use crate::{
    backend::{
        Control, ExtractTextBackend, MAX_TEXT_RESPONSE_BYTES, PageRasterizer, Qpdf,
        RenderPageBackend, RenderSpec, validate_render_dimensions,
    },
    error::{Error, Result},
    resample::{
        MAX_RUNGS, achromatic_to_gray, choose_rung, encode_jpeg, required_pixels, resampled,
    },
};
use lopdf::{Dictionary, Document, Object};
use pdfium_render::prelude::*;
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

mod layered;

/// Isolated adapter whose worker executable must handle the `pdfium-worker` subcommand.
pub struct PdfiumProvider {
    pub library: PathBuf,
    pub worker_executable: PathBuf,
}

impl PdfiumProvider {
    fn run(&self, request: Value, control: &Control) -> Result<Value> {
        let (code, bytes, _) = Qpdf {
            executable: self.worker_executable.clone(),
            exact: false,
            as_limit: 768 * 1024 * 1024,
            cpu_scale: 1,
        }
        .run(
            &[
                "pdfium-worker".into(),
                self.library
                    .to_str()
                    .ok_or(Error("BACKEND_UNAVAILABLE", None))?
                    .into(),
                request.to_string(),
            ],
            control,
        )?;
        if bytes.len() > MAX_TEXT_RESPONSE_BYTES {
            return Err(Error("LIMIT_EXCEEDED", None));
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| Error("INTERNAL", None))?;
        if code != 0 {
            return Err(Error(
                match value["error"].as_str() {
                    Some("BACKEND_UNAVAILABLE") => "BACKEND_UNAVAILABLE",
                    Some("INVALID_PDF") => "INVALID_PDF",
                    Some("INVALID_REQUEST") => "INVALID_REQUEST",
                    Some("LIMIT_EXCEEDED") => "LIMIT_EXCEEDED",
                    Some("TIMEOUT") => "TIMEOUT",
                    _ => "INTERNAL",
                },
                value["detail"]
                    .as_str()
                    .or_else(|| value["error"]["message"].as_str())
                    .map(String::from),
            ));
        }
        Ok(value)
    }
}

impl ExtractTextBackend for PdfiumProvider {
    fn extract_text(
        &self,
        input: &Path,
        pages: &[u64],
        control: &Control,
    ) -> Result<(Vec<Value>, Vec<Value>)> {
        let value = self.run(json!({"input":input,"pages":pages}), control)?;
        Ok((
            value.as_array().ok_or(Error("INTERNAL", None))?.clone(),
            Vec::new(),
        ))
    }
}

impl RenderPageBackend for PdfiumProvider {
    fn render_page(
        &self,
        input: &Path,
        spec: &RenderSpec,
        output: &Path,
        control: &Control,
    ) -> Result<Vec<Value>> {
        let mut req = json!({
            "input": input,
            "page": spec.page,
            "dpi": spec.dpi,
            "includeAnnotations": spec.include_annotations,
            "includeForms": spec.include_forms,
            "output": output,
        });
        if let Some((m, v)) = spec.page_boxes {
            req["pageBoxes"] = json!({
                "media": [m.0, m.1, m.2, m.3],
                "visible": [v.0, v.1, v.2, v.3],
            });
        }
        if let Some(crop) = spec.crop {
            req["crop"] = json!({
                "left": crop.left,
                "bottom": crop.bottom,
                "right": crop.right,
                "top": crop.top,
            });
        }
        self.run(req, control)?;
        Ok(Vec::new())
    }
}

impl PageRasterizer for PdfiumProvider {
    fn layered_document(&self, input: &Path, output: &Path, control: &Control) -> Result<Value> {
        self.run(
            json!({"layered": true, "input": input, "output": output}),
            control,
        )
    }

    fn rasterize_document(
        &self,
        input: &Path,
        output: &Path,
        rungs: &[(u32, u8)],
        target: Option<u64>,
        control: &Control,
    ) -> Result<Value> {
        self.run(
            json!({
                "rasterize": true,
                "input": input,
                "output": output,
                "rungs": rungs
                    .iter()
                    .map(|(d, q)| json!({"dpiCap": d, "jpegQuality": q}))
                    .collect::<Vec<_>>(),
                "targetBytes": target,
                "budgetMillis": control.remaining().as_millis() as u64,
            }),
            control,
        )
    }
}

/// Painted-path operators: `m l c v y` build paths, `f F f* B B* b b* s S`
/// paint them. A dense traced page runs hundreds of these; a simple diagram
/// or text page runs few or none.
const PATH_BUILD_OPS: &[&[u8]] = &[b"m", b"l", b"c", b"v", b"y"];
const PATH_PAINT_OPS: &[&[u8]] = &[
    b"f", b"F", b"f*", b"B", b"B*", b"b", b"b*", b"s", b"S", b"n",
];
const TEXT_OPS: &[&[u8]] = &[b"Tj", b"TJ", b"'", b"\""];
/// Operators whose semantics make page-region isolation uncertain (optional
/// content / layer ranges, blend or alpha state changes).
const UNCLEAR_OPS: &[&[u8]] = &[b"BDC", b"EMC", b"MP", b"DP", b"sh"];
/// Dense traced page: at least this many painted paths drawn on it.
const TRACED_PATH_FLOOR: usize = 64;

fn page_render_config((width, height): (u32, u32)) -> PdfRenderConfig {
    page_render_config_with((width, height), false, false)
}

fn page_render_config_with(
    (width, height): (u32, u32),
    include_annotations: bool,
    include_forms: bool,
) -> PdfRenderConfig {
    // With form drawing off, PDFium uses a transform matrix; with form drawing
    // on, PDFium renders via FPDF_RenderPageBitmap + FPDF_FFLDraw. `set_target_size`
    // scales both paths accurately to the DPI-derived pixel dimensions.
    PdfRenderConfig::new()
        .render_annotations(include_annotations)
        .render_form_data(include_forms)
        .set_target_size(width as i32, height as i32)
        .clear_before_rendering(true)
        .set_clear_color(PdfColor::WHITE)
}

type BoxRect = (f64, f64, f64, f64);

fn normalize_rect([x0, y0, x1, y1]: [f64; 4]) -> Option<BoxRect> {
    if ![x0, y0, x1, y1].iter().all(|n| n.is_finite()) {
        return None;
    }
    let (l, r) = (x0.min(x1), x0.max(x1));
    let (b, t) = (y0.min(y1), y0.max(y1));
    (l < r && b < t).then_some((l, b, r, t))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum LopdfPageBoxes {
    Resolved(BoxRect, BoxRect),
    Invalid,
    Unavailable,
}

fn deref_lopdf_obj<'a>(doc: &'a Document, mut o: &'a Object) -> Option<&'a Object> {
    for _ in 0..8 {
        match o {
            Object::Reference(id) => o = doc.get_object(*id).ok()?,
            _ => return Some(o),
        }
    }
    None
}

fn lopdf_page_boxes(input: &str, page_number: u64) -> LopdfPageBoxes {
    let Ok(doc) = Document::load(input) else {
        return LopdfPageBoxes::Unavailable;
    };
    if u32::try_from(page_number).is_err() || page_number == 0 {
        return LopdfPageBoxes::Invalid;
    }
    let Ok(catalog) = doc.catalog() else {
        return LopdfPageBoxes::Invalid;
    };
    let Ok(pages_root_ref) = catalog.get(b"Pages") else {
        return LopdfPageBoxes::Invalid;
    };
    let Ok(pages_root_id) = pages_root_ref.as_reference() else {
        return LopdfPageBoxes::Invalid;
    };

    const MAX_LOPDF_TREE_NODES: usize = 16_384;
    struct TreeFrame {
        id: lopdf::ObjectId,
        parent: Option<(usize, lopdf::ObjectId)>,
        depth: usize,
    }
    let mut stack = vec![TreeFrame {
        id: pages_root_id,
        parent: None,
        depth: 0,
    }];
    let mut nodes: Vec<(&Dictionary, Option<usize>)> = Vec::new();
    let mut visited_pages = std::collections::HashSet::new();
    let mut seen_leaves = std::collections::HashSet::new();
    let mut walked = 0usize;
    let mut leaf_count = 0u64;

    while let Some(TreeFrame {
        id: node_id,
        parent: parent_info,
        depth,
    }) = stack.pop()
    {
        walked += 1;
        if walked > MAX_LOPDF_TREE_NODES || depth >= 64 {
            return LopdfPageBoxes::Invalid;
        }
        let Ok(dict) = doc.get_dictionary(node_id) else {
            return LopdfPageBoxes::Invalid;
        };
        let parent_idx = match parent_info {
            None => {
                if dict
                    .get(b"Parent")
                    .is_ok_and(|v| !matches!(v, Object::Null))
                {
                    return LopdfPageBoxes::Invalid;
                }
                None
            }
            Some((pidx, expected_parent_id)) => {
                let Ok(parent_val) = dict.get(b"Parent") else {
                    return LopdfPageBoxes::Invalid;
                };
                if parent_val.as_reference().ok() != Some(expected_parent_id) {
                    return LopdfPageBoxes::Invalid;
                }
                Some(pidx)
            }
        };
        let cur_idx = nodes.len();
        nodes.push((dict, parent_idx));
        let Ok(raw_ty) = dict.get(b"Type") else {
            return LopdfPageBoxes::Invalid;
        };
        let Some(ty) = deref_lopdf_obj(&doc, raw_ty).and_then(|v| v.as_name().ok()) else {
            return LopdfPageBoxes::Invalid;
        };
        match ty {
            b"Pages" => {
                if !visited_pages.insert(node_id) {
                    return LopdfPageBoxes::Invalid;
                }
                let Some(raw_kids) = dict
                    .get(b"Kids")
                    .ok()
                    .filter(|v| !matches!(v, Object::Null))
                else {
                    return LopdfPageBoxes::Invalid;
                };
                let Some(kids_obj) = deref_lopdf_obj(&doc, raw_kids) else {
                    return LopdfPageBoxes::Invalid;
                };
                let Ok(kids) = kids_obj.as_array() else {
                    return LopdfPageBoxes::Invalid;
                };
                if walked
                    .saturating_add(stack.len())
                    .saturating_add(kids.len())
                    > MAX_LOPDF_TREE_NODES
                {
                    return LopdfPageBoxes::Invalid;
                }
                for kid in kids.iter().rev() {
                    let Ok(kid_id) = kid.as_reference() else {
                        return LopdfPageBoxes::Invalid;
                    };
                    stack.push(TreeFrame {
                        id: kid_id,
                        parent: Some((cur_idx, node_id)),
                        depth: depth + 1,
                    });
                }
            }
            b"Page" => {
                if parent_idx.is_none()
                    || dict.get(b"Kids").is_ok_and(|v| !matches!(v, Object::Null))
                {
                    return LopdfPageBoxes::Invalid;
                }
                if !seen_leaves.insert(node_id) {
                    return LopdfPageBoxes::Invalid;
                }
                leaf_count += 1;
                if leaf_count == page_number {
                    let deref_num = |o: &Object| -> Option<f64> {
                        match deref_lopdf_obj(&doc, o)? {
                            Object::Integer(i)
                                if (-9_007_199_254_740_992..=9_007_199_254_740_992).contains(i) =>
                            {
                                Some(*i as f64)
                            }
                            _ => None,
                        }
                    };
                    let parse_box = |obj: &Object| -> Option<BoxRect> {
                        let resolved = deref_lopdf_obj(&doc, obj)?;
                        let [a, b, c, d] = resolved.as_array().ok()?.as_slice() else {
                            return None;
                        };
                        normalize_rect([deref_num(a)?, deref_num(b)?, deref_num(c)?, deref_num(d)?])
                    };
                    let resolve_chain = |key: &[u8]| -> Option<Option<BoxRect>> {
                        let mut idx_opt = Some(cur_idx);
                        while let Some(idx) = idx_opt {
                            let d = nodes[idx].0;
                            if let Ok(raw) = d.get(key)
                                && !matches!(raw, Object::Null)
                            {
                                let resolved = deref_lopdf_obj(&doc, raw)?;
                                if !matches!(resolved, Object::Null) {
                                    return Some(Some(parse_box(resolved)?));
                                }
                            }
                            idx_opt = nodes[idx].1;
                        }
                        Some(None)
                    };
                    let Some(Some(media)) = resolve_chain(b"MediaBox") else {
                        return LopdfPageBoxes::Invalid;
                    };
                    let visible = match resolve_chain(b"CropBox") {
                        Some(Some(c)) => {
                            let (l, b, r, t) = (
                                media.0.max(c.0),
                                media.1.max(c.1),
                                media.2.min(c.2),
                                media.3.min(c.3),
                            );
                            if l < r && b < t {
                                (l, b, r, t)
                            } else {
                                return LopdfPageBoxes::Invalid;
                            }
                        }
                        Some(None) => media,
                        None => return LopdfPageBoxes::Invalid,
                    };
                    return LopdfPageBoxes::Resolved(media, visible);
                }
            }
            _ => return LopdfPageBoxes::Invalid,
        }
    }
    LopdfPageBoxes::Invalid
}

fn raster_geometry_supported<'a>(doc: &'a Document, mut page: &'a Dictionary) -> Option<()> {
    // The replacement image is placed at (0, 0) on the original page. Resolve
    // the nearest definition of each inheritable attribute before doing so.
    let mut attrs = [None; 3];
    let mut at_root = false;
    for _ in 0..64 {
        for (value, key) in attrs
            .iter_mut()
            .zip([&b"Rotate"[..], b"MediaBox", b"CropBox"])
        {
            if value.is_none() && page.get(key).is_ok() {
                *value = Some(page.get_deref(key, doc).ok()?);
            }
        }
        let Ok(parent) = page.get(b"Parent") else {
            at_root = true;
            break;
        };
        page = doc.get_dictionary(parent.as_reference().ok()?).ok()?;
    }
    if !at_root {
        return None;
    }
    let [rotation, media, crop] = attrs;
    let rect = |value: &Object| {
        let [x0, y0, x1, y1] = value.as_array().ok()?.as_slice() else {
            return None;
        };
        let coords = [
            x0.as_float().ok()?,
            y0.as_float().ok()?,
            x1.as_float().ok()?,
            y1.as_float().ok()?,
        ];
        coords.iter().all(|n| n.is_finite()).then_some(coords)
    };
    let media = rect(media?)?;
    if rotation.map_or(Some(0), |v| v.as_i64().ok())? % 360 != 0
        || media[0] != 0.0
        || media[1] != 0.0
        || media[2] <= 0.0
        || media[3] <= 0.0
        || crop.is_some_and(|v| rect(v) != Some(media))
    {
        return None;
    }
    Some(())
}

/// Positive-evidence check for a traced-graphics page: dense painted paths
/// with no text operators, no annotations, and no layer/blend/clip content
/// that makes region separation uncertain. Returns a skip reason when the
/// page keeps its original objects.
fn traced_evidence(
    doc: &Document,
    page: &Dictionary,
    contents: &[u8],
    layered: bool,
) -> Option<&'static str> {
    if page.get(b"Annots").is_ok() {
        return Some("annotations");
    }
    if raster_geometry_supported(doc, page).is_none() {
        return Some("page-geometry");
    }
    let resources =
        resample_lookup(doc, page, b"Resources").and_then(|r| r.as_dict().ok().cloned());
    if resources.as_ref().is_some_and(|r| {
        r.get(b"Properties").is_ok()
            || resample_lookup(doc, r, b"ExtGState").is_some_and(|gs| {
                gs.as_dict().ok().is_some_and(|d| {
                    d.iter().any(|(_, v)| {
                        v.as_dict().ok().is_some_and(|g| {
                            g.get(b"BM").is_ok()
                                || g.get(b"ca").is_ok()
                                || g.get(b"CA").is_ok()
                                || g.get(b"SMask").is_ok()
                        })
                    })
                })
            })
    }) {
        return Some("layers-or-blend");
    }
    let parsed = match lopdf::content::Content::decode(contents) {
        Ok(p) => p,
        // Undecodable content cannot be classified: keep the original
        // objects rather than risk rasterizing live text.
        Err(_) => return Some("unreadable"),
    };
    let mut paths = 0usize;
    for op in parsed.operations {
        if PATH_BUILD_OPS.contains(&op.operator.as_bytes())
            || PATH_PAINT_OPS.contains(&op.operator.as_bytes())
            || (layered && op.operator == "re")
        {
            paths += 1;
        } else if TEXT_OPS.contains(&op.operator.as_bytes()) {
            return Some("text");
        } else if UNCLEAR_OPS.contains(&op.operator.as_bytes()) {
            return Some("layered-content");
        } else if op.operator == "Do" {
            // A Do invocation may paint a Form XObject carrying its own
            // text or layered content — only evidence that it holds none
            // keeps the page eligible.
            let name = op
                .operands
                .first()
                .and_then(|o| o.as_name().ok().map(|n| n.to_vec()));
            let nested = name.and_then(|n| {
                resources
                    .as_ref()
                    .and_then(|r| resample_lookup(doc, r, b"XObject"))
                    .and_then(|x| x.as_dict().ok().cloned())
                    .and_then(|x| resample_lookup(doc, &x, &n))
                    .and_then(|o| match o {
                        Object::Stream(s) => Some(s),
                        _ => None,
                    })
            });
            match nested {
                Some(stream) => {
                    // Only a Form can carry operators; images are already
                    // pixels. Undecodable or layered form content keeps the
                    // page's original objects.
                    if stream
                        .dict
                        .get(b"Subtype")
                        .ok()
                        .is_some_and(|s| s.as_name().ok() == Some(&b"Form"[..]))
                    {
                        let bytes = stream
                            .decompressed_content()
                            .unwrap_or_else(|_| stream.content.clone());
                        match lopdf::content::Content::decode(&bytes) {
                            Err(_) => return Some("unreadable"),
                            Ok(inner) => {
                                for iop in inner.operations {
                                    if TEXT_OPS.contains(&iop.operator.as_bytes()) {
                                        return Some("text");
                                    }
                                    if UNCLEAR_OPS.contains(&iop.operator.as_bytes()) {
                                        return Some("layered-content");
                                    }
                                }
                            }
                        }
                    }
                }
                // Unresolvable XObject: cannot prove it carries no text.
                None => return Some("layered-content"),
            }
        }
    }
    if paths < TRACED_PATH_FLOOR {
        return Some("sparse-paths");
    }
    None
}

fn resample_lookup(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<Object> {
    dict.get_deref(key, doc).ok().cloned()
}

/// Page content stream bytes (decoded for evidence), the objects holding
/// them, and their stored on-disk size for file-size prediction.
fn page_contents(doc: &Document, page: &Dictionary) -> (Vec<u8>, Vec<Object>, u64) {
    let mut bytes = Vec::new();
    let mut refs = Vec::new();
    let mut stored = 0u64;
    // Read Contents unresolved so referenced streams are kept for removal.
    let contents = match page.get(b"Contents").ok().cloned() {
        Some(c) => c,
        None => return (bytes, refs, stored),
    };
    let mut items = Vec::new();
    match &contents {
        Object::Array(list) => items.extend(list.iter().cloned()),
        single => items.push(single.clone()),
    }
    let mut i = 0usize;
    let mut seen_arrays = std::collections::HashSet::new();
    while i < items.len() {
        let item = items[i].clone();
        if let Object::Reference(id) = item {
            // An indirect Contents may hold the stream list itself: resolve
            // array references so the streams inside reach refs.
            match doc.get_object(id) {
                Ok(Object::Array(list)) => {
                    if seen_arrays.insert(id) {
                        items.extend(list.iter().cloned());
                    }
                }
                Ok(Object::Stream(s)) => {
                    refs.push(item);
                    stored += s.content.len() as u64;
                    bytes.extend(
                        s.decompressed_content()
                            .unwrap_or_else(|_| s.content.clone()),
                    );
                }
                // Only stream references are tracked for removal.
                _ => {}
            }
        } else if let Object::Stream(s) = &item {
            stored += s.content.len() as u64;
            bytes.extend(
                s.decompressed_content()
                    .unwrap_or_else(|_| s.content.clone()),
            );
        }
        i += 1;
    }
    (bytes, refs, stored)
}

/// Rasterize eligible pages in place: each traced-graphics page becomes one
/// JPEG at the chosen rung while its MediaBox, rotation and page dict survive;
/// every other page and object stays byte-identical — photos, text, links and
/// uncertain content are never discarded. No fallback: render or assembly
/// failures propagate to the caller.
fn rasterize(document: &PdfDocument, request: &Value) -> Result<Value> {
    let input = request["input"]
        .as_str()
        .ok_or(Error("INVALID_REQUEST", None))?;
    let output = request["output"]
        .as_str()
        .ok_or(Error("INVALID_REQUEST", None))?;
    let rungs = request["rungs"]
        .as_array()
        .ok_or(Error("INVALID_REQUEST", None))?;
    if rungs.is_empty() || rungs.len() > MAX_RUNGS {
        return Err(Error("INVALID_REQUEST", None));
    }
    let mut ladder: Vec<(u32, u8)> = rungs
        .iter()
        .map(|r| {
            Ok((
                crate::request_integer(&r["dpiCap"])? as u32,
                crate::request_integer(&r["jpegQuality"])? as u8,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let target = request["targetBytes"]
        .as_u64()
        .ok_or(Error("INVALID_REQUEST", None))?;
    let budget = Duration::from_millis(request["budgetMillis"].as_u64().unwrap_or(0));
    let started = Instant::now();
    // Reserve 20% of the budget for the final apply+save, matching resample.
    let usable = budget.mul_f64(0.80);
    let spent = |now: Instant| now.duration_since(started) >= usable;

    let mut doc = Document::load(input).map_err(|_| Error("INVALID_PDF", None))?;
    let input_bytes = std::fs::metadata(input).map(|m| m.len()).unwrap_or(0);
    // Tagged structure and optional-content groups are document-level
    // protection rasterization would drop: bail entirely. Embedded files are
    // gated by the caller's inspect report.
    let tagged = doc
        .catalog()
        .ok()
        .map(|catalog| {
            catalog
                .get_deref(b"MarkInfo", &doc)
                .ok()
                .and_then(|mark| {
                    mark.as_dict()
                        .ok()
                        .and_then(|m| m.get_deref(b"Marked", &doc).ok())
                })
                .is_some_and(|v| matches!(v, Object::Boolean(true)))
                || catalog.get(b"StructTreeRoot").is_ok()
                || catalog.get(b"OCProperties").is_ok()
        })
        .unwrap_or(false);
    if tagged {
        return Ok(
            json!({"rasterizedPages": [], "skippedPages": [], "reason": "protected-structure"}),
        );
    }

    // Classify every page by positive evidence; each eligible page is
    // rendered once at the top rung and trial-encoded at every rung so rung
    // bytes are exact. Only one bitmap is held at a time — a whole document
    // of rendered pages would exceed the worker's memory cap.
    let page_ids = doc.get_pages();

    let mut eligible: Vec<(lopdf::ObjectId, i32, f64, f64, Vec<Object>, u64)> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    let mut rung_bytes = vec![0u64; ladder.len()];
    let mut usable_rungs = vec![true; ladder.len()];
    let mut measured = true;
    let mut replaced_total = 0u64;
    // Streams referenced by a page that keeps its original objects must
    // survive rebuild; every other content stream is dropped with its page.
    let mut kept_refs: std::collections::HashSet<lopdf::ObjectId> =
        std::collections::HashSet::new();
    for (index, page_id) in &page_ids {
        let page_dict = match doc.get_dictionary(*page_id) {
            Ok(d) => d.clone(),
            Err(_) => {
                skipped.push(json!({"page": index, "reason": "unreadable"}));
                continue;
            }
        };
        let (contents, old_refs, stored) = page_contents(&doc, &page_dict);
        match traced_evidence(&doc, &page_dict, &contents, false) {
            Some(reason) => {
                skipped.push(json!({"page": index, "reason": reason}));
                for r in old_refs {
                    if let Object::Reference(id) = r {
                        kept_refs.insert(id);
                    }
                }
            }
            None => {
                if spent(Instant::now()) {
                    measured = false;
                    skipped.push(json!({"page": index, "reason": "deadline"}));
                    for r in old_refs {
                        if let Object::Reference(id) = r {
                            kept_refs.insert(id);
                        }
                    }
                    continue;
                }
                let page = document
                    .pages()
                    .get(i32::try_from(index - 1).unwrap_or(i32::MAX))
                    .map_err(|_| Error("INVALID_PDF", None))?;
                let w_pt = f64::from(page.width().value);
                let h_pt = f64::from(page.height().value);
                let pixels = required_pixels((w_pt, h_pt), ladder[0].0);
                let image = page
                    .render_with_config(&page_render_config(pixels))
                    .map_err(|_| Error("RENDER_FAILED", None))?
                    .as_image()
                    .map_err(|_| Error("INTERNAL", None))?;
                for (i, &(_, quality)) in ladder.iter().enumerate() {
                    let pixels = required_pixels((w_pt, h_pt), ladder[i].0);
                    let resized = resampled(&image, pixels.0, pixels.1);
                    let gray = achromatic_to_gray(resized);
                    match encode_jpeg(&gray, quality) {
                        Some(jpeg) => rung_bytes[i] += jpeg.len() as u64,
                        None => usable_rungs[i] = false,
                    }
                }
                replaced_total += stored;
                eligible.push((
                    *page_id,
                    i32::try_from(index - 1).unwrap_or(i32::MAX),
                    w_pt,
                    h_pt,
                    old_refs,
                    stored,
                ));
            }
        }
    }
    if eligible.is_empty() {
        return Ok(json!({
            "rasterizedPages": [],
            "skippedPages": skipped,
        }));
    }
    if !measured {
        return Err(Error("TIMEOUT", Some("measure".into())));
    }
    // Rung bytes count JPEG payloads only; predict assembled size as input
    // minus the content streams being replaced plus each rung's payloads.
    let mut predicted: Vec<u64> = rung_bytes
        .iter()
        .map(|b| input_bytes.saturating_sub(replaced_total) + b)
        .collect();
    let mut chosen = choose_rung(&predicted, &usable_rungs, target);
    // The strided raster ladder is coarser than the descent ladder: when the
    // chosen rung lands well under target, try the midpoint of it and its
    // gentler neighbor first — same surgery, better fidelity when it fits.
    if chosen > 0 && predicted[chosen] + target / 5 < target {
        let mid = (
            (ladder[chosen - 1].0 + ladder[chosen].0) / 2,
            (ladder[chosen - 1].1 + ladder[chosen].1) / 2,
        );
        ladder.insert(chosen, mid);
        usable_rungs.insert(chosen, true);
        rung_bytes.insert(chosen, (rung_bytes[chosen - 1] + rung_bytes[chosen]) / 2);
        predicted.insert(chosen, (predicted[chosen - 1] + predicted[chosen]) / 2);
    }

    // Assemble at the chosen rung, then measure the real file: the estimate
    // covers stream bytes, not object framing, so a rung that predicts near
    // the target can land over it. Descend until it fits or rungs run out.
    let mut bytes;
    let mut rasterized_pages = Vec::with_capacity(eligible.len());
    let mut last_bytes = u64::MAX;
    loop {
        let (dpi, quality) = ladder[chosen];
        rasterized_pages.clear();
        bytes = 0u64;
        for (page_id, index, w_pt, h_pt, old_refs, _) in &eligible {
            if spent(Instant::now()) {
                return Err(Error("TIMEOUT", Some("assemble".into())));
            }
            let page = document
                .pages()
                .get(*index)
                .map_err(|_| Error("INVALID_PDF", None))?;
            // Render at the top rung and downsample to the chosen one, exactly
            // as measurement did — native low-DPI renders of traced strokes
            // produce larger JPEGs than the measured path implies, which
            // would break the rung choice.
            let pixels = required_pixels((*w_pt, *h_pt), ladder[0].0);
            let image = page
                .render_with_config(&page_render_config(pixels))
                .map_err(|_| Error("RENDER_FAILED", None))?
                .as_image()
                .map_err(|_| Error("INTERNAL", None))?;
            let pixels = required_pixels((*w_pt, *h_pt), dpi);
            let resized = resampled(&image, pixels.0, pixels.1);
            let gray = achromatic_to_gray(resized);
            let jpeg = encode_jpeg(&gray, quality).ok_or(Error("INTERNAL_ERROR", None))?;
            bytes += jpeg.len() as u64;
            let (w_px, h_px) = (i64::from(gray.width()), i64::from(gray.height()));
            let colorspace = if matches!(gray, image::DynamicImage::ImageLuma8(_)) {
                b"DeviceGray".to_vec()
            } else {
                b"DeviceRGB".to_vec()
            };
            let image_id = doc.new_object_id();
            doc.objects.insert(
                image_id,
                Object::Stream(lopdf::Stream::new(
                    Dictionary::from_iter(vec![
                        (b"Type".to_vec(), Object::Name(b"XObject".to_vec())),
                        (b"Subtype".to_vec(), Object::Name(b"Image".to_vec())),
                        (b"Width".to_vec(), Object::Integer(w_px)),
                        (b"Height".to_vec(), Object::Integer(h_px)),
                        (b"ColorSpace".to_vec(), Object::Name(colorspace)),
                        (b"BitsPerComponent".to_vec(), Object::Integer(8)),
                        (b"Filter".to_vec(), Object::Name(b"DCTDecode".to_vec())),
                    ]),
                    jpeg,
                )),
            );
            let content = format!("q {w_pt} 0 0 {h_pt} 0 0 cm /Im0 Do Q\n").into_bytes();
            let content_id = doc.new_object_id();
            doc.objects.insert(
                content_id,
                Object::Stream(lopdf::Stream::new(
                    Dictionary::from_iter(vec![(
                        b"Length".to_vec(),
                        Object::Integer(content.len() as i64),
                    )]),
                    content,
                )),
            );
            // Replace only Contents and Resources on the existing page dict:
            // MediaBox, Rotate and outline destinations survive untouched. Old
            // content streams become unreferenced and are dropped on save.
            if let Ok(mut dict) = doc.get_dictionary(*page_id).cloned() {
                dict.set(b"Resources", {
                    Dictionary::from_iter(vec![(
                        b"XObject".to_vec(),
                        Object::Dictionary(Dictionary::from_iter(vec![(
                            b"Im0".to_vec(),
                            Object::Reference(image_id),
                        )])),
                    )])
                });
                dict.set(b"Contents", Object::Reference(content_id));
                doc.objects.insert(*page_id, Object::Dictionary(dict));
            }
            for item in old_refs {
                if let Object::Reference(id) = item {
                    // A stream a skipped page also paints must stay.
                    if !kept_refs.contains(id) {
                        doc.objects.remove(id);
                    }
                }
            }
            rasterized_pages.push(page_id.0);
        }
        let mut file = std::fs::File::create(output).map_err(|_| Error("INTERNAL_ERROR", None))?;
        doc.save_to(&mut file)
            .map_err(|_| Error("INTERNAL_ERROR", None))?;
        file.flush().ok();
        let file_bytes = std::fs::metadata(output).map(|m| m.len()).unwrap_or(bytes);
        if file_bytes <= target {
            return Ok(json!({
                "rasterizedPages": rasterized_pages,
                "skippedPages": skipped,
                "bytes": file_bytes,
                "rasterizedImageBytes": bytes,
                "chosenRung": chosen,
                "rungBytes": rung_bytes,
                "usableRungs": usable_rungs,
            }));
        }
        // Over target: step to the next usable harder rung. Each retry
        // reloads the document because the assemble pass mutates it.
        let next =
            (chosen + 1..ladder.len()).find(|&r| usable_rungs[r] && predicted[r] < last_bytes);
        match next {
            Some(r) if !spent(Instant::now()) => {
                chosen = r;
                last_bytes = file_bytes;
                doc = Document::load(input).map_err(|_| Error("INVALID_PDF", None))?;
            }
            _ => {
                return Ok(json!({
                    "rasterizedPages": rasterized_pages,
                    "skippedPages": skipped,
                    "bytes": file_bytes,
                    "rasterizedImageBytes": bytes,
                    "chosenRung": chosen,
                    "rungBytes": rung_bytes,
                    "usableRungs": usable_rungs,
                }));
            }
        }
    }
}

fn dimensions(width: f32, height: f32, dpi: u32) -> Result<(u32, u32)> {
    let scale = |points: f32| -> Result<u32> {
        let pixels = (f64::from(points) * f64::from(dpi) / 72.0).ceil();
        if !pixels.is_finite() || pixels <= 0.0 || pixels > f64::from(u32::MAX) {
            return Err(Error("LIMIT_EXCEEDED", None));
        }
        Ok(pixels as u32)
    };
    let (width, height) = (scale(width)?, scale(height)?);
    validate_render_dimensions(width, height)?;
    Ok((width, height))
}

fn span(text: String, bounds: PdfRect) -> Result<Option<Value>> {
    if text.is_empty() {
        return Ok(None);
    }
    let [left, bottom, right, top] = [
        bounds.left().value,
        bounds.bottom().value,
        bounds.right().value,
        bounds.top().value,
    ];
    if ![left, bottom, right, top].iter().all(|n| n.is_finite()) || left > right || bottom > top {
        return Err(Error("INVALID_PDF", None));
    }
    Ok(Some(
        json!({"text":text,"bounds":{"left":left,"bottom":bottom,"right":right,"top":top}}),
    ))
}

fn decode_text(values: impl IntoIterator<Item = u32>) -> String {
    char::decode_utf16(
        values
            .into_iter()
            .map(|value| u16::try_from(value).unwrap_or(0xfffd)),
    )
    .map(|value| value.unwrap_or(char::REPLACEMENT_CHARACTER))
    .collect()
}

fn process(library: &Path, request: &Value) -> Result<Value> {
    if cfg!(feature = "lossless-only")
        && (request["layered"] == true || request["rasterize"] == true)
    {
        return Err(Error("INVALID_REQUEST", None));
    }
    if !library.is_absolute() {
        return Err(Error("BACKEND_UNAVAILABLE", None));
    }
    let bindings =
        Pdfium::bind_to_library(library).map_err(|_| Error("BACKEND_UNAVAILABLE", None))?;
    let pdfium = Pdfium::new(bindings);
    process_with_pdfium(&pdfium, request)
}

fn process_with_pdfium(pdfium: &Pdfium, request: &Value) -> Result<Value> {
    let input_path = request["input"]
        .as_str()
        .ok_or(Error("INVALID_REQUEST", None))?;
    let mut document = pdfium
        .load_pdf_from_file(input_path, None)
        .map_err(|_| Error("INVALID_PDF", None))?;
    if request["layered"] == true {
        return layered::rebuild(&document, request);
    }
    if request.get("rasterize").and_then(Value::as_bool) == Some(true) {
        return rasterize(&document, request);
    }
    let page_index = |number: u64| {
        number
            .checked_sub(1)
            .and_then(|n| i32::try_from(n).ok())
            .ok_or(Error("INVALID_REQUEST", None))
    };
    if let Some(pages) = request["pages"].as_array() {
        let mut result = Vec::new();
        let mut budget = 0;
        for number in pages {
            let idx = page_index(number.as_u64().ok_or(Error("INVALID_REQUEST", None))?)?;
            let page = document
                .pages()
                .get(idx)
                .map_err(|_| Error("INVALID_REQUEST", None))?;
            let text = page.text().map_err(|_| Error("INVALID_PDF", None))?;
            let mut spans = Vec::new();
            for segment in text.segments().iter() {
                if let Some(span) = span(segment.text(), segment.bounds())? {
                    budget += span.to_string().len();
                    if budget > MAX_TEXT_RESPONSE_BYTES / 2 || spans.len() >= 20_000 {
                        return Err(Error("LIMIT_EXCEEDED", None));
                    }
                    spans.push(span);
                }
            }
            let text = decode_text(text.chars().iter().map(|c| c.unicode_value()));
            budget += text.len();
            if budget > MAX_TEXT_RESPONSE_BYTES / 2 {
                return Err(Error("LIMIT_EXCEEDED", None));
            }
            result.push(json!({"page":number,"text":text,"spans":spans}));
        }
        Ok(json!(result))
    } else {
        let page_num = request["page"]
            .as_u64()
            .ok_or(Error("INVALID_REQUEST", None))?;
        let idx = page_index(page_num)?;
        let dpi = request["dpi"]
            .as_u64()
            .filter(|n| (36..=300).contains(n))
            .ok_or(Error("INVALID_REQUEST", None))? as u32;
        let include_annotations = request["includeAnnotations"].as_bool().unwrap_or(false);
        let include_forms = request["includeForms"].as_bool().unwrap_or(false);
        let mut applied_crop: Option<(f32, f32)> = None;
        if let Some(crop_req) = request.get("crop") {
            let req_left = crop_req["left"]
                .as_f64()
                .ok_or(Error("INVALID_REQUEST", None))?;
            let req_bottom = crop_req["bottom"]
                .as_f64()
                .ok_or(Error("INVALID_REQUEST", None))?;
            let req_right = crop_req["right"]
                .as_f64()
                .ok_or(Error("INVALID_REQUEST", None))?;
            let req_top = crop_req["top"]
                .as_f64()
                .ok_or(Error("INVALID_REQUEST", None))?;
            if ![req_left, req_bottom, req_right, req_top]
                .iter()
                .all(|n| n.is_finite())
                || req_left >= req_right
                || req_bottom >= req_top
            {
                return Err(Error(
                    "INVALID_REQUEST",
                    Some(
                        "/crop: left must be less than right and bottom must be less than top"
                            .into(),
                    ),
                ));
            }
            let (media, visible) = {
                if let Some(pb) = request.get("pageBoxes") {
                    let (pw, ph) = {
                        let page = document
                            .pages()
                            .get(idx)
                            .map_err(|_| Error("INVALID_REQUEST", None))?;
                        (page.width().value, page.height().value)
                    };
                    if !pw.is_finite() || !ph.is_finite() || pw <= 0.0 || ph <= 0.0 {
                        return Err(Error("INVALID_PDF", None));
                    }
                    let parse_json_box = |arr: &Value| -> Result<BoxRect> {
                        let [a, b, c, d] =
                            arr.as_array().ok_or(Error("INVALID_PDF", None))?.as_slice()
                        else {
                            return Err(Error("INVALID_PDF", None));
                        };
                        normalize_rect([
                            a.as_f64().ok_or(Error("INVALID_PDF", None))?,
                            b.as_f64().ok_or(Error("INVALID_PDF", None))?,
                            c.as_f64().ok_or(Error("INVALID_PDF", None))?,
                            d.as_f64().ok_or(Error("INVALID_PDF", None))?,
                        ])
                        .ok_or(Error("INVALID_PDF", None))
                    };
                    let m = parse_json_box(&pb["media"])?;
                    let v = parse_json_box(&pb["visible"])?;
                    if v.0 < m.0 || v.1 < m.1 || v.2 > m.2 || v.3 > m.3 {
                        return Err(Error("INVALID_PDF", None));
                    }
                    (m, v)
                } else {
                    let _ = document
                        .pages()
                        .get(idx)
                        .map_err(|_| Error("INVALID_REQUEST", None))?;
                    match lopdf_page_boxes(input_path, page_num) {
                        LopdfPageBoxes::Resolved(m, v) => (m, v),
                        LopdfPageBoxes::Invalid | LopdfPageBoxes::Unavailable => {
                            return Err(Error("INVALID_PDF", None));
                        }
                    }
                }
            };
            let left = visible.0.max(req_left);
            let bottom = visible.1.max(req_bottom);
            let right = visible.2.min(req_right);
            let top = visible.3.min(req_top);
            if left >= right || bottom >= top {
                return Err(Error(
                    "INVALID_REQUEST",
                    Some("crop rectangle lies outside the visible page bounds".into()),
                ));
            }
            fn f32_round_up(x: f64) -> Option<f32> {
                if !x.is_finite() {
                    return None;
                }
                let mut f = x as f32;
                if !f.is_finite() {
                    return None;
                }
                if f64::from(f) < x {
                    f = f.next_up();
                }
                (f.is_finite() && f64::from(f) >= x).then_some(f)
            }
            fn f32_round_down(x: f64) -> Option<f32> {
                if !x.is_finite() {
                    return None;
                }
                let mut f = x as f32;
                if !f.is_finite() {
                    return None;
                }
                if f64::from(f) > x {
                    f = f.next_down();
                }
                (f.is_finite() && f64::from(f) <= x).then_some(f)
            }
            let (Some(ml), Some(mb), Some(mr), Some(mt)) = (
                f32_round_down(media.0),
                f32_round_down(media.1),
                f32_round_up(media.2),
                f32_round_up(media.3),
            ) else {
                return Err(Error("INVALID_PDF", None));
            };
            if ml >= mr || mb >= mt {
                return Err(Error("INVALID_PDF", None));
            }
            let (Some(cl), Some(cb), Some(cr), Some(ct)) = (
                f32_round_up(left),
                f32_round_up(bottom),
                f32_round_down(right),
                f32_round_down(top),
            ) else {
                return Err(Error(
                    "INVALID_REQUEST",
                    Some(
                        "crop rectangle is too small or out of single-precision PDF coordinate range"
                            .into(),
                    ),
                ));
            };
            if cl >= cr
                || cb >= ct
                || f64::from(cl) < left
                || f64::from(cb) < bottom
                || f64::from(cr) > right
                || f64::from(ct) > top
                || cl < ml
                || cr > mr
                || cb < mb
                || ct > mt
            {
                return Err(Error(
                    "INVALID_REQUEST",
                    Some(
                        "crop rectangle is too small or out of single-precision PDF coordinate range"
                            .into(),
                    ),
                ));
            }
            {
                let mut page = document
                    .pages_mut()
                    .get(idx)
                    .map_err(|_| Error("INVALID_REQUEST", None))?;
                page.set_content_regeneration_strategy(PdfPageContentRegenerationStrategy::Manual);
                let media_rect = PdfRect::new_from_values(mb, ml, mt, mr);
                let crop_rect = PdfRect::new_from_values(cb, cl, ct, cr);
                page.boundaries_mut()
                    .set_media(media_rect)
                    .and_then(|()| page.boundaries_mut().set_crop(crop_rect))
                    .map_err(|_| Error("INVALID_PDF", None))?;
            }
            applied_crop = Some((cr - cl, ct - cb));
        }
        let mut page = document
            .pages_mut()
            .get(idx)
            .map_err(|_| Error("INVALID_REQUEST", None))?;
        if let Some((cw, ch)) = applied_crop {
            let (exp_w, exp_h) = match page.rotation().ok() {
                Some(PdfPageRenderRotation::Degrees90 | PdfPageRenderRotation::Degrees270) => {
                    (ch, cw)
                }
                _ => (cw, ch),
            };
            let actual_w = page.width().value;
            let actual_h = page.height().value;
            let tol_w = (exp_w * 1e-3).max(0.5);
            let tol_h = (exp_h * 1e-3).max(0.5);
            if !actual_w.is_finite()
                || !actual_h.is_finite()
                || !cw.is_finite()
                || !ch.is_finite()
                || cw <= 0.0
                || ch <= 0.0
                || (actual_w - exp_w).abs() > tol_w
                || (actual_h - exp_h).abs() > tol_h
            {
                return Err(Error(
                    "INVALID_REQUEST",
                    Some("crop rectangle could not be applied to page bounds".into()),
                ));
            }
        }
        if include_annotations != include_forms {
            page.set_content_regeneration_strategy(PdfPageContentRegenerationStrategy::Manual);
            let count = page.annotations().len();
            for annot_idx in 0..count {
                if let Ok(mut annot) = page.annotations_mut().get(annot_idx) {
                    let is_widget = matches!(
                        annot.annotation_type(),
                        PdfPageAnnotationType::Widget | PdfPageAnnotationType::XfaWidget
                    );
                    if (is_widget && !include_forms) || (!is_widget && !include_annotations) {
                        let _ = annot.set_is_hidden(true);
                    }
                }
            }
        }
        let pixels = dimensions(page.width().value, page.height().value, dpi)?;
        page.render_with_config(&page_render_config_with(
            pixels,
            include_annotations,
            include_forms,
        ))
        .map_err(|_| Error("INVALID_PDF", None))?
        .as_image()
        .map_err(|_| Error("INTERNAL", None))?
        .save_with_format(
            request["output"]
                .as_str()
                .ok_or(Error("INVALID_REQUEST", None))?,
            image::ImageFormat::Png,
        )
        .map_err(|_| Error("INTERNAL", None))?;
        Ok(Value::Null)
    }
}

/// Internal subprocess protocol; never emits native library diagnostics.
pub fn worker() -> i32 {
    let result = (|| {
        let mut args = std::env::args().skip(2);
        let library = args.next().ok_or(Error("INVALID_REQUEST", None))?;
        let request = args
            .next()
            .filter(|s| s.len() <= 65536)
            .ok_or(Error("INVALID_REQUEST", None))?;
        let request = serde_json::from_str(&request).map_err(|_| Error("INVALID_REQUEST", None))?;
        process(Path::new(&library), &request)
    })();
    let (value, code) = match result {
        Ok(value) => (value, 0),
        Err(error) => (json!({"error": error.0, "detail": error.1}), 1),
    };
    if serde_json::to_writer(std::io::stdout().lock(), &value).is_err() {
        return 1;
    }
    let _ = std::io::stdout().flush();
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_text_decodes_utf16_and_replaces_invalid_units() {
        assert_eq!(
            decode_text([0x41, 0x4e2d, 0xd83d, 0xde00, 0xd840, 0xdc00]),
            "A中\u{1f600}\u{20000}"
        );
        assert_eq!(decode_text([]), "");
        assert_eq!(
            decode_text([0xd83d, 0x41, 0xdc00, 0xd840]),
            "\u{fffd}A\u{fffd}\u{fffd}"
        );
        assert_eq!(decode_text([0x110000]), "\u{fffd}");
    }
    #[test]
    fn unavailable_library_is_canonical_and_cancellation_prevents_spawn() {
        assert_eq!(
            process(Path::new("/nonexistent/libpdfium.so"), &json!({}))
                .unwrap_err()
                .0,
            "BACKEND_UNAVAILABLE"
        );
        let provider = PdfiumProvider {
            library: "/nonexistent/libpdfium.so".into(),
            worker_executable: "/nonexistent/anpdf".into(),
        };
        let control = Control::default();
        control
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            provider
                .extract_text(Path::new("input.pdf"), &[1], &control)
                .unwrap_err()
                .0,
            "TIMEOUT"
        );
    }
    #[test]
    fn explicit_worker_path_is_used_by_library_callers() {
        let provider = PdfiumProvider {
            library: "/nonexistent/libpdfium.so".into(),
            worker_executable: "/nonexistent/anpdf-worker".into(),
        };
        assert_eq!(
            provider
                .extract_text(Path::new("input.pdf"), &[1], &Control::default())
                .unwrap_err()
                .0,
            "BACKEND_UNAVAILABLE"
        );
    }
    #[test]
    fn pixel_dimensions_are_bounded_before_allocation() {
        assert_eq!(dimensions(300.0, 200.0, 144).unwrap(), (600, 400));
        assert_eq!(dimensions(1.1, 2.1, 72).unwrap(), (2, 3));
        for (w, h) in [(0.0, 1.0), (f32::NAN, 1.0), (9000.0, 1.0), (5000.0, 5000.0)] {
            assert_eq!(dimensions(w, h, 72).unwrap_err().0, "LIMIT_EXCEEDED");
        }
    }
    #[test]
    fn spans_preserve_unicode_and_pdf_coordinates() {
        let bounds = PdfRect::new_from_values(-2.0, -1.0, 9.0, 8.0);
        let value = span("中文".into(), bounds).unwrap().unwrap();
        assert_eq!(
            value,
            json!({"text":"中文","bounds":{"left":-1.0,"bottom":-2.0,"right":8.0,"top":9.0}})
        );
        assert!(span(String::new(), bounds).unwrap().is_none());
        assert!(
            span(
                "x".into(),
                PdfRect::new_from_values(f32::NAN, 0.0, 1.0, 1.0)
            )
            .is_err()
        );
    }

    #[test]
    fn inherited_page_boxes_and_render_controls_work() {
        use lopdf::{Dictionary, Document, Object, Stream};

        let tmp = tempfile::tempdir().unwrap();
        let pdf_path = tmp.path().join("annot-widget.pdf");

        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();

        let red_ap_id = doc.add_object(Stream::new(
            Dictionary::from_iter(vec![
                (b"Type".to_vec(), Object::Name(b"XObject".to_vec())),
                (b"Subtype".to_vec(), Object::Name(b"Form".to_vec())),
                (
                    b"BBox".to_vec(),
                    Object::Array(vec![0.into(), 0.into(), 80.into(), 80.into()]),
                ),
            ]),
            b"1 0 0 rg 0 0 80 80 re f\n".to_vec(),
        ));
        let blue_ap_id = doc.add_object(Stream::new(
            Dictionary::from_iter(vec![
                (b"Type".to_vec(), Object::Name(b"XObject".to_vec())),
                (b"Subtype".to_vec(), Object::Name(b"Form".to_vec())),
                (
                    b"BBox".to_vec(),
                    Object::Array(vec![0.into(), 0.into(), 80.into(), 80.into()]),
                ),
            ]),
            b"0 0 1 rg 0 0 80 80 re f\n".to_vec(),
        ));
        let square_annot_id = doc.add_object(Dictionary::from_iter(vec![
            (b"Type".to_vec(), Object::Name(b"Annot".to_vec())),
            (b"Subtype".to_vec(), Object::Name(b"Square".to_vec())),
            (
                b"Rect".to_vec(),
                Object::Array(vec![10.into(), 10.into(), 90.into(), 90.into()]),
            ),
            (b"F".to_vec(), Object::Integer(4)),
            (
                b"AP".to_vec(),
                Object::Dictionary(Dictionary::from_iter(vec![(
                    b"N".to_vec(),
                    Object::Reference(red_ap_id),
                )])),
            ),
        ]));
        let widget_annot_id = doc.add_object(Dictionary::from_iter(vec![
            (b"Type".to_vec(), Object::Name(b"Annot".to_vec())),
            (b"Subtype".to_vec(), Object::Name(b"Widget".to_vec())),
            (b"FT".to_vec(), Object::Name(b"Tx".to_vec())),
            (
                b"T".to_vec(),
                Object::String(b"field1".to_vec(), lopdf::StringFormat::Literal),
            ),
            (
                b"Rect".to_vec(),
                Object::Array(vec![110.into(), 110.into(), 190.into(), 190.into()]),
            ),
            (b"F".to_vec(), Object::Integer(4)),
            (
                b"AP".to_vec(),
                Object::Dictionary(Dictionary::from_iter(vec![(
                    b"N".to_vec(),
                    Object::Reference(blue_ap_id),
                )])),
            ),
        ]));
        let content_id = doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
        let page1_id = doc.add_object(Dictionary::from_iter(vec![
            (b"Type".to_vec(), Object::Name(b"Page".to_vec())),
            (b"Parent".to_vec(), Object::Reference(pages_id)),
            (
                b"CropBox".to_vec(),
                Object::Array(vec![0.into(), 0.into(), 200.into(), 200.into()]),
            ),
            (b"Contents".to_vec(), Object::Reference(content_id)),
            (
                b"Annots".to_vec(),
                Object::Array(vec![
                    Object::Reference(square_annot_id),
                    Object::Reference(widget_annot_id),
                ]),
            ),
        ]));
        let page2_id = doc.add_object(Dictionary::from_iter(vec![
            (b"Type".to_vec(), Object::Name(b"Page".to_vec())),
            (b"Parent".to_vec(), Object::Reference(pages_id)),
            (
                b"MediaBox".to_vec(),
                Object::Array(vec![0.into(), 0.into(), 9000.into(), 9000.into()]),
            ),
            (b"Contents".to_vec(), Object::Reference(content_id)),
        ]));
        doc.objects.insert(
            pages_id,
            Object::Dictionary(Dictionary::from_iter(vec![
                (b"Type".to_vec(), Object::Name(b"Pages".to_vec())),
                (
                    b"MediaBox".to_vec(),
                    Object::Array(vec![(-20).into(), (-20).into(), 220.into(), 220.into()]),
                ),
                (
                    b"Kids".to_vec(),
                    Object::Array(vec![
                        Object::Reference(page1_id),
                        Object::Reference(page2_id),
                    ]),
                ),
                (b"Count".to_vec(), Object::Integer(2)),
            ])),
        );
        let catalog_id = doc.add_object(Dictionary::from_iter(vec![
            (b"Type".to_vec(), Object::Name(b"Catalog".to_vec())),
            (b"Pages".to_vec(), Object::Reference(pages_id)),
            (
                b"AcroForm".to_vec(),
                Object::Dictionary(Dictionary::from_iter(vec![(
                    b"Fields".to_vec(),
                    Object::Array(vec![Object::Reference(widget_annot_id)]),
                )])),
            ),
        ]));
        doc.trailer.set("Root", catalog_id);
        doc.save(&pdf_path).unwrap();

        // Inherited MediaBox (-20,-20,220,220) intersected with child CropBox (0,0,200,200).
        let LopdfPageBoxes::Resolved(media, visible) =
            lopdf_page_boxes(pdf_path.to_str().unwrap(), 1)
        else {
            panic!("expected resolved page boxes");
        };
        assert_eq!(media, (-20.0, -20.0, 220.0, 220.0));
        assert_eq!(visible, (0.0, 0.0, 200.0, 200.0));

        // Exercise real PDFium pixel isolation & cropping whenever pinned PDFium is present.
        let lib = std::env::var_os("ANPDF_PDFIUM_LIB")
            .map(PathBuf::from)
            .or_else(|| {
                let root = Path::new(env!("CARGO_MANIFEST_DIR"));
                let record = root.join("build/work/pdfium-path");
                std::fs::read_to_string(record).ok().map(|s| {
                    let p = Path::new(s.trim());
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        root.join(p)
                    }
                })
            })
            .and_then(|p| p.canonicalize().ok())
            .filter(|p| p.is_file());
        let Some(lib) = lib else {
            return;
        };
        let pdfium = Pdfium::new(Pdfium::bind_to_library(&lib).unwrap());

        for (inc_ann, inc_frm, expect_red, expect_blue) in [
            (false, false, false, false),
            (true, false, true, false),
            (false, true, false, true),
            (true, true, true, true),
        ] {
            let out_png = tmp.path().join(format!("r-{inc_ann}-{inc_frm}.png"));
            process_with_pdfium(
                &pdfium,
                &json!({
                    "input": pdf_path.to_str().unwrap(),
                    "page": 1,
                    "dpi": 72,
                    "includeAnnotations": inc_ann,
                    "includeForms": inc_frm,
                    "output": out_png.to_str().unwrap(),
                }),
            )
            .unwrap();
            let img = image::open(&out_png).unwrap().to_rgba8();
            assert_eq!(img.dimensions(), (200, 200));
            // PDF (50, 50) -> PNG x=50, y=200-50=150 (Square red).
            let sq = img.get_pixel(50, 150);
            // PDF (150, 150) -> PNG x=150, y=200-150=50 (Widget blue).
            let wg = img.get_pixel(150, 50);
            assert_eq!(
                sq[0] > 200 && sq[1] < 50,
                expect_red,
                "ann={inc_ann} frm={inc_frm} sq={sq:?}"
            );
            assert_eq!(
                wg[2] > 200 && wg[0] < 50,
                expect_blue,
                "ann={inc_ann} frm={inc_frm} wg={wg:?}"
            );
        }

        // Crop red Square only -> 80x80 red PNG.
        let crop_png = tmp.path().join("crop.png");
        process_with_pdfium(
            &pdfium,
            &json!({
                "input": pdf_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "includeAnnotations": true,
                "crop": {"left": 10.0, "bottom": 10.0, "right": 90.0, "top": 90.0},
                "output": crop_png.to_str().unwrap(),
            }),
        )
        .unwrap();
        let cropped = image::open(&crop_png).unwrap().to_rgba8();
        assert_eq!(cropped.dimensions(), (80, 80));
        let center = cropped.get_pixel(40, 40);
        assert!(center[0] > 200 && center[1] < 50, "{center:?}");

        // Crop a 9000x9000 oversized page to 100x100 -> succeeds without LIMIT_EXCEEDED.
        let huge_crop_png = tmp.path().join("huge-crop.png");
        process_with_pdfium(
            &pdfium,
            &json!({
                "input": pdf_path.to_str().unwrap(),
                "page": 2,
                "dpi": 72,
                "crop": {"left": 0.0, "bottom": 0.0, "right": 100.0, "top": 100.0},
                "output": huge_crop_png.to_str().unwrap(),
            }),
        )
        .unwrap();
        let huge_cropped = image::open(&huge_crop_png).unwrap();
        assert_eq!((huge_cropped.width(), huge_cropped.height()), (100, 100));

        // Out-of-bounds crop fails with INVALID_REQUEST without publishing a PNG.
        let oob_png = tmp.path().join("oob.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": pdf_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 250.0, "bottom": 250.0, "right": 300.0, "top": 300.0},
                "output": oob_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_REQUEST");
        assert!(!oob_png.exists());

        // Sub-ULP f32 collapse and f32 overflow fail closed with INVALID_REQUEST
        // instead of silently falling back to MediaBox.
        let collapsed_png = tmp.path().join("collapsed.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": pdf_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 100.0, "bottom": 100.0, "right": 100.0 + 1e-12, "top": 120.0},
                "output": collapsed_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_REQUEST");
        assert!(!collapsed_png.exists());

        let edge_collapsed_png = tmp.path().join("edge-collapsed.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": pdf_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 200.0 - 1e-12, "bottom": 0.0, "right": 250.0, "top": 100.0},
                "output": edge_collapsed_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_REQUEST");
        assert!(!edge_collapsed_png.exists());

        // Indirect numeric /CropBox coordinates are honored, so a crop inside the hidden
        // MediaBox margin fails closed instead of substituting MediaBox.
        let mut ind_doc = Document::with_version("1.5");
        let ind_pages_id = ind_doc.new_object_id();
        let ind_content_id = ind_doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
        let ind_left = ind_doc.add_object(Object::Integer(50));
        let ind_bottom = ind_doc.add_object(Object::Integer(50));
        let ind_right = ind_doc.add_object(Object::Integer(150));
        let ind_top = ind_doc.add_object(Object::Integer(150));
        let ind_crop_box = ind_doc.add_object(Object::Array(vec![
            Object::Reference(ind_left),
            Object::Reference(ind_bottom),
            Object::Reference(ind_right),
            Object::Reference(ind_top),
        ]));
        let ind_page_id = ind_doc.add_object(Dictionary::from_iter(vec![
            (b"Type".to_vec(), Object::Name(b"Page".to_vec())),
            (b"Parent".to_vec(), Object::Reference(ind_pages_id)),
            (
                b"MediaBox".to_vec(),
                Object::Array(vec![0.into(), 0.into(), 200.into(), 200.into()]),
            ),
            (b"CropBox".to_vec(), Object::Reference(ind_crop_box)),
            (b"Contents".to_vec(), Object::Reference(ind_content_id)),
        ]));
        ind_doc.objects.insert(
            ind_pages_id,
            Object::Dictionary(Dictionary::from_iter(vec![
                (b"Type".to_vec(), Object::Name(b"Pages".to_vec())),
                (
                    b"Kids".to_vec(),
                    Object::Array(vec![Object::Reference(ind_page_id)]),
                ),
                (b"Count".to_vec(), Object::Integer(1)),
            ])),
        );
        let ind_cat_id = ind_doc.add_object(Dictionary::from_iter(vec![
            (b"Type".to_vec(), Object::Name(b"Catalog".to_vec())),
            (b"Pages".to_vec(), Object::Reference(ind_pages_id)),
        ]));
        ind_doc.trailer.set("Root", ind_cat_id);
        let ind_pdf_path = tmp.path().join("indirect-cropbox.pdf");
        ind_doc.save(&ind_pdf_path).unwrap();

        assert_eq!(
            lopdf_page_boxes(ind_pdf_path.to_str().unwrap(), 1),
            LopdfPageBoxes::Resolved((0.0, 0.0, 200.0, 200.0), (50.0, 50.0, 150.0, 150.0))
        );
        let hidden_margin_png = tmp.path().join("hidden-margin.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": ind_pdf_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 0.0, "bottom": 0.0, "right": 40.0, "top": 40.0},
                "output": hidden_margin_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_REQUEST");
        assert!(!hidden_margin_png.exists());

        let visible_ind_png = tmp.path().join("visible-indirect.png");
        process_with_pdfium(
            &pdfium,
            &json!({
                "input": ind_pdf_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 60.0, "bottom": 60.0, "right": 140.0, "top": 140.0},
                "output": visible_ind_png.to_str().unwrap(),
            }),
        )
        .unwrap();
        let visible_ind_img = image::open(&visible_ind_png).unwrap();
        assert_eq!(
            (visible_ind_img.width(), visible_ind_img.height()),
            (80, 80)
        );

        // Corrupted/disjoint present /CropBox returns Invalid instead of falling back to MediaBox.
        let mut bad_crop_doc = ind_doc.clone();
        bad_crop_doc
            .get_object_mut(ind_page_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set(
                "CropBox",
                Object::Array(vec![210.into(), 210.into(), 250.into(), 250.into()]),
            );
        let bad_crop_path = tmp.path().join("disjoint-cropbox.pdf");
        bad_crop_doc.save(&bad_crop_path).unwrap();
        assert_eq!(
            lopdf_page_boxes(bad_crop_path.to_str().unwrap(), 1),
            LopdfPageBoxes::Invalid
        );
        let disjoint_png = tmp.path().join("disjoint-cropbox.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": bad_crop_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 0.0, "bottom": 0.0, "right": 40.0, "top": 40.0},
                "output": disjoint_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_PDF");
        assert!(!disjoint_png.exists());

        // Malformed /CropBox also fails closed even when MediaBox is valid and PDFium
        // FPDFPage_GetCropBox returns Err.
        for (name, bad_val) in [
            ("malformed-cropbox.pdf", Object::Name(b"Invalid".to_vec())),
            ("dangling-cropbox.pdf", Object::Reference((999, 0))),
        ] {
            let mut doc_case = ind_doc.clone();
            doc_case
                .get_object_mut(ind_page_id)
                .unwrap()
                .as_dict_mut()
                .unwrap()
                .set("CropBox", bad_val);
            let p = tmp.path().join(name);
            doc_case.save(&p).unwrap();
            assert_eq!(
                lopdf_page_boxes(p.to_str().unwrap(), 1),
                LopdfPageBoxes::Invalid
            );
            let out_png = tmp.path().join(format!("{name}.png"));
            let err = process_with_pdfium(
                &pdfium,
                &json!({
                    "input": p.to_str().unwrap(),
                    "page": 1,
                    "dpi": 72,
                    "crop": {"left": 0.0, "bottom": 0.0, "right": 40.0, "top": 40.0},
                    "output": out_png.to_str().unwrap(),
                }),
            )
            .unwrap_err();
            assert_eq!(err.0, "INVALID_PDF");
            assert!(!out_png.exists());
        }

        // Verified absent /CropBox resolves to MediaBox and crops cleanly.
        let mut absent_crop_doc = ind_doc;
        absent_crop_doc
            .get_object_mut(ind_page_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .remove(b"CropBox");
        let absent_crop_path = tmp.path().join("absent-cropbox.pdf");
        absent_crop_doc.save(&absent_crop_path).unwrap();
        assert_eq!(
            lopdf_page_boxes(absent_crop_path.to_str().unwrap(), 1),
            LopdfPageBoxes::Resolved((0.0, 0.0, 200.0, 200.0), (0.0, 0.0, 200.0, 200.0))
        );
        let absent_crop_png = tmp.path().join("absent-cropbox.png");
        process_with_pdfium(
            &pdfium,
            &json!({
                "input": absent_crop_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 0.0, "bottom": 0.0, "right": 80.0, "top": 80.0},
                "output": absent_crop_png.to_str().unwrap(),
            }),
        )
        .unwrap();
        let absent_img = image::open(&absent_crop_png).unwrap();
        assert_eq!((absent_img.width(), absent_img.height()), (80, 80));

        // Shifted-xref PDF where lopdf fails (Unavailable) and PDFium crop() errs:
        // direct calls without verified pageBoxes still fail closed, while passing
        // qpdf-resolved pageBoxes succeeds.
        let mut shifted_bytes = std::fs::read(&absent_crop_path).unwrap();
        let needle = b"200 200";
        if let Some(pos) = shifted_bytes
            .windows(needle.len())
            .position(|w| w == needle)
        {
            shifted_bytes.splice(pos..pos + needle.len(), *b"9000 9000");
        }
        let shifted_path = tmp.path().join("shifted-absent-crop.pdf");
        std::fs::write(&shifted_path, shifted_bytes).unwrap();
        assert_eq!(
            lopdf_page_boxes(shifted_path.to_str().unwrap(), 1),
            LopdfPageBoxes::Unavailable
        );
        let shifted_fail_png = tmp.path().join("shifted-fail.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": shifted_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 0.0, "bottom": 0.0, "right": 60.0, "top": 60.0},
                "output": shifted_fail_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_PDF");
        assert!(!shifted_fail_png.exists());

        let shifted_ok_png = tmp.path().join("shifted-ok.png");
        process_with_pdfium(
            &pdfium,
            &json!({
                "input": shifted_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 0.0, "bottom": 0.0, "right": 60.0, "top": 60.0},
                "pageBoxes": {"media": [0.0, 0.0, 9000.0, 9000.0], "visible": [0.0, 0.0, 9000.0, 9000.0]},
                "output": shifted_ok_png.to_str().unwrap(),
            }),
        )
        .unwrap();
        let shifted_img = image::open(&shifted_ok_png).unwrap();
        assert_eq!((shifted_img.width(), shifted_img.height()), (60, 60));

        // Page missing /Parent under a /Pages node carrying inherited /CropBox -> Invalid.
        let mut orphan_doc = absent_crop_doc.clone();
        orphan_doc
            .get_object_mut(ind_pages_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set(
                "CropBox",
                Object::Array(vec![50.into(), 50.into(), 150.into(), 150.into()]),
            );
        orphan_doc
            .get_object_mut(ind_page_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .remove(b"Parent");
        let orphan_path = tmp.path().join("orphan-leaf.pdf");
        orphan_doc.save(&orphan_path).unwrap();
        assert_eq!(
            lopdf_page_boxes(orphan_path.to_str().unwrap(), 1),
            LopdfPageBoxes::Invalid
        );
        let orphan_png = tmp.path().join("orphan-leaf.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": orphan_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 0.0, "bottom": 0.0, "right": 40.0, "top": 40.0},
                "output": orphan_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_PDF");
        assert!(!orphan_png.exists());

        // 65-level page tree fails closed in lopdf_page_boxes even when leaf defines both boxes.
        let mut deep_doc = Document::with_version("1.5");
        let deep_cat = deep_doc.new_object_id();
        let mut parent_id = None;
        let mut root_pages_id = None;
        let mut ids = Vec::new();
        for _ in 0..64 {
            ids.push(deep_doc.new_object_id());
        }
        let deep_leaf_id = deep_doc.new_object_id();
        let deep_content_id = deep_doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
        for (idx, &id) in ids.iter().enumerate() {
            let child = if idx + 1 < ids.len() {
                ids[idx + 1]
            } else {
                deep_leaf_id
            };
            let mut d = Dictionary::from_iter(vec![
                (b"Type".to_vec(), Object::Name(b"Pages".to_vec())),
                (b"Count".to_vec(), Object::Integer(1)),
                (
                    b"Kids".to_vec(),
                    Object::Array(vec![Object::Reference(child)]),
                ),
            ]);
            if let Some(pid) = parent_id {
                d.set("Parent", Object::Reference(pid));
            } else {
                root_pages_id = Some(id);
            }
            deep_doc.objects.insert(id, Object::Dictionary(d));
            parent_id = Some(id);
        }
        deep_doc.objects.insert(
            deep_leaf_id,
            Object::Dictionary(Dictionary::from_iter(vec![
                (b"Type".to_vec(), Object::Name(b"Page".to_vec())),
                (b"Parent".to_vec(), Object::Reference(*ids.last().unwrap())),
                (
                    b"MediaBox".to_vec(),
                    Object::Array(vec![0.into(), 0.into(), 100.into(), 100.into()]),
                ),
                (
                    b"CropBox".to_vec(),
                    Object::Array(vec![10.into(), 10.into(), 90.into(), 90.into()]),
                ),
                (b"Contents".to_vec(), Object::Reference(deep_content_id)),
            ])),
        );
        deep_doc.objects.insert(
            deep_cat,
            Object::Dictionary(Dictionary::from_iter(vec![
                (b"Type".to_vec(), Object::Name(b"Catalog".to_vec())),
                (b"Pages".to_vec(), Object::Reference(root_pages_id.unwrap())),
            ])),
        );
        deep_doc.trailer.set("Root", deep_cat);
        let deep_path = tmp.path().join("deep-65.pdf");
        deep_doc.save(&deep_path).unwrap();
        assert_eq!(
            lopdf_page_boxes(deep_path.to_str().unwrap(), 1),
            LopdfPageBoxes::Invalid
        );

        // High-origin crop rounds inward so f32 conversion never widens the requested box.
        let x0 = f64::from(1u32 << 25);
        let mut high_doc = Document::with_version("1.5");
        let high_pages = high_doc.new_object_id();
        let high_content = high_doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
        let high_page = high_doc.add_object(Dictionary::from_iter(vec![
            (b"Type".to_vec(), Object::Name(b"Page".to_vec())),
            (b"Parent".to_vec(), Object::Reference(high_pages)),
            (
                b"MediaBox".to_vec(),
                Object::Array(vec![
                    Object::Real(x0 as f32),
                    0.into(),
                    Object::Real((x0 + 100.0) as f32),
                    100.into(),
                ]),
            ),
            (b"Contents".to_vec(), Object::Reference(high_content)),
        ]));
        high_doc.objects.insert(
            high_pages,
            Object::Dictionary(Dictionary::from_iter(vec![
                (b"Type".to_vec(), Object::Name(b"Pages".to_vec())),
                (
                    b"Kids".to_vec(),
                    Object::Array(vec![Object::Reference(high_page)]),
                ),
                (b"Count".to_vec(), Object::Integer(1)),
            ])),
        );
        let high_cat = high_doc.add_object(Dictionary::from_iter(vec![
            (b"Type".to_vec(), Object::Name(b"Catalog".to_vec())),
            (b"Pages".to_vec(), Object::Reference(high_pages)),
        ]));
        high_doc.trailer.set("Root", high_cat);
        let high_path = tmp.path().join("high-origin.pdf");
        high_doc.save(&high_path).unwrap();

        let widen_fail_png = tmp.path().join("widen-fail.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": high_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": x0 + 1.0, "bottom": 0.0, "right": x0 + 7.0, "top": 40.0},
                "pageBoxes": {"media": [x0, 0.0, x0 + 100.0, 100.0], "visible": [x0, 0.0, x0 + 100.0, 100.0]},
                "output": widen_fail_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_REQUEST");
        assert!(!widen_fail_png.exists());

        let inward_ok_png = tmp.path().join("inward-ok.png");
        process_with_pdfium(
            &pdfium,
            &json!({
                "input": high_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": x0 + 1.0, "bottom": 0.0, "right": x0 + 9.0, "top": 40.0},
                "pageBoxes": {"media": [x0, 0.0, x0 + 100.0, 100.0], "visible": [x0, 0.0, x0 + 100.0, 100.0]},
                "output": inward_ok_png.to_str().unwrap(),
            }),
        )
        .unwrap();
        let inward_img = image::open(&inward_ok_png).unwrap();
        assert_eq!((inward_img.width(), inward_img.height()), (4, 40));

        // Direct fallback rejects root-page /Pages, unrelated child node /Type, and
        // real-valued source /CropBox (lossy f32 in lopdf); exact qpdf-style pageBoxes
        // rejects crops that cannot be represented without widening past visible bounds.
        let mut bad_type_doc = absent_crop_doc.clone();
        let bad_root_page = bad_type_doc.add_object(Dictionary::from_iter(vec![
            (b"Type".to_vec(), Object::Name(b"Page".to_vec())),
            (
                b"MediaBox".to_vec(),
                Object::Array(vec![0.into(), 0.into(), 100.into(), 100.into()]),
            ),
            (b"Contents".to_vec(), Object::Reference(ind_content_id)),
        ]));
        bad_type_doc
            .get_object_mut(ind_cat_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("Pages", Object::Reference(bad_root_page));
        let bad_root_page_path = tmp.path().join("catalog-pages-is-page.pdf");
        bad_type_doc.save(&bad_root_page_path).unwrap();
        assert_eq!(
            lopdf_page_boxes(bad_root_page_path.to_str().unwrap(), 1),
            LopdfPageBoxes::Invalid
        );
        let bad_root_png = tmp.path().join("bad-root.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": bad_root_page_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 0.0, "bottom": 0.0, "right": 40.0, "top": 40.0},
                "output": bad_root_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_PDF");
        assert!(!bad_root_png.exists());

        let mut wrong_child_doc = absent_crop_doc;
        wrong_child_doc
            .get_object_mut(ind_page_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("Type", Object::Name(b"Catalog".to_vec()));
        let wrong_child_path = tmp.path().join("wrong-child-type.pdf");
        wrong_child_doc.save(&wrong_child_path).unwrap();
        assert_eq!(
            lopdf_page_boxes(wrong_child_path.to_str().unwrap(), 1),
            LopdfPageBoxes::Invalid
        );
        let wrong_child_png = tmp.path().join("wrong-child.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": wrong_child_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": 0.0, "bottom": 0.0, "right": 40.0, "top": 40.0},
                "output": wrong_child_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert!(matches!(err.0, "INVALID_PDF" | "INVALID_REQUEST"));
        assert!(!wrong_child_png.exists());

        let x0_int = i64::from(1u32 << 25);
        let objs = [
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_string(),
            "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_string(),
            format!(
                "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [{x0_int} 0 {} 100] /CropBox [{}.0 0 {}.0 100] >>\nendobj\n",
                x0_int + 100,
                x0_int + 1,
                x0_int + 7,
            ),
        ];
        let mut raw_real_pdf = String::from("%PDF-1.5\n");
        let mut offs = vec![0usize];
        for obj in &objs {
            offs.push(raw_real_pdf.len());
            raw_real_pdf.push_str(obj);
        }
        let xref_off = raw_real_pdf.len();
        raw_real_pdf.push_str("xref\n0 4\n0000000000 65535 f \n");
        for off in &offs[1..] {
            raw_real_pdf.push_str(&format!("{off:010} 00000 n \n"));
        }
        raw_real_pdf.push_str(&format!(
            "trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
        ));
        let real_crop_path = tmp.path().join("real-cropbox.pdf");
        std::fs::write(&real_crop_path, raw_real_pdf).unwrap();
        assert_eq!(
            lopdf_page_boxes(real_crop_path.to_str().unwrap(), 1),
            LopdfPageBoxes::Invalid
        );
        let real_fail_png = tmp.path().join("real-fail.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": real_crop_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": x0, "bottom": 0.0, "right": x0 + 100.0, "top": 40.0},
                "output": real_fail_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_PDF");
        assert!(!real_fail_png.exists());

        let exact_vis_fail_png = tmp.path().join("exact-vis-fail.png");
        let err = process_with_pdfium(
            &pdfium,
            &json!({
                "input": high_path.to_str().unwrap(),
                "page": 1,
                "dpi": 72,
                "crop": {"left": x0, "bottom": 0.0, "right": x0 + 100.0, "top": 40.0},
                "pageBoxes": {"media": [x0, 0.0, x0 + 100.0, 100.0], "visible": [x0 + 1.0, 0.0, x0 + 7.0, 100.0]},
                "output": exact_vis_fail_png.to_str().unwrap(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_REQUEST");
        assert!(!exact_vis_fail_png.exists());
    }
}
