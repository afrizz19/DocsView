# Docs View

Fast, offline, view-only Android document reader built with Kotlin (Android Views — no Compose or Material Components), Rust (`docs_core`), UniFFI `0.33.0`, and `cargo-ndk`.

## Measured Results

Tested on a Xiaomi 2201116SG (`arm64-v8a`, Android 17 / SDK 37):

| Metric | Result | Target |
| --- | --- | --- |
| Cold start (`am start -W`, 3 runs) | 272–290 ms | < 500 ms |
| Release APK size (`DocsView-arm64-v8a.apk`) | 2.26 MB (2,369,873 B) | < 15 MB |
| Permissions (`aapt2 dump permissions`) | Only `com.docsview.app.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION` | No `INTERNET`, no storage permissions |
| Page alignment (`zipalign -c -P 16 -v 4`) | `Verification successful` | 16 KB ELF alignment |
| Rust core tests (`cargo test -p docs_core`) | 38 passed, 0 failed, 0 warnings | Passing, zero warnings |

Other split sizes: `DocsView-x86_64.apk` (2.39 MB, 2,501,003 B) and `DocsView-universal.apk` (4.98 MB, 5,221,270 B).

## Supported Formats

| Category | Extensions | Implementation |
| --- | --- | --- |
| PDF | `.pdf` | Native Android `PdfRenderer` with Rust header validation, LRU bitmap cache, pinch/double-tap zoom, and night invert |
| Text, Markdown & Code | `.txt`, `.log`, `.md`, `.kt`, `.rs`, `.py`, `.js`, `.ts`, `.json`, `.yaml`, `.toml`, `.sql`, and more | Sparse 128-line checkpointed windowing, Markdown/syntax UTF-16 spans, UTF-8 / UTF-16 LE & BE / Windows-1252 decoding |
| Spreadsheets | `.xlsx`, `.xlsm`, `.xls`, `.ods`, `.csv`, `.tsv` | `calamine` workbook reader + streaming RFC 4180 CSV/TSV parser with sheet switching and windowed grid (formulas show cached values) |
| Word Documents | `.docx`, `.odt` | `zip` + `quick-xml` parser for paragraphs, headings, bold/italic/underline/link spans, lists, tables, and embedded images |
| Presentations | `.pptx`, `.odp` | Slide-by-slide navigation with titles, bullets, tables, embedded images, and speaker notes |
| EPUB Books | `.epub` | Strictly offline sandboxed `WebView` with allowlist HTML/CSS/SVG sanitization and archive-local resource serving |
| Rich Text | `.rtf` | Pure-Rust tokenizer skipping metadata groups, decoding `\uN` and `\'XX` escapes, and bold/italic/underline spans |
| Legacy Office | `.doc`, `.ppt` | Best-effort OLE2 text extraction via `cfb` with encryption detection and approximate-layout warnings |

## Features & Security

- **Offline by design:** No `INTERNET` permission and no broad storage permissions. Files are opened strictly through Android's system picker (`ACTION_OPEN_DOCUMENT`) or `ACTION_VIEW` intents.
- **EPUB sandbox:** `WebView` disables JavaScript (`javaScriptEnabled = false`), network loads (`blockNetworkLoads = true`), file/content access, DOM storage, database, caching, multiple windows, and mixed content. `shouldOverrideUrlLoading` blocks all external navigation, and `shouldInterceptRequest` serves subresources exclusively from `https://epub.local/` via Rust's traversal-checked `read_epub_resource` (403 everywhere else). The Rust sanitizer strips `<script>`, `<iframe>`, `<object>`, `<embed>`, `<link>`, `<meta>`, event handler attributes, and remote URLs.
- **Resilient parsers:** `rust/Cargo.toml` keeps `panic = "unwind"`, and `DocSession` wraps opening and every FFI call in `catch_unwind` to return `DocError` instead of aborting the app. Archive readers enforce zip-bomb ratio checks, entry counts, XML/image/total memory caps, and clean damaged/encrypted errors.
- **Reading UX:** System / Light / Dark theme toggle, recent files list (up to 25 entries) with persistable URI permissions when offered by the provider, automatic position restore (line, page, sheet + row, slide, or chapter), font size controls (`A-` / `A+`), and error states that hide unused toolbar/navigation controls.

## Architecture

Each format lives in its own module under `rust/docs_core/src/formats/` and implements `FormatReader`, returning common `ContentBlock::{Text, Table, Image, Page}` types (plus windowed spreadsheet, slide, and EPUB helpers) over UniFFI `0.33.0`:

```text
rust/docs_core/src/
  detect.rs              # Magic byte, ZIP entry, MIME, extension, and shebang detection
  model.rs               # Shared UniFFI enums, records, and DocError
  text_index.rs          # Sparse 128-line byte-offset indexer & encoding decoder
  lib.rs                 # DocSession FFI boundary with catch_unwind guards
  formats/
    pdf.rs               # PDF header validation before native PdfRenderer
    txt.rs               # Plain text window reader
    markdown.rs          # Markdown block & UTF-16 span parser
    code.rs              # Multi-language syntax tokenizer
    spreadsheets.rs      # XLSX/XLSM/XLS/ODS (calamine) + streaming CSV/TSV reader
    word.rs              # DOCX & ODT parser
    slides.rs            # PPTX & ODP slide parser
    epub.rs              # EPUB container/OPF/TOC reader + HTML/CSS/SVG sanitizer
    legacy.rs            # RTF tokenizer + OLE2 DOC/PPT best-effort extractors

app/src/main/kotlin/com/docsview/app/
  MainActivity.kt            # Home screen, recent files, theme toggle, SAF picker
  ViewerDispatchActivity.kt  # ACTION_VIEW dispatcher
  FileRouter.kt              # Rust format detection, intent routing, insets, error formatting
  ContentRenderer.kt         # Shared Spannable & TableLayout rendering helpers
  RecentFilesStore.kt        # SharedPreferences + org.json recents and theme storage
  PdfViewerActivity.kt       # Native PdfRenderer viewer
  TextViewerActivity.kt      # Windowed TXT / Markdown / Code viewer
  SpreadsheetViewerActivity.kt
  RichDocViewerActivity.kt   # DOCX, ODT, DOC, RTF viewer
  SlidesViewerActivity.kt    # PPTX, ODP, PPT viewer
  EpubViewerActivity.kt      # Offline sandboxed EPUB WebView reader
```

## Build from Source

Prerequisites:
- JDK 21 (bytecode targets Java 17)
- Android SDK 36 (`minSdk = 26`, `targetSdk = 36`)
- Android NDK `28.2.13676358`
- Rust toolchain with `aarch64-linux-android` and `x86_64-linux-android` targets
- `cargo-ndk` (`cargo install cargo-ndk`)

Run Rust unit tests from `rust/`:

```sh
cd rust
cargo test -p docs_core
```

Build the release APKs (Gradle invokes `cargo-ndk` and generates UniFFI Kotlin bindings automatically):

```sh
# macOS / Linux
./gradlew :app:assembleRelease
```

```powershell
# Windows PowerShell
.\gradlew.bat :app:assembleRelease
```

Outputs are written to `app/build/outputs/apk/release/`.

## Download

Prebuilt APKs are attached to the GitHub Release:
- **`DocsView-arm64-v8a.apk`** — recommended for most modern Android phones (2.26 MB)
- **`DocsView-x86_64.apk`** — for x86_64 emulators / devices (2.39 MB)
- **`DocsView-universal.apk`** — includes both `arm64-v8a` and `x86_64` native libraries (4.98 MB)

## Limitations

- **Approximate layouts:** Word (`.docx`, `.odt`), PowerPoint (`.pptx`, `.odp`), and legacy Office (`.doc`, `.ppt`) render readable extracted structure rather than pixel-identical page layouts.
- **Cached formula values:** Spreadsheets display cached formula results and do not recalculate formulas.
- **Debug-signed release APKs:** Prebuilt APKs on GitHub are currently debug-signed for local sideloading. Configure your own release keystore in Gradle before distributing or publishing.
- **Complex Office files:** Real-world documents with unusual formatting or embedded objects continue to be validated in daily use.
- **Corrupt XLS messages:** Corrupt `.xls` files currently expose the underlying `cfb` error string (for example, `Cfb error: Invalid CFB file (...)`).

## License

Licensed under the MIT License. See [LICENSE](LICENSE) for details.
