# anPDF roadmap

## Current release

[v0.5.1](https://github.com/nextexcite/anPDF/releases/tag/v0.5.1) shipped on 2026-12-07 as a development milestone. Tag `v0.5.1` points at commit `6cd45a7ff5c36fa0659e62d3c92fc43fcc6e807f`; release workflow run [47745696291](https://github.com/nextexcite/anPDF/actions/runs/47745696291) passed all 13 jobs (exact-tree qualification across native/PDFium/OCI/Forge/privacy, publication, published-digest smoke tests, and asset upload), and Homebrew tap dispatch run [47748203237](https://github.com/nextexcite/homebrew-anpdf/actions/runs/47748203237) updated the formula (`8dfeb005a`). The release is still a prerelease/development milestone, not production qualification.

- **0.5.1 feature scope:** `inspectPdf` (`anpdf inspect`) exposes top-level `tagged`, bounded `outline` entries, extended metadata (`keywords`, `creationDate`, `modDate`), and deterministic per-page structural `fontCount` and `imageCount` (identical in `--no-default-features` builds, with scan-only page hints and outline preview in terminal summaries). Read-only operations (`inspectPdf`, `extractText`, `renderPage`) accept encrypted PDF passwords via protected channels (`--password-file`, fail-closed `/dev/tty` `--prompt-password`, `--request-file`, stdin, HTTP/MCP bodies) inside private staging without publishing a decrypted PDF. `renderPage` adds optional `includeAnnotations`, `includeForms`, and unrotated PDF-space `crop` (`--crop left,bottom,right,top`) with per-engine `engineCapabilities` in discovery.
- **0.5.1 completed qualification scope:** builds on the 0.5.0 qualification baseline with hosted `native`, `pdfium (ubuntu-26.04)`, `pdfium (ubuntu-26.04-arm)`, `pdfium (macos-26)`, `oci-smoke`, `forge-output`, and `privacy` lanes plus native `linux/amd64` and `linux/arm64` OCI builds (updated Debian snapshot for `openssl 3.5.10`), `macos-arm64` packaging, and published-digest smoke tests. Exact artifact checksums, digests, and scan counts are recorded in [QUALIFICATION.md](QUALIFICATION.md).
- **Accepted residuals:** formal legal sign-off/copyleft source-offer review, upstream Forge schema-fidelity breadth, vulnerability remediation beyond the fixable High/Critical gate, broader cross-version backend comparison, and any support claim beyond the exact recorded runner/backend matrix remain outside engineering evidence. Forms, visual/certificate signing, OCR, existing-text replacement, and remote multi-user hosting remain deferred.

## Recommended next work

1. **Let the owner choose the next feature slice.** The 0.5.1 evidence chain is closed; do not treat deferred forms, signing, OCR, or hosting as automatically committed work.
2. **Keep further compression work case-driven.** The full integration corpus already checks a traced-only page beside a mixed page with live text and a link. Do not repeat it as a new study. If scan legibility becomes a priority, use one synthetic degraded scan and its clean control; record size, elapsed time and small-glyph readability at the same render scale in the [case log](COMPRESSION-TECH-REVIEW.md#4-case-log). Finish with an adopt, reject, or defer decision rather than another model matrix.

## Deferred beyond 0.5.1

- **Compression:** degraded scans, small glyphs, and monochrome/CCITT inputs remain unmeasured classes. Use the [case template](COMPRESSION-TECH-REVIEW.md#5-case-template-copy-per-new-class) and [benchmark harness](BENCHMARK.md) when a case motivates a change. Compression capability discovery still does not predict which techniques will run on a document.
- **Qualification residuals:** formal legal sign-off/copyleft source-offer review, upstream Forge schema-fidelity breadth, and any support claim beyond the exact recorded runner/backend matrix remain outside engineering evidence. See [qualification](QUALIFICATION.md) before making stronger support claims.
- **Later features:** repair depth, form filling, visual and certificate signatures, OCR, existing-text replacement, and remote multi-user hosting each need a preservation or security design. None is promised by the current release.

Keep release evidence in `QUALIFICATION.md`, versioned changes in `CHANGELOG.md`, operation behavior in `PROTOCOLS.md`, and only current decisions and priorities here.
