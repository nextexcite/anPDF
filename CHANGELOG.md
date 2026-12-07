# Changelog

Notable changes follow [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and Semantic Versioning. Versions below 0.5.0 are development milestones without
SemVer prerelease suffixes, not production-qualified releases.

## [Unreleased]

## [0.5.1] - 2026-12-07

### Added
- `inspectPdf` (`anpdf inspect`) now exposes top-level `tagged`, normalized `outline` entries (`title`, 1-based `level`, optional resolved 1-based `page`, capped at 1,000 entries and 32 levels with `outlineTruncated` and `OUTLINE_TRUNCATED` via a flat `qpdf` object-graph walk), extended `metadata` (`keywords`, `creationDate`, `modDate`), and deterministic per-page structural `fontCount` and `imageCount` across CLI, HTTP, and MCP (identical in `--no-default-features` builds without PDFium; bounded resource traversal omits partial counts with `RESOURCE_COUNTS_OMITTED`). `tagged` and `outline` stay optional in `InspectResult` schema (`contractVersion: "1.0.0"`); strict closed-object validators should refresh schemas from discovery.
- Read-only `password` support on `inspectPdf`, `extractText`, and `renderPage` via `--password-file` (`chmod 600`), `--prompt-password` (fail-closed echo-disabled `/dev/tty` prompt), `--request-file`, piped stdin, and HTTP/MCP request bodies, unlocking content inputs inside private staging without publishing a decrypted PDF (`MFD_CLOEXEC` preserved in the parent on Linux until the intended `qpdf` child's `pre_exec`).
- `renderPage` (`anpdf render-page`) optional `includeAnnotations` (`--include-annotations`), `includeForms` (`--include-forms`), and `crop` (`--crop left,bottom,right,top` in unrotated PDF user space matching `extractText` span bounds, with `f32` precision/reloaded bounds checks on `pdfium`, `UNSUPPORTED_OPERATION` on `pdfoxide`, and per-engine `engineCapabilities` in CLI/HTTP discovery).

### Changed
- Terminal `anpdf inspect` summaries now display `tagged`, richer metadata snippets, a scan-only page hint (`fontCount == 0` with `imageCount > 0`), and an indented outline preview; `extractText` terminal output preserves newlines/tabs while escaping other control sequences; `--help` and shell completions (`bash`, `zsh`, `fish`) include the new read-only credential and render flags.

### Fixed
- Restored `--features pdfoxide` worker resource-limit compilation (`limit_worker_as`) and `--features lossless-only` `compress --help` unit-test compatibility.

## [0.5.0] - 2026-11-25

This is the first plain 0.5.0 milestone. The historical `v0.5.0-alpha.1` tag was an earlier layered-compression prerelease; this release supersedes that prerelease lineage and the intervening 0.4.x milestones.

### Added
- `reorderPages` / `anpdf reorder` writes every input page exactly once in a caller-specified output order across CLI, HTTP, and MCP. Invalid or incomplete permutations fail without publishing; extract keeps its ascending-subset semantics.
- Deterministic qualification coverage for in-flight filesystem races, MCP cancellation and EOF cleanup, raw HTTP disconnect cancellation, malformed input cases, compression bombs, pinned-backend deterministic structural output goldens, and an official TypeScript MCP client conformance probe.

### Changed
- Top-level CLI help groups the existing flat commands by task (inspect, organize pages, reduce size, read content, protect, serve, discover) and shared options by purpose. Command syntax is unchanged; there are no nested action families. Per-command operation notes and examples now precede grouped output, operation, credential, safety/server, and shared backend/transport options, and `compress --help` shows the strict lossless size-limit recipe with `--on-target-miss error`.
- Non-identity reordering of tagged PDFs fails closed as preservation-unknown rather than risking a stale logical reading-order tree. Identity reorder remains valid.
- Full qualification now includes a bounded native Linux arm64 lane in addition to Linux amd64 and macOS arm64.

### Deferred
- Form filling, visual signing, certificate signing, OCR, existing-text replacement, and remote multi-user hosting remain outside this release.

## [0.4.4] - 2026-11-24

### Fixed
- Explicit lossless compression never enables lossy passes, even when a size target is set. Target-only requests retain their v1 behavior.

### Changed
- Clarify CLI help and shared operation discovery. In destination-restricted MCP sessions, discovery omits split and writers excluded by the session policy.
- Strict compression size misses explain the measured candidate size and whether any output was published.
- Verify password protection in the staged macOS package and restricted OCI image before publication.

### Added
- Optional `lossless-only` build and MCP session controls for one allowed output path, operation, and byte ceiling.
- anPDF agent skill and repeatable, opt-in compression evaluation runner.

## [0.4.3] - 2026-11-23

### Fixed
- Layered compression no longer falls through to image downsampling on a size
  target miss. The warning explains that layered mode stays at 400 DPI.

### Changed
- `anpdf compress --help` explains the compression modes, defaults, target
  units, and option combinations, with runnable examples.

## [0.4.2] - 2026-11-23

### Added
- Brings opt-in `compress --mode layered` to the 0.4.x line, including the
  regular Homebrew formula. Eligible traced pages use separate bilevel,
  grayscale, and color layers at 400 DPI; rebuilt pages lose vector detail.
  If the layered pass times out, best-effort compression keeps the lossless
  candidate. Cancellation and strict size targets still apply.

## [0.5.0-alpha.1] - 2026-11-23

### Added
- Opt-in `compress --mode layered` (CLI, HTTP, and MCP). With PDFium, eligible
  traced pages are rebuilt at 400 DPI with separate bilevel, grayscale, and
  color layers. The layered output is used only when smaller than the lossless
  pass; ineligible pages are not rasterized. Rebuilt pages lose vector detail.
- Layered compression retains the lossless candidate on a processing deadline
  while still honoring cancellation and strict size targets.

## [0.4.1] - 2026-11-23

### Fixed
- PDFium scales page content to the DPI-derived bitmap size.
  This fixes shrunken or clipped content in `compress` page rasterization
  and `render-page`.
- Compression keeps traced pages in vector form when their effective page
  geometry, including inherited rotation or crop, makes raster placement unsafe.

### Changed
- A `--max-bytes` miss now reports what page rasterization actually did:
  `IMAGE_RESAMPLE_LIMITED` states whether the pass ran, was skipped because
  no PDFium renderer is available (e.g. a package that omits the shared
  library), exceeded the deadline, found no eligible traced-graphics pages,
  or was skipped because the document carries attachments. Raster-pass
  worker errors degrade to best-effort output plus a named reason instead
  of aborting the compression.
- Terminal progress during `compress` reports measured work, not
  predictions: lossless-pass bytes vs the target, each applied rung's
  finished bytes, rasterize eligibility and rebuilt-byte totals, and the
  verified final size.

## [0.4.0] - 2026-11-23

### Added
- Password protection: `encryptPdf` and `decryptPdf` operations (CLI
  `anpdf encrypt` / `anpdf decrypt`, HTTP `/v1/encrypt` / `/v1/decrypt`,
  MCP tools) apply and remove standard AES-256 encryption (PDF revision 6)
  via the qualified qpdf backend. Encrypt accepts an optional empty
  user (open) password — warned as `EMPTY_OPEN_PASSWORD`, owner-only
  permissions, no confidentiality — and an optional `ownerPassword`;
  when omitted, a random unguessable owner password is generated. Decrypt
  requires a valid user or owner password; a wrong password fails as
  `INVALID_PASSWORD`, decrypting an unencrypted input fails as
  `INVALID_REQUEST`, and any other operation on an encrypted input still
  fails as `ENCRYPTED_UNSUPPORTED`.
- Automatic page rasterization on a `compress --max-bytes` descent miss:
  when the size-targeted descent misses the target, `pageRasterization`
  renders eligible traced-graphics pages via the PDFium renderer (evidence
  gated — no annotation/text/tagged-structure pages, no attachments) and
  rebuilds the document around them (PR #27).
- Secrets never enter command arguments, environment, logs or errors. On a
  terminal, `anpdf encrypt`/`decrypt` prompt interactively with echo
  disabled (a blank owner answer generates one); scripts use
  `--password-file <f>` / `--owner-password-file <f>` (must be `chmod 600`),
  `--request-file` or piped stdin carrying the JSON `password` /
  `ownerPassword` fields. `--request-json` refuses literal password fields
  — argv is machine-readable. HTTP and MCP requests carry the fields in
  the body only; no filesystem path fields for secrets exist. The backend
  hands secrets to qpdf through an inherited anonymous descriptor (memfd)
  or a private staging file, never argv.
- Positional shorthand for both operations: `anpdf encrypt <doc.pdf>
  [<out.pdf>]` (default `<name>-encrypted.pdf`) and `anpdf decrypt
  <doc.pdf> [<out.pdf>]` (default `<name>-decrypted.pdf`).
- Inspect reports `encrypted: true` on protected inputs; encrypted outputs
  are re-inspected with the new password so the returned page count, forms
  and signatures status are verified after the rewrite, and
  `preservationEvidence` hashing works through encryption.
- New canonical error `INVALID_PASSWORD` (exit 3, HTTP 403).

## [0.3.4] - 2026-11-21

### Changed
- OCI image: advanced the pinned Debian snapshot to pick up glibc
  deb13u5.

## [0.3.3] - 2026-11-20

### Added
- Terminal progress reporting and human-readable byte sizes in CLI output;
  the argument parser is rebuilt on clap.
- Size-targeted compression improvements: the resample worker decodes each
  image once, measures every ladder rung and applies the gentlest rung
  that fits (~10% of target); worker memory is bounded by a per-worker
  /proc VmRSS poll under its own AS limit; deadlines scale with input
  size and the best-so-far candidate is published on exhaustion.
- `inspectPdf` parses the object graph shallowly by default; `deepCheck:
  true` opts into complete qpdf stream validation. PDF-writing operations
  keep the deep check on their inputs.

## [0.3.2] - 2026-11-20

### Added
- Positional CLI shorthand for every PDF operation: `anpdf inspect <doc.pdf>`,
  `anpdf merge <a.pdf> <b.pdf> [...] <out.pdf>`, `anpdf extract <doc.pdf> <pages>
  [-o <out.pdf>]`, `anpdf split <doc.pdf> <out=pages>...`, `anpdf remove-pages
  <doc.pdf> <pages>`, `anpdf compress <doc.pdf> [<out.pdf>]` (output defaults to
  `<name>-compressed.pdf`), `anpdf extract-text <doc.pdf> <pages>` and
  `anpdf render-page <doc.pdf> <page> [-o <image>]`. Shorthand flags cover
  `--output`/`-o`, `--replace`, `--preserve`, `--mode`, `--jpeg-quality`,
  `--level`, `--max-bytes`, `--on-target-miss`, `--allow-larger`, `--engine` and
  `--dpi`; `--` terminates flag parsing for dash-leading filenames. Shorthand
  produces the same contract request and identical result envelopes as
  `--request-json`/`--request-file`.
- `<pages>` shorthand accepts comma lists and ranges (`1,3`, `2-5`), and is
  also available as the `--pages <spec>` flag for extract, remove-pages and
  extract-text.
- Shorthand paths may be absolute or start with `~` (expanded via `$HOME`):
  the invocation's workspace root adapts to the files' common canonical
  directory, so `cd /tmp && anpdf compress ~/Downloads/x.pdf` works. An
  explicit `--root` pins the sandbox and refuses absolute inputs outside it;
  JSON requests, HTTP and MCP keep workspace-relative paths unchanged.
- Error envelopes carry a detail suffix naming the failing field, flag or
  file — e.g. `/input/path: 1 is not of type "string"`, `--level expects
  1, 2 or 3`, `input 'missing.pdf'`. The error schema and exit codes are
  unchanged, and envelopes stay identical across CLI, HTTP and MCP.

### Changed
- A bare `anpdf` or `anpdf <operation>` on a terminal prints command usage and
  exits instead of blocking on stdin; piped stdin still supplies the JSON
  request.
- On a terminal, successful results print a short plain-language summary
  (output path, sizes and saving, warnings in words) and errors lead with
  the specific reason (`anpdf <command>: <reason>`); `--json` prints the
  envelope on a terminal, and piped stdout/stderr keep the canonical
  envelopes byte-identical.
- Parse-stage `INVALID_REQUEST`/`UNSUPPORTED_OPERATION` print usage on a
  terminal; non-terminal stderr keeps the canonical JSON error envelope
  byte-identical.
- Non-UTF-8 arguments fail with `INVALID_REQUEST` instead of panicking.
- `anpdf serve` now fails fast with `INVALID_REQUEST` when `--token-file` is
  missing, at parse time.
- `--help`/`-h` works in any position for known commands (e.g.
  `anpdf compress doc.pdf --help`).
- Shell completions (bash/zsh/fish) cover the new shorthand flags and complete
  filenames for positional arguments.

## [0.3.1] - 2026-11-20

### Added
- Size-targeted compression: `maxOutputBytes` descends a DPI/JPEG-quality
  ladder through a sandboxed Rust resample worker (image XObjects decoded via
  lopdf, resampled with Lanczos3, re-encoded as JPEG) until the target is met
  or the ladder is exhausted. `compressionLevel` 1–3 presets the descent floor
  (1 = lossless only, 2 ≈ 200dpi at high quality, 3 ≈ 120dpi); `onTargetMiss`
  chooses best-effort publication with a `SIZE_TARGET_UNMET` warning or a 422
  failure. Results report `techniques`, `targetBytes` and `targetMet`.
- New synthetic fixtures (`oversampled.pdf`, `bitonal.pdf`) and benchmark
  corpus cases (oversampled color scan, bitonal scan, un-subsetted CJK,
  letterhead) covering the resample paths.

## [0.3.0] - 2026-11-20

### Added
- Capability registry and transport-neutral planning for structural, text and
  rendering backends; consistent engine discovery and canonical errors (PR #1).
- Subprocess-isolated PDFium embedded-text extraction with PDF-space spans and
  PNG rendering across CLI, HTTP and MCP. Pinned binary acquisition and notices
  cover Linux x64/arm64 and macOS arm64 (PR #5).
- Synthetic PDF corpus and external-provider comparison harness, including CJK,
  preservation and malformed-input scoring (PR #2).
- Per-output qpdf preservation reporting for metadata, bookmarks, annotations and
  attachments, optional required aspects, and inspection annotation counts (PR #3).

### Changed
- PDFium is the default text/render engine in standard native, Homebrew and OCI
  release recipes. Bundled-library discovery supports flat tarballs and Cellar
  layouts; `--no-default-features` retains structural-only builds (PR #8).
- qpdf 12.x >=12.4.2 is accepted; only 12.4.2 is qualified, other versions warn,
  and exact-version mode is required in CI/OCI (PR #3).
- Compression reports the bytes actually published and keeps validated original
  bytes when compression would not reduce size unless explicitly overridden (PR #3).

### Fixed
- Full-page PDFium text extraction on offset/rotated pages and UTF-16 decoding of
  supplementary characters; rendering excludes annotations and form widgets (PR #5).
- Privacy checks bind historical notice sanctions to each reaching ref's manifest
  and narrowly reviewed historical/web-merge identity exceptions (PRs #6 and #7).

### Known limitations
- PDFOxide is distributed only as a separate preview tag, not in standard releases.
- No OCR, form filling, signing, existing-text replacement or page-reordering API.
  Transforms reject encrypted, signed, form/XFA-bearing and preservation-unknown
  documents; secondary merge bookmarks/attachments are not merged.
- Text extraction is not OCR; structural success and benchmark scores do not
  certify visual correctness, signature trust, PDF/A, malware safety or production readiness.
- HTTP remains authenticated and loopback-only. Native macOS and linux/arm64 release
  artifacts require tag-time platform and vulnerability/license qualification.
- The Homebrew SHA-256 remains a deliberate placeholder until the v0.3.0 tarball
  is published and independently verified in a follow-up commit.

## [0.2.0] - 2026-11-20

### Added
- Bash, Zsh and Fish completions; macOS arm64 release tarball and Homebrew formula.
- Native multi-architecture linux/amd64 and linux/arm64 OCI release workflow with
  restricted smoke tests, auditable binaries, SBOMs and vulnerability/license audits.

### Changed
- Development milestone versioning without prerelease suffixes below 0.5.0.

[0.5.1]: https://github.com/nextexcite/anPDF/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/nextexcite/anPDF/compare/v0.4.4...v0.5.0
[0.4.3]: https://github.com/nextexcite/anPDF/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/nextexcite/anPDF/compare/v0.4.1...v0.4.2
[0.5.0-alpha.1]: https://github.com/nextexcite/anPDF/compare/v0.4.1...v0.5.0-alpha.1
[0.4.1]: https://github.com/nextexcite/anPDF/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/nextexcite/anPDF/compare/v0.3.4...v0.4.0
[0.3.0]: https://github.com/nextexcite/anPDF/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/nextexcite/anPDF/releases/tag/v0.2.0
