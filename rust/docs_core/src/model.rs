use thiserror::Error;

/// All recognized document formats across phases 1-7.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum DocFormat {
    Pdf,
    Txt,
    Markdown,
    Code,
    Xlsx,
    Xls,
    Ods,
    Csv,
    Docx,
    Odt,
    Pptx,
    Odp,
    Epub,
    Doc,
    Ppt,
    Rtf,
    Unknown,
}

impl DocFormat {
    pub fn display_label(self) -> &'static str {
        match self {
            DocFormat::Pdf => "PDF",
            DocFormat::Txt => "Plain Text",
            DocFormat::Markdown => "Markdown",
            DocFormat::Code => "Source Code",
            DocFormat::Xlsx => "Excel (XLSX)",
            DocFormat::Xls => "Excel Legacy (XLS)",
            DocFormat::Ods => "OpenDocument Sheet (ODS)",
            DocFormat::Csv => "CSV",
            DocFormat::Docx => "Word (DOCX)",
            DocFormat::Odt => "OpenDocument Text (ODT)",
            DocFormat::Pptx => "PowerPoint (PPTX)",
            DocFormat::Odp => "OpenDocument Slides (ODP)",
            DocFormat::Epub => "EPUB Book",
            DocFormat::Doc => "Word Legacy (DOC)",
            DocFormat::Ppt => "PowerPoint Legacy (PPT)",
            DocFormat::Rtf => "Rich Text (RTF)",
            DocFormat::Unknown => "Unknown Format",
        }
    }

    pub fn route(self) -> ViewerRoute {
        match self {
            DocFormat::Pdf => ViewerRoute::Pdf,
            DocFormat::Txt | DocFormat::Markdown | DocFormat::Code => ViewerRoute::Text,
            DocFormat::Xlsx | DocFormat::Xls | DocFormat::Ods | DocFormat::Csv => {
                ViewerRoute::Spreadsheet
            }
            DocFormat::Docx | DocFormat::Odt | DocFormat::Doc | DocFormat::Rtf => {
                ViewerRoute::Document
            }
            DocFormat::Pptx | DocFormat::Odp | DocFormat::Ppt => ViewerRoute::Slides,
            DocFormat::Epub => ViewerRoute::Book,
            DocFormat::Unknown => ViewerRoute::Unsupported,
        }
    }
}

/// High-level viewer destination on Android.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ViewerRoute {
    Pdf,
    Text,
    Spreadsheet,
    Document,
    Slides,
    Book,
    Unsupported,
}

/// Visual style for a text content block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TextStyle {
    Plain,
    Heading,
    Code,
    Quote,
    ListItem,
    Rule,
}

/// Inline formatting or syntax-highlighting token kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SpanKind {
    Bold,
    Italic,
    Underline,
    Code,
    Link,
    Keyword,
    StringLit,
    Comment,
    Number,
    TypeName,
    Preprocessor,
    Operator,
    HeadingMarker,
}

/// Byte/UTF-16-safe character span within a `ContentBlock::Text.text` string.
/// Offsets are measured in UTF-16 code units so Android `SpannableString` can
/// apply them directly with zero re-indexing cost.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TextSpan {
    pub start: u32,
    pub end: u32,
    pub kind: SpanKind,
    pub url: Option<String>,
}

/// Common content types returned by every format module.
#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum ContentBlock {
    Text {
        text: String,
        style: TextStyle,
        heading_level: u8,
        line_number: Option<u64>,
        spans: Vec<TextSpan>,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Image {
        mime_type: String,
        data: Vec<u8>,
        alt: Option<String>,
        width_px: Option<u32>,
        height_px: Option<u32>,
    },
    Page {
        index: u32,
        width_pt: f32,
        height_pt: f32,
        title: Option<String>,
    },
}

/// Result of classifying a file before routing it to a viewer.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DetectionResult {
    pub format: DocFormat,
    pub route: ViewerRoute,
    pub display_label: String,
    pub language: Option<String>,
    pub supported_now: bool,
    pub planned_phase: Option<String>,
    pub reason: String,
}

/// Metadata describing an opened document session.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DocMetadata {
    pub format: DocFormat,
    pub route: ViewerRoute,
    pub title: String,
    pub display_label: String,
    pub language: Option<String>,
    pub encoding: Option<String>,
    pub file_size: u64,
    pub total_items: u64,
    pub is_lossy: bool,
    pub warning: Option<String>,
}

/// A contiguous window of content blocks for lazy RecyclerView scrolling.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DocWindow {
    pub start_index: u64,
    pub total_count: u64,
    pub blocks: Vec<ContentBlock>,
}

/// Metadata for a single sheet inside a spreadsheet workbook or CSV file.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SheetInfo {
    pub name: String,
    pub row_count: u64,
    pub col_count: u32,
}

/// A contiguous window of rows from one spreadsheet sheet for lazy grid scrolling.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SheetWindow {
    pub sheet_index: u32,
    pub start_row: u64,
    pub total_rows: u64,
    pub col_count: u32,
    pub rows: Vec<Vec<String>>,
}

/// Metadata for a single chapter entry inside an EPUB book.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct EpubChapter {
    pub index: u32,
    pub title: String,
    pub href: String,
}

/// Embedded archive-local resource bytes served strictly offline for an EPUB book.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct EpubResource {
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// Summary capability row for the home screen.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FormatCapability {
    pub label: String,
    pub extensions: String,
    pub phase: String,
    pub ready: bool,
}

/// Errors surfaced cleanly across UniFFI instead of crashing the app.
#[derive(Debug, Error, uniffi::Error)]
pub enum DocError {
    #[error("Could not read file: {detail}")]
    Io { detail: String },
    #[error("Unsupported file format: {detail}")]
    UnsupportedFormat { detail: String },
    #[error("File appears damaged or truncated: {detail}")]
    DamagedFile { detail: String },
    #[error("Viewer for this format is planned for {phase}")]
    NotImplementedYet { phase: String },
    #[error("Unexpected reader error: {detail}")]
    Internal { detail: String },
}
