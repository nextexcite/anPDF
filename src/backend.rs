use crate::error::{Error, Result};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(target_os = "linux")]
use std::io::{Seek, SeekFrom};
use std::{
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// One coarse progress event emitted through [`Control::report`]. Engines
/// and the dispatcher report named phases with an optional position within
/// a bounded series; front-ends (the CLI's stderr spinner) may render them
/// and agents may ignore them entirely.
#[derive(Debug, Clone)]
pub struct Progress {
    /// Operation phase, e.g. "staging", "inspect", "compress", "resample".
    pub phase: &'static str,
    /// Human detail line, e.g. "resampling images to 150 dpi".
    pub detail: String,
    /// Position within a bounded series (rung i of n) when known.
    pub step: Option<(u64, u64)>,
}

/// Front-end progress sink installed on [`Control`].
pub type ProgressSink = Arc<dyn Fn(&Progress) + Send + Sync>;

#[derive(Clone)]
pub struct Control {
    pub cancelled: Arc<AtomicBool>,
    pub deadline: Instant,
    /// Optional progress sink. Backends call `report()`; transports install
    /// it (or leave None — reporting is then a no-op).
    pub progress: Option<ProgressSink>,
}
impl Default for Control {
    fn default() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            deadline: Instant::now() + Duration::from_secs(60),
            progress: None,
        }
    }
}
impl Control {
    pub fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) || Instant::now() > self.deadline {
            Err(Error("TIMEOUT", None))
        } else {
            Ok(())
        }
    }
    /// Wall-clock budget left before the deadline; subprocess CPU limits
    /// derive from it so a worker never outlives its job.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
    /// Emit a coarse progress event to the optional sink installed by the
    /// calling front-end. Cheap no-op when no sink is installed.
    pub fn report(&self, phase: &'static str, detail: impl Into<String>, step: Option<(u64, u64)>) {
        if let Some(progress) = &self.progress {
            progress(&Progress {
                phase,
                detail: detail.into(),
                step,
            });
        }
    }
}
/// Wall-clock budget for a compress job: a 60 s base plus a per-MiB
/// allowance for image-resample passes, bounded at 10 minutes. Large
/// scanned documents need several minutes of resampling work that the flat
/// default deadline could never fit; the cap keeps the job bounded.
/// `ANPDF_JOB_DEADLINE_MS` overrides the budget for integration tests.
pub fn compress_deadline(input_bytes: u64) -> Duration {
    compress_deadline_targeted(input_bytes, false)
}
/// A size-targeted compress may run a second optimization phase — adaptive
/// page rasterization — after image resampling misses the target, so its
/// budget carries an extra bounded slice.
pub fn compress_deadline_targeted(input_bytes: u64, targeted: bool) -> Duration {
    if let Some(ms) = std::env::var("ANPDF_JOB_DEADLINE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
    {
        return Duration::from_millis(ms);
    }
    let extra = if targeted { 60 } else { 0 };
    Duration::from_secs(60 + input_bytes.div_ceil(1024 * 1024) * 20 + extra)
        .min(Duration::from_secs(600))
}
const MAX_JSON_OBJECTS: usize = 200_000;
const MAX_WALK_NODES: usize = 2_000_000;
const MAX_RESOURCE_WORK: usize = 250_000;
const MAX_CACHED_RESOURCE_ENTRIES: usize = 50_000;
const MAX_FORM_DEPTH: usize = 32;
const MAX_FORMS_PER_PAGE: usize = 256;
const MAX_PAGE_TREE_NODES: usize = 10_000;
pub const MAX_OUTLINE_ITEMS: usize = 1_000;
pub const MAX_OUTLINE_DEPTH: usize = 32;
const MAX_OUTLINE_TITLE_BYTES: usize = 4_096;
const MAX_OUTLINE_TITLE_HASH_BYTES: usize = 1024 * 1024;
const MAX_OUTLINE_WALK: usize = 20_000;
const MAX_EVIDENCE_ITEMS: usize = 2_000;
const MAX_EVIDENCE_DEPTH: u64 = 256;
const MAX_EVIDENCE_BYTES: usize = 256 * 1024;
const MAX_NAMED_DEST_WORK: usize = 50_000;
const MAX_NAMED_DEST_KEY_BYTES: usize = 1024 * 1024;
const MAX_DEST_CANON_BYTES: usize = 8_192;
const MAX_DEST_CANON_NODES: usize = 1_024;
const MAX_OUTLINE_CANON_BUDGET: usize = 256 * 1024;

#[cfg(target_os = "macos")]
pub(crate) fn child_rss_exceeded(pid: i32, limit: u64) -> bool {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast::<libc::c_void>(),
            size,
        )
    };
    rc == size && info.pti_resident_size > limit
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn child_rss_exceeded(pid: i32, limit: u64) -> bool {
    // Linux: read VmRSS from procfs so the RLIMIT_AS clamp's tolerated
    // failure path still leaves the worker's memory bounded.
    let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return false;
    };
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .is_some_and(|kb| kb * 1024 > limit)
}

#[derive(Clone, Copy)]
pub enum CompressMode {
    Lossless,
    Lossy { jpeg_quality: u8 },
}

/// A secret handed to a spawned backend worker without crossing argv, the
/// process environment, or any loggable surface: on Linux an inherited
/// anonymous `memfd` descriptor (`/proc/self/fd/N`); elsewhere a
/// staging-local file opened private (0o600) at creation and unlinked on
/// drop. The worker's argv carries only the descriptor or staging path,
/// which names a channel meaningless outside the spawned process.
struct SecretChannel {
    arg: String,
    _fd: Option<std::fs::File>,
    staging_file: Option<PathBuf>,
    inherit_fd: Option<libc::c_int>,
}
impl SecretChannel {
    /// `dir` is the job's private staging directory (the input or output's
    /// parent); it holds the file fallback and must already be private.
    fn new(dir: &Path, secret: &[u8]) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::FromRawFd;
            // Keep MFD_CLOEXEC set in the parent so unrelated workers spawned
            // concurrently never inherit the secret fd; only the intended qpdf
            // child clears FD_CLOEXEC inside its pre_exec hook.
            let fd = unsafe { libc::memfd_create(c"anpdf-secret".as_ptr(), libc::MFD_CLOEXEC) };
            if fd >= 0 {
                let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
                file.write_all(secret).and_then(|_| file.write_all(b"\n"))?;
                file.seek(SeekFrom::Start(0))?;
                return Ok(Self {
                    arg: format!("/proc/self/fd/{fd}"),
                    _fd: Some(file),
                    staging_file: None,
                    inherit_fd: Some(fd),
                });
            }
            // Older kernels lack memfd: fall through to a private file.
        }
        let path = dir.join(".anpdf-secret");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(secret).and_then(|_| file.write_all(b"\n"))?;
        file.sync_all()?;
        Ok(Self {
            arg: path
                .to_str()
                .ok_or(Error("ACCESS_DENIED", None))?
                .to_string(),
            _fd: Some(file),
            staging_file: Some(path),
            inherit_fd: None,
        })
    }
    fn arg(&self) -> &str {
        &self.arg
    }
    fn inherit_fd(&self) -> Option<libc::c_int> {
        self.inherit_fd
    }
}
impl Drop for SecretChannel {
    fn drop(&mut self) {
        if let Some(path) = &self.staging_file {
            let _ = std::fs::remove_file(path);
        }
    }
}
/// A random, unguessable owner password for callers who omit one, inside
/// the 127-byte specification bound and never persisted anywhere.
pub fn generated_owner() -> Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
fn invalid_password(stderr: &[u8]) -> bool {
    std::str::from_utf8(stderr).is_ok_and(|s| s.contains("invalid password"))
}

pub trait Backend: Send + Sync {
    fn inspect(
        &self,
        path: &Path,
        password: Option<&str>,
        control: &Control,
        deep: bool,
    ) -> Result<(Value, Vec<Value>)>;
    fn transform(
        &self,
        paths: &[PathBuf],
        pages: Option<&[u64]>,
        out: &Path,
        control: &Control,
    ) -> Result<Vec<Value>>;
    fn compress(
        &self,
        path: &Path,
        mode: CompressMode,
        out: &Path,
        control: &Control,
    ) -> Result<Vec<Value>>;
    fn encrypt(
        &self,
        input: &Path,
        out: &Path,
        user: &str,
        owner: &str,
        control: &Control,
    ) -> Result<Vec<Value>>;
    fn decrypt(
        &self,
        input: &Path,
        out: &Path,
        password: &str,
        control: &Control,
    ) -> Result<Vec<Value>>;
    /// Structural verification of a page's MediaBox and clipped visible box
    /// (inherited /CropBox intersected with /MediaBox, or MediaBox when
    /// /CropBox is verified absent). Default returns `None` for mock backends.
    fn page_boxes(
        &self,
        _path: &Path,
        _password: Option<&str>,
        _page: u64,
        _control: &Control,
    ) -> Result<Option<(PageBox, PageBox)>> {
        Ok(None)
    }
}

/// Raster pass used by the compression size ladder. One call covers the
/// whole search: the worker resamples oversized image XObjects at every
/// `rungs` (dpi cap, JPEG quality) pair, measures exact per-rung byte totals,
/// picks the gentlest rung fitting `target` (the hardest when none fits), and
/// saves once — the `Backend::compress` pass that follows only applies the
/// structural finish.
pub trait ImageResampler: Send + Sync {
    fn resample_images(
        &self,
        input: &Path,
        output: &Path,
        rungs: &[(u32, u8)],
        target: Option<u64>,
        control: &Control,
    ) -> Result<Value>;
}

pub const MAX_TEXT_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PNG_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_RENDER_SIDE: u32 = 8192;
pub const MAX_RENDER_PIXELS: u64 = 16 * 1024 * 1024;

pub fn validate_render_dimensions(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(Error("INTERNAL", None));
    }
    if width > MAX_RENDER_SIDE
        || height > MAX_RENDER_SIDE
        || u64::from(width) * u64::from(height) > MAX_RENDER_PIXELS
    {
        return Err(Error("LIMIT_EXCEEDED", None));
    }
    Ok(())
}

/// Return the contract's ExtractedPage objects and warnings from private staged input.
/// Providers must bound worker output and honor the shared job deadline/cancellation.
pub trait ExtractTextBackend: Send + Sync {
    fn extract_text(
        &self,
        input: &Path,
        pages: &[u64],
        control: &Control,
    ) -> Result<(Vec<Value>, Vec<Value>)>;
}

pub type PageBox = (f64, f64, f64, f64);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Crop {
    pub left: f64,
    pub bottom: f64,
    pub right: f64,
    pub top: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderSpec {
    pub page: u64,
    pub dpi: u32,
    pub include_annotations: bool,
    pub include_forms: bool,
    pub crop: Option<Crop>,
    pub page_boxes: Option<(PageBox, PageBox)>,
}

/// Write a PNG at the private staging path and return warnings, not a workspace path.
/// Enforce dimensions before allocating pixels; finish any worker before returning.
pub trait RenderPageBackend: Send + Sync {
    fn supports_crop(&self) -> bool {
        true
    }

    fn render_page(
        &self,
        input: &Path,
        spec: &RenderSpec,
        output: &Path,
        control: &Control,
    ) -> Result<Vec<Value>>;
}

/// Rebuild eligible pages as raster JPEGs at the gentlest rung fitting
/// `target`, editing the input document in place into `output`. Same isolation
/// rules as the resample worker: one bounded subprocess, staging-only paths,
/// summary JSON on stdout. Pages carrying text, annotations, layers or other
/// protected content keep their original objects.
pub trait PageRasterizer: Send + Sync {
    fn layered_document(&self, input: &Path, output: &Path, control: &Control) -> Result<Value>;

    fn rasterize_document(
        &self,
        input: &Path,
        output: &Path,
        rungs: &[(u32, u8)],
        target: Option<u64>,
        control: &Control,
    ) -> Result<Value>;
}

pub struct Qpdf {
    pub executable: PathBuf,
    pub exact: bool,
    /// Address-space bound for spawned workers; the resample worker needs
    /// more than qpdf since it holds decoded pixels and encoded rungs.
    pub as_limit: libc::rlim_t,
    /// CPU budget multiplier: parallel workers burn CPU across threads, so
    /// the resample worker gets remaining × its thread count.
    pub cpu_scale: u64,
}

pub(crate) fn limit_worker_as(
    cmd: &mut Command,
    file_limit: libc::rlim_t,
    cpu_secs: u64,
    as_limit: libc::rlim_t,
    inherit_fd: Option<libc::c_int>,
) {
    unsafe {
        cmd.pre_exec(move || {
            if let Some(fd) = inherit_fd {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            for (res, max) in [(libc::RLIMIT_FSIZE, file_limit), (libc::RLIMIT_NOFILE, 64)] {
                let r = libc::rlimit {
                    rlim_cur: max,
                    rlim_max: max,
                };
                if libc::setrlimit(res, &r) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            // A hard cap inherited from the parent cannot be raised; clamp
            // address space and CPU to it (and tolerate failure) rather than
            // fail the spawn — the parent's deadline/RSS poll still bounds
            // the worker.
            let mut cur: libc::rlimit = std::mem::zeroed();
            #[cfg(not(target_os = "macos"))]
            {
                let mut as_cap = as_limit;
                if libc::getrlimit(libc::RLIMIT_AS, &mut cur) == 0
                    && cur.rlim_max != libc::RLIM_INFINITY
                {
                    as_cap = as_cap.min(cur.rlim_max);
                }
                let r = libc::rlimit {
                    rlim_cur: as_cap,
                    rlim_max: as_cap,
                };
                let _ = libc::setrlimit(libc::RLIMIT_AS, &r);
            }
            #[cfg(target_os = "macos")]
            let _ = as_limit;
            let mut cpu_cap = cpu_secs as libc::rlim_t;
            if libc::getrlimit(libc::RLIMIT_CPU, &mut cur) == 0
                && cur.rlim_max != libc::RLIM_INFINITY
            {
                cpu_cap = cpu_cap.min(cur.rlim_max);
            }
            let r = libc::rlimit {
                rlim_cur: cpu_cap,
                rlim_max: cpu_cap,
            };
            let _ = libc::setrlimit(libc::RLIMIT_CPU, &r);
            Ok(())
        });
    }
}

fn bounded(mut r: impl Read, max: usize, overflow: Arc<AtomicBool>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut b = [0; 8192];
    loop {
        match r.read(&mut b) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() + n > max {
                    overflow.store(true, Ordering::Relaxed);
                    break;
                }
                out.extend_from_slice(&b[..n]);
            }
        }
    }
    out
}
impl Qpdf {
    pub(crate) fn run(
        &self,
        args: &[String],
        control: &Control,
    ) -> Result<(i32, Vec<u8>, Vec<u8>)> {
        self.run_with_fd(args, None, control)
    }
    fn run_with_fd(
        &self,
        args: &[String],
        inherit_fd: Option<libc::c_int>,
        control: &Control,
    ) -> Result<(i32, Vec<u8>, Vec<u8>)> {
        control.check()?;
        let mut cmd = Command::new(&self.executable);
        cmd.args(args)
            .env_clear()
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The worker's CPU budget tracks the job's remaining deadline: a
        // resample pass on a large scan needs far more CPU than the old flat
        // 60 s, and the parent still kills the process at the deadline.
        let cpu_secs = control
            .remaining()
            .as_secs()
            .saturating_mul(self.cpu_scale.max(1))
            .saturating_add(30)
            .clamp(30, 600);
        limit_worker_as(
            &mut cmd,
            250 * 1024 * 1024,
            cpu_secs,
            self.as_limit,
            inherit_fd,
        );
        let mut child = cmd
            .spawn()
            .map_err(|_| Error("BACKEND_UNAVAILABLE", None))?;
        let pid = child.id() as i32;
        let overflow = Arc::new(AtomicBool::new(false));
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let f = overflow.clone();
        let out = std::thread::spawn(move || bounded(stdout, 32 * 1024 * 1024, f));
        let f = overflow.clone();
        let err = std::thread::spawn(move || bounded(stderr, 65536, f));
        let status = loop {
            let mem_exceeded = child_rss_exceeded(pid, self.as_limit);
            if control.check().is_err() || overflow.load(Ordering::Relaxed) || mem_exceeded {
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                let _ = child.wait();
                let _ = out.join();
                let _ = err.join();
                return Err(Error(
                    if mem_exceeded || overflow.load(Ordering::Relaxed) {
                        "LIMIT_EXCEEDED"
                    } else {
                        "TIMEOUT"
                    },
                    None,
                ));
            }
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => {
                    unsafe { libc::kill(-pid, libc::SIGKILL) };
                    let _ = child.wait();
                    let _ = out.join();
                    let _ = err.join();
                    return Err(Error("INTERNAL", None));
                }
            }
        };
        // Kill descendants before joining pipe readers, even if the leader exited.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        let bytes = out.join().map_err(|_| Error("INTERNAL", None))?;
        let err_bytes = err.join().unwrap_or_default();
        if overflow.load(Ordering::Relaxed) {
            return Err(Error("LIMIT_EXCEEDED", None));
        }
        if status.code().is_none() {
            return Err(Error("LIMIT_EXCEEDED", None));
        }
        Ok((status.code().unwrap(), bytes, err_bytes))
    }
    /// Run one qpdf invocation described by a job JSON document. The
    /// document — which may carry passwords — reaches the worker through
    /// an inherited descriptor or private staging file; argv stays clean
    /// and secrets survive line breaks (a `--password-file` reads only
    /// its first line).
    fn run_job(
        &self,
        dir: &Path,
        job: &Value,
        control: &Control,
    ) -> Result<(i32, Vec<u8>, Vec<u8>)> {
        let bytes = serde_json::to_vec(job).map_err(|_| Error("INTERNAL", None))?;
        let channel = SecretChannel::new(dir, &bytes)?;
        self.run_with_fd(
            &[format!("--job-json-file={}", channel.arg())],
            channel.inherit_fd(),
            control,
        )
    }
    fn qualified(&self, control: &Control) -> Result<Vec<Value>> {
        let (code, bytes, _) = self.run(&["--version".into()], control)?;
        let exact = self.exact || std::env::var_os("ANPDF_QPDF_EXACT").is_some_and(|v| v == "1");
        let version = qpdf_version(&bytes).ok_or(Error("BACKEND_UNAVAILABLE", None))?;
        if code != 0 || !supported_version(version, exact) {
            return Err(Error("BACKEND_UNAVAILABLE", None));
        }
        Ok(if version == (12, 4, 2) {
            vec![]
        } else {
            vec![
                json!({"code":"BACKEND_VERSION_UNTESTED","message":"This qpdf 12.x version is accepted but only 12.4.2 is qualified."}),
            ]
        })
    }
    fn preservation_evidence(
        &self,
        v: &Value,
        path: &str,
        password: Option<&str>,
        control: &Control,
    ) -> Result<(bool, Value)> {
        let dir = Path::new(path)
            .parent()
            .ok_or(Error("ACCESS_DENIED", None))?;
        let objs = &v["qpdf"][1];
        let trailer = &objs["trailer"]["value"];
        let info = trailer
            .get("/Info")
            .map(|i| i.as_str().and_then(|r| resolve_obj(objs, r)).unwrap_or(i));
        let catalog = trailer["/Root"].as_str().and_then(|r| resolve_obj(objs, r));
        let xmp = catalog.and_then(|c| c.get("/Metadata"));
        let mut evidence = json!({});
        let mut metadata = vec![info.cloned().unwrap_or(Value::Null)];
        let mut metadata_known = !walk_any(&json!(info), |m| {
            m.values().any(|v| {
                v.as_str()
                    .is_some_and(|s| s.ends_with(" R") && !s.starts_with("u:"))
            })
        })?;
        if let Some(xmp) = xmp {
            if let Some(reference) = xmp.as_str().and_then(|r| r.strip_suffix(" R")) {
                let mut job = json!({
                    "inputFile": path,
                    "showObject": reference.replace(' ', ","),
                    "filteredStreamData": "",
                });
                if let Some(p) = password {
                    job["password"] = p.into();
                }
                let (code, bytes, _) = self.run_job(dir, &job, control)?;
                if code == 0 {
                    metadata.push(json!(hex_hash(&bytes)));
                } else {
                    metadata_known = false;
                }
            } else {
                metadata_known = false;
            }
        }
        if metadata_known {
            evidence["metadata"] = json!(hex_hash(
                &serde_json::to_vec(&metadata).map_err(|_| Error("INTERNAL", None))?
            ));
        }
        if let Some(attachments) = v["attachments"].as_object() {
            let mut normalized = json!({});
            let mut known = true;
            for (key, attachment) in attachments {
                if attachment["streams"]
                    .as_object()
                    .is_none_or(|m| m.len() != 1)
                {
                    known = false;
                    break;
                }
                let mut job = json!({"inputFile": path, "showAttachment": key});
                if let Some(p) = password {
                    job["password"] = p.into();
                }
                let extracted = self.run_job(dir, &job, control);
                control.check()?;
                let Ok((0, bytes, _)) = extracted else {
                    known = false;
                    break;
                };
                let mut detail = attachment.clone();
                if let Some(map) = detail.as_object_mut() {
                    map.remove("filespec");
                    map.remove("preferredcontents");
                }
                normalized[key] = json!({"detail":detail,"sha256":hex_hash(&bytes)});
            }
            if known {
                evidence["attachments"] = json!(hex_hash(
                    &serde_json::to_vec(&normalized).map_err(|_| Error("INTERNAL", None))?
                ));
            }
        }
        Ok((info.is_some() || xmp.is_some(), evidence))
    }
}
fn hex_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn qpdf_version(bytes: &[u8]) -> Option<(u64, u64, u64)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let version = text.lines().next()?.strip_prefix("qpdf version ")?;
    let parts = version.split('.').collect::<Vec<_>>();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some((
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ))
}
fn supported_version(version: (u64, u64, u64), exact: bool) -> bool {
    version == (12, 4, 2) || (!exact && version.0 == 12 && version >= (12, 4, 2))
}
fn warning(code: i32) -> Vec<Value> {
    if code == 3 {
        vec![
            json!({"code":"QPDF_WARNINGS","message":"qpdf reported structural warnings; appearance and signature trust are not checked."}),
        ]
    } else {
        vec![]
    }
}
fn walk_any(
    root: &Value,
    mut pred: impl FnMut(&serde_json::Map<String, Value>) -> bool,
) -> Result<bool> {
    let mut stack = vec![root];
    let mut visited = 0usize;
    while let Some(node) = stack.pop() {
        visited += 1;
        if visited > MAX_WALK_NODES {
            return Err(Error("LIMIT_EXCEEDED", None));
        }
        match node {
            Value::Object(m) => {
                if pred(m) {
                    return Ok(true);
                }
                stack.extend(m.values());
            }
            Value::Array(a) => stack.extend(a.iter()),
            _ => {}
        }
    }
    Ok(false)
}
fn walk(v: &Value, key: &str) -> Result<bool> {
    walk_any(v, |m| m.contains_key(key))
}
fn sig(v: &Value) -> Result<bool> {
    walk_any(v, |m| {
        // The /Encrypt dictionary also carries /Perms (encrypted permission
        // bytes) — its /Filter names a security handler, never a signature.
        let encryption_dict = m.get("/Filter").is_some_and(|x| x == "/Standard");
        !encryption_dict
            && (m.get("/Type").is_some_and(|x| x == "/Sig")
                || m.get("/FT").is_some_and(|x| x == "/Sig")
                || m.contains_key("/ByteRange")
                || m.contains_key("/Perms"))
    })
}
fn resolve_obj<'a>(objs: &'a Value, r: &str) -> Option<&'a Value> {
    if !is_indirect_ref(r) {
        return None;
    }
    objs.get(format!("obj:{r}")).and_then(|o| o.get("value"))
}
fn resolve_dict<'a>(objs: &'a Value, v: &'a Value) -> Option<&'a Value> {
    match v {
        Value::Object(_) => Some(v),
        Value::String(r) if is_indirect_ref(r) => objs
            .get(format!("obj:{r}"))
            .and_then(|o| {
                o.get("value")
                    .or_else(|| o.get("stream").and_then(|s| s.get("dict")))
            })
            .filter(|d| d.is_object()),
        _ => None,
    }
}
fn is_indirect_ref(s: &str) -> bool {
    if s.len() > 32 {
        return false;
    }
    let Some(rest) = s.strip_suffix(" R") else {
        return false;
    };
    let Some((obj, gen_num)) = rest.split_once(' ') else {
        return false;
    };
    !obj.is_empty()
        && obj.bytes().all(|b| b.is_ascii_digit())
        && !gen_num.is_empty()
        && gen_num.bytes().all(|b| b.is_ascii_digit())
}
fn resolve_indirect<'a>(objs: &'a Value, mut v: &'a Value) -> &'a Value {
    for _ in 0..8 {
        let Some(r) = v.as_str().filter(|s| is_indirect_ref(s)) else {
            break;
        };
        let Some(resolved) = objs.get(format!("obj:{r}")).and_then(|o| {
            o.get("value")
                .or_else(|| o.get("stream").and_then(|s| s.get("dict")))
        }) else {
            break;
        };
        v = resolved;
    }
    v
}
enum InheritedAttr<'a> {
    Found(Option<&'a str>, &'a Value),
    Absent,
    Indeterminate,
}
fn inherited_attr_checked<'a>(objs: &'a Value, start: &'a Value, key: &str) -> InheritedAttr<'a> {
    let mut cur = start;
    let mut seen = Vec::new();
    for _ in 0..32 {
        if !cur.is_object() {
            return InheritedAttr::Indeterminate;
        }
        if let Some(v) = cur.get(key) {
            return InheritedAttr::Found(v.as_str().filter(|s| is_indirect_ref(s)), v);
        }
        let Some(parent_val) = cur.get("/Parent") else {
            return InheritedAttr::Absent;
        };
        if parent_val.is_null() {
            return InheritedAttr::Absent;
        }
        let Some(parent_ref) = parent_val.as_str().filter(|s| is_indirect_ref(s)) else {
            return InheritedAttr::Indeterminate;
        };
        if seen.contains(&parent_ref) {
            return InheritedAttr::Indeterminate;
        }
        seen.push(parent_ref);
        let Some(next) = resolve_obj(objs, parent_ref).filter(|v| v.is_object()) else {
            return InheritedAttr::Indeterminate;
        };
        cur = next;
    }
    InheritedAttr::Indeterminate
}
fn inherited_attr<'a>(objs: &'a Value, start: &'a Value, key: &str) -> Option<&'a Value> {
    match inherited_attr_checked(objs, start, key) {
        InheritedAttr::Found(_, v) => Some(v),
        InheritedAttr::Absent | InheritedAttr::Indeterminate => None,
    }
}
fn resolve_indirect_strict<'a>(objs: &'a Value, mut v: &'a Value) -> Result<&'a Value> {
    for _ in 0..8 {
        let Some(r) = v.as_str().filter(|s| is_indirect_ref(s)) else {
            return Ok(v);
        };
        v = resolve_obj(objs, r).ok_or(Error("INVALID_PDF", None))?;
    }
    if v.as_str().is_some_and(is_indirect_ref) {
        return Err(Error("INVALID_PDF", None));
    }
    Ok(v)
}
fn parse_qpdf_box(objs: &Value, v: &Value) -> Result<PageBox> {
    let v = resolve_indirect_strict(objs, v)?;
    let [a, b, c, d] = v.as_array().ok_or(Error("INVALID_PDF", None))?.as_slice() else {
        return Err(Error("INVALID_PDF", None));
    };
    let num = |elem: &Value| -> Result<f64> {
        let resolved = resolve_indirect_strict(objs, elem)?;
        if let Some(i) = resolved.as_i64() {
            if !(-9_007_199_254_740_992..=9_007_199_254_740_992).contains(&i) {
                return Err(Error("INVALID_PDF", None));
            }
            return Ok(i as f64);
        }
        if let Some(u) = resolved.as_u64() {
            if u > 9_007_199_254_740_992 {
                return Err(Error("INVALID_PDF", None));
            }
            return Ok(u as f64);
        }
        let n = resolved.as_f64().ok_or(Error("INVALID_PDF", None))?;
        if !n.is_finite() {
            return Err(Error("INVALID_PDF", None));
        }
        Ok(n)
    };
    let [x0, y0, x1, y1] = [num(a)?, num(b)?, num(c)?, num(d)?];
    let (l, r) = (x0.min(x1), x0.max(x1));
    let (b, t) = (y0.min(y1), y0.max(y1));
    if l < r && b < t {
        Ok((l, b, r, t))
    } else {
        Err(Error("INVALID_PDF", None))
    }
}
fn extract_page_boxes_from_qpdf(
    v: &Value,
    page_num: u64,
    control: &Control,
) -> Result<(PageBox, PageBox)> {
    let objs = v["qpdf"]
        .as_array()
        .and_then(|a| a.get(1))
        .filter(|m| m.is_object())
        .ok_or(Error("INVALID_PDF", None))?;
    if objs.as_object().is_some_and(|m| m.len() > MAX_JSON_OBJECTS) {
        return Err(Error("LIMIT_EXCEEDED", None));
    }
    let root_ref = objs
        .get("trailer")
        .and_then(|t| t.get("value"))
        .and_then(|t| t.get("/Root"))
        .and_then(Value::as_str)
        .filter(|s| is_indirect_ref(s))
        .ok_or(Error("INVALID_PDF", None))?;
    let catalog = resolve_obj(objs, root_ref)
        .and_then(Value::as_object)
        .ok_or(Error("INVALID_PDF", None))?;
    let pages_root = catalog
        .get("/Pages")
        .filter(|v| !v.is_null())
        .ok_or(Error("INVALID_PDF", None))?;

    let mut stack: Vec<(Option<&str>, &Value, Option<usize>, usize)> = vec![(
        pages_root.as_str().filter(|s| is_indirect_ref(s)),
        pages_root,
        None,
        0,
    )];
    let mut nodes: Vec<(&Value, Option<usize>)> = Vec::new();
    let mut visited_nodes = std::collections::HashSet::new();
    let mut seen_page_refs = std::collections::HashSet::new();
    let mut walked = 0usize;
    let mut leaf_count = 0u64;

    while let Some((maybe_ref, val, parent_idx, depth)) = stack.pop() {
        walked += 1;
        if walked.is_multiple_of(256) {
            control.check()?;
        }
        if walked > MAX_PAGE_TREE_NODES {
            return Err(Error("LIMIT_EXCEEDED", None));
        }
        if depth >= 64 {
            return Err(Error("INVALID_PDF", None));
        }
        let dict_val = if let Some(r) = maybe_ref {
            resolve_obj(objs, r)
        } else if val.is_object() {
            Some(val)
        } else {
            None
        }
        .ok_or(Error("INVALID_PDF", None))?;
        let dict = dict_val.as_object().ok_or(Error("INVALID_PDF", None))?;
        match parent_idx {
            None => {
                if dict.get("/Parent").is_some_and(|v| !v.is_null()) {
                    return Err(Error("INVALID_PDF", None));
                }
            }
            Some(pidx) => {
                let parent_ref = dict
                    .get("/Parent")
                    .and_then(Value::as_str)
                    .filter(|s| is_indirect_ref(s))
                    .ok_or(Error("INVALID_PDF", None))?;
                let resolved_parent =
                    resolve_obj(objs, parent_ref).ok_or(Error("INVALID_PDF", None))?;
                if !std::ptr::eq(resolved_parent, nodes[pidx].0) {
                    return Err(Error("INVALID_PDF", None));
                }
            }
        }
        let cur_idx = nodes.len();
        nodes.push((dict_val, parent_idx));
        let raw_ty = dict.get("/Type").ok_or(Error("INVALID_PDF", None))?;
        let ty = resolve_indirect_strict(objs, raw_ty)?
            .as_str()
            .ok_or(Error("INVALID_PDF", None))?;
        match ty {
            "/Pages" => {
                if !visited_nodes.insert(std::ptr::from_ref(dict_val) as usize) {
                    return Err(Error("INVALID_PDF", None));
                }
                let kids_val = dict
                    .get("/Kids")
                    .filter(|v| !v.is_null())
                    .ok_or(Error("INVALID_PDF", None))?;
                let kids = resolve_indirect_strict(objs, kids_val)?
                    .as_array()
                    .ok_or(Error("INVALID_PDF", None))?;
                if walked
                    .saturating_add(stack.len())
                    .saturating_add(kids.len())
                    > MAX_PAGE_TREE_NODES
                {
                    return Err(Error("LIMIT_EXCEEDED", None));
                }
                for kid in kids.iter().rev() {
                    let kid_ref = kid.as_str().filter(|s| is_indirect_ref(s));
                    stack.push((kid_ref, kid, Some(cur_idx), depth + 1));
                }
            }
            "/Page" => {
                if parent_idx.is_none() || dict.get("/Kids").is_some_and(|v| !v.is_null()) {
                    return Err(Error("INVALID_PDF", None));
                }
                if let Some(r) = maybe_ref
                    && !seen_page_refs.insert(r)
                {
                    return Err(Error("INVALID_PDF", None));
                }
                leaf_count += 1;
                if leaf_count > 2000 {
                    return Err(Error("LIMIT_EXCEEDED", None));
                }
                if leaf_count == page_num {
                    let resolve_chain = |key: &str| -> Result<Option<PageBox>> {
                        let mut idx_opt = Some(cur_idx);
                        while let Some(idx) = idx_opt {
                            let d = nodes[idx].0.as_object().ok_or(Error("INVALID_PDF", None))?;
                            if let Some(raw) = d.get(key)
                                && !raw.is_null()
                            {
                                let resolved = resolve_indirect_strict(objs, raw)?;
                                if !resolved.is_null() {
                                    return Ok(Some(parse_qpdf_box(objs, resolved)?));
                                }
                            }
                            idx_opt = nodes[idx].1;
                        }
                        Ok(None)
                    };
                    let media = resolve_chain("/MediaBox")?.ok_or(Error("INVALID_PDF", None))?;
                    let visible = match resolve_chain("/CropBox")? {
                        Some(c) => {
                            let (l, b, r, t) = (
                                media.0.max(c.0),
                                media.1.max(c.1),
                                media.2.min(c.2),
                                media.3.min(c.3),
                            );
                            if l < r && b < t {
                                (l, b, r, t)
                            } else {
                                return Err(Error("INVALID_PDF", None));
                            }
                        }
                        None => media,
                    };
                    return Ok((media, visible));
                }
            }
            _ => return Err(Error("INVALID_PDF", None)),
        }
    }
    Err(Error("INVALID_PDF", None))
}
fn qpdf_text_slice(v: &Value) -> Option<&str> {
    let s = v.as_str()?;
    if let Some(u) = s.strip_prefix("u:") {
        Some(u)
    } else if s.starts_with("b:") {
        None
    } else {
        Some(s)
    }
}
fn qpdf_text(v: &Value) -> Option<String> {
    qpdf_text_slice(v).map(str::to_string)
}
fn bounded_utf8_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}
fn extract_metadata(objs: &Value) -> Value {
    let mut map = serde_json::Map::new();
    let info = match objs
        .get("trailer")
        .and_then(|t| t.get("value"))
        .and_then(|t| t.get("/Info"))
    {
        Some(Value::String(r)) => resolve_obj(objs, r),
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    if let Some(info) = info {
        for (pdf_key, json_key) in [
            ("/Title", "title"),
            ("/Author", "author"),
            ("/Subject", "subject"),
            ("/Keywords", "keywords"),
            ("/Creator", "creator"),
            ("/Producer", "producer"),
            ("/CreationDate", "creationDate"),
            ("/ModDate", "modDate"),
        ] {
            if let Some(text) = info.get(pdf_key).and_then(qpdf_text) {
                map.insert(json_key.to_string(), Value::String(text));
            }
        }
    }
    Value::Object(map)
}
struct PageRef<'a> {
    object: Option<&'a str>,
    dict: Option<&'a Value>,
    page_num: u64,
    label: Option<&'a str>,
    images: Option<&'a [Value]>,
}

fn extract_page_refs<'a>(
    v: &'a Value,
    objs: &'a Value,
    control: &Control,
) -> Result<Vec<PageRef<'a>>> {
    if let Some(pages) = v.get("pages").and_then(Value::as_array) {
        if pages.len() > 2000 {
            return Err(Error("LIMIT_EXCEEDED", None));
        }
        return Ok(pages
            .iter()
            .enumerate()
            .map(|(idx, p)| {
                let obj = p["object"].as_str();
                PageRef {
                    object: obj,
                    dict: obj.and_then(|r| resolve_obj(objs, r)),
                    page_num: p["pageposfrom1"].as_u64().unwrap_or((idx + 1) as u64),
                    label: p["label"].as_str(),
                    images: p["images"].as_array().map(Vec::as_slice),
                }
            })
            .collect());
    }
    if !objs.is_object() {
        return Err(Error("PRESERVATION_UNKNOWN", None));
    }
    let root_ref = objs
        .get("trailer")
        .and_then(|t| t.get("value"))
        .and_then(|t| t.get("/Root"))
        .and_then(Value::as_str)
        .filter(|s| is_indirect_ref(s))
        .ok_or(Error("INVALID_PDF", None))?;
    let catalog = resolve_obj(objs, root_ref)
        .and_then(Value::as_object)
        .ok_or(Error("INVALID_PDF", None))?;
    let pages_root = catalog
        .get("/Pages")
        .filter(|v| !v.is_null())
        .ok_or(Error("INVALID_PDF", None))?;

    let mut stack: Vec<(Option<&'a str>, &'a Value)> = vec![(
        pages_root.as_str().filter(|s| is_indirect_ref(s)),
        pages_root,
    )];
    let mut visited_nodes = std::collections::HashSet::new();
    let mut seen_page_refs = std::collections::HashSet::new();
    let mut walked = 0usize;
    let mut leaves = Vec::new();

    while let Some((maybe_ref, val)) = stack.pop() {
        walked += 1;
        if walked.is_multiple_of(256) {
            control.check()?;
        }
        if walked > MAX_PAGE_TREE_NODES {
            return Err(Error("LIMIT_EXCEEDED", None));
        }
        let dict_val = if let Some(r) = maybe_ref {
            resolve_obj(objs, r)
        } else if val.is_object() {
            Some(val)
        } else {
            None
        }
        .ok_or(Error("INVALID_PDF", None))?;
        let dict = dict_val.as_object().ok_or(Error("INVALID_PDF", None))?;
        let ty = dict.get("/Type").and_then(Value::as_str);
        let is_pages = ty == Some("/Pages") || (ty != Some("/Page") && dict.contains_key("/Kids"));
        if is_pages {
            if !visited_nodes.insert(std::ptr::from_ref(dict_val) as usize) {
                return Err(Error("INVALID_PDF", None));
            }
            if let Some(kids_val) = dict.get("/Kids").filter(|v| !v.is_null()) {
                let kids = resolve_indirect(objs, kids_val)
                    .as_array()
                    .ok_or(Error("INVALID_PDF", None))?;
                if walked
                    .saturating_add(stack.len())
                    .saturating_add(kids.len())
                    > MAX_PAGE_TREE_NODES
                {
                    return Err(Error("LIMIT_EXCEEDED", None));
                }
                for kid in kids.iter().rev() {
                    let kid_ref = kid.as_str().filter(|s| is_indirect_ref(s));
                    stack.push((kid_ref, kid));
                }
            }
        } else {
            if let Some(r) = maybe_ref
                && !seen_page_refs.insert(r)
            {
                return Err(Error("INVALID_PDF", None));
            }
            if leaves.len() >= 2000 {
                return Err(Error("LIMIT_EXCEEDED", None));
            }
            leaves.push(PageRef {
                object: maybe_ref,
                dict: Some(dict_val),
                page_num: (leaves.len() + 1) as u64,
                label: None,
                images: None,
            });
        }
    }
    Ok(leaves)
}

enum ResolvedDest {
    Page(u64, Option<String>),
    Action(Option<String>),
    None,
    Broken,
}

struct OutlineExtraction {
    has_outline: bool,
    outline: Vec<Value>,
    truncated: bool,
    bookmarks_evidence: Option<String>,
}

struct NamedDests<'a> {
    name_dests: std::collections::HashMap<&'a str, &'a Value>,
    string_dests: std::collections::HashMap<&'a str, &'a Value>,
    max_name_key_len: usize,
    max_string_key_len: usize,
    lookup_byte_budget: usize,
    lookup_cache: std::collections::HashMap<usize, Option<&'a Value>>,
    complete: bool,
}

struct BoundedBuf<'a> {
    buf: Vec<u8>,
    limit: usize,
    shared_budget: &'a mut usize,
}

impl std::io::Write for BoundedBuf<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "destination canonicalization byte limit exceeded",
            ));
        }
        if *self.shared_budget < data.len() {
            *self.shared_budget = 0;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "outline canonicalization budget exceeded",
            ));
        }
        *self.shared_budget -= data.len();
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn canonical_static_value(
    v: &Value,
    depth: usize,
    nodes: &mut usize,
    out: &mut BoundedBuf<'_>,
) -> Option<()> {
    use std::io::Write as _;
    if depth > 16 || *nodes == 0 {
        return None;
    }
    *nodes -= 1;
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => {
            serde_json::to_writer(&mut *out, v).ok()?;
        }
        Value::String(s) => {
            if is_indirect_ref(s) {
                return None;
            }
            serde_json::to_writer(&mut *out, s).ok()?;
        }
        Value::Array(arr) => {
            if arr.len() > *nodes {
                return None;
            }
            out.write_all(b"[").ok()?;
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.write_all(b",").ok()?;
                }
                canonical_static_value(item, depth + 1, nodes, out)?;
            }
            out.write_all(b"]").ok()?;
        }
        Value::Object(map) => {
            if map.len() > *nodes {
                return None;
            }
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.write_all(b"{").ok()?;
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.write_all(b",").ok()?;
                }
                serde_json::to_writer(&mut *out, *k).ok()?;
                out.write_all(b":").ok()?;
                canonical_static_value(&map[*k], depth + 1, nodes, out)?;
            }
            out.write_all(b"}").ok()?;
        }
    }
    Some(())
}

fn canonical_static_slice(
    items: &[Value],
    depth: usize,
    nodes: &mut usize,
    out: &mut BoundedBuf<'_>,
) -> Option<()> {
    use std::io::Write as _;
    if depth > 16 || *nodes == 0 {
        return None;
    }
    *nodes -= 1;
    if items.len() > *nodes {
        return None;
    }
    out.write_all(b"[").ok()?;
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.write_all(b",").ok()?;
        }
        canonical_static_value(item, depth + 1, nodes, out)?;
    }
    out.write_all(b"]").ok()?;
    Some(())
}

enum CanonTarget<'a> {
    Value(&'a Value),
    Slice(&'a [Value], usize),
}

fn canonical_hash_cached(
    target: CanonTarget<'_>,
    shared_budget: &mut usize,
    cache: &mut std::collections::HashMap<usize, Option<String>>,
) -> Option<String> {
    let key = match target {
        CanonTarget::Value(v) => std::ptr::from_ref(v) as usize,
        CanonTarget::Slice(_, k) => k,
    };
    if let Some(cached) = cache.get(&key) {
        return cached.clone();
    }
    let mut writer = BoundedBuf {
        buf: Vec::new(),
        limit: MAX_DEST_CANON_BYTES,
        shared_budget,
    };
    let mut nodes = MAX_DEST_CANON_NODES;
    let ok = match target {
        CanonTarget::Value(v) => canonical_static_value(v, 0, &mut nodes, &mut writer).is_some(),
        CanonTarget::Slice(items, _) => {
            canonical_static_slice(items, 0, &mut nodes, &mut writer).is_some()
        }
    };
    let digest = ok.then(|| hex_hash(&writer.buf));
    cache.insert(key, digest.clone());
    digest
}

fn collect_named_dests<'a>(
    objs: &'a Value,
    catalog: &'a serde_json::Map<String, Value>,
    control: &Control,
) -> Result<NamedDests<'a>> {
    let mut dests = NamedDests {
        name_dests: std::collections::HashMap::new(),
        string_dests: std::collections::HashMap::new(),
        max_name_key_len: 0,
        max_string_key_len: 0,
        lookup_byte_budget: MAX_NAMED_DEST_KEY_BYTES,
        lookup_cache: std::collections::HashMap::new(),
        complete: true,
    };
    let mut budget = MAX_NAMED_DEST_WORK;
    let mut key_byte_budget = MAX_NAMED_DEST_KEY_BYTES;
    let mut seen_key_ptrs = std::collections::HashSet::new();
    let mut steps = 0usize;

    if let Some(dests_entry) = catalog.get("/Dests") {
        if let Some(map) = resolve_dict(objs, dests_entry).and_then(Value::as_object) {
            for (k, v) in map {
                steps += 1;
                if steps.is_multiple_of(256) {
                    control.check()?;
                }
                if budget == 0 || k.len() > key_byte_budget {
                    dests.complete = false;
                    return Ok(dests);
                }
                budget -= 1;
                key_byte_budget -= k.len();
                dests.max_name_key_len = dests.max_name_key_len.max(k.len());
                // /Catalog /Dests maps PDF Name objects (keys starting with '/').
                dests.name_dests.insert(k.as_str(), v);
            }
        } else if !dests_entry.is_null() {
            dests.complete = false;
        }
    }

    if let Some(names_entry) = catalog.get("/Names")
        && let Some(names_dict) = resolve_dict(objs, names_entry).and_then(Value::as_object)
        && let Some(tree_entry) = names_dict.get("/Dests")
        && !tree_entry.is_null()
    {
        let mut stack = vec![tree_entry];
        let mut seen_nodes = std::collections::HashSet::new();
        while let Some(node_val) = stack.pop() {
            steps += 1;
            if steps.is_multiple_of(256) {
                control.check()?;
            }
            if budget == 0 {
                dests.complete = false;
                break;
            }
            budget -= 1;
            if let Some(r) = node_val.as_str().filter(|s| is_indirect_ref(s))
                && !seen_nodes.insert(r)
            {
                dests.complete = false;
                continue;
            }
            let Some(node) = resolve_dict(objs, node_val).and_then(Value::as_object) else {
                dests.complete = false;
                continue;
            };
            if let Some(pairs) = node
                .get("/Names")
                .map(|v| resolve_indirect(objs, v))
                .and_then(Value::as_array)
            {
                for chunk in pairs.chunks(2) {
                    steps += 1;
                    if steps.is_multiple_of(256) {
                        control.check()?;
                    }
                    if chunk.len() != 2 || budget == 0 {
                        dests.complete = false;
                        break;
                    }
                    budget -= 1;
                    // /Catalog /Names /Dests maps PDF string objects (qpdf "u:" / "b:").
                    let key_val = resolve_indirect(objs, &chunk[0]);
                    let Some(raw_key) = key_val.as_str().filter(|s| !is_indirect_ref(s)) else {
                        dests.complete = false;
                        continue;
                    };
                    let key_ptr = std::ptr::from_ref(key_val) as usize;
                    if !seen_key_ptrs.insert(key_ptr) {
                        dests.complete = false;
                        continue;
                    }
                    if raw_key.len() > key_byte_budget {
                        dests.complete = false;
                        break;
                    }
                    key_byte_budget -= raw_key.len();
                    dests.max_string_key_len = dests.max_string_key_len.max(raw_key.len());
                    dests.string_dests.insert(raw_key, &chunk[1]);
                }
            }
            if let Some(kids) = node
                .get("/Kids")
                .map(|v| resolve_indirect(objs, v))
                .and_then(Value::as_array)
            {
                if stack.len().saturating_add(kids.len()) > budget {
                    dests.complete = false;
                    break;
                }
                for kid in kids.iter().rev() {
                    stack.push(kid);
                }
            }
        }
    }
    Ok(dests)
}

#[allow(clippy::too_many_arguments)]
fn resolve_explicit_dest<'a>(
    objs: &'a Value,
    val: &'a Value,
    page_by_obj: &std::collections::HashMap<&str, u64>,
    named_dests: &mut Option<NamedDests<'a>>,
    catalog: Option<&'a serde_json::Map<String, Value>>,
    need_evidence: bool,
    canon_budget: &mut usize,
    dest_hash_cache: &mut std::collections::HashMap<usize, Option<String>>,
    control: &Control,
) -> Result<ResolvedDest> {
    let mut cur = resolve_indirect(objs, val);
    if let Some(key) = cur.as_str()
        && !is_indirect_ref(key)
    {
        if named_dests.is_none()
            && let Some(cat) = catalog
        {
            *named_dests = Some(collect_named_dests(objs, cat, control)?);
        }
        let Some(nd) = named_dests.as_mut() else {
            return Ok(ResolvedDest::Broken);
        };
        let is_name = key.starts_with('/');
        let max_len = if is_name {
            nd.max_name_key_len
        } else {
            nd.max_string_key_len
        };
        if key.len() > max_len {
            return Ok(ResolvedDest::Broken);
        }
        let key_ptr = std::ptr::from_ref(cur) as usize;
        let found = if let Some(cached) = nd.lookup_cache.get(&key_ptr) {
            *cached
        } else if key.len() > nd.lookup_byte_budget {
            nd.complete = false;
            nd.lookup_cache.insert(key_ptr, None);
            None
        } else {
            nd.lookup_byte_budget -= key.len();
            let hit = if is_name {
                nd.name_dests.get(key).copied()
            } else {
                nd.string_dests.get(key).copied()
            };
            nd.lookup_cache.insert(key_ptr, hit);
            hit
        };
        let Some(target) = found else {
            return Ok(ResolvedDest::Broken);
        };
        cur = resolve_indirect(objs, target);
    }
    if let Some(dict) = cur.as_object() {
        let Some(inner) = dict.get("/D") else {
            return Ok(ResolvedDest::Broken);
        };
        cur = resolve_indirect(objs, inner);
    }
    let Some(arr) = cur.as_array() else {
        return Ok(ResolvedDest::Broken);
    };
    let Some(first_ref) = arr
        .first()
        .and_then(Value::as_str)
        .filter(|s| is_indirect_ref(s))
    else {
        return Ok(ResolvedDest::Broken);
    };
    let Some(&page_pos) = page_by_obj.get(first_ref) else {
        return Ok(ResolvedDest::Broken);
    };
    let dest_hash = if need_evidence {
        canonical_hash_cached(
            CanonTarget::Slice(&arr[1..], std::ptr::from_ref(cur) as usize),
            canon_budget,
            dest_hash_cache,
        )
    } else {
        None
    };
    Ok(ResolvedDest::Page(page_pos, dest_hash))
}

#[allow(clippy::too_many_arguments)]
fn resolve_outline_dest<'a>(
    objs: &'a Value,
    node: &'a serde_json::Map<String, Value>,
    page_by_obj: &std::collections::HashMap<&str, u64>,
    named_dests: &mut Option<NamedDests<'a>>,
    catalog: Option<&'a serde_json::Map<String, Value>>,
    need_evidence: bool,
    canon_budget: &mut usize,
    dest_hash_cache: &mut std::collections::HashMap<usize, Option<String>>,
    control: &Control,
) -> Result<ResolvedDest> {
    let dest_entry = node.get("/Dest").filter(|v| !v.is_null());
    let action_entry = node.get("/A").filter(|v| !v.is_null());
    if let (Some(dest), Some(_)) = (dest_entry, action_entry) {
        return match resolve_explicit_dest(
            objs,
            dest,
            page_by_obj,
            named_dests,
            catalog,
            false,
            canon_budget,
            dest_hash_cache,
            control,
        )? {
            ResolvedDest::Page(p, _) => Ok(ResolvedDest::Page(p, None)),
            other => Ok(other),
        };
    }
    if let Some(dest) = dest_entry {
        return resolve_explicit_dest(
            objs,
            dest,
            page_by_obj,
            named_dests,
            catalog,
            need_evidence,
            canon_budget,
            dest_hash_cache,
            control,
        );
    }
    if let Some(action) = action_entry {
        let Some(act_val) = resolve_dict(objs, action) else {
            return Ok(ResolvedDest::Broken);
        };
        let Some(act) = act_val.as_object() else {
            return Ok(ResolvedDest::Broken);
        };
        let has_next = act.get("/Next").is_some_and(|v| !v.is_null());
        if act.get("/S").and_then(Value::as_str) == Some("/GoTo") {
            let Some(d) = act.get("/D").filter(|v| !v.is_null()) else {
                return Ok(ResolvedDest::Broken);
            };
            let extra_keys = act
                .keys()
                .any(|k| !matches!(k.as_str(), "/Type" | "/S" | "/D"));
            let want_hash = need_evidence && !has_next && !extra_keys;
            let resolved = resolve_explicit_dest(
                objs,
                d,
                page_by_obj,
                named_dests,
                catalog,
                want_hash,
                canon_budget,
                dest_hash_cache,
                control,
            )?;
            return Ok(match resolved {
                ResolvedDest::Page(p, _) if !want_hash => ResolvedDest::Page(p, None),
                other => other,
            });
        }
        if has_next || !need_evidence {
            return Ok(ResolvedDest::Action(None));
        }
        let act_hash =
            canonical_hash_cached(CanonTarget::Value(act_val), canon_budget, dest_hash_cache);
        return Ok(ResolvedDest::Action(act_hash));
    }
    Ok(ResolvedDest::None)
}

fn extract_outlines_from_objects(
    objs: &Value,
    pages: &[PageRef<'_>],
    control: &Control,
) -> Result<OutlineExtraction> {
    let mut page_by_obj = std::collections::HashMap::new();
    for p in pages {
        if let Some(obj) = p.object
            && (1..=2000).contains(&p.page_num)
        {
            page_by_obj.insert(obj, p.page_num);
        }
    }
    let catalog = objs
        .get("trailer")
        .and_then(|t| t.get("value"))
        .and_then(|t| t.get("/Root"))
        .and_then(Value::as_str)
        .and_then(|r| resolve_obj(objs, r))
        .and_then(Value::as_object);
    let Some(cat) = catalog else {
        return Ok(OutlineExtraction {
            has_outline: false,
            outline: Vec::new(),
            truncated: false,
            bookmarks_evidence: None,
        });
    };
    let Some(outlines_val) = cat.get("/Outlines").filter(|v| !v.is_null()) else {
        return Ok(OutlineExtraction {
            has_outline: false,
            outline: Vec::new(),
            truncated: false,
            bookmarks_evidence: Some("[]".into()),
        });
    };
    let outlines_dict = match outlines_val {
        Value::Object(m) => Some(m),
        Value::String(r) if is_indirect_ref(r) => resolve_obj(objs, r).and_then(Value::as_object),
        _ => None,
    };
    let Some(outlines_dict) = outlines_dict else {
        return Ok(OutlineExtraction {
            has_outline: false,
            outline: Vec::new(),
            truncated: false,
            bookmarks_evidence: None,
        });
    };
    if let Some(ty) = outlines_dict.get("/Type").filter(|v| !v.is_null())
        && resolve_indirect_strict(objs, ty)
            .ok()
            .and_then(Value::as_str)
            != Some("/Outlines")
    {
        return Ok(OutlineExtraction {
            has_outline: false,
            outline: Vec::new(),
            truncated: false,
            bookmarks_evidence: None,
        });
    }
    let Some(first_entry) = outlines_dict.get("/First").filter(|v| !v.is_null()) else {
        let last_absent = outlines_dict.get("/Last").is_none_or(Value::is_null);
        let count_zero = match outlines_dict.get("/Count").filter(|v| !v.is_null()) {
            None => true,
            Some(c) => resolve_indirect_strict(objs, c)
                .ok()
                .is_some_and(|v| v.is_null() || v.as_i64() == Some(0)),
        };
        return Ok(OutlineExtraction {
            has_outline: false,
            outline: Vec::new(),
            truncated: false,
            bookmarks_evidence: (last_absent && count_zero).then(|| "[]".into()),
        });
    };
    let Some(first_ref) = first_entry.as_str().filter(|s| is_indirect_ref(s)) else {
        return Ok(OutlineExtraction {
            has_outline: false,
            outline: Vec::new(),
            truncated: false,
            bookmarks_evidence: None,
        });
    };

    struct OutlineFrame<'a> {
        level: u64,
        obj_ref: &'a str,
        visible: bool,
        expected_prev: Option<&'a str>,
        expected_last: Option<&'a str>,
    }

    let empty_digest = hex_hash(&[]);
    let mut outline = Vec::new();
    let mut truncated = false;
    let mut evidence_items: Vec<Value> = Vec::new();
    let mut evidence_ok = true;
    let root_last = match outlines_dict.get("/Last").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => match v.as_str().filter(|s| is_indirect_ref(s)) {
            Some(r) => Some(r),
            None => {
                evidence_ok = false;
                None
            }
        },
    };
    let expected_root_visible = match outlines_dict.get("/Count").filter(|v| !v.is_null()) {
        None => None,
        Some(c) => match resolve_indirect_strict(objs, c) {
            Ok(v) if v.is_null() => None,
            Ok(v) => match v.as_i64().filter(|&n| n >= 0) {
                Some(n) => Some(n as u64),
                None => {
                    evidence_ok = false;
                    None
                }
            },
            Err(_) => {
                evidence_ok = false;
                None
            }
        },
    };
    let mut named_dests: Option<NamedDests<'_>> = None;
    let mut canon_budget = MAX_OUTLINE_CANON_BUDGET;
    let mut dest_hash_cache: std::collections::HashMap<usize, Option<String>> =
        std::collections::HashMap::new();
    let mut title_hash_budget = MAX_OUTLINE_TITLE_HASH_BYTES;
    let mut title_hash_cache: std::collections::HashMap<usize, Option<String>> =
        std::collections::HashMap::new();
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![OutlineFrame {
        level: 1,
        obj_ref: first_ref,
        visible: true,
        expected_prev: None,
        expected_last: root_last,
    }];
    let mut walked = 0usize;
    let mut visible_count = 0u64;

    while let Some(frame) = stack.pop() {
        walked += 1;
        if walked.is_multiple_of(256) {
            control.check()?;
        }
        if walked > MAX_OUTLINE_WALK {
            truncated = true;
            evidence_ok = false;
            break;
        }
        if frame.level > MAX_OUTLINE_DEPTH as u64 && !evidence_ok {
            truncated = true;
            continue;
        }
        if outline.len() >= MAX_OUTLINE_ITEMS && !evidence_ok {
            truncated = true;
            break;
        }
        if !visited.insert(frame.obj_ref) {
            truncated = true;
            evidence_ok = false;
            continue;
        }
        let Some(node) = resolve_obj(objs, frame.obj_ref).and_then(Value::as_object) else {
            truncated = true;
            evidence_ok = false;
            continue;
        };
        if frame.visible {
            visible_count += 1;
        }
        if let Some(prev_val) = node.get("/Prev").filter(|v| !v.is_null())
            && prev_val.as_str() != frame.expected_prev
        {
            evidence_ok = false;
        }
        let title_val = node
            .get("/Title")
            .map(|v| resolve_indirect(objs, v))
            .unwrap_or(&Value::Null);
        let raw_title = title_val.as_str().unwrap_or("");
        let item_count = match node.get("/Count").filter(|v| !v.is_null()) {
            None => None,
            Some(c) => match resolve_indirect_strict(objs, c) {
                Ok(v) if v.is_null() => None,
                Ok(v) => match v.as_i64() {
                    Some(n) => Some(n),
                    None => {
                        evidence_ok = false;
                        None
                    }
                },
                Err(_) => {
                    evidence_ok = false;
                    None
                }
            },
        };
        let open = item_count.is_none_or(|c| c >= 0);
        let dest = resolve_outline_dest(
            objs,
            node,
            &page_by_obj,
            &mut named_dests,
            Some(cat),
            evidence_ok
                && frame.level <= MAX_EVIDENCE_DEPTH
                && evidence_items.len() < MAX_EVIDENCE_ITEMS,
            &mut canon_budget,
            &mut dest_hash_cache,
            control,
        )?;
        let (page_opt, dest_hash_opt) = match dest {
            ResolvedDest::Page(p, hash) => (Some(p), hash),
            ResolvedDest::Action(hash) => (None, hash),
            ResolvedDest::None => (None, Some(empty_digest.clone())),
            ResolvedDest::Broken => (None, None),
        };
        if frame.level <= MAX_OUTLINE_DEPTH as u64 {
            if outline.len() < MAX_OUTLINE_ITEMS {
                let disp_title = bounded_utf8_str(
                    qpdf_text_slice(title_val).unwrap_or_default(),
                    MAX_OUTLINE_TITLE_BYTES,
                );
                let mut entry = serde_json::Map::new();
                entry.insert("title".into(), Value::String(disp_title));
                entry.insert("level".into(), json!(frame.level));
                if let Some(p) = page_opt {
                    entry.insert("page".into(), json!(p));
                }
                outline.push(Value::Object(entry));
            } else {
                truncated = true;
            }
        } else {
            truncated = true;
        }
        if evidence_ok {
            if frame.level > MAX_EVIDENCE_DEPTH || evidence_items.len() >= MAX_EVIDENCE_ITEMS {
                evidence_ok = false;
            } else if let Some(dhash) = dest_hash_opt {
                let title_ptr = std::ptr::from_ref(title_val) as usize;
                let title_hash = if let Some(cached) = title_hash_cache.get(&title_ptr) {
                    cached.clone()
                } else if raw_title.len() > title_hash_budget {
                    title_hash_cache.insert(title_ptr, None);
                    None
                } else {
                    title_hash_budget -= raw_title.len();
                    let h = Some(hex_hash(raw_title.as_bytes()));
                    title_hash_cache.insert(title_ptr, h.clone());
                    h
                };
                if let Some(thash) = title_hash {
                    evidence_items.push(json!({
                        "l": frame.level,
                        "o": open,
                        "t": thash,
                        "p": page_opt,
                        "d": dhash,
                    }));
                } else {
                    evidence_ok = false;
                }
            } else {
                evidence_ok = false;
            }
        }
        if let Some(next_val) = node.get("/Next").filter(|v| !v.is_null()) {
            if let Some(next_ref) = next_val.as_str().filter(|s| is_indirect_ref(s)) {
                if frame.level <= MAX_OUTLINE_DEPTH as u64 || evidence_ok {
                    stack.push(OutlineFrame {
                        level: frame.level,
                        obj_ref: next_ref,
                        visible: frame.visible,
                        expected_prev: Some(frame.obj_ref),
                        expected_last: frame.expected_last,
                    });
                }
            } else {
                evidence_ok = false;
            }
        } else if frame.expected_last.is_some_and(|exp| exp != frame.obj_ref) {
            evidence_ok = false;
        }
        if let Some(child_val) = node.get("/First").filter(|v| !v.is_null()) {
            if item_count == Some(0) {
                evidence_ok = false;
            }
            let child_last = match node.get("/Last").filter(|v| !v.is_null()) {
                None => None,
                Some(lv) => match lv.as_str().filter(|s| is_indirect_ref(s)) {
                    Some(r) => Some(r),
                    None => {
                        evidence_ok = false;
                        None
                    }
                },
            };
            if let Some(child_ref) = child_val.as_str().filter(|s| is_indirect_ref(s)) {
                let child_level = frame.level.saturating_add(1);
                if child_level <= MAX_OUTLINE_DEPTH as u64
                    || (evidence_ok && child_level <= MAX_EVIDENCE_DEPTH)
                {
                    stack.push(OutlineFrame {
                        level: child_level,
                        obj_ref: child_ref,
                        visible: frame.visible && open,
                        expected_prev: None,
                        expected_last: child_last,
                    });
                } else {
                    truncated = true;
                    if child_level > MAX_EVIDENCE_DEPTH {
                        evidence_ok = false;
                    }
                }
            } else {
                truncated = true;
                evidence_ok = false;
            }
        } else if node.get("/Last").is_some_and(|v| !v.is_null())
            || item_count.is_some_and(|c| c != 0)
        {
            evidence_ok = false;
        }
    }
    if expected_root_visible.is_some_and(|exp| exp != visible_count) {
        evidence_ok = false;
    }

    let bookmarks_evidence = if evidence_ok && named_dests.as_ref().is_none_or(|n| n.complete) {
        serde_json::to_string(&evidence_items)
            .ok()
            .filter(|s| s.len() <= MAX_EVIDENCE_BYTES)
    } else {
        None
    };

    Ok(OutlineExtraction {
        has_outline: true,
        outline,
        truncated,
        bookmarks_evidence,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ResKey<'a> {
    Indirect(&'a str),
    Inline(usize),
}

struct CachedSubtree<'a> {
    fonts: Vec<ResKey<'a>>,
    images: Vec<ResKey<'a>>,
    forms: Vec<ResKey<'a>>,
    rel_form_depth: usize,
}

struct SubtreeOutcome<'a> {
    fonts: std::collections::HashSet<ResKey<'a>>,
    images: std::collections::HashSet<ResKey<'a>>,
    forms: std::collections::HashSet<ResKey<'a>>,
    rel_form_depth: usize,
    complete: bool,
    cacheable: bool,
}

fn charge_fields(
    remaining_budget: &mut usize,
    ops: &mut usize,
    units: usize,
    control: &Control,
) -> Result<bool> {
    *ops = ops.saturating_add(1);
    if ops.is_multiple_of(256) {
        control.check()?;
    }
    if *remaining_budget < units {
        *remaining_budget = 0;
        return Ok(false);
    }
    *remaining_budget -= units;
    Ok(true)
}

struct ResourceCounter<'a> {
    remaining_budget: usize,
    cached_entries: usize,
    max_cached_entries: usize,
    ops: usize,
    res_cache: std::collections::HashMap<&'a str, CachedSubtree<'a>>,
    form_cache: std::collections::HashMap<&'a str, CachedSubtree<'a>>,
    in_progress_res: std::collections::HashSet<&'a str>,
    in_progress_forms: std::collections::HashSet<ResKey<'a>>,
}

impl<'a> ResourceCounter<'a> {
    fn new(budget: usize) -> Self {
        Self::with_limits(budget, MAX_CACHED_RESOURCE_ENTRIES)
    }

    fn with_limits(budget: usize, max_cached_entries: usize) -> Self {
        Self {
            remaining_budget: budget,
            cached_entries: 0,
            max_cached_entries,
            ops: 0,
            res_cache: std::collections::HashMap::new(),
            form_cache: std::collections::HashMap::new(),
            in_progress_res: std::collections::HashSet::new(),
            in_progress_forms: std::collections::HashSet::new(),
        }
    }

    fn charge(&mut self, units: usize, control: &Control) -> Result<bool> {
        charge_fields(&mut self.remaining_budget, &mut self.ops, units, control)
    }

    fn count_page(
        &mut self,
        page: &PageRef<'a>,
        dict: &'a Value,
        objs: &'a Value,
        control: &Control,
    ) -> Result<Option<(usize, usize)>> {
        control.check()?;
        let mut images = std::collections::HashSet::new();
        if let Some(page_images) = page.images {
            if !self.charge(page_images.len().max(1), control)? {
                return Ok(None);
            }
            for img in page_images {
                if let Some(obj_ref) = img["object"].as_str() {
                    images.insert(ResKey::Indirect(obj_ref));
                } else {
                    images.insert(ResKey::Inline(std::ptr::from_ref(img) as usize));
                }
            }
        }
        let (res_ref, res_val) = match inherited_attr_checked(objs, dict, "/Resources") {
            InheritedAttr::Found(r, v) => (r, v),
            InheritedAttr::Absent => return Ok(Some((0, images.len()))),
            InheritedAttr::Indeterminate => return Ok(None),
        };
        if res_val.is_null() {
            return Ok(Some((0, images.len())));
        }
        if images.is_empty()
            && let Some(r) = res_ref
            && let Some(cached) = self.res_cache.get(r)
        {
            if cached.rel_form_depth > MAX_FORM_DEPTH || cached.forms.len() > MAX_FORMS_PER_PAGE {
                return Ok(None);
            }
            if !charge_fields(&mut self.remaining_budget, &mut self.ops, 1, control)? {
                return Ok(None);
            }
            return Ok(Some((cached.fonts.len(), cached.images.len())));
        }
        let mut page_forms = std::collections::HashSet::new();
        let mut outcome =
            self.walk_resources(objs, res_ref, res_val, 0, &mut page_forms, control)?;
        if !outcome.complete {
            return Ok(None);
        }
        outcome.images.extend(images);
        Ok(Some((outcome.fonts.len(), outcome.images.len())))
    }

    fn walk_resources(
        &mut self,
        objs: &'a Value,
        res_ref: Option<&'a str>,
        res_val: &'a Value,
        depth: usize,
        page_forms: &mut std::collections::HashSet<ResKey<'a>>,
        control: &Control,
    ) -> Result<SubtreeOutcome<'a>> {
        if !self.charge(1, control)? {
            return Ok(SubtreeOutcome {
                fonts: Default::default(),
                images: Default::default(),
                forms: Default::default(),
                rel_form_depth: 0,
                complete: false,
                cacheable: false,
            });
        }
        if let Some(r) = res_ref {
            if self.in_progress_res.contains(r) {
                return Ok(SubtreeOutcome {
                    fonts: Default::default(),
                    images: Default::default(),
                    forms: Default::default(),
                    rel_form_depth: 0,
                    complete: true,
                    cacheable: false,
                });
            }
            if let Some(cached) = self.res_cache.get(r) {
                if depth.saturating_add(cached.rel_form_depth) > MAX_FORM_DEPTH {
                    return Ok(SubtreeOutcome {
                        fonts: Default::default(),
                        images: Default::default(),
                        forms: Default::default(),
                        rel_form_depth: 0,
                        complete: false,
                        cacheable: false,
                    });
                }
                let merge_cost = 1usize
                    .saturating_add(cached.fonts.len())
                    .saturating_add(cached.images.len())
                    .saturating_add(cached.forms.len());
                if !charge_fields(
                    &mut self.remaining_budget,
                    &mut self.ops,
                    merge_cost,
                    control,
                )? {
                    return Ok(SubtreeOutcome {
                        fonts: Default::default(),
                        images: Default::default(),
                        forms: Default::default(),
                        rel_form_depth: 0,
                        complete: false,
                        cacheable: false,
                    });
                }
                for fk in &cached.forms {
                    if !page_forms.contains(fk) {
                        if page_forms.len() >= MAX_FORMS_PER_PAGE {
                            return Ok(SubtreeOutcome {
                                fonts: Default::default(),
                                images: Default::default(),
                                forms: Default::default(),
                                rel_form_depth: 0,
                                complete: false,
                                cacheable: false,
                            });
                        }
                        page_forms.insert(*fk);
                    }
                }
                let fonts = cached.fonts.iter().copied().collect();
                let images = cached.images.iter().copied().collect();
                let forms = cached.forms.iter().copied().collect();
                return Ok(SubtreeOutcome {
                    fonts,
                    images,
                    forms,
                    rel_form_depth: cached.rel_form_depth,
                    complete: true,
                    cacheable: true,
                });
            }
        }
        let Some(rdict) = resolve_dict(objs, res_val) else {
            return Ok(SubtreeOutcome {
                fonts: Default::default(),
                images: Default::default(),
                forms: Default::default(),
                rel_form_depth: 0,
                complete: false,
                cacheable: false,
            });
        };
        if let Some(r) = res_ref {
            self.in_progress_res.insert(r);
        }

        let mut fonts = std::collections::HashSet::new();
        let mut images = std::collections::HashSet::new();
        let mut forms = std::collections::HashSet::new();
        let mut rel_form_depth = 0usize;
        let mut complete = true;
        let mut cacheable = true;

        if let Some(font_entry) = rdict.get("/Font").filter(|v| !v.is_null()) {
            let Some(font_map) = resolve_dict(objs, font_entry).and_then(Value::as_object) else {
                if let Some(r) = res_ref {
                    self.in_progress_res.remove(r);
                }
                return Ok(SubtreeOutcome {
                    fonts,
                    images,
                    forms,
                    rel_form_depth: 0,
                    complete: false,
                    cacheable: false,
                });
            };
            if !self.charge(font_map.len().max(1), control)? {
                if let Some(r) = res_ref {
                    self.in_progress_res.remove(r);
                }
                return Ok(SubtreeOutcome {
                    fonts,
                    images,
                    forms,
                    rel_form_depth: 0,
                    complete: false,
                    cacheable: false,
                });
            }
            for fval in font_map.values() {
                if let Some(fref) = fval.as_str().filter(|s| is_indirect_ref(s)) {
                    fonts.insert(ResKey::Indirect(fref));
                } else if fval.is_object() {
                    fonts.insert(ResKey::Inline(std::ptr::from_ref(fval) as usize));
                }
            }
        }

        if let Some(xobj_entry) = rdict.get("/XObject").filter(|v| !v.is_null()) {
            let Some(xobj_map) = resolve_dict(objs, xobj_entry).and_then(Value::as_object) else {
                if let Some(r) = res_ref {
                    self.in_progress_res.remove(r);
                }
                return Ok(SubtreeOutcome {
                    fonts,
                    images,
                    forms,
                    rel_form_depth: 0,
                    complete: false,
                    cacheable: false,
                });
            };
            if !self.charge(xobj_map.len().max(1), control)? {
                if let Some(r) = res_ref {
                    self.in_progress_res.remove(r);
                }
                return Ok(SubtreeOutcome {
                    fonts,
                    images,
                    forms,
                    rel_form_depth: 0,
                    complete: false,
                    cacheable: false,
                });
            }
            for xval in xobj_map.values() {
                let Some(xd) = resolve_dict(objs, xval) else {
                    complete = false;
                    cacheable = false;
                    break;
                };
                let subtype = xd.get("/Subtype").and_then(Value::as_str);
                if subtype == Some("/Image") || xd.get("/ImageMask") == Some(&Value::Bool(true)) {
                    if let Some(xref) = xval.as_str().filter(|s| is_indirect_ref(s)) {
                        images.insert(ResKey::Indirect(xref));
                    } else {
                        images.insert(ResKey::Inline(std::ptr::from_ref(xval) as usize));
                    }
                } else if subtype == Some("/Form") {
                    let form_ref = xval.as_str().filter(|s| is_indirect_ref(s));
                    let form_key = form_ref
                        .map(ResKey::Indirect)
                        .unwrap_or_else(|| ResKey::Inline(std::ptr::from_ref(xval) as usize));
                    if self.in_progress_forms.contains(&form_key) {
                        cacheable = false;
                        continue;
                    }
                    if depth >= MAX_FORM_DEPTH {
                        complete = false;
                        cacheable = false;
                        break;
                    }
                    if !page_forms.contains(&form_key) {
                        if page_forms.len() >= MAX_FORMS_PER_PAGE {
                            complete = false;
                            cacheable = false;
                            break;
                        }
                        page_forms.insert(form_key);
                    }
                    forms.insert(form_key);
                    rel_form_depth = rel_form_depth.max(1);

                    if let Some(r) = form_ref
                        && let Some(cached) = self.form_cache.get(r)
                    {
                        if depth
                            .saturating_add(1)
                            .saturating_add(cached.rel_form_depth)
                            > MAX_FORM_DEPTH
                        {
                            complete = false;
                            cacheable = false;
                            break;
                        }
                        let merge_cost = 1usize
                            .saturating_add(cached.fonts.len())
                            .saturating_add(cached.images.len())
                            .saturating_add(cached.forms.len());
                        if !charge_fields(
                            &mut self.remaining_budget,
                            &mut self.ops,
                            merge_cost,
                            control,
                        )? {
                            complete = false;
                            cacheable = false;
                            break;
                        }
                        let mut exceeded = false;
                        for fk in &cached.forms {
                            if !page_forms.contains(fk) {
                                if page_forms.len() >= MAX_FORMS_PER_PAGE {
                                    exceeded = true;
                                    break;
                                }
                                page_forms.insert(*fk);
                            }
                        }
                        if exceeded {
                            complete = false;
                            cacheable = false;
                            break;
                        }
                        fonts.extend(cached.fonts.iter().copied());
                        images.extend(cached.images.iter().copied());
                        forms.extend(cached.forms.iter().copied());
                        rel_form_depth = rel_form_depth.max(1 + cached.rel_form_depth);
                        continue;
                    }
                    let Some(sub_res) = xd.get("/Resources").filter(|v| !v.is_null()) else {
                        continue;
                    };
                    self.in_progress_forms.insert(form_key);
                    let sub_res_ref = sub_res.as_str().filter(|s| is_indirect_ref(s));
                    let sub = self.walk_resources(
                        objs,
                        sub_res_ref,
                        sub_res,
                        depth + 1,
                        page_forms,
                        control,
                    )?;
                    self.in_progress_forms.remove(&form_key);
                    cacheable &= sub.cacheable;
                    if !sub.complete {
                        complete = false;
                        cacheable = false;
                        break;
                    }
                    let merge_cost = sub.fonts.len() + sub.images.len() + sub.forms.len();
                    if merge_cost > 0 && !self.charge(merge_cost, control)? {
                        complete = false;
                        cacheable = false;
                        break;
                    }
                    rel_form_depth = rel_form_depth.max(1 + sub.rel_form_depth);
                    if let Some(r) = form_ref
                        && sub.cacheable
                        && !self.form_cache.contains_key(r)
                    {
                        let entry_cost = 1usize
                            .saturating_add(sub.fonts.len())
                            .saturating_add(sub.images.len())
                            .saturating_add(sub.forms.len());
                        if self.cached_entries.saturating_add(entry_cost) <= self.max_cached_entries
                        {
                            self.form_cache.insert(
                                r,
                                CachedSubtree {
                                    fonts: sub.fonts.iter().copied().collect(),
                                    images: sub.images.iter().copied().collect(),
                                    forms: sub.forms.iter().copied().collect(),
                                    rel_form_depth: sub.rel_form_depth,
                                },
                            );
                            self.cached_entries += entry_cost;
                        }
                    }
                    fonts.extend(sub.fonts);
                    images.extend(sub.images);
                    forms.extend(sub.forms);
                }
            }
        }

        if let Some(r) = res_ref {
            self.in_progress_res.remove(r);
            if complete && cacheable && !self.res_cache.contains_key(r) {
                let entry_cost = 1usize
                    .saturating_add(fonts.len())
                    .saturating_add(images.len())
                    .saturating_add(forms.len());
                if self.cached_entries.saturating_add(entry_cost) <= self.max_cached_entries {
                    self.res_cache.insert(
                        r,
                        CachedSubtree {
                            fonts: fonts.iter().copied().collect(),
                            images: images.iter().copied().collect(),
                            forms: forms.iter().copied().collect(),
                            rel_form_depth,
                        },
                    );
                    self.cached_entries += entry_cost;
                }
            }
        }
        Ok(SubtreeOutcome {
            fonts,
            images,
            forms,
            rel_form_depth,
            complete,
            cacheable,
        })
    }
}

fn extract_pages(
    pages: &[PageRef<'_>],
    objs: &Value,
    control: &Control,
) -> Result<(Vec<Value>, bool)> {
    let mut counter = ResourceCounter::new(MAX_RESOURCE_WORK);
    let mut out = Vec::with_capacity(pages.len().min(2000));
    let mut omitted = false;
    for page in pages.iter().take(2000) {
        control.check()?;
        let mut entry = serde_json::Map::new();
        entry.insert("pageNumber".into(), json!(page.page_num));
        if let Some(dict) = page.dict {
            let annots = dict.get("/Annots");
            let annots =
                annots.and_then(|a| a.as_str().and_then(|r| resolve_obj(objs, r)).or(Some(a)));
            if annots.is_none() || annots.is_some_and(Value::is_array) {
                entry.insert(
                    "annotationCount".into(),
                    json!(annots.and_then(Value::as_array).map_or(0, Vec::len)),
                );
            }
            match counter.count_page(page, dict, objs, control)? {
                Some((font_count, image_count)) => {
                    entry.insert("fontCount".into(), json!(font_count));
                    entry.insert("imageCount".into(), json!(image_count));
                }
                None => omitted = true,
            }
        }
        let rot = page
            .dict
            .and_then(|d| inherited_attr(objs, d, "/Rotate"))
            .and_then(Value::as_i64)
            .map(|r| r.rem_euclid(360))
            .filter(|r| matches!(r, 0 | 90 | 180 | 270))
            .unwrap_or(0);
        entry.insert("rotation".into(), json!(rot));
        if let Some(arr) = page
            .dict
            .and_then(|d| inherited_attr(objs, d, "/MediaBox"))
            .and_then(Value::as_array)
            .filter(|a| a.len() == 4)
            && let (Some(x0), Some(y0), Some(x1), Some(y1)) = (
                arr[0].as_f64(),
                arr[1].as_f64(),
                arr[2].as_f64(),
                arr[3].as_f64(),
            )
        {
            let w = (x1 - x0).abs();
            let h = (y1 - y0).abs();
            if w.is_finite() && h.is_finite() {
                entry.insert("widthPoints".into(), json!(w));
                entry.insert("heightPoints".into(), json!(h));
            }
        }
        if let Some(label) = page.label {
            entry.insert("label".into(), json!(label));
        }
        out.push(Value::Object(entry));
    }
    Ok((out, omitted))
}
fn tagged_document(v: &Value) -> bool {
    let objs = &v[1];
    let Some(catalog) = objs["trailer"]["value"]["/Root"]
        .as_str()
        .and_then(|r| resolve_obj(objs, r))
    else {
        return false;
    };
    if catalog.get("/StructTreeRoot").is_some() {
        return true;
    }
    catalog.get("/MarkInfo").is_some_and(|mark| {
        let dict = mark
            .as_str()
            .and_then(|r| resolve_obj(objs, r))
            .unwrap_or(mark);
        dict["/Marked"] == true
    })
}

fn inspect_json_with_evidence(
    v: &Value,
    warn_code: i32,
    control: &Control,
) -> Result<(Value, Vec<Value>, Option<String>)> {
    let objs = v["qpdf"]
        .as_array()
        .and_then(|a| a.get(1))
        .unwrap_or(&Value::Null);
    if objs.as_object().is_some_and(|m| m.len() > MAX_JSON_OBJECTS) {
        return Err(Error("LIMIT_EXCEEDED", None));
    }
    let page_refs = extract_page_refs(v, objs, control)?;
    let pages = page_refs.len();
    let known = objs.is_object();
    let pdf_version = v["qpdf"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|m| m["pdfversion"].as_str())
        .unwrap_or("");
    let forms = if walk(&v["qpdf"], "/AcroForm")?
        || walk(&v["qpdf"], "/XFA")?
        || v["acroform"]["hasacroform"] == true
    {
        "present"
    } else if known && v["acroform"]["hasacroform"] == false {
        "absent"
    } else {
        "unknown"
    };
    let signatures = if sig(&v["qpdf"])? {
        "present"
    } else if known {
        "absent"
    } else {
        "unknown"
    };
    let actions = if walk(&v["qpdf"], "/OpenAction")? || walk(&v["qpdf"], "/AA")? {
        "present"
    } else if known {
        "absent"
    } else {
        "unknown"
    };
    let outline_info = extract_outlines_from_objects(objs, &page_refs, control)?;
    let has_attachments = v["attachments"].as_object().is_some_and(|m| !m.is_empty());
    let metadata = extract_metadata(objs);
    let (page_infos, resources_omitted) = extract_pages(&page_refs, objs, control)?;
    let mut warnings = warning(warn_code);
    if resources_omitted {
        warnings.push(json!({
            "code": "RESOURCE_COUNTS_OMITTED",
            "message": "Font and image resource counts were omitted for one or more pages after reaching the structural traversal bound."
        }));
    }
    let mut report = json!({
        "pageCount": pages,
        "pdfVersion": pdf_version,
        "structuralStatus": if warn_code == 3 { "warnings" } else { "valid" },
        "encrypted": v["encrypt"]["encrypted"].as_bool() == Some(true),
        "tagged": tagged_document(&v["qpdf"]),
        "forms": forms,
        "signatures": signatures,
        "signatureValidity": "notChecked",
        "actions": actions,
        "hasOutline": outline_info.has_outline,
        "outline": outline_info.outline,
        "hasAttachments": has_attachments,
        "metadata": metadata,
        "pages": page_infos,
    });
    if outline_info.truncated {
        report["outlineTruncated"] = json!(true);
    }
    Ok((report, warnings, outline_info.bookmarks_evidence))
}

#[cfg(test)]
fn inspect_json(v: &Value, warn_code: i32) -> Result<(Value, Vec<Value>)> {
    let (report, warnings, _) = inspect_json_with_evidence(v, warn_code, &Control::default())?;
    Ok((report, warnings))
}
impl Qpdf {
    fn run_json_job(
        &self,
        path: &str,
        password: Option<&str>,
        json_keys: &[&str],
        control: &Control,
    ) -> Result<(i32, Value)> {
        // The password reaches qpdf inside a job JSON document carried on
        // an inherited descriptor or private staging file — argv stays
        // clean and line breaks in the password survive (a password file
        // would carry only the first line).
        let dir = Path::new(path)
            .parent()
            .ok_or(Error("ACCESS_DENIED", None))?;
        let mut job = json!({
            "inputFile": path,
            "json": "latest",
            "jsonStreamData": "none",
            "jsonKey": json_keys,
        });
        if let Some(p) = password {
            job["password"] = p.into();
        }
        let (code, data, stderr) = self.run_job(dir, &job, control)?;
        if code != 0 && code != 3 {
            if invalid_password(&stderr) {
                // No password supplied means the document is protected, not
                // that a supplied secret was wrong.
                return Err(Error(
                    if password.is_none() {
                        "ENCRYPTED_UNSUPPORTED"
                    } else {
                        "INVALID_PASSWORD"
                    },
                    None,
                ));
            }
            // A rejected dump is either an invalid document or one needing a
            // password; --is-encrypted distinguishes (0 encrypted, 2 not).
            let (encrypted, _, _) =
                self.run(&["--is-encrypted".into(), path.to_string()], control)?;
            return Err(Error(
                if encrypted == 0 {
                    "ENCRYPTED_UNSUPPORTED"
                } else {
                    "INVALID_PDF"
                },
                None,
            ));
        }
        let v: Value = serde_json::from_slice(&data).map_err(|_| Error("INVALID_PDF", None))?;
        if v["encrypt"]["encrypted"].as_bool() == Some(true) && password.is_none() {
            return Err(Error("ENCRYPTED_UNSUPPORTED", None));
        }
        Ok((code, v))
    }
}

impl Backend for Qpdf {
    fn inspect(
        &self,
        path: &Path,
        password: Option<&str>,
        control: &Control,
        deep: bool,
    ) -> Result<(Value, Vec<Value>)> {
        let mut warnings = self.qualified(control)?;
        let path = path
            .to_str()
            .ok_or(Error("ACCESS_DENIED", None))?
            .to_string();
        let dir = Path::new(&path)
            .parent()
            .ok_or(Error("ACCESS_DENIED", None))?;
        let (code, v) = self.run_json_job(
            &path,
            password,
            &["qpdf", "encrypt", "attachments", "acroform"],
            control,
        )?;
        // `deep` re-runs qpdf --check, which decodes and validates every
        // stream payload — the slow part on large documents. The default
        // pass parses the object graph only; the dispatcher discloses that
        // scope to callers.
        let mut warn_code = if code == 3 { 3 } else { 0 };
        if deep {
            let mut check_job = json!({"inputFile": path, "check": ""});
            if let Some(p) = password {
                check_job["password"] = p.into();
            }
            let (check, _, check_err) = self.run_job(dir, &check_job, control)?;
            if check != 0 && check != 3 {
                return Err(Error(
                    if invalid_password(&check_err) {
                        "INVALID_PASSWORD"
                    } else {
                        "INVALID_PDF"
                    },
                    None,
                ));
            }
            if check == 3 {
                warn_code = 3;
            }
        }
        let (mut report, w, bookmarks_evidence) =
            inspect_json_with_evidence(&v, warn_code, control)?;
        // --check rejects degenerate documents the dump tolerates; a page
        // tree with zero pages fails there, so keep the shallow pass equal.
        if report["pageCount"].as_u64() == Some(0) {
            return Err(Error("INVALID_PDF", None));
        }
        let (has_metadata, mut evidence) =
            self.preservation_evidence(&v, &path, password, control)?;
        if let Some(bookmarks) = bookmarks_evidence {
            evidence["bookmarks"] = Value::String(bookmarks);
        }
        report["hasMetadata"] = json!(has_metadata);
        report["preservationEvidence"] = evidence;
        warnings.extend(w);
        Ok((report, warnings))
    }
    fn page_boxes(
        &self,
        path: &Path,
        password: Option<&str>,
        page: u64,
        control: &Control,
    ) -> Result<Option<(PageBox, PageBox)>> {
        self.qualified(control)?;
        let path = path.to_str().ok_or(Error("ACCESS_DENIED", None))?;
        let (_, v) = self.run_json_job(path, password, &["qpdf", "encrypt"], control)?;
        Ok(Some(extract_page_boxes_from_qpdf(&v, page, control)?))
    }
    fn transform(
        &self,
        paths: &[PathBuf],
        pages: Option<&[u64]>,
        out: &Path,
        control: &Control,
    ) -> Result<Vec<Value>> {
        let mut args = vec![
            paths
                .first()
                .ok_or(Error("INVALID_REQUEST", None))?
                .to_str()
                .ok_or(Error("ACCESS_DENIED", None))?
                .into(),
            "--deterministic-id".into(),
            "--pages".into(),
        ];
        for path in paths {
            args.push(path.to_str().ok_or(Error("ACCESS_DENIED", None))?.into());
            args.push(
                pages
                    .map(|p| p.iter().map(u64::to_string).collect::<Vec<_>>().join(","))
                    .unwrap_or("1-z".into()),
            );
        }
        args.push("--".into());
        args.push(out.to_str().ok_or(Error("ACCESS_DENIED", None))?.into());
        let (code, _, _) = self.run(&args, control)?;
        if code != 0 && code != 3 {
            return Err(Error("INVALID_PDF", None));
        }
        Ok(warning(code))
    }
    fn compress(
        &self,
        path: &Path,
        mode: CompressMode,
        out: &Path,
        control: &Control,
    ) -> Result<Vec<Value>> {
        let mut args = vec![
            "--deterministic-id".into(),
            "--compress-streams=y".into(),
            "--recompress-flate".into(),
            "--compression-level=9".into(),
            "--object-streams=generate".into(),
            "--remove-unreferenced-resources=yes".into(),
        ];
        if let CompressMode::Lossy { jpeg_quality } = mode {
            args.push("--optimize-images".into());
            args.push(format!("--jpeg-quality={jpeg_quality}"));
        }
        args.push("--".into());
        args.push(path.to_str().ok_or(Error("ACCESS_DENIED", None))?.into());
        args.push(out.to_str().ok_or(Error("ACCESS_DENIED", None))?.into());
        let (code, _, _) = self.run(&args, control)?;
        if code != 0 && code != 3 {
            return Err(Error("INVALID_PDF", None));
        }
        Ok(warning(code))
    }
    fn encrypt(
        &self,
        input: &Path,
        out: &Path,
        user: &str,
        owner: &str,
        control: &Control,
    ) -> Result<Vec<Value>> {
        let mut warnings = self.qualified(control)?;
        let dir = out.parent().ok_or(Error("ACCESS_DENIED", None))?;
        // The job JSON carries both passwords; it reaches qpdf as an
        // inherited descriptor or private staging file — argv stays clean.
        let (code, _, stderr) = self.run_job(
            dir,
            &json!({
                "inputFile": input.to_str().ok_or(Error("ACCESS_DENIED", None))?,
                "outputFile": out.to_str().ok_or(Error("ACCESS_DENIED", None))?,
                "encrypt": {
                    "userPassword": user,
                    "ownerPassword": owner,
                    "256bit": {}
                }
            }),
            control,
        )?;
        if code != 0 && code != 3 {
            return Err(Error(
                if invalid_password(&stderr) {
                    "INVALID_PASSWORD"
                } else {
                    "INVALID_PDF"
                },
                None,
            ));
        }
        warnings.extend(warning(code));
        Ok(warnings)
    }
    fn decrypt(
        &self,
        input: &Path,
        out: &Path,
        password: &str,
        control: &Control,
    ) -> Result<Vec<Value>> {
        let mut warnings = self.qualified(control)?;
        let dir = out.parent().ok_or(Error("ACCESS_DENIED", None))?;
        let (code, _, stderr) = self.run_job(
            dir,
            &json!({
                "inputFile": input.to_str().ok_or(Error("ACCESS_DENIED", None))?,
                "outputFile": out.to_str().ok_or(Error("ACCESS_DENIED", None))?,
                "password": password,
                "decrypt": "",
            }),
            control,
        )?;
        if code != 0 && code != 3 {
            return Err(Error(
                if invalid_password(&stderr) {
                    "INVALID_PASSWORD"
                } else {
                    "INVALID_PDF"
                },
                None,
            ));
        }
        warnings.extend(warning(code));
        Ok(warnings)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Control, PageRef, extract_metadata, extract_outlines_from_objects, extract_page_refs,
        extract_pages,
    };
    use serde_json::{Value, json};

    fn extract_pages_from_value(
        v: &Value,
        objs: &Value,
        control: &Control,
    ) -> super::Result<(Vec<Value>, bool)> {
        let refs = extract_page_refs(v, objs, control)?;
        extract_pages(&refs, objs, control)
    }

    fn extract_outlines_from_value(
        objs: &Value,
        pages: &Value,
        control: &Control,
    ) -> super::Result<super::OutlineExtraction> {
        let doc = json!({"pages": pages});
        let refs = extract_page_refs(&doc, objs, control)?;
        extract_outlines_from_objects(objs, &refs, control)
    }

    fn page_ref(obj: &str) -> PageRef<'_> {
        PageRef {
            object: Some(obj),
            dict: None,
            page_num: 1,
            label: None,
            images: None,
        }
    }

    #[test]
    fn attachment_evidence_is_best_effort_with_bounded_processes() {
        use super::{Control, Qpdf};
        use std::{
            fs,
            os::unix::fs::PermissionsExt,
            time::{Duration, Instant},
        };

        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("backend");
        fs::write(&executable, "#!/bin/sh\nprintf synthetic\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let qpdf = Qpdf {
            executable: executable.clone(),
            exact: false,
            as_limit: 768 * 1024 * 1024,
            cpu_scale: 1,
        };
        let report = json!({"outlines":[], "pages":[], "attachments":{"sample.txt":{"streams":{"/F":"1 0 R"}}}, "qpdf":[{},{}]});
        let (_, evidence) = qpdf
            .preservation_evidence(&report, "input.pdf", None, &Control::default())
            .unwrap();
        assert!(evidence["attachments"].is_string());
        for script in [
            "#!/bin/sh\ndd if=/dev/zero bs=1048576 count=33 2>/dev/null\n",
            "#!/bin/sh\nexit 2\n",
        ] {
            fs::write(&executable, script).unwrap();
            let (_, evidence) = qpdf
                .preservation_evidence(&report, "input.pdf", None, &Control::default())
                .unwrap();
            assert!(evidence.get("attachments").is_none());
        }
        let empty = json!({"attachments":{}, "outlines":[], "pages":[], "qpdf":[{},{}]});
        assert!(
            qpdf.preservation_evidence(&empty, "input.pdf", None, &Control::default())
                .unwrap()
                .1["attachments"]
                .is_string()
        );
        fs::write(&executable, "#!/bin/sh\nexec sleep 10\n").unwrap();
        let control = Control {
            deadline: Instant::now() + Duration::from_millis(40),
            ..Control::default()
        };
        let start = Instant::now();
        assert_eq!(
            qpdf.preservation_evidence(&report, "input.pdf", None, &control)
                .unwrap_err()
                .0,
            "TIMEOUT"
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn version_range_and_strict_mode() {
        use super::{qpdf_version, supported_version};
        for (text, expected) in [
            ("12.4.1", false),
            ("12.4.2", true),
            ("12.4.10", true),
            ("12.10.0", true),
            ("13.0.0", false),
            ("11.9.9", false),
        ] {
            let version =
                qpdf_version(format!("qpdf version {text}\nRun qpdf --copyright\n").as_bytes())
                    .unwrap();
            assert_eq!(supported_version(version, false), expected);
            assert_eq!(supported_version(version, true), text == "12.4.2");
        }
        for text in [
            "",
            "12.4.2",
            "qpdf version 12.4",
            "qpdf version 12.4.2.1",
            "qpdf version 12.4.2-dev",
            "qpdf version +12.4.2",
            "qpdf version 12.4.2 extra",
            "qpdf version 99999999999999999999999.4.2",
        ] {
            assert!(qpdf_version(text.as_bytes()).is_none(), "{text}");
        }
    }

    #[test]
    fn annotation_counts_resolve_arrays_and_leave_unknown_unreported() {
        let v = json!({"pages":[{"object":"1 0 R"},{"object":"2 0 R"},{"object":"3 0 R"},{"object":"4 0 R"},{"object":"5 0 R"}]});
        let objs = json!({
            "obj:1 0 R":{"value":{"/Annots":["8 0 R","9 0 R"]}},
            "obj:2 0 R":{"value":{"/Annots":"7 0 R"}},
            "obj:3 0 R":{"value":{"/Annots":false,"/Resources":false}},
            "obj:4 0 R":{"value":{}},
            "obj:5 0 R":{"value":{"/Resources":{"/XObject":{"/Fm1":"10 0 R"}}}},
            "obj:7 0 R":{"value":["9 0 R"]},
            "obj:10 0 R":{"stream":{"dict":{"/Subtype":"/Form","/Resources":{"/Font":{"/F1":"11 0 R"},"/XObject":{"/Im1":"12 0 R","/Self":"10 0 R"}}}}},
            "obj:11 0 R":{"value":{"/Type":"/Font","/Subtype":"/Type1"}},
            "obj:12 0 R":{"stream":{"dict":{"/Subtype":"/Image","/Width":10,"/Height":10}}}
        });
        let (pages, omitted) =
            extract_pages_from_value(&v, &objs, &super::Control::default()).unwrap();
        assert_eq!(pages[0]["annotationCount"], 2);
        assert_eq!(pages[0]["fontCount"], 0);
        assert_eq!(pages[0]["imageCount"], 0);
        assert_eq!(pages[1]["annotationCount"], 1);
        assert!(pages[2].get("annotationCount").is_none());
        assert!(pages[2].get("fontCount").is_none());
        assert!(pages[2].get("imageCount").is_none());
        assert!(omitted);
        assert_eq!(pages[3]["annotationCount"], 0);
        assert_eq!(pages[4]["fontCount"], 1);
        assert_eq!(pages[4]["imageCount"], 1);
    }

    #[test]
    fn metadata_and_inherited_page_geometry() {
        let v = json!({
            "pages": [
                {"object": "3 0 R", "pageposfrom1": 1, "label": "i"},
                {"object": "4 0 R", "pageposfrom1": 2, "label": null, "images": [{"object": "6 0 R"}]}
            ],
            "qpdf": [
                {"pdfversion": "1.7"},
                {
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/MediaBox": [0, 0, 612, 792], "/Rotate": -90, "/Resources": {"/Font": {"/F1": {"/Type": "/Font"}}}}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R"}},
                    "obj:4 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R", "/MediaBox": [10, 20, 310, 420], "/Rotate": 180, "/Resources": {"/XObject": {"/Im1": "6 0 R"}}}},
                    "obj:5 0 R": {"value": {"/Title": "u:Report", "/Author": "u:Alice", "/Subject": "b:deadbeef", "/Keywords": "u:pdf, local", "/Producer": "anPDF", "/CreationDate": "u:D:20260101000000Z", "/ModDate": "u:D:20260102000000Z"}},
                    "obj:6 0 R": {"stream": {"dict": {"/Subtype": "/Image"}}},
                    "trailer": {"value": {"/Info": "5 0 R"}}
                }
            ]
        });
        let objs = &v["qpdf"][1];
        assert_eq!(
            extract_metadata(objs),
            json!({
                "title": "Report",
                "author": "Alice",
                "keywords": "pdf, local",
                "producer": "anPDF",
                "creationDate": "D:20260101000000Z",
                "modDate": "D:20260102000000Z"
            })
        );
        assert_eq!(
            extract_pages_from_value(&v, objs, &super::Control::default()).unwrap(),
            (
                vec![
                    json!({"pageNumber": 1, "rotation": 270, "widthPoints": 612.0, "heightPoints": 792.0, "label": "i", "annotationCount": 0, "fontCount": 1, "imageCount": 0}),
                    json!({"pageNumber": 2, "rotation": 180, "widthPoints": 300.0, "heightPoints": 400.0, "annotationCount": 0, "fontCount": 0, "imageCount": 1})
                ],
                false
            )
        );
    }

    #[test]
    fn outline_normalization_and_bounds() {
        use super::{Control, MAX_OUTLINE_DEPTH, MAX_OUTLINE_ITEMS};
        let pages =
            json!([{"object": "3 0 R", "pageposfrom1": 1}, {"object": "4 0 R", "pageposfrom1": 2}]);
        let flat = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Type": "/Catalog", "/Pages": "2 0 R", "/Outlines": "9 0 R", "/Dests": "20 0 R"}},
            "obj:9 0 R": {"value": {"/First": "10 0 R"}},
            "obj:10 0 R": {"value": {"/Title": "u:Part 1", "/Dest": ["3 0 R", "/Fit"], "/First": "11 0 R", "/Next": "13 0 R"}},
            "obj:11 0 R": {"value": {"/Title": "u:Section 1.1", "/A": "14 0 R", "/Next": "12 0 R"}},
            "obj:12 0 R": {"value": {"/Title": "u:Named Dest", "/Dest": "/NamedTwo", "/Next": "15 0 R"}},
            "obj:15 0 R": {"value": {"/Title": "u:External", "/A": {"/S": "/URI", "/URI": "https://example.invalid"}}},
            "obj:13 0 R": {"value": {"/Title": "u:Section Header"}},
            "obj:14 0 R": {"value": {"/S": "/GoTo", "/D": ["4 0 R", "/Fit"]}},
            "obj:20 0 R": {"value": {"/NamedTwo": ["4 0 R", "/XYZ", 0, 100, 0]}}
        });
        let ext = extract_outlines_from_value(&flat, &pages, &Control::default()).unwrap();
        assert!(ext.has_outline && !ext.truncated && ext.bookmarks_evidence.is_some());
        assert_eq!(
            ext.outline,
            vec![
                json!({"title": "Part 1", "level": 1, "page": 1}),
                json!({"title": "Section 1.1", "level": 2, "page": 2}),
                json!({"title": "Named Dest", "level": 2, "page": 2}),
                json!({"title": "External", "level": 2}),
                json!({"title": "Section Header", "level": 1}),
            ]
        );

        // >1000 siblings: presentation caps at 1000, evidence retains <=2000.
        let mut many = serde_json::Map::new();
        many.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
        many.insert(
            "obj:1 0 R".into(),
            json!({"value": {"/Catalog": true, "/Outlines": "5 0 R"}}),
        );
        many.insert("obj:5 0 R".into(), json!({"value": {"/First": "10 0 R"}}));
        for i in 0..=MAX_OUTLINE_ITEMS {
            let oid = 10 + i;
            let mut d = serde_json::Map::new();
            d.insert("/Title".into(), json!(format!("u:Item {i}")));
            d.insert("/Dest".into(), json!(["3 0 R", "/Fit"]));
            if i < MAX_OUTLINE_ITEMS {
                d.insert("/Next".into(), json!(format!("{} 0 R", oid + 1)));
            }
            many.insert(format!("obj:{oid} 0 R"), json!({"value": Value::Object(d)}));
        }
        let capped =
            extract_outlines_from_value(&Value::Object(many), &pages, &Control::default()).unwrap();
        assert!(capped.truncated);
        assert_eq!(capped.outline.len(), MAX_OUTLINE_ITEMS);
        assert!(capped.bookmarks_evidence.is_some());

        // 140 nested levels: presentation keeps 32 and truncates, without hitting
        // recursion limits; cyclic and broken destinations omit preservation evidence.
        let mut deep = serde_json::Map::new();
        deep.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
        deep.insert("obj:1 0 R".into(), json!({"value": {"/Outlines": "5 0 R"}}));
        deep.insert("obj:5 0 R".into(), json!({"value": {"/First": "10 0 R"}}));
        for depth in 0..140 {
            let oid = 10 + depth;
            let mut d = serde_json::Map::new();
            d.insert("/Title".into(), json!(format!("u:d{depth}")));
            d.insert("/Dest".into(), json!(["3 0 R", "/Fit"]));
            if depth < 139 {
                d.insert("/First".into(), json!(format!("{} 0 R", oid + 1)));
            }
            deep.insert(format!("obj:{oid} 0 R"), json!({"value": Value::Object(d)}));
        }
        let deep_ext =
            extract_outlines_from_value(&Value::Object(deep), &pages, &Control::default()).unwrap();
        assert!(deep_ext.truncated);
        assert_eq!(deep_ext.outline.len(), MAX_OUTLINE_DEPTH);
        assert!(deep_ext.bookmarks_evidence.is_some());

        // Cycle + broken dest fail closed on bookmarks preservation evidence.
        let cyclic = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
            "obj:5 0 R": {"value": {"/First": "6 0 R"}},
            "obj:6 0 R": {"value": {"/Title": "u:Loop", "/Dest": ["999 0 R", "/Fit"], "/First": "6 0 R"}}
        });
        let cyc_ext = extract_outlines_from_value(&cyclic, &pages, &Control::default()).unwrap();
        assert!(cyc_ext.truncated && cyc_ext.bookmarks_evidence.is_none());
        assert_eq!(cyc_ext.outline, vec![json!({"title": "Loop", "level": 1})]);
    }

    #[test]
    fn outline_dest_bounds_memoization_state_chains_and_namespaces() {
        use super::Control;
        let pages = json!([{"object": "3 0 R", "pageposfrom1": 1}]);

        // 1. Oversized single destination (> 8 KiB) fails closed without building unbounded buffer.
        let huge = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
            "obj:5 0 R": {"value": {"/First": "6 0 R"}},
            "obj:6 0 R": {"value": {"/Title": "u:Huge", "/Dest": ["3 0 R", "/Fit", "x".repeat(9000)]}}
        });
        let huge_ext = extract_outlines_from_value(&huge, &pages, &Control::default()).unwrap();
        assert_eq!(
            huge_ext.outline,
            vec![json!({"title": "Huge", "level": 1, "page": 1})]
        );
        assert!(huge_ext.bookmarks_evidence.is_none());

        // 2. 500 bookmarks sharing one 4 KiB indirect destination succeed via memoization,
        //    whereas 100 bookmarks with distinct 4 KiB destinations exhaust the 256 KiB budget.
        let mut shared_map = serde_json::Map::new();
        shared_map.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
        shared_map.insert("obj:1 0 R".into(), json!({"value": {"/Outlines": "5 0 R"}}));
        shared_map.insert("obj:5 0 R".into(), json!({"value": {"/First": "10 0 R"}}));
        shared_map.insert(
            "obj:9 0 R".into(),
            json!({"value": ["3 0 R", "/XYZ", "x".repeat(4096)]}),
        );
        for i in 0..500 {
            let oid = 10 + i;
            let mut d = serde_json::Map::new();
            d.insert("/Title".into(), json!(format!("u:S{i}")));
            d.insert("/Dest".into(), json!("9 0 R"));
            if i + 1 < 500 {
                d.insert("/Next".into(), json!(format!("{} 0 R", oid + 1)));
            }
            shared_map.insert(format!("obj:{oid} 0 R"), json!({"value": Value::Object(d)}));
        }
        let shared_ext =
            extract_outlines_from_value(&Value::Object(shared_map), &pages, &Control::default())
                .unwrap();
        assert!(shared_ext.bookmarks_evidence.is_some());

        let mut distinct_map = serde_json::Map::new();
        distinct_map.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
        distinct_map.insert("obj:1 0 R".into(), json!({"value": {"/Outlines": "5 0 R"}}));
        distinct_map.insert("obj:5 0 R".into(), json!({"value": {"/First": "10 0 R"}}));
        for i in 0..100 {
            let oid = 10 + i;
            let mut d = serde_json::Map::new();
            d.insert("/Title".into(), json!(format!("u:D{i}")));
            d.insert(
                "/Dest".into(),
                json!(["3 0 R", "/XYZ", format!("{i:04}{}", "y".repeat(4096))]),
            );
            if i + 1 < 100 {
                d.insert("/Next".into(), json!(format!("{} 0 R", oid + 1)));
            }
            distinct_map.insert(format!("obj:{oid} 0 R"), json!({"value": Value::Object(d)}));
        }
        let distinct_ext =
            extract_outlines_from_value(&Value::Object(distinct_map), &pages, &Control::default())
                .unwrap();
        assert!(distinct_ext.bookmarks_evidence.is_none());

        // 3. Expanded (/Count 1) vs collapsed (/Count -1) alters bookmark evidence.
        let mk_open = |count: i64| {
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": "6 0 R"}},
                "obj:6 0 R": {"value": {"/Title": "u:P", "/Count": count, "/First": "7 0 R", "/Dest": ["3 0 R", "/Fit"]}},
                "obj:7 0 R": {"value": {"/Title": "u:C", "/Dest": ["3 0 R", "/Fit"]}}
            })
        };
        let open_ext =
            extract_outlines_from_value(&mk_open(1), &pages, &Control::default()).unwrap();
        let closed_ext =
            extract_outlines_from_value(&mk_open(-1), &pages, &Control::default()).unwrap();
        assert_ne!(open_ext.bookmarks_evidence, closed_ext.bookmarks_evidence);

        // 4. /GoTo with /Next and node with both /Dest & /A still show primary page in preview
        //    but omit preservation evidence (fail-closed).
        let chained = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
            "obj:5 0 R": {"value": {"/First": "6 0 R"}},
            "obj:6 0 R": {"value": {"/Title": "u:Chained", "/A": {"/S": "/GoTo", "/D": ["3 0 R", "/Fit"], "/Next": {"/S": "/URI", "/URI": "https://example.invalid"}}}}
        });
        let chained_ext =
            extract_outlines_from_value(&chained, &pages, &Control::default()).unwrap();
        assert_eq!(
            chained_ext.outline,
            vec![json!({"title": "Chained", "level": 1, "page": 1})]
        );
        assert!(chained_ext.bookmarks_evidence.is_none());

        let dual = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
            "obj:5 0 R": {"value": {"/First": "6 0 R"}},
            "obj:6 0 R": {"value": {"/Title": "u:Dual", "/Dest": ["3 0 R", "/Fit"], "/A": {"/S": "/URI", "/URI": "https://example.invalid"}}}
        });
        let dual_ext = extract_outlines_from_value(&dual, &pages, &Control::default()).unwrap();
        assert_eq!(
            dual_ext.outline,
            vec![json!({"title": "Dual", "level": 1, "page": 1})]
        );
        assert!(dual_ext.bookmarks_evidence.is_none());

        // 5. Named destinations keep /Catalog /Dests (names) separate from /Names /Dests (strings).
        let cross_str = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R", "/Dests": {"/Intro": ["3 0 R", "/Fit"]}}},
            "obj:5 0 R": {"value": {"/First": "6 0 R"}},
            "obj:6 0 R": {"value": {"/Title": "u:WrongStr", "/Dest": "u:Intro"}}
        });
        let cross_str_ext =
            extract_outlines_from_value(&cross_str, &pages, &Control::default()).unwrap();
        assert_eq!(
            cross_str_ext.outline,
            vec![json!({"title": "WrongStr", "level": 1})]
        );
        assert!(cross_str_ext.bookmarks_evidence.is_none());

        let cross_name = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R", "/Names": {"/Dests": {"/Names": ["u:Sec1", ["3 0 R", "/Fit"]]}}}},
            "obj:5 0 R": {"value": {"/First": "6 0 R"}},
            "obj:6 0 R": {"value": {"/Title": "u:WrongName", "/Dest": "/Sec1"}}
        });
        let cross_name_ext =
            extract_outlines_from_value(&cross_name, &pages, &Control::default()).unwrap();
        assert_eq!(
            cross_name_ext.outline,
            vec![json!({"title": "WrongName", "level": 1})]
        );
        assert!(cross_name_ext.bookmarks_evidence.is_none());

        let valid_ns = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {
                "/Outlines": "5 0 R",
                "/Dests": {"/Intro": ["3 0 R", "/Fit"]},
                "/Names": {"/Dests": {"/Names": ["u:Sec1", ["3 0 R", "/Fit"]]}}
            }},
            "obj:5 0 R": {"value": {"/First": "6 0 R"}},
            "obj:6 0 R": {"value": {"/Title": "u:Name", "/Dest": "/Intro", "/Next": "7 0 R"}},
            "obj:7 0 R": {"value": {"/Title": "u:Str", "/Dest": "u:Sec1"}}
        });
        let valid_ns_ext =
            extract_outlines_from_value(&valid_ns, &pages, &Control::default()).unwrap();
        assert_eq!(
            valid_ns_ext.outline,
            vec![
                json!({"title": "Name", "level": 1, "page": 1}),
                json!({"title": "Str", "level": 1, "page": 1}),
            ]
        );
        assert!(valid_ns_ext.bookmarks_evidence.is_some());
    }

    #[test]
    fn outline_title_and_named_dest_bounds() {
        use super::{Control, MAX_OUTLINE_TITLE_BYTES};
        let pages = json!([{"object": "3 0 R", "pageposfrom1": 1}]);

        // 1. 500 bookmarks referencing one shared indirect 100 KiB /Title succeed via memoization,
        //    whereas a single 2 MiB title exceeds the 1 MiB hashing cap and omits evidence.
        let big_title = format!("u:{}", "t".repeat(100 * 1024));
        let mut shared_titles = serde_json::Map::new();
        shared_titles.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
        shared_titles.insert("obj:1 0 R".into(), json!({"value": {"/Outlines": "5 0 R"}}));
        shared_titles.insert("obj:5 0 R".into(), json!({"value": {"/First": "10 0 R"}}));
        shared_titles.insert("obj:9 0 R".into(), json!({"value": big_title}));
        for i in 0..500 {
            let oid = 10 + i;
            let mut d = serde_json::Map::new();
            d.insert("/Title".into(), json!("9 0 R"));
            d.insert("/Dest".into(), json!(["3 0 R", "/Fit"]));
            if i + 1 < 500 {
                d.insert("/Next".into(), json!(format!("{} 0 R", oid + 1)));
            }
            shared_titles.insert(format!("obj:{oid} 0 R"), json!({"value": Value::Object(d)}));
        }
        let shared_ext =
            extract_outlines_from_value(&Value::Object(shared_titles), &pages, &Control::default())
                .unwrap();
        assert!(shared_ext.bookmarks_evidence.is_some());
        assert_eq!(
            shared_ext.outline[0]["title"].as_str().unwrap().len(),
            MAX_OUTLINE_TITLE_BYTES
        );

        let oversized_title = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
            "obj:5 0 R": {"value": {"/First": "6 0 R"}},
            "obj:6 0 R": {"value": {"/Title": format!("u:{}", "z".repeat(2 * 1024 * 1024)), "/Dest": ["3 0 R", "/Fit"]}}
        });
        let over_ext =
            extract_outlines_from_value(&oversized_title, &pages, &Control::default()).unwrap();
        assert_eq!(
            over_ext.outline[0]["title"].as_str().unwrap().len(),
            MAX_OUTLINE_TITLE_BYTES
        );
        assert!(over_ext.bookmarks_evidence.is_none());

        // 2. Repeated indirect key in /Names /Dests is flagged incomplete without repeated hashing,
        //    and cancellation inside a large /Names leaf aborts cleanly with TIMEOUT.
        let mut repeated_names = Vec::new();
        for _ in 0..20 {
            repeated_names.push(json!("9 0 R"));
            repeated_names.push(json!(["3 0 R", "/Fit"]));
        }
        let dup_names_doc = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R", "/Names": {"/Dests": {"/Names": repeated_names}}}},
            "obj:9 0 R": {"value": format!("u:{}", "k".repeat(64 * 1024))},
            "obj:5 0 R": {"value": {"/First": "6 0 R"}},
            "obj:6 0 R": {"value": {"/Title": "u:N", "/Dest": "9 0 R"}}
        });
        let dup_ext =
            extract_outlines_from_value(&dup_names_doc, &pages, &Control::default()).unwrap();
        assert!(dup_ext.bookmarks_evidence.is_none());

        let mut big_leaf = Vec::new();
        for i in 0..1000 {
            big_leaf.push(json!(format!("u:K{i}")));
            big_leaf.push(json!(["3 0 R", "/Fit"]));
        }
        let cancel_doc = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R", "/Names": {"/Dests": {"/Names": big_leaf}}}},
            "obj:5 0 R": {"value": {"/First": "6 0 R"}},
            "obj:6 0 R": {"value": {"/Title": "u:N", "/Dest": "u:K1"}}
        });
        let control = Control::default();
        control
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let err = extract_outlines_from_value(&cancel_doc, &pages, &control)
            .err()
            .map(|e| e.0);
        assert_eq!(err, Some("TIMEOUT"));

        // 3. Repeated 2 MiB unmatched string dest ending in " R" is rejected in O(1) without scanning/hashing.
        let mut big_unmatched = serde_json::Map::new();
        big_unmatched.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
        big_unmatched.insert(
            "obj:1 0 R".into(),
            json!({"value": {"/Outlines": "5 0 R", "/Names": {"/Dests": {"/Names": ["u:K", ["3 0 R", "/Fit"]]}}}}),
        );
        big_unmatched.insert("obj:5 0 R".into(), json!({"value": {"/First": "10 0 R"}}));
        big_unmatched.insert(
            "obj:9 0 R".into(),
            json!({"value": format!("u:{} R", "x".repeat(2 * 1024 * 1024))}),
        );
        for i in 0..2000 {
            let oid = 10 + i;
            let mut d = serde_json::Map::new();
            d.insert("/Title".into(), json!("9 0 R"));
            d.insert("/Dest".into(), json!("9 0 R"));
            if i + 1 < 2000 {
                d.insert("/Next".into(), json!(format!("{} 0 R", oid + 1)));
            }
            big_unmatched.insert(format!("obj:{oid} 0 R"), json!({"value": Value::Object(d)}));
        }
        let unmatched_ext =
            extract_outlines_from_value(&Value::Object(big_unmatched), &pages, &Control::default())
                .unwrap();
        assert!(unmatched_ext.bookmarks_evidence.is_none());

        // 4. Shared matched 200 KiB key succeeds via lookup_cache across 500 items, whereas
        //    10 distinct 200 KiB strings exhaust lookup_byte_budget and fail closed.
        let key200k = format!("u:{}", "m".repeat(200 * 1024));
        let mut shared_lookup = serde_json::Map::new();
        shared_lookup.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
        shared_lookup.insert(
            "obj:1 0 R".into(),
            json!({"value": {"/Outlines": "5 0 R", "/Names": {"/Dests": {"/Names": [key200k.clone(), ["3 0 R", "/Fit"]]}}}}),
        );
        shared_lookup.insert("obj:5 0 R".into(), json!({"value": {"/First": "10 0 R"}}));
        shared_lookup.insert("obj:9 0 R".into(), json!({"value": key200k.clone()}));
        for i in 0..500 {
            let oid = 10 + i;
            let mut d = serde_json::Map::new();
            d.insert("/Title".into(), json!(format!("u:L{i}")));
            d.insert("/Dest".into(), json!("9 0 R"));
            if i + 1 < 500 {
                d.insert("/Next".into(), json!(format!("{} 0 R", oid + 1)));
            }
            shared_lookup.insert(format!("obj:{oid} 0 R"), json!({"value": Value::Object(d)}));
        }
        let shared_lookup_ext =
            extract_outlines_from_value(&Value::Object(shared_lookup), &pages, &Control::default())
                .unwrap();
        assert!(shared_lookup_ext.bookmarks_evidence.is_some());
        assert_eq!(shared_lookup_ext.outline[0]["page"], 1);

        // 5 distinct inline matches with key200k stay within the 1 MiB lookup budget,
        // whereas 6 exceed it and fail closed with bookmarks_evidence = None.
        let build_distinct_inline_doc = |count: usize| {
            let mut m = serde_json::Map::new();
            m.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
            m.insert(
                "obj:1 0 R".into(),
                json!({"value": {"/Outlines": "5 0 R", "/Names": {"/Dests": {"/Names": [key200k.clone(), ["3 0 R", "/Fit"]]}}}}),
            );
            m.insert("obj:5 0 R".into(), json!({"value": {"/First": "10 0 R"}}));
            for i in 0..count {
                let oid = 10 + i;
                let mut d = serde_json::Map::new();
                d.insert("/Title".into(), json!(format!("u:U{i}")));
                d.insert("/Dest".into(), json!(key200k.clone()));
                if i + 1 < count {
                    d.insert("/Next".into(), json!(format!("{} 0 R", oid + 1)));
                }
                m.insert(format!("obj:{oid} 0 R"), json!({"value": Value::Object(d)}));
            }
            Value::Object(m)
        };
        let under_budget_ext =
            extract_outlines_from_value(&build_distinct_inline_doc(5), &pages, &Control::default())
                .unwrap();
        assert_eq!(under_budget_ext.outline[4]["page"], 1);
        assert!(under_budget_ext.bookmarks_evidence.is_some());

        let over_budget_ext =
            extract_outlines_from_value(&build_distinct_inline_doc(6), &pages, &Control::default())
                .unwrap();
        assert_eq!(over_budget_ext.outline[0]["page"], 1);
        assert_eq!(over_budget_ext.outline[4]["page"], 1);
        assert!(over_budget_ext.outline[5].get("page").is_none());
        assert!(over_budget_ext.bookmarks_evidence.is_none());

        // 4. Shared explicit destination array with a 2 MiB non-ref page string is rejected
        //    in O(1) without hashing the first element across 2000 outline items.
        let mut big_dest_arr = serde_json::Map::new();
        big_dest_arr.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
        big_dest_arr.insert("obj:1 0 R".into(), json!({"value": {"/Outlines": "5 0 R"}}));
        big_dest_arr.insert("obj:5 0 R".into(), json!({"value": {"/First": "10 0 R"}}));
        big_dest_arr.insert(
            "obj:9 0 R".into(),
            json!({"value": [format!("u:{}", "p".repeat(2 * 1024 * 1024)), "/Fit"]}),
        );
        for i in 0..2000 {
            let oid = 10 + i;
            let mut d = serde_json::Map::new();
            d.insert("/Title".into(), json!(format!("u:D{i}")));
            d.insert("/Dest".into(), json!("9 0 R"));
            if i + 1 < 2000 {
                d.insert("/Next".into(), json!(format!("{} 0 R", oid + 1)));
            }
            big_dest_arr.insert(format!("obj:{oid} 0 R"), json!({"value": Value::Object(d)}));
        }
        let big_dest_arr_ext =
            extract_outlines_from_value(&Value::Object(big_dest_arr), &pages, &Control::default())
                .unwrap();
        assert_eq!(big_dest_arr_ext.outline.len(), 1000);
        assert!(big_dest_arr_ext.outline[0].get("page").is_none());
        assert!(big_dest_arr_ext.bookmarks_evidence.is_none());

        // 5. Verified empty outlines emit "[]" evidence, whereas unresolvable outlines emit None.
        let no_outlines = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {}}
        });
        let no_outlines_ext =
            extract_outlines_from_value(&no_outlines, &pages, &Control::default()).unwrap();
        assert!(!no_outlines_ext.has_outline);
        assert_eq!(no_outlines_ext.bookmarks_evidence.as_deref(), Some("[]"));

        let empty_outlines = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
            "obj:5 0 R": {"value": {"/Type": "/Outlines", "/Count": 0}}
        });
        let empty_outlines_ext =
            extract_outlines_from_value(&empty_outlines, &pages, &Control::default()).unwrap();
        assert!(!empty_outlines_ext.has_outline);
        assert_eq!(empty_outlines_ext.bookmarks_evidence.as_deref(), Some("[]"));

        for unreadable in [
            json!({}),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "99 0 R"}}
            }),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": 123}}
            }),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/Last": "6 0 R"}}
            }),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/Count": 2}}
            }),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/Count": -1}}
            }),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/Count": "bad"}}
            }),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"stream": {"dict": {}}}
            }),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/Type": "/Pages"}}
            }),
        ] {
            let ext =
                extract_outlines_from_value(&unreadable, &pages, &Control::default()).unwrap();
            assert!(!ext.has_outline);
            assert!(ext.bookmarks_evidence.is_none());
        }

        // 6. Contradictory nonempty outlines keep readable prefix but withhold evidence.
        for bad_nonempty in [
            // Root /Last points to unvisited sibling "8 0 R".
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": "6 0 R", "/Last": "8 0 R", "/Count": 1}},
                "obj:6 0 R": {"value": {"/Title": "u:A", "/Dest": ["3 0 R", "/Fit"]}},
                "obj:8 0 R": {"value": {"/Title": "u:Unvisited", "/Dest": ["3 0 R", "/Fit"]}}
            }),
            // Root /Last points early ("6 0 R") before "/Next": "7 0 R".
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": "6 0 R", "/Last": "6 0 R", "/Count": 2}},
                "obj:6 0 R": {"value": {"/Title": "u:A", "/Next": "7 0 R", "/Dest": ["3 0 R", "/Fit"]}},
                "obj:7 0 R": {"value": {"/Title": "u:B", "/Prev": "6 0 R", "/Dest": ["3 0 R", "/Fit"]}}
            }),
            // Contradictory root /Count values (5, 0, -1).
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": "6 0 R", "/Last": "6 0 R", "/Count": 5}},
                "obj:6 0 R": {"value": {"/Title": "u:A", "/Dest": ["3 0 R", "/Fit"]}}
            }),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": "6 0 R", "/Last": "6 0 R", "/Count": 0}},
                "obj:6 0 R": {"value": {"/Title": "u:A", "/Dest": ["3 0 R", "/Fit"]}}
            }),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": "6 0 R", "/Last": "6 0 R", "/Count": -1}},
                "obj:6 0 R": {"value": {"/Title": "u:A", "/Dest": ["3 0 R", "/Fit"]}}
            }),
            // /First entry itself has /Prev.
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": "6 0 R", "/Last": "6 0 R", "/Count": 1}},
                "obj:6 0 R": {"value": {"/Title": "u:A", "/Prev": "9 0 R", "/Dest": ["3 0 R", "/Fit"]}}
            }),
            // Leaf entry has /Last or nonzero /Count.
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": "6 0 R", "/Last": "6 0 R", "/Count": 1}},
                "obj:6 0 R": {"value": {"/Title": "u:A", "/Last": "8 0 R", "/Dest": ["3 0 R", "/Fit"]}}
            }),
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": "6 0 R", "/Last": "6 0 R", "/Count": 1}},
                "obj:6 0 R": {"value": {"/Title": "u:A", "/Count": 2, "/Dest": ["3 0 R", "/Fit"]}}
            }),
            // Parent item /Last disagrees with child chain.
            json!({
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
                "obj:5 0 R": {"value": {"/First": "6 0 R", "/Last": "6 0 R", "/Count": 2}},
                "obj:6 0 R": {"value": {"/Title": "u:P", "/First": "7 0 R", "/Last": "99 0 R", "/Count": 1, "/Dest": ["3 0 R", "/Fit"]}},
                "obj:7 0 R": {"value": {"/Title": "u:C", "/Dest": ["3 0 R", "/Fit"]}}
            }),
        ] {
            let ext =
                extract_outlines_from_value(&bad_nonempty, &pages, &Control::default()).unwrap();
            assert!(ext.has_outline);
            assert!(!ext.outline.is_empty());
            assert!(ext.bookmarks_evidence.is_none());
        }

        // Consistent nonempty outline with a collapsed child subtree (/Count 2) preserves evidence.
        let consistent_collapsed = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Outlines": "5 0 R"}},
            "obj:5 0 R": {"value": {"/First": "6 0 R", "/Last": "8 0 R", "/Count": 2}},
            "obj:6 0 R": {"value": {"/Title": "u:P", "/First": "7 0 R", "/Last": "7 0 R", "/Count": -1, "/Next": "8 0 R", "/Dest": ["3 0 R", "/Fit"]}},
            "obj:7 0 R": {"value": {"/Title": "u:HiddenChild", "/Dest": ["3 0 R", "/Fit"]}},
            "obj:8 0 R": {"value": {"/Title": "u:Next", "/Prev": "6 0 R", "/Count": 0, "/Dest": ["3 0 R", "/Fit"]}}
        });
        let consistent_ext =
            extract_outlines_from_value(&consistent_collapsed, &pages, &Control::default())
                .unwrap();
        assert!(consistent_ext.has_outline);
        assert!(consistent_ext.bookmarks_evidence.is_some());
    }

    #[test]
    fn resource_counts_cache_cycles_budget_and_cancellation() {
        use super::{Control, MAX_FORM_DEPTH, MAX_FORMS_PER_PAGE, ResourceCounter};
        use std::sync::atomic::Ordering;

        let p3 = page_ref("3 0 R");
        let objs = json!({
            "obj:3 0 R": {"value": {"/Resources": "10 0 R"}},
            "obj:10 0 R": {"value": {"/Font": {"/F1": "11 0 R"}, "/XObject": {"/Fm": "12 0 R"}}},
            "obj:11 0 R": {"value": {"/Subtype": "/Type1"}},
            "obj:12 0 R": {"stream": {"dict": {"/Subtype": "/Form", "/Resources": {"/Font": {"/F2": "13 0 R"}, "/XObject": {"/Self": "12 0 R", "/Im1": "14 0 R"}}}}},
            "obj:13 0 R": {"value": {"/Subtype": "/Type1"}},
            "obj:14 0 R": {"stream": {"dict": {"/Subtype": "/Image"}}}
        });
        let mut rc = ResourceCounter::new(50);
        let control = Control::default();
        assert_eq!(
            rc.count_page(&p3, &objs["obj:3 0 R"]["value"], &objs, &control)
                .unwrap(),
            Some((2, 1))
        );

        // Two sibling Forms with distinct direct /F1 fonts count as 2 fonts, not 1.
        let sibling_inline = json!({
            "obj:3 0 R": {"value": {"/Resources": {"/XObject": {"/FmA": "20 0 R", "/FmB": "21 0 R"}}}},
            "obj:20 0 R": {"stream": {"dict": {"/Subtype": "/Form", "/Resources": {"/Font": {"/F1": {"/Subtype": "/Type1"}}}}}},
            "obj:21 0 R": {"stream": {"dict": {"/Subtype": "/Form", "/Resources": {"/Font": {"/F1": {"/Subtype": "/Type1"}}}}}}
        });
        let mut sib_rc = ResourceCounter::new(100);
        assert_eq!(
            sib_rc
                .count_page(
                    &p3,
                    &sibling_inline["obj:3 0 R"]["value"],
                    &sibling_inline,
                    &control
                )
                .unwrap(),
            Some((2, 0))
        );

        // Many distinct indirect page resource dicts pointing to one large shared Form (200 fonts)
        // must still charge work budget on cache hits and cap retained cache entries.
        let mut big_fonts = serde_json::Map::new();
        let mut many_pages = serde_json::Map::new();
        for f in 0..200 {
            let fid = 1000 + f;
            big_fonts.insert(format!("/F{f}"), json!(format!("{fid} 0 R")));
            many_pages.insert(
                format!("obj:{fid} 0 R"),
                json!({"value": {"/Subtype": "/Type1"}}),
            );
        }
        many_pages.insert(
            "obj:12 0 R".into(),
            json!({"stream": {"dict": {"/Subtype": "/Form", "/Resources": {"/Font": Value::Object(big_fonts)}}}}),
        );
        for p in 0..20 {
            let pid = 100 + p;
            let res_id = 200 + p;
            many_pages.insert(
                format!("obj:{pid} 0 R"),
                json!({"value": {"/Resources": format!("{res_id} 0 R")}}),
            );
            many_pages.insert(
                format!("obj:{res_id} 0 R"),
                json!({"value": {"/XObject": {"/Fm": "12 0 R"}}}),
            );
        }
        let many_objs = Value::Object(many_pages);
        let page_ids: Vec<String> = (100..120).map(|pid| format!("{pid} 0 R")).collect();
        let mut capped_rc = ResourceCounter::with_limits(1_000, 500);
        let mut counted = 0usize;
        let mut skipped = 0usize;
        for (p, r) in page_ids.iter().enumerate() {
            let pid = 100 + p;
            let pr = page_ref(r);
            match capped_rc
                .count_page(
                    &pr,
                    &many_objs[format!("obj:{pid} 0 R")]["value"],
                    &many_objs,
                    &control,
                )
                .unwrap()
            {
                Some((200, 0)) => counted += 1,
                None => skipped += 1,
                other => panic!("unexpected result: {other:?}"),
            }
        }
        assert!((1..=5).contains(&counted), "counted={counted}");
        assert!(skipped >= 15, "skipped={skipped}");
        assert!(capped_rc.cached_entries > 250 && capped_rc.cached_entries <= 500);

        let mut cap_only_rc = ResourceCounter::with_limits(20_000, 500);
        for (p, r) in page_ids.iter().enumerate() {
            let pid = 100 + p;
            let pr = page_ref(r);
            assert_eq!(
                cap_only_rc
                    .count_page(
                        &pr,
                        &many_objs[format!("obj:{pid} 0 R")]["value"],
                        &many_objs,
                        &control,
                    )
                    .unwrap(),
                Some((200, 0))
            );
        }
        assert!(cap_only_rc.cached_entries > 250 && cap_only_rc.cached_entries <= 500);
        assert_eq!(cap_only_rc.res_cache.len(), 1);

        // Exhausting budget omits counts cleanly instead of returning 0/0.
        let mut exhausted = ResourceCounter::new(2);
        assert_eq!(
            exhausted
                .count_page(
                    &p3,
                    &many_objs["obj:100 0 R"]["value"],
                    &many_objs,
                    &control
                )
                .unwrap(),
            None
        );

        // Depth limit order independence at the exact cache boundary:
        // shared 2-level Form 900 (rel_form_depth = 1) is reached at:
        // - depth 31 (via 31-form chain -> 31 + 1 + 1 = 33 > 32 -> rejected on cache check)
        // - depth 30 (via 30-form chain -> 30 + 1 + 1 = 32 <= 32 -> accepted)
        // - depth 0 (direct -> 0 + 1 + 1 = 2 <= 32 -> accepted)
        let mut depth_map = serde_json::Map::new();
        depth_map.insert(
            "obj:900 0 R".into(),
            json!({"stream": {"dict": {"/Subtype": "/Form", "/Resources": {"/XObject": {"/SubF": "901 0 R"}}}}}),
        );
        depth_map.insert(
            "obj:901 0 R".into(),
            json!({"stream": {"dict": {"/Subtype": "/Form", "/Resources": {"/Font": {"/F1": "902 0 R"}}}}}),
        );
        depth_map.insert(
            "obj:902 0 R".into(),
            json!({"value": {"/Subtype": "/Type1"}}),
        );
        for d in 0..(MAX_FORM_DEPTH - 1) {
            let oid = 500 + d;
            let next_target = if d + 1 == MAX_FORM_DEPTH - 1 {
                "900 0 R".to_string()
            } else {
                format!("{} 0 R", oid + 1)
            };
            depth_map.insert(
                format!("obj:{oid} 0 R"),
                json!({"stream": {"dict": {"/Subtype": "/Form", "/Resources": {"/XObject": {"/Next": next_target}}}}}),
            );
        }
        for d in 0..(MAX_FORM_DEPTH - 2) {
            let oid = 600 + d;
            let next_target = if d + 1 == MAX_FORM_DEPTH - 2 {
                "900 0 R".to_string()
            } else {
                format!("{} 0 R", oid + 1)
            };
            depth_map.insert(
                format!("obj:{oid} 0 R"),
                json!({"stream": {"dict": {"/Subtype": "/Form", "/Resources": {"/XObject": {"/Next": next_target}}}}}),
            );
        }
        depth_map.insert(
            "obj:1 0 R".into(),
            json!({"value": {"/Resources": {"/XObject": {"/ChainFail": "500 0 R"}}}}),
        );
        depth_map.insert(
            "obj:2 0 R".into(),
            json!({"value": {"/Resources": {"/XObject": {"/ChainPass": "600 0 R"}}}}),
        );
        depth_map.insert(
            "obj:3 0 R".into(),
            json!({"value": {"/Resources": {"/XObject": {"/Direct": "900 0 R"}}}}),
        );
        let depth_objs = Value::Object(depth_map);
        let run_order = |order: [&str; 3]| -> Vec<Option<(usize, usize)>> {
            let mut rc = ResourceCounter::new(50_000);
            order
                .into_iter()
                .map(|r| {
                    rc.count_page(
                        &page_ref(r),
                        &depth_objs[format!("obj:{r}")]["value"],
                        &depth_objs,
                        &control,
                    )
                    .unwrap()
                })
                .collect()
        };
        assert_eq!(
            run_order(["1 0 R", "2 0 R", "3 0 R"]),
            vec![None, Some((1, 0)), Some((1, 0))]
        );
        assert_eq!(
            run_order(["3 0 R", "2 0 R", "1 0 R"]),
            vec![Some((1, 0)), Some((1, 0)), None]
        );

        // MAX_FORMS_PER_PAGE order independence: shared Form G with 100 subforms on Page A (with
        // 200 other forms -> > 256 -> omitted) vs Page B alone (<= 256 -> counted).
        let mut form_cap_map = serde_json::Map::new();
        let mut g_xobjs = serde_json::Map::new();
        for i in 0..100 {
            let oid = 2000 + i;
            form_cap_map.insert(
                format!("obj:{oid} 0 R"),
                json!({"stream": {"dict": {"/Subtype": "/Form"}}}),
            );
            g_xobjs.insert(format!("/G{i}"), json!(format!("{oid} 0 R")));
        }
        form_cap_map.insert(
            "obj:800 0 R".into(),
            json!({"stream": {"dict": {"/Subtype": "/Form", "/Resources": {"/XObject": Value::Object(g_xobjs)}}}}),
        );
        let mut a_xobjs = serde_json::Map::new();
        for i in 0..MAX_FORMS_PER_PAGE.saturating_sub(56) {
            let oid = 3000 + i;
            form_cap_map.insert(
                format!("obj:{oid} 0 R"),
                json!({"stream": {"dict": {"/Subtype": "/Form"}}}),
            );
            a_xobjs.insert(format!("/A{i}"), json!(format!("{oid} 0 R")));
        }
        a_xobjs.insert("/SharedG".into(), json!("800 0 R"));
        form_cap_map.insert(
            "obj:1 0 R".into(),
            json!({"value": {"/Resources": {"/XObject": Value::Object(a_xobjs)}}}),
        );
        form_cap_map.insert(
            "obj:2 0 R".into(),
            json!({"value": {"/Resources": {"/XObject": {"/SharedG": "800 0 R"}}}}),
        );
        let fcap_objs = Value::Object(form_cap_map);
        let run_fcap = |order: [&str; 2]| -> Vec<Option<(usize, usize)>> {
            let mut rc = ResourceCounter::new(50_000);
            order
                .into_iter()
                .map(|r| {
                    rc.count_page(
                        &page_ref(r),
                        &fcap_objs[format!("obj:{r}")]["value"],
                        &fcap_objs,
                        &control,
                    )
                    .unwrap()
                })
                .collect()
        };
        assert_eq!(run_fcap(["1 0 R", "2 0 R"]), vec![None, Some((0, 0))]);
        assert_eq!(run_fcap(["2 0 R", "1 0 R"]), vec![Some((0, 0)), None]);

        // Cancelled control aborts cleanly with TIMEOUT.
        control.cancelled.store(true, Ordering::Relaxed);
        let mut cancel_rc = ResourceCounter::new(100);
        let err = cancel_rc
            .count_page(
                &p3,
                &many_objs["obj:100 0 R"]["value"],
                &many_objs,
                &control,
            )
            .unwrap_err();
        assert_eq!(err.0, "TIMEOUT");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn secret_channel_memfd_sets_cloexec_in_parent() {
        use super::SecretChannel;
        use std::os::fd::AsRawFd;
        let tmp = tempfile::tempdir().unwrap();
        let ch = SecretChannel::new(tmp.path(), b"secret").unwrap();
        if let Some(fd) = ch.inherit_fd() {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0);
            assert_eq!(ch._fd.as_ref().unwrap().as_raw_fd(), fd);
        }
    }

    #[test]
    fn circular_or_deep_parent_omits_resource_counts() {
        let v = json!({
            "pages": [{"object": "1 0 R", "pageposfrom1": 1, "label": null}],
            "qpdf": [{}, {"obj:1 0 R": {"value": {"/Parent": "2 0 R"}}, "obj:2 0 R": {"value": {"/Parent": "1 0 R"}}}]
        });
        assert_eq!(
            extract_pages_from_value(&v, &v["qpdf"][1], &super::Control::default()).unwrap(),
            (
                vec![json!({"pageNumber": 1, "rotation": 0, "annotationCount": 0})],
                true
            )
        );

        let mut deep = serde_json::Map::new();
        for i in 1..=35 {
            let mut d = serde_json::Map::new();
            if i < 35 {
                d.insert("/Parent".into(), json!(format!("{} 0 R", i + 1)));
            }
            deep.insert(format!("obj:{i} 0 R"), json!({"value": Value::Object(d)}));
        }
        let deep_v = json!({
            "pages": [{"object": "1 0 R", "pageposfrom1": 1}],
            "qpdf": [{}, Value::Object(deep)]
        });
        assert_eq!(
            extract_pages_from_value(&deep_v, &deep_v["qpdf"][1], &super::Control::default())
                .unwrap(),
            (
                vec![json!({"pageNumber": 1, "rotation": 0, "annotationCount": 0})],
                true
            )
        );

        let non_dict_parent = json!({
            "pages": [
                {"object": "1 0 R", "pageposfrom1": 1},
                {"object": "2 0 R", "pageposfrom1": 2}
            ],
            "qpdf": [{}, {
                "obj:1 0 R": {"value": {"/Parent": "99 0 R"}},
                "obj:2 0 R": {"value": {"/Parent": "98 0 R"}},
                "obj:99 0 R": {"value": 42},
                "obj:98 0 R": {"value": [1, 2]}
            }]
        });
        assert_eq!(
            extract_pages_from_value(
                &non_dict_parent,
                &non_dict_parent["qpdf"][1],
                &super::Control::default()
            )
            .unwrap(),
            (
                vec![
                    json!({"pageNumber": 1, "rotation": 0, "annotationCount": 0}),
                    json!({"pageNumber": 2, "rotation": 0, "annotationCount": 0}),
                ],
                true
            )
        );
    }

    #[test]
    fn page_tree_walk_order_cycle_and_limit() {
        let objs = json!({
            "trailer": {"value": {"/Root": "1 0 R"}},
            "obj:1 0 R": {"value": {"/Type": "/Catalog", "/Pages": "2 0 R"}},
            "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["3 0 R", "4 0 R"]}},
            "obj:3 0 R": {"value": {"/Type": "/Page", "/MediaBox": [0, 0, 100, 100]}},
            "obj:4 0 R": {"value": {"/Type": "/Pages", "/Kids": ["5 0 R"]}},
            "obj:5 0 R": {"value": {"/Type": "/Page", "/MediaBox": [0, 0, 200, 200]}}
        });
        let doc = json!({"qpdf": [{"pdfversion": "1.7"}, objs]});
        let refs = extract_page_refs(&doc, &doc["qpdf"][1], &Control::default()).unwrap();
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].object, Some("3 0 R"));
        assert_eq!(refs[0].page_num, 1);
        assert_eq!(refs[1].object, Some("5 0 R"));
        assert_eq!(refs[1].page_num, 2);

        let cyclic = json!({
            "qpdf": [{}, {
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["2 0 R"]}}
            }]
        });
        assert_eq!(
            extract_page_refs(&cyclic, &cyclic["qpdf"][1], &Control::default())
                .err()
                .map(|e| e.0),
            Some("INVALID_PDF")
        );

        let mut many_objs = serde_json::Map::new();
        many_objs.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
        many_objs.insert("obj:1 0 R".into(), json!({"value": {"/Pages": "2 0 R"}}));
        let mut kids = Vec::new();
        for i in 10..2012 {
            many_objs.insert(format!("obj:{i} 0 R"), json!({"value": {"/Type": "/Page"}}));
            kids.push(json!(format!("{i} 0 R")));
        }
        many_objs.insert(
            "obj:2 0 R".into(),
            json!({"value": {"/Type": "/Pages", "/Kids": kids}}),
        );
        let too_many = json!({"qpdf": [{}, Value::Object(many_objs)]});
        assert_eq!(
            extract_page_refs(&too_many, &too_many["qpdf"][1], &Control::default())
                .err()
                .map(|e| e.0),
            Some("LIMIT_EXCEEDED")
        );

        let wide_kids: Vec<Value> = (0..10_001).map(|_| json!("20 0 R")).collect();
        let wide_tree = json!({
            "qpdf": [{}, {
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": wide_kids}}
            }]
        });
        assert_eq!(
            extract_page_refs(&wide_tree, &wide_tree["qpdf"][1], &Control::default())
                .err()
                .map(|e| e.0),
            Some("LIMIT_EXCEEDED")
        );
    }

    #[test]
    fn deep_nesting_nonfinite_mediabox_and_object_bomb_limits() {
        use super::{MAX_JSON_OBJECTS, inspect_json, walk};
        let mut nested = json!({"/Sig": true});
        for _ in 0..300 {
            nested = json!({"child": nested});
        }
        assert!(walk(&nested, "/Sig").unwrap());

        let huge_box = json!({
            "pages": [{"object": "1 0 R", "pageposfrom1": 1, "label": null}],
            "acroform": {"hasacroform": false},
            "outlines": [],
            "attachments": {},
            "qpdf": [
                {"pdfversion": "1.7"},
                {"obj:1 0 R": {"value": {"/Type": "/Page", "/MediaBox": [-1e308, 0.0, 1e308, 100.0]}}}
            ]
        });
        let (res, _) = inspect_json(&huge_box, 0).unwrap();
        assert_eq!(res["tagged"], false);
        assert_eq!(res["outline"], json!([]));
        assert_eq!(
            res["pages"],
            json!([{"pageNumber": 1, "rotation": 0, "annotationCount": 0, "fontCount": 0, "imageCount": 0}])
        );

        let mut objs = serde_json::Map::new();
        for i in 0..=MAX_JSON_OBJECTS {
            objs.insert(format!("obj:{i} 0 R"), json!({}));
        }
        let bomb = json!({"pages": [], "qpdf": [{"pdfversion": "1.7"}, Value::Object(objs)]});
        assert_eq!(inspect_json(&bomb, 0).unwrap_err().0, "LIMIT_EXCEEDED");
    }

    #[test]
    fn extract_page_boxes_handles_inheritance_indirects_nulls_and_failures() {
        use super::{Control, extract_page_boxes_from_qpdf};
        let control = Control::default();

        // 1. Direct /MediaBox and verified absent /CropBox -> visible equals media.
        let absent_crop = json!({
            "qpdf": [{}, {
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["3 0 R"], "/Count": 1}},
                "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R", "/MediaBox": [0, 0, 9000, 9000]}}
            }]
        });
        assert_eq!(
            extract_page_boxes_from_qpdf(&absent_crop, 1, &control).unwrap(),
            ((0.0, 0.0, 9000.0, 9000.0), (0.0, 0.0, 9000.0, 9000.0))
        );

        // 2. Child /CropBox: null inherits parent /CropBox, indirect box, and indirect coordinates.
        let inherited = json!({
            "qpdf": [{}, {
                "trailer": {"value": {"/Root": "1 0 R"}},
                "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                "obj:2 0 R": {"value": {"/Type": "/Pages", "/MediaBox": [-20, -20, 220, 220], "/CropBox": "4 0 R", "/Kids": ["3 0 R"], "/Count": 1}},
                "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R", "/CropBox": null}},
                "obj:4 0 R": {"value": ["5 0 R", 10, 100, 150]},
                "obj:5 0 R": {"value": 25}
            }]
        });
        assert_eq!(
            extract_page_boxes_from_qpdf(&inherited, 1, &control).unwrap(),
            ((-20.0, -20.0, 220.0, 220.0), (25.0, 10.0, 100.0, 150.0))
        );

        // 3. Disjoint, malformed, dangling box/coord refs, and parent cycles fail with INVALID_PDF.
        let cases = [
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R", "/MediaBox": [0, 0, 100, 100], "/CropBox": [110, 110, 150, 150]}}
                }]
            }),
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R", "/MediaBox": [0, 0, 100, 100], "/CropBox": "/Invalid"}}
                }]
            }),
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R", "/MediaBox": [0, 0, 100, 100], "/CropBox": "999 0 R"}}
                }]
            }),
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R", "/MediaBox": [0, 0, 100, 100], "/CropBox": ["999 0 R", 0, 50, 50]}}
                }]
            }),
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:4 0 R": {"value": {"/Type": "/Pages", "/Parent": "5 0 R"}},
                    "obj:5 0 R": {"value": {"/Type": "/Pages", "/Parent": "4 0 R"}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "4 0 R", "/MediaBox": [0, 0, 100, 100]}}
                }]
            }),
            // Leaf omits /Parent under a /Pages node carrying inherited /CropBox -> rejected.
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/CropBox": [10, 10, 50, 50], "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/MediaBox": [0, 0, 100, 100]}}
                }]
            }),
            // Leaf /Parent: null under a /Pages node -> rejected.
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/CropBox": [10, 10, 50, 50], "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": null, "/MediaBox": [0, 0, 100, 100]}}
                }]
            }),
            // Leaf /Parent skips intermediate /Pages node carrying /CropBox -> rejected.
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/MediaBox": [0, 0, 100, 100], "/Kids": ["4 0 R"], "/Count": 1}},
                    "obj:4 0 R": {"value": {"/Type": "/Pages", "/Parent": "2 0 R", "/CropBox": [10, 10, 50, 50], "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R"}}
                }]
            }),
            // Catalog /Pages root itself has non-null /Parent -> rejected.
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/Parent": "9 0 R", "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R", "/MediaBox": [0, 0, 100, 100]}},
                    "obj:9 0 R": {"value": {"/Type": "/Pages"}}
                }]
            }),
            // Catalog /Pages points directly to /Type /Page -> rejected.
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Page", "/MediaBox": [0, 0, 100, 100]}}
                }]
            }),
            // Unrelated child node type /Catalog without /Kids -> rejected.
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Type": "/Catalog", "/Parent": "2 0 R", "/MediaBox": [0, 0, 100, 100]}}
                }]
            }),
            // Leaf missing /Type -> rejected.
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Parent": "2 0 R", "/MediaBox": [0, 0, 100, 100]}}
                }]
            }),
            // /Type /Page with non-null /Kids -> rejected.
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages", "/Kids": ["3 0 R"], "/Count": 1}},
                    "obj:3 0 R": {"value": {"/Type": "/Page", "/Parent": "2 0 R", "/Kids": [], "/MediaBox": [0, 0, 100, 100]}}
                }]
            }),
            // /Type /Pages missing /Kids -> rejected.
            json!({
                "qpdf": [{}, {
                    "trailer": {"value": {"/Root": "1 0 R"}},
                    "obj:1 0 R": {"value": {"/Pages": "2 0 R"}},
                    "obj:2 0 R": {"value": {"/Type": "/Pages"}}
                }]
            }),
        ];
        for bad in cases {
            assert_eq!(
                extract_page_boxes_from_qpdf(&bad, 1, &control)
                    .unwrap_err()
                    .0,
                "INVALID_PDF"
            );
        }

        // 4. 65-level-deep page tree is rejected even when the leaf defines both boxes.
        let mut deep = serde_json::Map::new();
        deep.insert("trailer".into(), json!({"value": {"/Root": "1 0 R"}}));
        deep.insert("obj:1 0 R".into(), json!({"value": {"/Pages": "10 0 R"}}));
        for d in 0..64 {
            let id = 10 + d;
            let mut node = serde_json::Map::new();
            node.insert("/Type".into(), json!("/Pages"));
            node.insert("/Count".into(), json!(1));
            node.insert("/Kids".into(), json!([format!("{} 0 R", id + 1)]));
            if d > 0 {
                node.insert("/Parent".into(), json!(format!("{} 0 R", id - 1)));
            }
            deep.insert(
                format!("obj:{id} 0 R"),
                json!({"value": Value::Object(node)}),
            );
        }
        deep.insert(
            "obj:74 0 R".into(),
            json!({"value": {
                "/Type": "/Page",
                "/Parent": "73 0 R",
                "/MediaBox": [0, 0, 100, 100],
                "/CropBox": [10, 10, 90, 90]
            }}),
        );
        let deep_val = json!({"qpdf": [{}, Value::Object(deep)]});
        assert_eq!(
            extract_page_boxes_from_qpdf(&deep_val, 1, &control)
                .unwrap_err()
                .0,
            "INVALID_PDF"
        );
    }
}
