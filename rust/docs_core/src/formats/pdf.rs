use crate::model::DocError;

/// Fast sanity validation before handing a PDF descriptor to Android's PdfRenderer.
/// Returns a clear error for empty, truncated, or non-PDF files instead of failing mysteriously.
pub fn validate_header(header: &[u8], file_size: i64) -> Result<(), DocError> {
    if file_size == 0 || header.is_empty() {
        return Err(DocError::DamagedFile {
            detail: "This PDF file is empty.".into(),
        });
    }
    if file_size > 0 && file_size < 16 {
        return Err(DocError::DamagedFile {
            detail: "This PDF file is too small to be valid.".into(),
        });
    }
    let search_len = header.len().min(1024);
    let has_magic = header[..search_len]
        .windows(5)
        .any(|w| w == b"%PDF-");
    if !has_magic {
        return Err(DocError::DamagedFile {
            detail: "Missing %PDF- header signature. The file may be damaged or not a PDF."
                .into(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_pdf_header() {
        assert!(validate_header(b"%PDF-1.7\n1 0 obj\n", 1024).is_ok());
    }

    #[test]
    fn rejects_empty_and_corrupt_headers() {
        assert!(validate_header(b"", 0).is_err());
        assert!(validate_header(b"not a pdf at all", 100).is_err());
    }
}
