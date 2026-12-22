use crate::model::{
    ContentBlock, DocError, DocMetadata, DocWindow, EpubChapter, EpubResource, SheetInfo,
    SheetWindow,
};

pub mod code;
pub mod epub;
pub mod legacy;
pub mod markdown;
pub mod pdf;
pub mod slides;
pub mod spreadsheets;
pub mod txt;
pub mod word;

/// Common contract implemented by every format module.
pub trait FormatReader: Send + Sync {
    fn metadata(&self) -> DocMetadata;
    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError>;

    /// Spreadsheet-capable modules override these; other formats return defaults cleanly.
    fn sheets(&self) -> Vec<SheetInfo> {
        Vec::new()
    }

    fn read_sheet_window(
        &self,
        _sheet_index: u32,
        _start_row: u64,
        _row_count: u32,
    ) -> Result<SheetWindow, DocError> {
        Err(DocError::UnsupportedFormat {
            detail: "This document does not contain spreadsheet sheets.".into(),
        })
    }

    /// Slide-capable modules (PPTX, ODP, legacy PPT) override these.
    fn slide_count(&self) -> u32 {
        0
    }

    fn read_slide_blocks(&self, _index: u32) -> Result<Vec<ContentBlock>, DocError> {
        Err(DocError::UnsupportedFormat {
            detail: "This document does not contain slides.".into(),
        })
    }

    /// EPUB book readers override these.
    fn epub_chapters(&self) -> Vec<EpubChapter> {
        Vec::new()
    }

    fn read_epub_chapter(&self, _index: u32) -> Result<String, DocError> {
        Err(DocError::UnsupportedFormat {
            detail: "This document is not an EPUB book.".into(),
        })
    }

    fn read_epub_resource(&self, _href: &str) -> Result<EpubResource, DocError> {
        Err(DocError::UnsupportedFormat {
            detail: "This document does not expose embedded EPUB resources.".into(),
        })
    }
}
