pub mod detect;
pub mod formats;
pub mod model;
pub mod text_index;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use formats::code::CodeReader;
use formats::epub::EpubReader;
use formats::legacy::{DocReader, PptReader, RtfReader};
use formats::markdown::MarkdownReader;
use formats::slides::SlidesReader;
use formats::spreadsheets::{CsvReader, SpreadsheetReader};
use formats::txt::TxtReader;
use formats::word::WordReader;
use formats::FormatReader;
use model::{
    ContentBlock, DetectionResult, DocError, DocFormat, DocMetadata, DocWindow, EpubChapter,
    EpubResource, FormatCapability, SheetInfo, SheetWindow, ViewerRoute,
};
use text_index::TextIndex;

uniffi::setup_scaffolding!();

/// Active document reading session shared safely across Kotlin background threads.
#[derive(uniffi::Object)]
pub struct DocSession {
    reader: Arc<dyn FormatReader>,
}

#[uniffi::export]
impl DocSession {
    /// Opens a document directly from an Android file descriptor (`ParcelFileDescriptor.detachFd()`).
    /// Ownership of `fd` always transfers to Rust and is closed on success or error.
    #[uniffi::constructor]
    pub fn open_fd(
        fd: i32,
        file_name: Option<String>,
        mime_type: Option<String>,
        fallback_cache_dir: Option<String>,
    ) -> Result<Arc<Self>, DocError> {
        #[cfg(unix)]
        {
            use std::os::fd::FromRawFd;
            if fd < 0 {
                return Err(DocError::Io {
                    detail: format!("Invalid file descriptor ({fd})."),
                });
            }
            // SAFETY: Kotlin passes ownership of a detached ParcelFileDescriptor fd exactly once.
            let file = unsafe { File::from_raw_fd(fd) };
            open_from_file(
                file,
                file_name.as_deref(),
                mime_type.as_deref(),
                fallback_cache_dir.as_deref(),
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (fd, file_name, mime_type, fallback_cache_dir);
            Err(DocError::UnsupportedFormat {
                detail: "Raw FD opening is only supported on Unix/Android targets.".into(),
            })
        }
    }

    #[uniffi::constructor]
    pub fn open_path(
        path: String,
        file_name: Option<String>,
        mime_type: Option<String>,
    ) -> Result<Arc<Self>, DocError> {
        let file = File::open(&path).map_err(|e| DocError::Io {
            detail: e.to_string(),
        })?;
        let name = file_name.as_deref().or(Some(path.as_str()));
        open_from_file(file, name, mime_type.as_deref(), None)
    }

    pub fn metadata(&self) -> DocMetadata {
        catch_unwind(AssertUnwindSafe(|| self.reader.metadata())).unwrap_or_else(|_| DocMetadata {
            format: DocFormat::Unknown,
            route: ViewerRoute::Unsupported,
            title: "Document".into(),
            display_label: DocFormat::Unknown.display_label().to_string(),
            language: None,
            encoding: None,
            file_size: 0,
            total_items: 0,
            is_lossy: true,
            warning: Some("Reader recovered from an unexpected error reading metadata.".into()),
        })
    }

    pub fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        let capped = count.clamp(1, 512);
        catch_unwind(AssertUnwindSafe(|| self.reader.read_window(start_index, capped)))
            .unwrap_or_else(|_| {
                Err(DocError::Internal {
                    detail: "Reader recovered from an unexpected error while reading this section."
                        .into(),
                })
            })
    }

    pub fn sheets(&self) -> Vec<SheetInfo> {
        catch_unwind(AssertUnwindSafe(|| self.reader.sheets())).unwrap_or_default()
    }

    pub fn read_sheet_window(
        &self,
        sheet_index: u32,
        start_row: u64,
        row_count: u32,
    ) -> Result<SheetWindow, DocError> {
        let capped = row_count.clamp(1, 256);
        catch_unwind(AssertUnwindSafe(|| {
            self.reader.read_sheet_window(sheet_index, start_row, capped)
        }))
        .unwrap_or_else(|_| {
            Err(DocError::Internal {
                detail: "Reader recovered from an unexpected error while reading worksheet rows."
                    .into(),
            })
        })
    }

    pub fn slide_count(&self) -> u32 {
        catch_unwind(AssertUnwindSafe(|| self.reader.slide_count())).unwrap_or(0)
    }

    pub fn read_slide_blocks(&self, index: u32) -> Result<Vec<ContentBlock>, DocError> {
        catch_unwind(AssertUnwindSafe(|| self.reader.read_slide_blocks(index))).unwrap_or_else(
            |_| {
                Err(DocError::Internal {
                    detail: "Reader recovered from an unexpected error while reading this slide."
                        .into(),
                })
            },
        )
    }

    pub fn epub_chapters(&self) -> Vec<EpubChapter> {
        catch_unwind(AssertUnwindSafe(|| self.reader.epub_chapters())).unwrap_or_default()
    }

    pub fn read_epub_chapter(&self, index: u32) -> Result<String, DocError> {
        catch_unwind(AssertUnwindSafe(|| self.reader.read_epub_chapter(index))).unwrap_or_else(
            |_| {
                Err(DocError::Internal {
                    detail: "Reader recovered from an unexpected error while reading this chapter."
                        .into(),
                })
            },
        )
    }

    pub fn read_epub_resource(&self, href: String) -> Result<EpubResource, DocError> {
        catch_unwind(AssertUnwindSafe(|| self.reader.read_epub_resource(&href))).unwrap_or_else(
            |_| {
                Err(DocError::Internal {
                    detail:
                        "Reader recovered from an unexpected error while reading an embedded resource."
                            .into(),
                })
            },
        )
    }
}

fn open_from_file(
    mut file: File,
    file_name: Option<&str>,
    mime_type: Option<&str>,
    fallback_cache_dir: Option<&str>,
) -> Result<Arc<DocSession>, DocError> {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut header = [0u8; 8192];
        let is_seekable = file.seek(SeekFrom::Start(0)).is_ok();
        let header_slice = if is_seekable {
            let n = file
                .read(&mut header)
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            let _ = file.seek(SeekFrom::Start(0));
            &header[..n]
        } else {
            &[][..]
        };

        let mut detection = detect::detect_format(file_name, mime_type, header_slice);
        let title = file_name
            .and_then(|s| s.rsplit(['/', '\\']).next())
            .filter(|s| !s.is_empty())
            .unwrap_or("Document")
            .to_string();

        // Direct binary/archive/streaming format readers (each spools non-seekable streams safely).
        match detection.format {
            DocFormat::Xlsx | DocFormat::Xls | DocFormat::Ods => {
                let reader: Arc<dyn FormatReader> = Arc::new(SpreadsheetReader::open(
                    file,
                    detection.format,
                    title,
                    fallback_cache_dir,
                )?);
                return Ok(Arc::new(DocSession { reader }));
            }
            DocFormat::Csv => {
                let reader: Arc<dyn FormatReader> =
                    Arc::new(CsvReader::open(file, title, fallback_cache_dir)?);
                return Ok(Arc::new(DocSession { reader }));
            }
            DocFormat::Docx | DocFormat::Odt => {
                let reader: Arc<dyn FormatReader> = Arc::new(WordReader::open(
                    file,
                    detection.format,
                    title,
                    fallback_cache_dir,
                )?);
                return Ok(Arc::new(DocSession { reader }));
            }
            DocFormat::Pptx | DocFormat::Odp => {
                let reader: Arc<dyn FormatReader> = Arc::new(SlidesReader::open(
                    file,
                    detection.format,
                    title,
                    fallback_cache_dir,
                )?);
                return Ok(Arc::new(DocSession { reader }));
            }
            DocFormat::Epub => {
                let reader: Arc<dyn FormatReader> =
                    Arc::new(EpubReader::open(file, title, fallback_cache_dir)?);
                return Ok(Arc::new(DocSession { reader }));
            }
            DocFormat::Doc => {
                let reader: Arc<dyn FormatReader> =
                    Arc::new(DocReader::open(file, title, fallback_cache_dir)?);
                return Ok(Arc::new(DocSession { reader }));
            }
            DocFormat::Ppt => {
                let reader: Arc<dyn FormatReader> =
                    Arc::new(PptReader::open(file, title, fallback_cache_dir)?);
                return Ok(Arc::new(DocSession { reader }));
            }
            DocFormat::Rtf => {
                let reader: Arc<dyn FormatReader> =
                    Arc::new(RtfReader::open(file, title, fallback_cache_dir)?);
                return Ok(Arc::new(DocSession { reader }));
            }
            DocFormat::Pdf => {
                return Err(DocError::UnsupportedFormat {
                    detail: "PDF files should be opened with the PDF viewer.".into(),
                });
            }
            DocFormat::Txt | DocFormat::Markdown | DocFormat::Code | DocFormat::Unknown => {}
        }

        // Build sparse line index for text/markdown/code/unknown files (also spools non-seekable streams).
        let index = TextIndex::from_file(file, fallback_cache_dir)?;
        if !is_seekable {
            let mut sniff = [0u8; 4096];
            let first = index.read_all_utf8_capped(sniff.len())?;
            let bytes = first.as_bytes();
            let len = bytes.len().min(sniff.len());
            sniff[..len].copy_from_slice(&bytes[..len]);
            detection = detect::detect_format(file_name, mime_type, &sniff[..len]);
        }

        let reader: Arc<dyn FormatReader> = match detection.format {
            DocFormat::Markdown => Arc::new(MarkdownReader::new(index, title)?),
            DocFormat::Code => Arc::new(CodeReader::new(index, title, detection.language)),
            DocFormat::Txt | DocFormat::Unknown => Arc::new(TxtReader::new(index, title)),
            DocFormat::Pdf => {
                return Err(DocError::UnsupportedFormat {
                    detail: "PDF files should be opened with the PDF viewer.".into(),
                });
            }
            other => {
                return Err(DocError::UnsupportedFormat {
                    detail: format!(
                        "Stream was detected as {} after spooling; please reopen from local storage.",
                        other.display_label()
                    ),
                });
            }
        };

        Ok(Arc::new(DocSession { reader }))
    }));

    result.unwrap_or_else(|_| {
        Err(DocError::Internal {
            detail: "Reader recovered from an unexpected error while opening this file.".into(),
        })
    })
}

/// Phase 1 skeleton entry point retained for diagnostics and smoke testing.
#[uniffi::export]
pub fn core_hello(name: String) -> String {
    format!(
        "DocsView Rust core v{} ready for {name}",
        env!("CARGO_PKG_VERSION")
    )
}

/// Detects the format and target viewer from name, MIME type, and leading bytes.
#[uniffi::export]
pub fn detect_document_format(
    file_name: Option<String>,
    mime_type: Option<String>,
    header_bytes: Vec<u8>,
) -> DetectionResult {
    let result = catch_unwind(AssertUnwindSafe(|| {
        detect::detect_format(file_name.as_deref(), mime_type.as_deref(), &header_bytes)
    }));

    result.unwrap_or_else(|_| DetectionResult {
        format: DocFormat::Unknown,
        route: ViewerRoute::Unsupported,
        display_label: DocFormat::Unknown.display_label().to_string(),
        language: None,
        supported_now: false,
        planned_phase: None,
        reason: "reader recovered from unexpected detection error".into(),
    })
}

/// Validates leading PDF bytes before passing a descriptor to Android's PdfRenderer.
#[uniffi::export]
pub fn validate_pdf_header(header_bytes: Vec<u8>, file_size: i64) -> Result<(), DocError> {
    catch_unwind(AssertUnwindSafe(|| {
        formats::pdf::validate_header(&header_bytes, file_size)
    }))
    .unwrap_or_else(|_| {
        Err(DocError::DamagedFile {
            detail: "PDF validation failed unexpectedly.".into(),
        })
    })
}

/// Returns the viewer capability matrix shown on the home screen.
#[uniffi::export]
pub fn supported_formats() -> Vec<FormatCapability> {
    detect::supported_formats()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn hello_mentions_version_and_name() {
        let msg = core_hello("Android".to_string());
        assert!(msg.contains("0.1.0"));
        assert!(msg.contains("Android"));
    }

    #[test]
    fn ffi_detect_handles_pdf_header() {
        let res = detect_document_format(
            Some("scan.pdf".into()),
            Some("application/pdf".into()),
            b"%PDF-1.5\n".to_vec(),
        );
        assert_eq!(res.format, DocFormat::Pdf);
        assert!(res.supported_now);
    }

    #[test]
    fn open_path_streams_large_txt_window() {
        let path = std::env::temp_dir().join(format!("docsview_large_{}.txt", std::process::id()));
        let mut f = File::create(&path).unwrap();
        for i in 1..=2000 {
            writeln!(f, "Entry #{i}: fast offline reading").unwrap();
        }
        f.flush().unwrap();
        let session = DocSession::open_path(path.to_string_lossy().into(), None, None).unwrap();
        assert_eq!(session.metadata().total_items, 2000);
        let win = session.read_window(1500, 10).unwrap();
        assert_eq!(win.blocks.len(), 10);
        let _ = std::fs::remove_file(&path);
    }
}
