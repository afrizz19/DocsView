# Architecture

Docs View is two layers with one narrow boundary between them. Rust (`docs_core`) detects and parses files. Kotlin draws the result with plain Android Views. The two talk through [UniFFI](https://github.com/mozilla/uniffi-rs) bindings generated at build time.

```mermaid
flowchart TD
    A[System file picker] --> R[FileRouter]
    B["Open with… from another app"] --> D[ViewerDispatchActivity] --> R
    R -- first 8 KB of the file --> DET[detect.rs]
    DET -- format and route --> R
    R --> V[Viewer activity]
    V -- file descriptor --> S[DocSession]
    subgraph core["Rust: docs_core"]
        DET
        S --> F["formats/*"]
    end
    F -- ContentBlock windows --> V
    V -. PDF pages .-> P[Android PdfRenderer]
    V -. EPUB HTML .-> W[Sandboxed WebView]
```

## Opening a file

1. `FileRouter` reads the first 8 KB and passes it to `detect.rs` with the file name and MIME type. Magic bytes win over the extension, so a PDF named `notes.txt` still opens as a PDF.
2. The detected route picks a viewer activity.
3. The viewer hands a file descriptor to `DocSession`, which owns it from then on. No storage permission is needed.
4. The viewer asks for small windows of content as you scroll, not the whole document at once.

Every format module implements the `FormatReader` trait in `formats/mod.rs` and returns the same `ContentBlock::{Text, Table, Image, Page}` types. Spreadsheets, slides and EPUB books add their own windowed calls.

PDFs are the exception: Rust checks the header, then Android's built-in `PdfRenderer` draws the pages.

## Source map

```text
rust/docs_core/src/
  detect.rs              # Magic byte, ZIP entry, MIME, extension, and shebang detection
  model.rs               # Shared UniFFI enums, records, and DocError
  text_index.rs          # Sparse 128-line byte-offset indexer and encoding decoder
  lib.rs                 # DocSession FFI boundary with catch_unwind guards
  formats/
    pdf.rs               # PDF header validation before native PdfRenderer
    txt.rs               # Plain text window reader
    markdown.rs          # Markdown block and UTF-16 span parser
    code.rs              # Multi-language syntax tokenizer
    spreadsheets.rs      # XLSX/XLSM/XLS/ODS (calamine) + streaming CSV/TSV reader
    word.rs              # DOCX and ODT parser
    slides.rs            # PPTX and ODP slide parser
    epub.rs              # EPUB container/OPF/TOC reader + HTML/CSS/SVG sanitizer
    legacy.rs            # RTF tokenizer + OLE2 DOC/PPT best-effort extractors

app/src/main/kotlin/com/docsview/app/
  MainActivity.kt            # Home screen, recent files, theme toggle, file picker
  ViewerDispatchActivity.kt  # Receives "Open with" (ACTION_VIEW) intents
  FileRouter.kt              # Format detection, viewer routing, insets, error messages
  ContentRenderer.kt         # Shared text span and table rendering
  RecentFilesStore.kt        # Recent files, reading positions, and theme preference
  PdfViewerActivity.kt       # Native PdfRenderer viewer
  TextViewerActivity.kt      # Text, Markdown, and code viewer
  SpreadsheetViewerActivity.kt
  RichDocViewerActivity.kt   # DOCX, ODT, DOC, and RTF viewer
  SlidesViewerActivity.kt    # PPTX, ODP, and PPT viewer
  EpubViewerActivity.kt      # Offline sandboxed EPUB reader
```

## Handling untrusted files

- **No network.** The app does not request the `INTERNET` permission.
- **Panics don't crash the app.** Rust is built with `panic = "unwind"`, and `DocSession` wraps opening and every call in `catch_unwind`, returning a `DocError` instead.
- **Archives are capped.** ZIP-based readers check compression ratios and entry counts, and limit XML, image and total memory.
- **EPUB books are sandboxed.** The `WebView` has JavaScript, network loads, file and content access, DOM storage, database, caching, multiple windows and mixed content turned off.
  - `shouldOverrideUrlLoading` blocks external navigation.
  - `shouldInterceptRequest` serves resources only from `https://epub.local/`, through Rust's traversal-checked `read_epub_resource`. Everything else gets a 403.
  - The Rust sanitizer strips `<script>`, `<iframe>`, `<object>`, `<embed>`, `<link>`, `<meta>`, event handlers and remote URLs.
