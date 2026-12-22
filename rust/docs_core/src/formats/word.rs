use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use encoding_rs::Encoding;
use quick_xml::events::{BytesRef, BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use zip::ZipArchive;

use crate::formats::FormatReader;
use crate::model::{
    ContentBlock, DocError, DocFormat, DocMetadata, DocWindow, SpanKind, TextSpan, TextStyle,
    ViewerRoute,
};
use crate::text_index::utf16_index;

/// Hard caps guarding against zip bombs, memory exhaustion, and pathological documents.
const MAX_ARCHIVE_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 4_096;
const MAX_XML_BYTES: usize = 16 * 1024 * 1024;
const MAX_META_XML_BYTES: usize = 1024 * 1024;
const MAX_STYLES_XML_BYTES: usize = 4 * 1024 * 1024;
const MAX_SINGLE_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES: usize = 24 * 1024 * 1024;
const MAX_BLOCKS: usize = 20_000;
const MAX_TABLE_COLS: usize = 256;
const MAX_TABLE_ROWS: usize = 5_000;
const MAX_REPEATED_ROWS: u64 = 64;
const MAX_TABLE_CELL_CHARS: usize = 4_096;
const MAX_PARAGRAPH_CHARS: usize = 64 * 1024;
const MAX_XML_DEPTH: usize = 256;
const MAX_SPACE_RUN: usize = 64;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempGuard(Option<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Unified reader for WordprocessingML (DOCX) and OpenDocument Text (ODT) files.
pub struct WordReader {
    format: DocFormat,
    title: String,
    file_size: u64,
    blocks: Vec<ContentBlock>,
    is_lossy: bool,
    warning: Option<String>,
}

impl WordReader {
    pub fn open(
        file: File,
        format: DocFormat,
        title: String,
        fallback_cache_dir: Option<&str>,
    ) -> Result<Self, DocError> {
        let (seekable_file, file_size, _temp_guard) =
            ensure_seekable(file, fallback_cache_dir)?;

        if file_size == 0 {
            return Err(DocError::DamagedFile {
                detail: "This document file is empty.".into(),
            });
        }
        if file_size > MAX_ARCHIVE_FILE_BYTES {
            return Err(DocError::DamagedFile {
                detail: "This document exceeds the 128 MB archive safety limit.".into(),
            });
        }

        let archive = open_zip_archive(seekable_file)?;
        Self::from_archive(archive, format, title, file_size)
    }

    pub fn open_docx(
        file: File,
        title: String,
        fallback_cache_dir: Option<&str>,
    ) -> Result<Self, DocError> {
        Self::open(file, DocFormat::Docx, title, fallback_cache_dir)
    }

    pub fn open_odt(
        file: File,
        title: String,
        fallback_cache_dir: Option<&str>,
    ) -> Result<Self, DocError> {
        Self::open(file, DocFormat::Odt, title, fallback_cache_dir)
    }

    pub fn from_bytes(bytes: &[u8], format: DocFormat, title: String) -> Result<Self, DocError> {
        if bytes.is_empty() {
            return Err(DocError::DamagedFile {
                detail: "This document file is empty.".into(),
            });
        }
        let archive = open_zip_archive(Cursor::new(bytes))?;
        Self::from_archive(archive, format, title, bytes.len() as u64)
    }

    fn from_archive<R: Read + Seek>(
        mut archive: ZipArchive<R>,
        format: DocFormat,
        fallback_title: String,
        file_size: u64,
    ) -> Result<Self, DocError> {
        if archive.len() > MAX_ZIP_ENTRIES {
            return Err(DocError::DamagedFile {
                detail: format!(
                    "Archive contains too many entries ({}, limit {MAX_ZIP_ENTRIES}).",
                    archive.len()
                ),
            });
        }

        let mut ctx = ParseContext::new();
        let (doc_title, blocks) = match format {
            DocFormat::Docx => parse_docx(&mut archive, &mut ctx)?,
            DocFormat::Odt => parse_odt(&mut archive, &mut ctx)?,
            _ => {
                return Err(DocError::UnsupportedFormat {
                    detail: format!("{} is not a DOCX or ODT document.", format.display_label()),
                });
            }
        };

        let title = doc_title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or(fallback_title);

        let warning = ctx.finish_warning();
        Ok(Self {
            format,
            title,
            file_size,
            blocks,
            is_lossy: ctx.is_lossy,
            warning,
        })
    }
}

impl FormatReader for WordReader {
    fn metadata(&self) -> DocMetadata {
        DocMetadata {
            format: self.format,
            route: ViewerRoute::Document,
            title: self.title.clone(),
            display_label: self.format.display_label().to_string(),
            language: None,
            encoding: Some("UTF-8".into()),
            file_size: self.file_size,
            total_items: self.blocks.len() as u64,
            is_lossy: self.is_lossy,
            warning: self.warning.clone(),
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        let total = self.blocks.len() as u64;
        if start_index >= total || count == 0 {
            return Ok(DocWindow {
                start_index,
                total_count: total,
                blocks: Vec::new(),
            });
        }
        let s = start_index as usize;
        let e = s.saturating_add(count as usize).min(self.blocks.len());
        Ok(DocWindow {
            start_index,
            total_count: total,
            blocks: self.blocks[s..e].to_vec(),
        })
    }
}

// ---------------------------------------------------------------------------
// Archive, XML, and safety helpers
// ---------------------------------------------------------------------------

struct ParseContext {
    total_image_bytes: usize,
    is_lossy: bool,
    warnings: Vec<String>,
    seen_warnings: HashSet<String>,
    blocks_truncated: bool,
}

impl ParseContext {
    fn new() -> Self {
        Self {
            total_image_bytes: 0,
            is_lossy: false,
            warnings: Vec::new(),
            seen_warnings: HashSet::new(),
            blocks_truncated: false,
        }
    }

    fn warn(&mut self, msg: impl Into<String>) {
        self.is_lossy = true;
        let s = msg.into();
        if self.seen_warnings.insert(s.clone()) {
            self.warnings.push(s);
        }
    }

    fn finish_warning(&self) -> Option<String> {
        if self.warnings.is_empty() {
            None
        } else {
            Some(self.warnings.join(" "))
        }
    }

    fn push_block(&mut self, blocks: &mut Vec<ContentBlock>, block: ContentBlock) -> bool {
        if blocks.len() >= MAX_BLOCKS {
            if !self.blocks_truncated {
                self.blocks_truncated = true;
                self.warn(format!(
                    "Document truncated at {MAX_BLOCKS} blocks to protect memory."
                ));
            }
            return false;
        }
        blocks.push(block);
        true
    }
}

fn ensure_seekable(
    mut file: File,
    fallback_cache_dir: Option<&str>,
) -> Result<(File, u64, TempGuard), DocError> {
    match file.seek(SeekFrom::End(0)) {
        Ok(size) => {
            file.seek(SeekFrom::Start(0))
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            Ok((file, size, TempGuard(None)))
        }
        Err(_) => {
            let cache_dir = fallback_cache_dir.ok_or_else(|| DocError::Io {
                detail: "Document stream is not seekable and no cache directory was provided."
                    .into(),
            })?;
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_path = PathBuf::from(cache_dir)
                .join(format!("docsview_word_{}_{}.tmp", std::process::id(), id));
            let mut tmp = File::create(&tmp_path)
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            let mut limited = file.take(MAX_ARCHIVE_FILE_BYTES + 1);
            let copied = io::copy(&mut limited, &mut tmp)
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            if copied > MAX_ARCHIVE_FILE_BYTES {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(DocError::DamagedFile {
                    detail: "This document exceeds the 128 MB archive safety limit.".into(),
                });
            }
            drop(tmp);
            let reopened = File::open(&tmp_path)
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            Ok((reopened, copied, TempGuard(Some(tmp_path))))
        }
    }
}

fn friendly_zip_error_message(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("could not find eocd")
        || lower.contains("central directory")
        || lower.contains("invalid zip archive")
        || lower.contains("invalid digital")
    {
        "This document archive appears incomplete or damaged.".into()
    } else {
        format!("Archive is corrupt or not a valid ZIP document: {raw}")
    }
}

fn open_zip_archive<R: Read + Seek>(reader: R) -> Result<ZipArchive<R>, DocError> {
    ZipArchive::new(reader).map_err(|e| DocError::DamagedFile {
        detail: friendly_zip_error_message(&e.to_string()),
    })
}

enum EntryReadError {
    NotFound,
    Encrypted,
    TooLarge,
    Io(String),
}

fn find_zip_entry_index<R: Read + Seek>(archive: &mut ZipArchive<R>, target: &str) -> Option<usize> {
    if archive.by_name(target).is_ok() {
        // Resolve exact index without holding borrow.
        for i in 0..archive.len() {
            if let Ok(entry) = archive.by_index(i) {
                if let Ok(name) = entry.name() {
                    if name.as_ref() == target {
                        return Some(i);
                    }
                }
            }
        }
    }
    let target_lower = target.to_ascii_lowercase();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            if let Ok(name) = entry.name() {
                if name.replace('\\', "/").to_ascii_lowercase() == target_lower {
                    return Some(i);
                }
            }
        }
    }
    None
}

fn read_zip_entry_bounded<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    raw_path: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, EntryReadError> {
    let Some(clean_path) = sanitize_zip_path(raw_path) else {
        return Err(EntryReadError::NotFound);
    };
    let Some(idx) = find_zip_entry_index(archive, &clean_path) else {
        return Err(EntryReadError::NotFound);
    };
    let entry = archive
        .by_index(idx)
        .map_err(|e| EntryReadError::Io(friendly_zip_error_message(&e.to_string())))?;

    if entry.is_dir() {
        return Err(EntryReadError::NotFound);
    }
    if entry.encrypted() {
        return Err(EntryReadError::Encrypted);
    }
    if entry.size() > max_bytes as u64 {
        return Err(EntryReadError::TooLarge);
    }

    let cap = max_bytes.saturating_add(1) as u64;
    let initial = (entry.size() as usize).min(max_bytes).min(1024 * 1024);
    let mut buf = Vec::with_capacity(initial);
    entry
        .take(cap)
        .read_to_end(&mut buf)
        .map_err(|e| EntryReadError::Io(e.to_string()))?;
    if buf.len() > max_bytes {
        return Err(EntryReadError::TooLarge);
    }
    Ok(buf)
}

fn read_required_xml<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    path: &str,
) -> Result<String, DocError> {
    match read_zip_entry_bounded(archive, path, MAX_XML_BYTES) {
        Ok(bytes) => decode_xml_bytes(&bytes, path),
        Err(EntryReadError::NotFound) => Err(DocError::DamagedFile {
            detail: format!("Missing required XML entry '{path}'."),
        }),
        Err(EntryReadError::Encrypted) => Err(DocError::UnsupportedFormat {
            detail: "This document is password-protected or encrypted.".into(),
        }),
        Err(EntryReadError::TooLarge) => Err(DocError::DamagedFile {
            detail: format!("XML entry '{path}' exceeds the 16 MB safety limit."),
        }),
        Err(EntryReadError::Io(detail)) => Err(DocError::DamagedFile {
            detail: format!("Failed to read '{path}': {detail}"),
        }),
    }
}

fn read_optional_xml<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    path: &str,
    max_bytes: usize,
) -> Option<String> {
    let bytes = read_zip_entry_bounded(archive, path, max_bytes).ok()?;
    decode_xml_bytes(&bytes, path).ok()
}

fn decode_xml_bytes(bytes: &[u8], label: &str) -> Result<String, DocError> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return std::str::from_utf8(rest)
            .map(|s| s.to_string())
            .map_err(|_| DocError::DamagedFile {
                detail: format!("Invalid UTF-8 in '{label}'."),
            });
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (cow, _, had_err) = encoding_rs::UTF_16LE.decode(rest);
        if had_err {
            return Err(DocError::DamagedFile {
                detail: format!("Invalid UTF-16LE in '{label}'."),
            });
        }
        return Ok(cow.into_owned());
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (cow, _, had_err) = encoding_rs::UTF_16BE.decode(rest);
        if had_err {
            return Err(DocError::DamagedFile {
                detail: format!("Invalid UTF-16BE in '{label}'."),
            });
        }
        return Ok(cow.into_owned());
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return Ok(s.to_string());
    }
    // Check declared XML encoding label in ASCII prolog before rejecting bytes.
    if let Some(enc_label) = sniff_xml_declared_encoding(bytes) {
        if let Some(encoding) = Encoding::for_label(enc_label.as_bytes()) {
            let (cow, _, _) = encoding.decode(bytes);
            return Ok(cow.into_owned());
        }
    }
    Err(DocError::DamagedFile {
        detail: format!("XML entry '{label}' is not valid UTF-8 or a supported encoding."),
    })
}

fn sniff_xml_declared_encoding(bytes: &[u8]) -> Option<String> {
    let head = &bytes[..bytes.len().min(256)];
    let s = String::from_utf8_lossy(head);
    let end = s.find("?>")?;
    let decl = &s[..end];
    let idx = decl.find("encoding=")?;
    let after = decl[idx + "encoding=".len()..].trim_start();
    let quote = after.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &after[1..];
    let close = rest.find(quote)?;
    Some(rest[..close].trim().to_string())
}

fn percent_decode_path(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn sanitize_zip_path(raw: &str) -> Option<String> {
    let decoded = percent_decode_path(raw)?;
    let no_frag = decoded.split('#').next().unwrap_or("");
    let no_query = no_frag.split('?').next().unwrap_or("");
    if no_query.contains('\0') || no_query.contains('\\') || no_query.contains(':') {
        return None;
    }
    let trimmed = no_query.trim_start_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return None,
            _ => parts.push(seg),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn resolve_rel_target(base_dir: &str, raw_target: &str) -> Option<String> {
    let decoded = percent_decode_path(raw_target)?;
    let no_frag = decoded.split('#').next().unwrap_or("");
    let no_query = no_frag.split('?').next().unwrap_or("");
    if no_query.is_empty() || no_query.contains('\0') || no_query.contains('\\') || no_query.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    if let Some(root_rel) = no_query.strip_prefix('/') {
        for seg in root_rel.split('/') {
            match seg {
                "" | "." => continue,
                ".." => return None,
                _ => parts.push(seg),
            }
        }
    } else {
        for seg in base_dir.split('/') {
            if !seg.is_empty() {
                parts.push(seg);
            }
        }
        for seg in no_query.split('/') {
            match seg {
                "" | "." => continue,
                ".." => {
                    parts.pop()?;
                }
                _ => parts.push(seg),
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn sanitize_hyperlink(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') {
        return Some(trimmed.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn make_xml_reader(xml: &str) -> Reader<&[u8]> {
    let mut reader = Reader::from_str(xml);
    let cfg = reader.config_mut();
    cfg.check_end_names = true;
    cfg.expand_empty_elements = true;
    cfg.trim_text(false);
    reader
}

fn attr_value(e: &BytesStart<'_>, local_name: &str) -> Option<String> {
    for attr_res in e.attributes() {
        let Ok(attr) = attr_res else {
            continue;
        };
        if attr.key.local_name().as_ref() == local_name {
            if let Ok(val) = attr.normalized_value(XmlVersion::Implicit1_0) {
                return Some(val.into_owned());
            }
        }
    }
    None
}

fn resolve_general_ref(r: &BytesRef<'_>) -> String {
    if r.is_char_ref() {
        if let Ok(Some(ch)) = r.resolve_char_ref() {
            return ch.to_string();
        }
    }
    let content = r.xml10_content();
    match content.as_ref() {
        "amp" => "&".into(),
        "lt" => "<".into(),
        "gt" => ">".into(),
        "quot" => "\"".into(),
        "apos" => "'".into(),
        other => format!("&{other};"),
    }
}

fn is_xml_bool_on(val: Option<&str>) -> bool {
    match val.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0") | Some("false") | Some("off") | Some("none") => false,
        _ => true,
    }
}

fn extract_dc_title(xml: &str) -> Option<String> {
    let mut reader = make_xml_reader(xml);
    let mut in_title = false;
    let mut depth: usize = 0;
    let mut out = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return None;
                }
                if e.local_name().as_ref() == "title" {
                    in_title = true;
                }
            }
            Ok(Event::End(e)) => {
                if e.local_name().as_ref() == "title" && in_title {
                    break;
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Text(t)) if in_title => out.push_str(&t.xml10_content()),
            Ok(Event::CData(c)) if in_title => out.push_str(&c.xml10_content()),
            Ok(Event::GeneralRef(r)) if in_title => out.push_str(&resolve_general_ref(&r)),
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(256).collect())
    }
}

// ---------------------------------------------------------------------------
// Image extraction, MIME detection, and dimension probing
// ---------------------------------------------------------------------------

fn detect_image_mime(path: &str, bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"BM") && bytes.len() >= 26 {
        return Some("image/bmp");
    }
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png") {
        Some("image/png")
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        Some("image/jpeg")
    } else if lower.ends_with(".gif") {
        Some("image/gif")
    } else if lower.ends_with(".webp") {
        Some("image/webp")
    } else if lower.ends_with(".bmp") {
        Some("image/bmp")
    } else {
        None
    }
}

fn probe_image_dimensions(mime: &str, bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    match mime {
        "image/png" => {
            if bytes.len() >= 24 && &bytes[12..16] == b"IHDR" {
                let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
                let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
                return (Some(w), Some(h));
            }
            (None, None)
        }
        "image/gif" => {
            if bytes.len() >= 10 {
                let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
                let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
                return (Some(w), Some(h));
            }
            (None, None)
        }
        "image/bmp" => {
            if bytes.len() >= 26 {
                let w = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]);
                let h = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]);
                if w > 0 && h != 0 {
                    return (Some(w as u32), Some(h.unsigned_abs()));
                }
            }
            (None, None)
        }
        "image/jpeg" => probe_jpeg_dimensions(bytes),
        _ => (None, None),
    }
}

fn probe_jpeg_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return (None, None);
    }
    let mut i = 2usize;
    while i + 3 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
        ) && seg_len >= 7
        {
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return (Some(w), Some(h));
        }
        i += seg_len;
    }
    (None, None)
}

fn load_image_block<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    zip_path: &str,
    alt: Option<String>,
    ctx: &mut ParseContext,
) -> Option<ContentBlock> {
    if ctx.total_image_bytes >= MAX_TOTAL_IMAGE_BYTES {
        ctx.warn("Some embedded images were skipped because the 24 MB image budget was reached.");
        return None;
    }
    let remaining = MAX_TOTAL_IMAGE_BYTES - ctx.total_image_bytes;
    let allowed = MAX_SINGLE_IMAGE_BYTES.min(remaining);
    let data = match read_zip_entry_bounded(archive, zip_path, allowed) {
        Ok(b) => b,
        Err(EntryReadError::TooLarge) => {
            ctx.warn("One or more embedded images exceeded size limits and were skipped.");
            return None;
        }
        Err(EntryReadError::Encrypted) => {
            ctx.warn("One or more encrypted embedded images were skipped.");
            return None;
        }
        Err(EntryReadError::NotFound) | Err(EntryReadError::Io(_)) => {
            ctx.warn("One or more embedded images could not be loaded.");
            return None;
        }
    };
    let Some(mime) = detect_image_mime(zip_path, &data) else {
        ctx.warn("One or more unsupported embedded image formats (such as EMF/WMF) were skipped.");
        return None;
    };
    ctx.total_image_bytes = ctx.total_image_bytes.saturating_add(data.len());
    let (width_px, height_px) = probe_image_dimensions(mime, &data);
    Some(ContentBlock::Image {
        mime_type: mime.to_string(),
        data,
        alt: alt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        width_px,
        height_px,
    })
}

// ---------------------------------------------------------------------------
// Text / UTF-16 span builder and table builder
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct RunStyle {
    bold: bool,
    italic: bool,
    underline: bool,
}

#[derive(Default)]
struct TextBuilder {
    text: String,
    utf16_len: u32,
    spans: Vec<TextSpan>,
    truncated: bool,
}

impl TextBuilder {
    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn append(&mut self, raw: &str, style: RunStyle, max_chars: usize) {
        if raw.is_empty() || self.truncated {
            return;
        }
        let current_chars = self.text.chars().count();
        let remaining = max_chars.saturating_sub(current_chars);
        if remaining == 0 {
            self.truncated = true;
            return;
        }
        let slice = match raw.char_indices().nth(remaining) {
            Some((byte_idx, _)) => {
                self.truncated = true;
                &raw[..byte_idx]
            }
            None => raw,
        };
        if slice.is_empty() {
            return;
        }
        let start = self.utf16_len;
        let added = utf16_index(slice, slice.len());
        let end = start.saturating_add(added);
        self.text.push_str(slice);
        self.utf16_len = end;

        if end > start {
            if style.bold {
                push_or_merge_span(&mut self.spans, start, end, SpanKind::Bold, None);
            }
            if style.italic {
                push_or_merge_span(&mut self.spans, start, end, SpanKind::Italic, None);
            }
            if style.underline {
                push_or_merge_span(&mut self.spans, start, end, SpanKind::Underline, None);
            }
        }
    }

    fn add_link_span(&mut self, start: u32, url: String) {
        if self.utf16_len > start {
            push_or_merge_span(&mut self.spans, start, self.utf16_len, SpanKind::Link, Some(url));
        }
    }

    fn prepend_prefix(&mut self, prefix: &str) {
        if prefix.is_empty() {
            return;
        }
        let shift = utf16_index(prefix, prefix.len());
        for span in &mut self.spans {
            span.start = span.start.saturating_add(shift);
            span.end = span.end.saturating_add(shift);
        }
        let mut combined = String::with_capacity(prefix.len() + self.text.len());
        combined.push_str(prefix);
        combined.push_str(&self.text);
        self.text = combined;
        self.utf16_len = self.utf16_len.saturating_add(shift);
    }

    fn into_text_block(
        self,
        style: TextStyle,
        heading_level: u8,
    ) -> Option<ContentBlock> {
        if self.text.trim().is_empty() {
            return None;
        }
        Some(ContentBlock::Text {
            text: self.text,
            style,
            heading_level,
            line_number: None,
            spans: self.spans,
        })
    }
}

fn push_or_merge_span(
    spans: &mut Vec<TextSpan>,
    start: u32,
    end: u32,
    kind: SpanKind,
    url: Option<String>,
) {
    if let Some(last) = spans
        .iter_mut()
        .rev()
        .find(|s| s.kind == kind && s.url == url && s.end == start)
    {
        last.end = end;
        return;
    }
    spans.push(TextSpan {
        start,
        end,
        kind,
        url,
    });
}

struct TableBuilder {
    header_rows: Vec<Vec<String>>,
    body_rows: Vec<Vec<String>>,
    current_row: Vec<String>,
    in_header_section: bool,
    current_row_repeat: u64,
    current_cell_repeat: usize,
    current_cell_text: String,
    in_row: bool,
    in_cell: bool,
}

impl TableBuilder {
    fn new() -> Self {
        Self {
            header_rows: Vec::new(),
            body_rows: Vec::new(),
            current_row: Vec::new(),
            in_header_section: false,
            current_row_repeat: 1,
            current_cell_repeat: 1,
            current_cell_text: String::new(),
            in_row: false,
            in_cell: false,
        }
    }

    fn start_row(&mut self, repeat: u64) {
        self.current_row.clear();
        self.current_row_repeat = repeat;
        self.in_row = true;
    }

    fn start_cell(&mut self, repeat: usize) {
        self.current_cell_text.clear();
        self.current_cell_repeat = repeat;
        self.in_cell = true;
    }

    fn finish_cell(&mut self, ctx: &mut ParseContext) {
        if !self.in_cell {
            return;
        }
        self.in_cell = false;
        let text = self.current_cell_text.trim().to_string();
        let is_empty = text.is_empty();
        let remaining_cols = MAX_TABLE_COLS.saturating_sub(self.current_row.len());
        let repeat = if is_empty {
            // Retain trailing empty repeats sparingly; trim_trailing_empties removes unused tails.
            self.current_cell_repeat.min(remaining_cols)
        } else if self.current_cell_repeat > remaining_cols {
            ctx.warn("A wide table was truncated at 256 columns.");
            remaining_cols
        } else {
            self.current_cell_repeat
        };
        for _ in 0..repeat {
            self.current_row.push(text.clone());
        }
        self.current_cell_text.clear();
    }

    fn finish_row(&mut self, ctx: &mut ParseContext) {
        if !self.in_row {
            return;
        }
        if self.in_cell {
            self.finish_cell(ctx);
        }
        self.in_row = false;
        while self.current_row.last().is_some_and(|c| c.is_empty()) {
            self.current_row.pop();
        }
        if self.current_row.is_empty() {
            return;
        }
        let total_existing = self.header_rows.len() + self.body_rows.len();
        let remaining = MAX_TABLE_ROWS.saturating_sub(total_existing);
        if remaining == 0 {
            ctx.warn("A large table was truncated at 5,000 rows.");
            self.current_row.clear();
            return;
        }
        let target_vec = if self.in_header_section {
            &mut self.header_rows
        } else {
            &mut self.body_rows
        };
        let capped_repeat = self.current_row_repeat.min(MAX_REPEATED_ROWS);
        if self.current_row_repeat > MAX_REPEATED_ROWS {
            ctx.warn("Repeated table rows were capped for safe display.");
        }
        let copies = (capped_repeat as usize).min(remaining);
        for _ in 0..copies {
            target_vec.push(self.current_row.clone());
        }
        self.current_row.clear();
    }

    fn into_block(self) -> Option<ContentBlock> {
        let mut all_header = self.header_rows;
        let mut body = self.body_rows;
        if all_header.is_empty() && body.is_empty() {
            return None;
        }
        let headers = if !all_header.is_empty() {
            let first = all_header.remove(0);
            if !all_header.is_empty() {
                all_header.extend(body);
                body = all_header;
            }
            first
        } else {
            body.remove(0)
        };
        let col_count = headers
            .len()
            .max(body.iter().map(|r| r.len()).max().unwrap_or(0))
            .min(MAX_TABLE_COLS);
        if col_count == 0 {
            return None;
        }
        let mut norm_headers = headers;
        norm_headers.truncate(col_count);
        norm_headers.resize(col_count, String::new());
        for row in &mut body {
            row.truncate(col_count);
            row.resize(col_count, String::new());
        }
        Some(ContentBlock::Table {
            headers: norm_headers,
            rows: body,
        })
    }
}

fn append_cell_paragraph(cell: &mut String, para_text: &str) {
    let trimmed = para_text.trim();
    if trimmed.is_empty() {
        return;
    }
    if !cell.is_empty() {
        if cell.chars().count() < MAX_TABLE_CELL_CHARS {
            cell.push('\n');
        } else {
            return;
        }
    }
    let remaining = MAX_TABLE_CELL_CHARS.saturating_sub(cell.chars().count());
    if remaining == 0 {
        return;
    }
    match trimmed.char_indices().nth(remaining) {
        Some((idx, _)) => cell.push_str(&trimmed[..idx]),
        None => cell.push_str(trimmed),
    }
}

// ---------------------------------------------------------------------------
// DOCX parser
// ---------------------------------------------------------------------------

struct DocxRel {
    target: String,
    external: bool,
}

#[derive(Clone, Default)]
struct DocxStyleInfo {
    name: Option<String>,
    based_on: Option<String>,
    is_list: bool,
    num_id: Option<String>,
    outline_lvl: Option<u8>,
}

struct PendingImage {
    zip_path: String,
    alt: Option<String>,
}

struct DocxParaState {
    style_id: Option<String>,
    heading_level: Option<u8>,
    num_id: Option<String>,
    ilvl: usize,
    builder: TextBuilder,
    images: Vec<PendingImage>,
    links: Vec<(u32, String)>,
}

impl DocxParaState {
    fn new() -> Self {
        Self {
            style_id: None,
            heading_level: None,
            num_id: None,
            ilvl: 0,
            builder: TextBuilder::default(),
            images: Vec::new(),
            links: Vec::new(),
        }
    }
}

fn parse_docx<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    ctx: &mut ParseContext,
) -> Result<(Option<String>, Vec<ContentBlock>), DocError> {
    let document_xml = read_required_xml(archive, "word/document.xml")?;
    let doc_title = read_optional_xml(archive, "docProps/core.xml", MAX_META_XML_BYTES)
        .and_then(|xml| extract_dc_title(&xml));
    let rels = read_optional_xml(archive, "word/_rels/document.xml.rels", MAX_XML_BYTES)
        .map(|xml| parse_docx_rels(&xml))
        .unwrap_or_default();
    let styles = read_optional_xml(archive, "word/styles.xml", MAX_STYLES_XML_BYTES)
        .map(|xml| parse_docx_styles(&xml))
        .unwrap_or_default();
    let numbering = read_optional_xml(archive, "word/numbering.xml", MAX_STYLES_XML_BYTES)
        .map(|xml| parse_docx_numbering(&xml))
        .unwrap_or_default();

    let mut reader = make_xml_reader(&document_xml);
    let mut blocks = Vec::new();
    let mut depth: usize = 0;
    let mut skip_depth: usize = 0;
    let mut in_body = false;
    let mut in_ppr = false;
    let mut in_rpr = false;
    let mut in_run = false;
    let mut in_text = false;
    let mut in_drawing = false;
    let mut pending_alt: Option<String> = None;
    let mut run_style = RunStyle::default();
    let mut saved_para: Option<DocxParaState> = None;
    let mut table_stack: Vec<TableBuilder> = Vec::new();
    let mut list_counters: HashMap<(String, usize), u32> = HashMap::new();
    let mut deferred_table_images: Vec<PendingImage> = Vec::new();

    loop {
        let event = reader.read_event().map_err(|e| DocError::DamagedFile {
            detail: format!("Malformed XML in word/document.xml: {e}"),
        })?;
        match event {
            Event::Start(e) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(DocError::DamagedFile {
                        detail: "XML nesting depth exceeds safety limit.".into(),
                    });
                }
                let local = e.local_name();
                let name = local.as_ref();

                if skip_depth > 0 {
                    if matches!(name, "Fallback" | "del" | "instrText") {
                        skip_depth += 1;
                    }
                    continue;
                }
                if matches!(name, "Fallback" | "del" | "instrText") {
                    skip_depth = 1;
                    continue;
                }

                match name {
                    "body" => in_body = true,
                    "tbl" if in_body => {
                        if table_stack.len() < 8 {
                            table_stack.push(TableBuilder::new());
                        }
                    }
                    "tr" if !table_stack.is_empty() => {
                        if let Some(tbl) = table_stack.last_mut() {
                            tbl.start_row(1);
                        }
                    }
                    "tc" if !table_stack.is_empty() => {
                        if let Some(tbl) = table_stack.last_mut() {
                            tbl.start_cell(1);
                        }
                    }
                    "gridSpan" if !table_stack.is_empty() => {
                        if let Some(val) = attr_value(&e, "val").and_then(|v| v.parse::<usize>().ok()) {
                            if let Some(tbl) = table_stack.last_mut() {
                                tbl.current_cell_repeat = val.clamp(1, MAX_TABLE_COLS);
                            }
                        }
                    }
                    "p" if in_body && !in_drawing => {
                        saved_para = Some(DocxParaState::new());
                    }
                    "pPr" if saved_para.is_some() => in_ppr = true,
                    "pStyle" if in_ppr => {
                        if let Some(p) = saved_para.as_mut() {
                            p.style_id = attr_value(&e, "val");
                        }
                    }
                    "outlineLvl" if in_ppr => {
                        if let Some(val) = attr_value(&e, "val").and_then(|v| v.parse::<u8>().ok()) {
                            if val <= 5 {
                                if let Some(p) = saved_para.as_mut() {
                                    p.heading_level = Some(val + 1);
                                }
                            }
                        }
                    }
                    "numId" if in_ppr => {
                        if let Some(val) = attr_value(&e, "val") {
                            if val != "0" {
                                if let Some(p) = saved_para.as_mut() {
                                    p.num_id = Some(val);
                                }
                            }
                        }
                    }
                    "ilvl" if in_ppr => {
                        if let Some(val) = attr_value(&e, "val").and_then(|v| v.parse::<usize>().ok()) {
                            if let Some(p) = saved_para.as_mut() {
                                p.ilvl = val.min(10);
                            }
                        }
                    }
                    "hyperlink" => {
                        if let Some(p) = saved_para.as_mut() {
                            let url = attr_value(&e, "id")
                                .and_then(|id| rels.get(&id))
                                .and_then(|rel| sanitize_hyperlink(&rel.target))
                                .or_else(|| {
                                    attr_value(&e, "anchor")
                                        .filter(|a| !a.is_empty())
                                        .map(|a| format!("#{a}"))
                                });
                            if let Some(u) = url {
                                p.links.push((p.builder.utf16_len, u));
                            }
                        }
                    }
                    "r" if saved_para.is_some() => {
                        in_run = true;
                        run_style = RunStyle::default();
                    }
                    "rPr" if in_run => in_rpr = true,
                    "b" | "bCs" if in_rpr => {
                        run_style.bold = is_xml_bool_on(attr_value(&e, "val").as_deref());
                    }
                    "i" | "iCs" if in_rpr => {
                        run_style.italic = is_xml_bool_on(attr_value(&e, "val").as_deref());
                    }
                    "u" if in_rpr => {
                        run_style.underline = is_xml_bool_on(attr_value(&e, "val").as_deref());
                    }
                    "rStyle" if in_rpr => {
                        if let Some(v) = attr_value(&e, "val") {
                            let lower = v.to_ascii_lowercase();
                            if lower.contains("strong") {
                                run_style.bold = true;
                            } else if lower.contains("emphasis") {
                                run_style.italic = true;
                            }
                        }
                    }
                    "t" if in_run => in_text = true,
                    "br" | "cr" if in_run => {
                        if let Some(p) = saved_para.as_mut() {
                            p.builder.append("\n", run_style, MAX_PARAGRAPH_CHARS);
                        }
                    }
                    "tab" if in_run => {
                        if let Some(p) = saved_para.as_mut() {
                            p.builder.append("\t", run_style, MAX_PARAGRAPH_CHARS);
                        }
                    }
                    "noBreakHyphen" if in_run => {
                        if let Some(p) = saved_para.as_mut() {
                            p.builder.append("\u{2011}", run_style, MAX_PARAGRAPH_CHARS);
                        }
                    }
                    "drawing" | "pict" if saved_para.is_some() => {
                        in_drawing = true;
                        pending_alt = None;
                    }
                    "docPr" if in_drawing => {
                        pending_alt = attr_value(&e, "descr")
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| attr_value(&e, "title").filter(|s| !s.trim().is_empty()))
                            .or_else(|| attr_value(&e, "name").filter(|s| !s.trim().is_empty()));
                    }
                    "blip" if in_drawing => {
                        if let Some(rid) = attr_value(&e, "embed") {
                            if let Some(rel) = rels.get(&rid) {
                                if !rel.external {
                                    if let Some(path) = resolve_rel_target("word", &rel.target) {
                                        if let Some(p) = saved_para.as_mut() {
                                            p.images.push(PendingImage {
                                                zip_path: path,
                                                alt: pending_alt.take(),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "imagedata" if in_drawing => {
                        if let Some(rid) = attr_value(&e, "id") {
                            if let Some(rel) = rels.get(&rid) {
                                if !rel.external {
                                    if let Some(path) = resolve_rel_target("word", &rel.target) {
                                        if let Some(p) = saved_para.as_mut() {
                                            p.images.push(PendingImage {
                                                zip_path: path,
                                                alt: pending_alt.take(),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::End(e) => {
                let local = e.local_name();
                let name = local.as_ref();
                depth = depth.saturating_sub(1);

                if skip_depth > 0 {
                    if matches!(name, "Fallback" | "del" | "instrText") {
                        skip_depth -= 1;
                    }
                    continue;
                }

                match name {
                    "body" => in_body = false,
                    "t" => in_text = false,
                    "rPr" => in_rpr = false,
                    "r" => {
                        in_run = false;
                        in_rpr = false;
                        in_text = false;
                        run_style = RunStyle::default();
                    }
                    "pPr" => in_ppr = false,
                    "drawing" | "pict" => {
                        in_drawing = false;
                        pending_alt = None;
                    }
                    "hyperlink" => {
                        if let Some(p) = saved_para.as_mut() {
                            if let Some((start, url)) = p.links.pop() {
                                p.builder.add_link_span(start, url);
                            }
                        }
                    }
                    "p" if !in_drawing => {
                        if let Some(mut para) = saved_para.take() {
                            // Close any unclosed hyperlink spans safely.
                            while let Some((start, url)) = para.links.pop() {
                                para.builder.add_link_span(start, url);
                            }
                            if para.builder.truncated {
                                ctx.warn("One or more very long paragraphs were truncated.");
                            }
                            if let Some(tbl) = table_stack.last_mut() {
                                if tbl.in_cell {
                                    append_cell_paragraph(&mut tbl.current_cell_text, &para.builder.text);
                                }
                                deferred_table_images.extend(para.images);
                            } else {
                                let (style, heading_level, prefix) = resolve_docx_para_style(
                                    &para,
                                    &styles,
                                    &numbering,
                                    &mut list_counters,
                                );
                                if !para.builder.is_empty() && !para.builder.text.trim().is_empty() {
                                    if let Some(pref) = prefix {
                                        para.builder.prepend_prefix(&pref);
                                    }
                                    if let Some(block) =
                                        para.builder.into_text_block(style, heading_level)
                                    {
                                        ctx.push_block(&mut blocks, block);
                                    }
                                }
                                for img in para.images {
                                    if blocks.len() >= MAX_BLOCKS {
                                        break;
                                    }
                                    if let Some(block) =
                                        load_image_block(archive, &img.zip_path, img.alt, ctx)
                                    {
                                        ctx.push_block(&mut blocks, block);
                                    }
                                }
                            }
                        }
                    }
                    "tc" => {
                        if let Some(tbl) = table_stack.last_mut() {
                            tbl.finish_cell(ctx);
                        }
                    }
                    "tr" => {
                        if let Some(tbl) = table_stack.last_mut() {
                            tbl.finish_row(ctx);
                        }
                    }
                    "tbl" => {
                        if let Some(mut tbl) = table_stack.pop() {
                            if table_stack.is_empty() {
                                tbl.finish_row(ctx);
                                if let Some(block) = tbl.into_block() {
                                    ctx.push_block(&mut blocks, block);
                                }
                                for img in deferred_table_images.drain(..) {
                                    if blocks.len() >= MAX_BLOCKS {
                                        break;
                                    }
                                    if let Some(block) =
                                        load_image_block(archive, &img.zip_path, img.alt, ctx)
                                    {
                                        ctx.push_block(&mut blocks, block);
                                    }
                                }
                            } else if let Some(parent) = table_stack.last_mut() {
                                // Flatten nested table text cleanly into the outer cell.
                                tbl.finish_row(ctx);
                                for row in tbl.header_rows.into_iter().chain(tbl.body_rows) {
                                    append_cell_paragraph(
                                        &mut parent.current_cell_text,
                                        &row.join(" | "),
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(t) if in_text && skip_depth == 0 => {
                if let Some(p) = saved_para.as_mut() {
                    p.builder.append(&t.xml10_content(), run_style, MAX_PARAGRAPH_CHARS);
                }
            }
            Event::CData(c) if in_text && skip_depth == 0 => {
                if let Some(p) = saved_para.as_mut() {
                    p.builder.append(&c.xml10_content(), run_style, MAX_PARAGRAPH_CHARS);
                }
            }
            Event::GeneralRef(r) if in_text && skip_depth == 0 => {
                if let Some(p) = saved_para.as_mut() {
                    let s = resolve_general_ref(&r);
                    p.builder.append(&s, run_style, MAX_PARAGRAPH_CHARS);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    // Flush any dangling table if document XML ended slightly abruptly.
    while let Some(mut tbl) = table_stack.pop() {
        tbl.finish_row(ctx);
        if table_stack.is_empty() {
            if let Some(block) = tbl.into_block() {
                ctx.push_block(&mut blocks, block);
            }
        }
    }

    Ok((doc_title, blocks))
}

fn parse_docx_rels(xml: &str) -> HashMap<String, DocxRel> {
    let mut map = HashMap::new();
    let mut reader = make_xml_reader(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "Relationship" => {
                let Some(id) = attr_value(&e, "Id") else {
                    continue;
                };
                let Some(target) = attr_value(&e, "Target") else {
                    continue;
                };
                let external = attr_value(&e, "TargetMode")
                    .is_some_and(|m| m.eq_ignore_ascii_case("external"));
                map.insert(id, DocxRel { target, external });
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    map
}

fn parse_docx_styles(xml: &str) -> HashMap<String, DocxStyleInfo> {
    let mut styles = HashMap::new();
    let mut reader = make_xml_reader(xml);
    let mut current_id: Option<String> = None;
    let mut current = DocxStyleInfo::default();
    let mut in_ppr = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "style" => {
                    let is_para = attr_value(&e, "type")
                        .is_none_or(|t| t.eq_ignore_ascii_case("paragraph"));
                    if is_para {
                        current_id = attr_value(&e, "styleId");
                        current = DocxStyleInfo::default();
                    }
                }
                "name" if current_id.is_some() => {
                    current.name = attr_value(&e, "val");
                }
                "basedOn" if current_id.is_some() => {
                    current.based_on = attr_value(&e, "val");
                }
                "pPr" if current_id.is_some() => in_ppr = true,
                "numId" if in_ppr => {
                    if let Some(v) = attr_value(&e, "val") {
                        if v != "0" {
                            current.is_list = true;
                            current.num_id = Some(v);
                        }
                    }
                }
                "outlineLvl" if in_ppr => {
                    if let Some(v) = attr_value(&e, "val").and_then(|s| s.parse::<u8>().ok()) {
                        if v <= 5 {
                            current.outline_lvl = Some(v + 1);
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "pPr" => in_ppr = false,
                "style" => {
                    if let Some(id) = current_id.take() {
                        styles.insert(id.to_ascii_lowercase(), current.clone());
                    }
                    in_ppr = false;
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    styles
}

fn parse_docx_numbering(xml: &str) -> HashMap<(String, usize), bool> {
    let mut abstract_fmts: HashMap<(String, usize), bool> = HashMap::new();
    let mut num_to_abstract: HashMap<String, String> = HashMap::new();
    let mut reader = make_xml_reader(xml);
    let mut cur_abs: Option<String> = None;
    let mut cur_ilvl: Option<usize> = None;
    let mut cur_num: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "abstractNum" => cur_abs = attr_value(&e, "abstractNumId"),
                "lvl" if cur_abs.is_some() => {
                    cur_ilvl = attr_value(&e, "ilvl").and_then(|v| v.parse::<usize>().ok());
                }
                "numFmt" if cur_abs.is_some() => {
                    if let (Some(abs), Some(ilvl), Some(fmt)) =
                        (cur_abs.as_ref(), cur_ilvl, attr_value(&e, "val"))
                    {
                        let ordered = !fmt.eq_ignore_ascii_case("bullet")
                            && !fmt.eq_ignore_ascii_case("none");
                        abstract_fmts.insert((abs.clone(), ilvl), ordered);
                    }
                }
                "num" => cur_num = attr_value(&e, "numId"),
                "abstractNumId" if cur_num.is_some() => {
                    if let (Some(num_id), Some(abs_id)) = (cur_num.as_ref(), attr_value(&e, "val")) {
                        num_to_abstract.insert(num_id.clone(), abs_id);
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "lvl" => cur_ilvl = None,
                "abstractNum" => {
                    cur_abs = None;
                    cur_ilvl = None;
                }
                "num" => cur_num = None,
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    let mut out = HashMap::new();
    for (num_id, abs_id) in num_to_abstract {
        for ((a_id, ilvl), ordered) in &abstract_fmts {
            if a_id == &abs_id {
                out.insert((num_id.clone(), *ilvl), *ordered);
            }
        }
    }
    out
}

fn classify_style_name(name: &str) -> (Option<TextStyle>, Option<u8>) {
    let lower = name.trim().to_ascii_lowercase().replace(' ', "");
    if lower == "title" {
        return (Some(TextStyle::Heading), Some(1));
    }
    if lower == "subtitle" {
        return (Some(TextStyle::Heading), Some(2));
    }
    for prefix in ["heading", "head"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if let Ok(lvl) = rest.parse::<u8>() {
                if (1..=6).contains(&lvl) {
                    return (Some(TextStyle::Heading), Some(lvl));
                }
            }
        }
    }
    if lower.contains("listparagraph") || lower.contains("listbullet") || lower.contains("listnumber") {
        return (Some(TextStyle::ListItem), None);
    }
    if lower.contains("quote") {
        return (Some(TextStyle::Quote), None);
    }
    if lower == "code" || lower.contains("preformatted") || lower.contains("monospace") {
        return (Some(TextStyle::Code), None);
    }
    (None, None)
}

fn resolve_docx_para_style(
    para: &DocxParaState,
    styles: &HashMap<String, DocxStyleInfo>,
    numbering: &HashMap<(String, usize), bool>,
    counters: &mut HashMap<(String, usize), u32>,
) -> (TextStyle, u8, Option<String>) {
    let mut heading_level = para.heading_level;
    let mut text_style: Option<TextStyle> = None;
    let mut effective_num_id = para.num_id.clone();

    if let Some(sid) = para.style_id.as_deref() {
        let (st, hl) = classify_style_name(sid);
        if text_style.is_none() {
            text_style = st;
        }
        if heading_level.is_none() {
            heading_level = hl;
        }
        let mut cursor = Some(sid.to_ascii_lowercase());
        let mut guard = 0usize;
        while let Some(key) = cursor.take() {
            if guard >= 16 {
                break;
            }
            guard += 1;
            if let Some(info) = styles.get(&key) {
                if let Some(name) = info.name.as_deref() {
                    let (st, hl) = classify_style_name(name);
                    if text_style.is_none() {
                        text_style = st;
                    }
                    if heading_level.is_none() {
                        heading_level = hl;
                    }
                }
                if heading_level.is_none() {
                    heading_level = info.outline_lvl;
                }
                if effective_num_id.is_none() && info.is_list {
                    effective_num_id = info.num_id.clone();
                    if text_style.is_none() {
                        text_style = Some(TextStyle::ListItem);
                    }
                }
                cursor = info.based_on.as_deref().map(|b| b.to_ascii_lowercase());
            }
        }
    }

    if let Some(lvl) = heading_level {
        return (TextStyle::Heading, lvl.clamp(1, 6), None);
    }

    if let Some(num_id) = effective_num_id {
        let indent = "  ".repeat(para.ilvl.min(6));
        let is_ordered = numbering
            .get(&(num_id.clone(), para.ilvl))
            .copied()
            .unwrap_or(false);
        let prefix = if is_ordered {
            let entry = counters.entry((num_id, para.ilvl)).or_insert(0);
            *entry = entry.saturating_add(1);
            format!("{indent}{}. ", *entry)
        } else {
            format!("{indent}\u{2022} ")
        };
        return (TextStyle::ListItem, 0, Some(prefix));
    }

    if text_style == Some(TextStyle::ListItem) {
        let indent = "  ".repeat(para.ilvl.min(6));
        return (TextStyle::ListItem, 0, Some(format!("{indent}\u{2022} ")));
    }

    (text_style.unwrap_or(TextStyle::Plain), 0, None)
}

// ---------------------------------------------------------------------------
// ODT parser
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct OdtStyleDef {
    parent: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
}

struct OdtListState {
    ordered: bool,
    counter: u32,
}

struct OdtParaState {
    style: TextStyle,
    heading_level: u8,
    prefix: Option<String>,
    builder: TextBuilder,
    style_stack: Vec<RunStyle>,
    links: Vec<(u32, String)>,
}

impl OdtParaState {
    fn new(style: TextStyle, heading_level: u8, prefix: Option<String>, base_run: RunStyle) -> Self {
        Self {
            style,
            heading_level,
            prefix,
            builder: TextBuilder::default(),
            style_stack: vec![base_run],
            links: Vec::new(),
        }
    }

    fn current_run_style(&self) -> RunStyle {
        self.style_stack.last().copied().unwrap_or_default()
    }
}

fn parse_odt<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    ctx: &mut ParseContext,
) -> Result<(Option<String>, Vec<ContentBlock>), DocError> {
    let content_xml = read_required_xml(archive, "content.xml")?;
    let doc_title = read_optional_xml(archive, "meta.xml", MAX_META_XML_BYTES)
        .and_then(|xml| extract_dc_title(&xml));

    let mut styles: HashMap<String, OdtStyleDef> = HashMap::new();
    let mut list_styles: HashMap<(String, usize), bool> = HashMap::new();
    if let Some(styles_xml) = read_optional_xml(archive, "styles.xml", MAX_STYLES_XML_BYTES) {
        parse_odt_styles(&styles_xml, &mut styles, &mut list_styles);
    }
    parse_odt_styles(&content_xml, &mut styles, &mut list_styles);

    let mut reader = make_xml_reader(&content_xml);
    let mut blocks = Vec::new();
    let mut depth: usize = 0;
    let mut in_body = false;
    let mut in_body_text = false;
    let mut body_text_depth: usize = 0;
    let mut skip_depth: usize = 0;
    let mut para: Option<OdtParaState> = None;
    let mut list_stack: Vec<OdtListState> = Vec::new();
    let mut pending_list_item_prefix = false;
    let mut table_stack: Vec<TableBuilder> = Vec::new();
    let mut in_frame = false;
    let mut frame_alt: Option<String> = None;
    let mut frame_image_emitted = false;
    let mut in_svg_desc = false;
    let mut svg_desc_buf = String::new();
    let mut pending_frame_images: Vec<PendingImage> = Vec::new();

    loop {
        let event = reader.read_event().map_err(|e| DocError::DamagedFile {
            detail: format!("Malformed XML in content.xml: {e}"),
        })?;
        match event {
            Event::Start(e) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(DocError::DamagedFile {
                        detail: "XML nesting depth exceeds safety limit.".into(),
                    });
                }
                let local = e.local_name();
                let name = local.as_ref();

                if skip_depth > 0 {
                    if name == "annotation" {
                        skip_depth += 1;
                    }
                    continue;
                }
                if name == "annotation" {
                    skip_depth = 1;
                    continue;
                }

                match name {
                    "body" => in_body = true,
                    "text" if in_body && !in_body_text => {
                        in_body_text = true;
                        body_text_depth = 1;
                    }
                    "text" if in_body_text => {
                        body_text_depth += 1;
                    }
                    _ if !in_body_text => {}
                    "list" => {
                        let style_name = attr_value(&e, "style-name").unwrap_or_default();
                        let level = list_stack.len() + 1;
                        let ordered = list_styles
                            .get(&(style_name, level))
                            .copied()
                            .unwrap_or(false);
                        list_stack.push(OdtListState {
                            ordered,
                            counter: 0,
                        });
                    }
                    "list-item" => {
                        if let Some(top) = list_stack.last_mut() {
                            top.counter = top.counter.saturating_add(1);
                            pending_list_item_prefix = true;
                        }
                    }
                    "table" => {
                        if table_stack.len() < 8 {
                            table_stack.push(TableBuilder::new());
                        }
                    }
                    "table-header-rows" => {
                        if let Some(tbl) = table_stack.last_mut() {
                            tbl.in_header_section = true;
                        }
                    }
                    "table-row" => {
                        if let Some(tbl) = table_stack.last_mut() {
                            let repeat = attr_value(&e, "number-rows-repeated")
                                .and_then(|v| v.parse::<u64>().ok())
                                .unwrap_or(1)
                                .max(1);
                            tbl.start_row(repeat);
                        }
                    }
                    "table-cell" => {
                        if let Some(tbl) = table_stack.last_mut() {
                            let repeat = attr_value(&e, "number-columns-repeated")
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(1)
                                .max(1);
                            tbl.start_cell(repeat);
                        }
                    }
                    "h" => {
                        let level = attr_value(&e, "outline-level")
                            .and_then(|v| v.parse::<u8>().ok())
                            .unwrap_or(1)
                            .clamp(1, 6);
                        let style_name = attr_value(&e, "style-name");
                        let base_run = style_name
                            .as_deref()
                            .map(|n| resolve_odt_run_style(n, &styles))
                            .unwrap_or_default();
                        para = Some(OdtParaState::new(TextStyle::Heading, level, None, base_run));
                    }
                    "p" => {
                        let style_name = attr_value(&e, "style-name");
                        let base_run = style_name
                            .as_deref()
                            .map(|n| resolve_odt_run_style(n, &styles))
                            .unwrap_or_default();
                        let (style, prefix) = if pending_list_item_prefix && !list_stack.is_empty() {
                            pending_list_item_prefix = false;
                            let indent = "  ".repeat(list_stack.len().saturating_sub(1).min(6));
                            let p = if let Some(top) = list_stack.last() {
                                if top.ordered {
                                    format!("{indent}{}. ", top.counter)
                                } else {
                                    format!("{indent}\u{2022} ")
                                }
                            } else {
                                format!("{indent}\u{2022} ")
                            };
                            (TextStyle::ListItem, Some(p))
                        } else if let Some(sn) = style_name.as_deref() {
                            let lower = sn.to_ascii_lowercase();
                            if lower.contains("quote") {
                                (TextStyle::Quote, None)
                            } else if lower.contains("preformatted") || lower.contains("code") {
                                (TextStyle::Code, None)
                            } else {
                                (TextStyle::Plain, None)
                            }
                        } else {
                            (TextStyle::Plain, None)
                        };
                        para = Some(OdtParaState::new(style, 0, prefix, base_run));
                    }
                    "span" => {
                        if let Some(p) = para.as_mut() {
                            let parent = p.current_run_style();
                            let merged = attr_value(&e, "style-name")
                                .map(|sn| merge_odt_run_style(parent, &sn, &styles))
                                .unwrap_or(parent);
                            p.style_stack.push(merged);
                        }
                    }
                    "a" => {
                        if let Some(p) = para.as_mut() {
                            if let Some(href) = attr_value(&e, "href").and_then(|h| sanitize_hyperlink(&h)) {
                                p.links.push((p.builder.utf16_len, href));
                            }
                        }
                    }
                    "s" => {
                        if let Some(p) = para.as_mut() {
                            let count = attr_value(&e, "c")
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(1)
                                .clamp(1, MAX_SPACE_RUN);
                            let spaces = " ".repeat(count);
                            p.builder.append(&spaces, p.current_run_style(), MAX_PARAGRAPH_CHARS);
                        }
                    }
                    "tab" => {
                        if let Some(p) = para.as_mut() {
                            p.builder.append("\t", p.current_run_style(), MAX_PARAGRAPH_CHARS);
                        }
                    }
                    "line-break" => {
                        if let Some(p) = para.as_mut() {
                            p.builder.append("\n", p.current_run_style(), MAX_PARAGRAPH_CHARS);
                        }
                    }
                    "frame" => {
                        in_frame = true;
                        frame_alt = attr_value(&e, "name").filter(|s| !s.trim().is_empty());
                        frame_image_emitted = false;
                    }
                    "desc" | "title" if in_frame => {
                        in_svg_desc = true;
                        svg_desc_buf.clear();
                    }
                    "image" if in_frame && !frame_image_emitted => {
                        if let Some(href) = attr_value(&e, "href") {
                            if let Some(zip_path) = sanitize_odt_image_href(&href) {
                                frame_image_emitted = true;
                                pending_frame_images.push(PendingImage {
                                    zip_path,
                                    alt: frame_alt.clone(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::End(e) => {
                let local = e.local_name();
                let name = local.as_ref();
                depth = depth.saturating_sub(1);

                if skip_depth > 0 {
                    if name == "annotation" {
                        skip_depth -= 1;
                    }
                    continue;
                }
                if !in_body_text {
                    if name == "body" {
                        in_body = false;
                    }
                    continue;
                }

                match name {
                    "text" => {
                        body_text_depth = body_text_depth.saturating_sub(1);
                        if body_text_depth == 0 {
                            in_body_text = false;
                        }
                    }
                    "span" => {
                        if let Some(p) = para.as_mut() {
                            if p.style_stack.len() > 1 {
                                p.style_stack.pop();
                            }
                        }
                    }
                    "a" => {
                        if let Some(p) = para.as_mut() {
                            if let Some((start, url)) = p.links.pop() {
                                p.builder.add_link_span(start, url);
                            }
                        }
                    }
                    "h" | "p" => {
                        if let Some(mut p) = para.take() {
                            while let Some((start, url)) = p.links.pop() {
                                p.builder.add_link_span(start, url);
                            }
                            if p.builder.truncated {
                                ctx.warn("One or more very long paragraphs were truncated.");
                            }
                            if let Some(tbl) = table_stack.last_mut() {
                                if tbl.in_cell {
                                    append_cell_paragraph(&mut tbl.current_cell_text, &p.builder.text);
                                }
                            } else if !p.builder.text.trim().is_empty() {
                                if let Some(pref) = p.prefix.as_deref() {
                                    p.builder.prepend_prefix(pref);
                                }
                                if let Some(block) = p.builder.into_text_block(p.style, p.heading_level) {
                                    ctx.push_block(&mut blocks, block);
                                }
                            }
                            if table_stack.is_empty() {
                                for img in pending_frame_images.drain(..) {
                                    if blocks.len() >= MAX_BLOCKS {
                                        break;
                                    }
                                    if let Some(block) =
                                        load_image_block(archive, &img.zip_path, img.alt, ctx)
                                    {
                                        ctx.push_block(&mut blocks, block);
                                    }
                                }
                            }
                        }
                    }
                    "desc" | "title" if in_svg_desc => {
                        in_svg_desc = false;
                        let desc = svg_desc_buf.trim();
                        if !desc.is_empty() {
                            frame_alt = Some(desc.to_string());
                            if let Some(last) = pending_frame_images.last_mut() {
                                last.alt = frame_alt.clone();
                            }
                        }
                    }
                    "frame" => {
                        in_frame = false;
                        in_svg_desc = false;
                        frame_alt = None;
                        frame_image_emitted = false;
                        if para.is_none() && table_stack.is_empty() {
                            for img in pending_frame_images.drain(..) {
                                if blocks.len() >= MAX_BLOCKS {
                                    break;
                                }
                                if let Some(block) =
                                    load_image_block(archive, &img.zip_path, img.alt, ctx)
                                {
                                    ctx.push_block(&mut blocks, block);
                                }
                            }
                        }
                    }
                    "list-item" => {
                        pending_list_item_prefix = false;
                    }
                    "list" => {
                        list_stack.pop();
                    }
                    "table-cell" => {
                        if let Some(tbl) = table_stack.last_mut() {
                            tbl.finish_cell(ctx);
                        }
                    }
                    "table-row" => {
                        if let Some(tbl) = table_stack.last_mut() {
                            tbl.finish_row(ctx);
                        }
                    }
                    "table-header-rows" => {
                        if let Some(tbl) = table_stack.last_mut() {
                            tbl.in_header_section = false;
                        }
                    }
                    "table" => {
                        if let Some(mut tbl) = table_stack.pop() {
                            if table_stack.is_empty() {
                                tbl.finish_row(ctx);
                                if let Some(block) = tbl.into_block() {
                                    ctx.push_block(&mut blocks, block);
                                }
                                for img in pending_frame_images.drain(..) {
                                    if blocks.len() >= MAX_BLOCKS {
                                        break;
                                    }
                                    if let Some(block) =
                                        load_image_block(archive, &img.zip_path, img.alt, ctx)
                                    {
                                        ctx.push_block(&mut blocks, block);
                                    }
                                }
                            } else if let Some(parent) = table_stack.last_mut() {
                                tbl.finish_row(ctx);
                                for row in tbl.header_rows.into_iter().chain(tbl.body_rows) {
                                    append_cell_paragraph(
                                        &mut parent.current_cell_text,
                                        &row.join(" | "),
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(t) if skip_depth == 0 => {
                if in_svg_desc {
                    svg_desc_buf.push_str(&t.xml10_content());
                } else if let Some(p) = para.as_mut() {
                    let s = t.xml10_content();
                    p.builder.append(&s, p.current_run_style(), MAX_PARAGRAPH_CHARS);
                }
            }
            Event::CData(c) if skip_depth == 0 => {
                if in_svg_desc {
                    svg_desc_buf.push_str(&c.xml10_content());
                } else if let Some(p) = para.as_mut() {
                    let s = c.xml10_content();
                    p.builder.append(&s, p.current_run_style(), MAX_PARAGRAPH_CHARS);
                }
            }
            Event::GeneralRef(r) if skip_depth == 0 => {
                let s = resolve_general_ref(&r);
                if in_svg_desc {
                    svg_desc_buf.push_str(&s);
                } else if let Some(p) = para.as_mut() {
                    p.builder.append(&s, p.current_run_style(), MAX_PARAGRAPH_CHARS);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    while let Some(mut tbl) = table_stack.pop() {
        tbl.finish_row(ctx);
        if table_stack.is_empty() {
            if let Some(block) = tbl.into_block() {
                ctx.push_block(&mut blocks, block);
            }
        }
    }

    Ok((doc_title, blocks))
}

fn sanitize_odt_image_href(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Reject external schemes like http:, https:, file:, data:, etc.
    if trimmed.contains(':') {
        return None;
    }
    sanitize_zip_path(trimmed.trim_start_matches("./"))
}

fn parse_odt_styles(
    xml: &str,
    styles: &mut HashMap<String, OdtStyleDef>,
    list_styles: &mut HashMap<(String, usize), bool>,
) {
    let mut reader = make_xml_reader(xml);
    let mut cur_style_name: Option<String> = None;
    let mut cur_style = OdtStyleDef::default();
    let mut cur_list_name: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "style" => {
                    cur_style_name = attr_value(&e, "name");
                    cur_style = OdtStyleDef {
                        parent: attr_value(&e, "parent-style-name"),
                        ..OdtStyleDef::default()
                    };
                }
                "text-properties" if cur_style_name.is_some() => {
                    if let Some(w) = attr_value(&e, "font-weight") {
                        let lower = w.to_ascii_lowercase();
                        if lower == "bold" || lower.parse::<u32>().is_ok_and(|n| n >= 600) {
                            cur_style.bold = Some(true);
                        } else if lower == "normal" || lower.parse::<u32>().is_ok_and(|n| n < 600) {
                            cur_style.bold = Some(false);
                        }
                    }
                    if let Some(st) = attr_value(&e, "font-style") {
                        let lower = st.to_ascii_lowercase();
                        if lower == "italic" || lower == "oblique" {
                            cur_style.italic = Some(true);
                        } else if lower == "normal" {
                            cur_style.italic = Some(false);
                        }
                    }
                    if let Some(u) = attr_value(&e, "text-underline-style") {
                        let lower = u.to_ascii_lowercase();
                        if lower == "none" || lower.is_empty() {
                            cur_style.underline = Some(false);
                        } else {
                            cur_style.underline = Some(true);
                        }
                    }
                }
                "list-style" => {
                    cur_list_name = attr_value(&e, "name");
                }
                "list-level-style-number" if cur_list_name.is_some() => {
                    if let Some(name) = cur_list_name.as_ref() {
                        let lvl = attr_value(&e, "level")
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(1);
                        list_styles.insert((name.clone(), lvl), true);
                    }
                }
                "list-level-style-bullet" if cur_list_name.is_some() => {
                    if let Some(name) = cur_list_name.as_ref() {
                        let lvl = attr_value(&e, "level")
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(1);
                        list_styles.insert((name.clone(), lvl), false);
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "style" => {
                    if let Some(name) = cur_style_name.take() {
                        styles.insert(name, cur_style.clone());
                    }
                }
                "list-style" => cur_list_name = None,
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

fn resolve_odt_run_style(name: &str, styles: &HashMap<String, OdtStyleDef>) -> RunStyle {
    merge_odt_run_style(RunStyle::default(), name, styles)
}

fn merge_odt_run_style(
    mut base: RunStyle,
    name: &str,
    styles: &HashMap<String, OdtStyleDef>,
) -> RunStyle {
    let mut chain = Vec::new();
    let mut cursor = Some(name);
    let mut guard = 0usize;
    while let Some(key) = cursor.take() {
        if guard >= 16 {
            break;
        }
        guard += 1;
        if let Some(def) = styles.get(key) {
            chain.push(def);
            cursor = def.parent.as_deref();
        }
    }
    for def in chain.into_iter().rev() {
        if let Some(b) = def.bold {
            base.bold = b;
        }
        if let Some(i) = def.italic {
            base.italic = i;
        }
        if let Some(u) = def.underline {
            base.underline = u;
        }
    }
    base
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    /// Minimal valid 1x1 PNG image.
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // signature
        0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', // IHDR
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, // 1x1
        0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE,
        0x00, 0x00, 0x00, 0x0C, b'I', b'D', b'A', b'T',
        0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00,
        0x18, 0xDD, 0x8D, 0xB0,
        0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            let opts =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for (name, data) in entries {
                writer.start_file(*name, opts).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn parses_docx_headings_utf16_emoji_spans_links_table_and_image() {
        let core_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties"
  xmlns:dc="http://purl.org/dc/elements/1.1/">
  <dc:title>DOCX Demo</dc:title>
</cp:coreProperties>"#;

        let rels_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.org" TargetMode="External"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/pixel.png"/>
  <Relationship Id="rIdBad" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="javascript:alert(1)" TargetMode="External"/>
</Relationships>"#;

        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
  xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
  xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
  xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing">
  <w:body>
    <w:p>
      <w:pPr><w:pStyle w:val="Heading1"/></w:pPr>
      <w:r><w:t>Main Title</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t xml:space="preserve">Hi 😀 </w:t></w:r>
      <w:r><w:rPr><w:b/><w:i/><w:u w:val="single"/></w:rPr><w:t>Bold</w:t></w:r>
      <w:r><w:t xml:space="preserve"> &amp; </w:t></w:r>
      <w:hyperlink r:id="rId1"><w:r><w:t>Docs</w:t></w:r></w:hyperlink>
      <w:hyperlink r:id="rIdBad"><w:r><w:t>Bad</w:t></w:r></w:hyperlink>
      <w:r><w:br/><w:tab/><w:t>End</w:t></w:r>
    </w:p>
    <w:p>
      <w:pPr><w:pStyle w:val="ListParagraph"/></w:pPr>
      <w:r><w:t>First item</w:t></w:r>
    </w:p>
    <w:tbl>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Col A</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Col B</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>1</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>2</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
    <w:p>
      <w:r>
        <w:drawing>
          <wp:docPr id="1" name="Picture 1" descr="Tiny dot"/>
          <a:blip r:embed="rId2"/>
        </w:drawing>
      </w:r>
    </w:p>
  </w:body>
</w:document>"#;

        let bytes = build_zip(&[
            ("docProps/core.xml", core_xml.as_bytes()),
            ("word/_rels/document.xml.rels", rels_xml.as_bytes()),
            ("word/document.xml", doc_xml.as_bytes()),
            ("word/media/pixel.png", TINY_PNG),
        ]);

        let reader = WordReader::from_bytes(&bytes, DocFormat::Docx, "fallback.docx".into())
            .expect("docx should parse cleanly");
        let meta = reader.metadata();
        assert_eq!(meta.title, "DOCX Demo");
        assert_eq!(meta.route, ViewerRoute::Document);
        assert_eq!(meta.total_items, 5);
        assert!(!meta.is_lossy);

        let win = reader.read_window(0, 10).unwrap();
        assert_eq!(win.blocks.len(), 5);

        match &win.blocks[0] {
            ContentBlock::Text {
                text,
                style,
                heading_level,
                ..
            } => {
                assert_eq!(text, "Main Title");
                assert_eq!(*style, TextStyle::Heading);
                assert_eq!(*heading_level, 1);
            }
            other => panic!("expected heading, got {other:?}"),
        }

        match &win.blocks[1] {
            ContentBlock::Text { text, spans, .. } => {
                assert_eq!(text, "Hi 😀 Bold & DocsBad\n\tEnd");
                // UTF-16: "Hi " (3) + "😀" (2) + " " (1) = 6; "Bold" = 4 -> 6..10
                assert!(spans.contains(&TextSpan {
                    start: 6,
                    end: 10,
                    kind: SpanKind::Bold,
                    url: None,
                }));
                assert!(spans.contains(&TextSpan {
                    start: 6,
                    end: 10,
                    kind: SpanKind::Italic,
                    url: None,
                }));
                assert!(spans.contains(&TextSpan {
                    start: 6,
                    end: 10,
                    kind: SpanKind::Underline,
                    url: None,
                }));
                // " & " = 3 -> 10 + 3 = 13; "Docs" = 4 -> 13..17
                assert!(spans.contains(&TextSpan {
                    start: 13,
                    end: 17,
                    kind: SpanKind::Link,
                    url: Some("https://example.org".into()),
                }));
                // javascript: scheme must be stripped
                assert!(!spans.iter().any(|s| s.url.as_deref().is_some_and(|u| u.starts_with("javascript:"))));
            }
            other => panic!("expected rich paragraph, got {other:?}"),
        }

        match &win.blocks[2] {
            ContentBlock::Text { text, style, .. } => {
                assert_eq!(*style, TextStyle::ListItem);
                assert_eq!(text, "\u{2022} First item");
            }
            other => panic!("expected list item, got {other:?}"),
        }

        match &win.blocks[3] {
            ContentBlock::Table { headers, rows } => {
                assert_eq!(headers, &vec!["Col A".to_string(), "Col B".to_string()]);
                assert_eq!(rows, &vec![vec!["1".to_string(), "2".to_string()]]);
            }
            other => panic!("expected table, got {other:?}"),
        }

        match &win.blocks[4] {
            ContentBlock::Image {
                mime_type,
                data,
                alt,
                width_px,
                height_px,
            } => {
                assert_eq!(mime_type, "image/png");
                assert_eq!(data.as_slice(), TINY_PNG);
                assert_eq!(alt.as_deref(), Some("Tiny dot"));
                assert_eq!(*width_px, Some(1));
                assert_eq!(*height_px, Some(1));
            }
            other => panic!("expected image, got {other:?}"),
        }
    }

    #[test]
    fn parses_odt_heading_list_table_repeated_cols_and_image() {
        let meta_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-meta xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
  xmlns:dc="http://purl.org/dc/elements/1.1/">
  <office:meta><dc:title>ODT Sample</dc:title></office:meta>
</office:document-meta>"#;

        let content_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content
  xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
  xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
  xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0"
  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
  xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
  xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
  xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0"
  xmlns:xlink="http://www.w3.org/1999/xlink">
  <office:automatic-styles>
    <style:style style:name="TBold" style:family="text">
      <style:text-properties fo:font-weight="bold"/>
    </style:style>
    <text:list-style style:name="LNum">
      <text:list-level-style-number text:level="1"/>
    </text:list-style>
  </office:automatic-styles>
  <office:body>
    <office:text>
      <text:h text:outline-level="2">Section Two</text:h>
      <text:p>Hello <text:span text:style-name="TBold">ODT</text:span> <text:a xlink:href="https://oasis.example">link</text:a></text:p>
      <text:list text:style-name="LNum">
        <text:list-item><text:p>Alpha</text:p></text:list-item>
        <text:list-item><text:p>Beta</text:p></text:list-item>
      </text:list>
      <table:table>
        <table:table-row>
          <table:table-cell><text:p>K</text:p></table:table-cell>
          <table:table-cell table:number-columns-repeated="2"><text:p>V</text:p></table:table-cell>
          <table:table-cell table:number-columns-repeated="1024"/>
        </table:table-row>
        <table:table-row>
          <table:table-cell><text:p>1</text:p></table:table-cell>
          <table:table-cell><text:p>2</text:p></table:table-cell>
          <table:table-cell><text:p>3</text:p></table:table-cell>
        </table:table-row>
      </table:table>
      <text:p><draw:frame draw:name="Logo"><draw:image xlink:href="Pictures/logo.png"/><svg:desc>ODT icon</svg:desc></draw:frame></text:p>
    </office:text>
  </office:body>
</office:document-content>"#;

        let bytes = build_zip(&[
            ("meta.xml", meta_xml.as_bytes()),
            ("content.xml", content_xml.as_bytes()),
            ("Pictures/logo.png", TINY_PNG),
        ]);

        let reader = WordReader::from_bytes(&bytes, DocFormat::Odt, "fallback.odt".into())
            .expect("odt should parse cleanly");
        assert_eq!(reader.metadata().title, "ODT Sample");
        assert_eq!(reader.metadata().total_items, 6);

        let win = reader.read_window(0, 10).unwrap();
        match &win.blocks[0] {
            ContentBlock::Text {
                text,
                style,
                heading_level,
                ..
            } => {
                assert_eq!(text, "Section Two");
                assert_eq!(*style, TextStyle::Heading);
                assert_eq!(*heading_level, 2);
            }
            other => panic!("expected heading, got {other:?}"),
        }
        match &win.blocks[1] {
            ContentBlock::Text { text, spans, .. } => {
                assert_eq!(text, "Hello ODT link");
                assert!(spans.iter().any(|s| s.kind == SpanKind::Bold && s.start == 6 && s.end == 9));
                assert!(spans.iter().any(|s| s.kind == SpanKind::Link && s.start == 10 && s.end == 14));
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
        match &win.blocks[2] {
            ContentBlock::Text { text, style, .. } => {
                assert_eq!(*style, TextStyle::ListItem);
                assert_eq!(text, "1. Alpha");
            }
            other => panic!("expected numbered list item 1, got {other:?}"),
        }
        match &win.blocks[3] {
            ContentBlock::Text { text, style, .. } => {
                assert_eq!(*style, TextStyle::ListItem);
                assert_eq!(text, "2. Beta");
            }
            other => panic!("expected numbered list item 2, got {other:?}"),
        }
        match &win.blocks[4] {
            ContentBlock::Table { headers, rows } => {
                assert_eq!(
                    headers,
                    &vec!["K".to_string(), "V".to_string(), "V".to_string()]
                );
                assert_eq!(
                    rows,
                    &vec![vec!["1".to_string(), "2".to_string(), "3".to_string()]]
                );
            }
            other => panic!("expected table with trimmed trailing empty repeats, got {other:?}"),
        }
        match &win.blocks[5] {
            ContentBlock::Image {
                mime_type,
                data,
                alt,
                ..
            } => {
                assert_eq!(mime_type, "image/png");
                assert_eq!(data.as_slice(), TINY_PNG);
                assert_eq!(alt.as_deref(), Some("ODT icon"));
            }
            other => panic!("expected odt image, got {other:?}"),
        }
    }

    #[test]
    fn rejects_corrupt_zip_missing_xml_and_malformed_xml() {
        let err = WordReader::from_bytes(b"not a zip archive", DocFormat::Docx, "bad.docx".into());
        match err {
            Err(DocError::DamagedFile { detail }) => {
                assert_eq!(detail, "This document archive appears incomplete or damaged.");
                assert!(!detail.to_ascii_lowercase().contains("eocd"));
            }
            _ => panic!("expected DamagedFile for corrupt zip"),
        }

        let missing_docx = build_zip(&[("word/other.xml", b"<root/>")]);
        let err = WordReader::from_bytes(&missing_docx, DocFormat::Docx, "empty.docx".into());
        assert!(matches!(err, Err(DocError::DamagedFile { .. })));

        let missing_odt = build_zip(&[("meta.xml", b"<root/>")]);
        let err = WordReader::from_bytes(&missing_odt, DocFormat::Odt, "empty.odt".into());
        assert!(matches!(err, Err(DocError::DamagedFile { .. })));

        let bad_xml = build_zip(&[("word/document.xml", b"<w:document><w:body></w:wrong>")]);
        let err = WordReader::from_bytes(&bad_xml, DocFormat::Docx, "broken.docx".into());
        assert!(matches!(err, Err(DocError::DamagedFile { .. })));
    }

    #[test]
    fn rejects_path_traversal_and_external_targets() {
        assert_eq!(sanitize_zip_path("../etc/passwd"), None);
        assert_eq!(sanitize_zip_path("word/%2e%2e/secret"), None);
        assert_eq!(sanitize_zip_path("word\\media\\a.png"), None);
        assert_eq!(resolve_rel_target("word", "../../etc/passwd"), None);
        assert_eq!(
            resolve_rel_target("word", "media/image1.png").as_deref(),
            Some("word/media/image1.png")
        );
        assert_eq!(
            resolve_rel_target("word", "/word/media/image1.png").as_deref(),
            Some("word/media/image1.png")
        );
        assert_eq!(sanitize_odt_image_href("https://example.com/a.png"), None);
        assert_eq!(sanitize_odt_image_href("../secret.png"), None);
        assert_eq!(
            sanitize_odt_image_href("./Pictures/a.png").as_deref(),
            Some("Pictures/a.png")
        );
    }
}
