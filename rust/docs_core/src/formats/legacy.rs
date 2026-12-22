use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use cfb::CompoundFile;
use encoding_rs::{Encoding, UTF_16LE, WINDOWS_1252};

use crate::formats::FormatReader;
use crate::model::{
    ContentBlock, DocError, DocFormat, DocMetadata, DocWindow, SpanKind, TextSpan, TextStyle,
    ViewerRoute,
};

const MAX_LEGACY_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RTF_INPUT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_OLE_STREAM_BYTES: u64 = 32 * 1024 * 1024;
const MAX_DECODED_CHARS: usize = 2 * 1024 * 1024;
const MAX_BLOCKS: usize = 20_000;
const MAX_SLIDES: usize = 500;
const MAX_RTF_DEPTH: usize = 128;
const MAX_PPT_DEPTH: usize = 64;
const MAX_PPT_RECORDS: usize = 200_000;
const MAX_DOC_PIECE_COUNT: usize = 65_536;
const MAX_LINE_CHARS: usize = 8 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempGuard(Option<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn ensure_seekable_file(
    mut file: File,
    fallback_cache_dir: Option<&str>,
    tag: &str,
) -> Result<(File, u64, TempGuard), DocError> {
    let mut temp_guard = TempGuard(None);
    let file_size = match file.seek(SeekFrom::End(0)) {
        Ok(size) => {
            if size > MAX_LEGACY_FILE_BYTES {
                return Err(DocError::UnsupportedFormat {
                    detail: format!(
                        "This file ({:.1} MB) exceeds the {} MB limit for legacy formats.",
                        size as f64 / (1024.0 * 1024.0),
                        MAX_LEGACY_FILE_BYTES / (1024 * 1024)
                    ),
                });
            }
            file.seek(SeekFrom::Start(0))
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            size
        }
        Err(_) => {
            let cache_dir = fallback_cache_dir.ok_or_else(|| DocError::Io {
                detail: "File stream is not seekable and no cache directory was provided.".into(),
            })?;
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_path = PathBuf::from(cache_dir)
                .join(format!("docsview_{tag}_{}_{}.tmp", std::process::id(), id));
            let mut tmp = File::create(&tmp_path)
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            let mut limited = file.take(MAX_LEGACY_FILE_BYTES + 1);
            let copied = io::copy(&mut limited, &mut tmp).map_err(|e| DocError::Io {
                detail: e.to_string(),
            })?;
            if copied > MAX_LEGACY_FILE_BYTES {
                drop(tmp);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(DocError::UnsupportedFormat {
                    detail: format!(
                        "This file exceeds the {} MB limit for legacy formats.",
                        MAX_LEGACY_FILE_BYTES / (1024 * 1024)
                    ),
                });
            }
            drop(tmp);
            file = File::open(&tmp_path)
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            temp_guard = TempGuard(Some(tmp_path));
            copied
        }
    };
    Ok((file, file_size, temp_guard))
}

fn read_capped<R: Read>(mut reader: R, limit: u64) -> Result<(Vec<u8>, bool), DocError> {
    let mut buf = Vec::new();
    let mut limited = (&mut reader).take(limit.saturating_add(1));
    limited
        .read_to_end(&mut buf)
        .map_err(|e| DocError::DamagedFile {
            detail: format!("Failed to read document stream: {e}"),
        })?;
    if buf.len() as u64 > limit {
        buf.truncate(limit as usize);
        Ok((buf, true))
    } else {
        Ok((buf, false))
    }
}

fn slice_window(blocks: &[ContentBlock], start_index: u64, count: u32) -> DocWindow {
    let total = blocks.len() as u64;
    if start_index >= total || count == 0 {
        return DocWindow {
            start_index,
            total_count: total,
            blocks: Vec::new(),
        };
    }
    let s = start_index as usize;
    let e = s.saturating_add(count as usize).min(blocks.len());
    DocWindow {
        start_index,
        total_count: total,
        blocks: blocks[s..e].to_vec(),
    }
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let slice = bytes.get(offset..end)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = bytes.get(offset..end)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn find_root_stream_path<F>(comp: &CompoundFile<F>, target_name: &str) -> Option<PathBuf> {
    let exact = PathBuf::from(format!("/{target_name}"));
    if comp.is_stream(&exact) {
        return Some(exact);
    }
    for entry in comp.read_root_storage() {
        if entry.is_stream() && entry.name().eq_ignore_ascii_case(target_name) {
            return Some(entry.path().to_path_buf());
        }
    }
    None
}

fn has_ole_encryption<F>(comp: &CompoundFile<F>) -> bool {
    find_root_stream_path(comp, "EncryptedPackage").is_some()
        || find_root_stream_path(comp, "EncryptionInfo").is_some()
}

fn text_to_blocks(text: &str, max_blocks: usize) -> (Vec<ContentBlock>, bool) {
    let mut blocks = Vec::new();
    let mut truncated = false;
    let mut consecutive_empty = 0usize;
    let mut line_number: u64 = 1;

    for raw_line in text.split('\n') {
        let trimmed_end = raw_line.trim_end();
        if trimmed_end.is_empty() {
            if blocks.is_empty() || consecutive_empty >= 1 {
                continue;
            }
            consecutive_empty += 1;
            blocks.push(ContentBlock::Text {
                text: String::new(),
                style: TextStyle::Plain,
                heading_level: 0,
                line_number: Some(line_number),
                spans: Vec::new(),
            });
            line_number += 1;
        } else {
            consecutive_empty = 0;
            if trimmed_end.chars().count() <= MAX_LINE_CHARS {
                blocks.push(ContentBlock::Text {
                    text: trimmed_end.to_string(),
                    style: TextStyle::Plain,
                    heading_level: 0,
                    line_number: Some(line_number),
                    spans: Vec::new(),
                });
                line_number += 1;
            } else {
                // Split extremely long paragraphs so Android TextView layout stays responsive.
                let mut chunk = String::new();
                let mut count = 0usize;
                for ch in trimmed_end.chars() {
                    chunk.push(ch);
                    count += 1;
                    if count >= MAX_LINE_CHARS {
                        blocks.push(ContentBlock::Text {
                            text: std::mem::take(&mut chunk),
                            style: TextStyle::Plain,
                            heading_level: 0,
                            line_number: Some(line_number),
                            spans: Vec::new(),
                        });
                        line_number += 1;
                        count = 0;
                        if blocks.len() >= max_blocks {
                            truncated = true;
                            break;
                        }
                    }
                }
                if !chunk.is_empty() && blocks.len() < max_blocks {
                    blocks.push(ContentBlock::Text {
                        text: chunk,
                        style: TextStyle::Plain,
                        heading_level: 0,
                        line_number: Some(line_number),
                        spans: Vec::new(),
                    });
                    line_number += 1;
                }
            }
        }
        if blocks.len() >= max_blocks {
            truncated = true;
            break;
        }
    }

    while matches!(blocks.last(), Some(ContentBlock::Text { text, .. }) if text.is_empty()) {
        blocks.pop();
    }

    (blocks, truncated)
}

// ===========================================================================
// RTF Reader (pure-Rust tokenizer, zero extra crate dependencies)
// ===========================================================================

pub struct RtfReader {
    title: String,
    file_size: u64,
    encoding_label: String,
    blocks: Vec<ContentBlock>,
    is_lossy: bool,
    warning: Option<String>,
}

impl RtfReader {
    pub fn open(
        file: File,
        title: String,
        fallback_cache_dir: Option<&str>,
    ) -> Result<Self, DocError> {
        let (file, file_size, _guard) = ensure_seekable_file(file, fallback_cache_dir, "rtf")?;
        let (bytes, input_truncated) = read_capped(file, MAX_RTF_INPUT_BYTES)?;
        let mut reader = Self::from_bytes(&bytes, title, file_size)?;
        if input_truncated {
            reader.is_lossy = true;
            reader.warning = Some(format!(
                "RTF file exceeds {} MB; showing the first {} MB of simplified text.",
                MAX_RTF_INPUT_BYTES / (1024 * 1024),
                MAX_RTF_INPUT_BYTES / (1024 * 1024)
            ));
        }
        Ok(reader)
    }

    pub fn from_bytes(bytes: &[u8], title: String, file_size: u64) -> Result<Self, DocError> {
        let trimmed = trim_leading_ascii_ws(bytes);
        if !trimmed.starts_with(b"{\\rtf") {
            return Err(DocError::DamagedFile {
                detail: "File does not start with a valid RTF header ({\\rtf).".into(),
            });
        }

        let parsed = parse_rtf(trimmed)?;
        let mut notes = Vec::new();
        if parsed.truncated {
            notes.push("Content truncated at safe memory limit.");
        }
        if parsed.unbalanced_braces {
            notes.push("Unbalanced group braces detected; some formatting may be incomplete.");
        }
        if parsed.had_lossy_sequences {
            notes.push("Some malformed escapes or characters were skipped.");
        }
        let warning = if notes.is_empty() {
            Some("RTF viewer: showing simplified text and basic styles.".into())
        } else {
            Some(notes.join(" "))
        };

        Ok(Self {
            title,
            file_size,
            encoding_label: parsed.encoding_label,
            blocks: parsed.blocks,
            is_lossy: true,
            warning,
        })
    }
}

impl FormatReader for RtfReader {
    fn metadata(&self) -> DocMetadata {
        DocMetadata {
            format: DocFormat::Rtf,
            route: ViewerRoute::Document,
            title: self.title.clone(),
            display_label: DocFormat::Rtf.display_label().to_string(),
            language: None,
            encoding: Some(self.encoding_label.clone()),
            file_size: self.file_size,
            total_items: self.blocks.len() as u64,
            is_lossy: self.is_lossy,
            warning: self.warning.clone(),
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        Ok(slice_window(&self.blocks, start_index, count))
    }
}

#[derive(Clone)]
struct RtfState {
    bold: bool,
    italic: bool,
    underline: bool,
    hidden: bool,
    uc: usize,
    skip_destination: bool,
}

impl Default for RtfState {
    fn default() -> Self {
        Self {
            bold: false,
            italic: false,
            underline: false,
            hidden: false,
            uc: 1,
            skip_destination: false,
        }
    }
}

struct RtfParagraph {
    text: String,
    utf16_len: u32,
    spans: Vec<TextSpan>,
    bold_start: Option<u32>,
    italic_start: Option<u32>,
    underline_start: Option<u32>,
}

impl RtfParagraph {
    fn new() -> Self {
        Self {
            text: String::new(),
            utf16_len: 0,
            spans: Vec::new(),
            bold_start: None,
            italic_start: None,
            underline_start: None,
        }
    }

    fn sync_spans(&mut self, bold: bool, italic: bool, underline: bool) {
        if !bold {
            if let Some(start) = self.bold_start.take() {
                if self.utf16_len > start {
                    self.spans.push(TextSpan {
                        start,
                        end: self.utf16_len,
                        kind: SpanKind::Bold,
                        url: None,
                    });
                }
            }
        }
        if !italic {
            if let Some(start) = self.italic_start.take() {
                if self.utf16_len > start {
                    self.spans.push(TextSpan {
                        start,
                        end: self.utf16_len,
                        kind: SpanKind::Italic,
                        url: None,
                    });
                }
            }
        }
        if !underline {
            if let Some(start) = self.underline_start.take() {
                if self.utf16_len > start {
                    self.spans.push(TextSpan {
                        start,
                        end: self.utf16_len,
                        kind: SpanKind::Underline,
                        url: None,
                    });
                }
            }
        }
        if bold && self.bold_start.is_none() {
            self.bold_start = Some(self.utf16_len);
        }
        if italic && self.italic_start.is_none() {
            self.italic_start = Some(self.utf16_len);
        }
        if underline && self.underline_start.is_none() {
            self.underline_start = Some(self.utf16_len);
        }
    }

    fn push_str(&mut self, s: &str, state: &RtfState) {
        if s.is_empty() || state.skip_destination || state.hidden {
            return;
        }
        self.sync_spans(state.bold, state.italic, state.underline);
        self.text.push_str(s);
        self.utf16_len = self.utf16_len.saturating_add(s.encode_utf16().count() as u32);
    }

    fn push_char(&mut self, ch: char, state: &RtfState) {
        if state.skip_destination || state.hidden {
            return;
        }
        self.sync_spans(state.bold, state.italic, state.underline);
        self.text.push(ch);
        self.utf16_len = self.utf16_len.saturating_add(ch.len_utf16() as u32);
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn finish(&mut self, line_number: u64) -> ContentBlock {
        self.sync_spans(false, false, false);
        let text = std::mem::take(&mut self.text);
        let spans = std::mem::take(&mut self.spans);
        self.utf16_len = 0;
        ContentBlock::Text {
            text,
            style: TextStyle::Plain,
            heading_level: 0,
            line_number: Some(line_number),
            spans,
        }
    }
}

struct ParsedRtf {
    blocks: Vec<ContentBlock>,
    encoding_label: String,
    truncated: bool,
    unbalanced_braces: bool,
    had_lossy_sequences: bool,
}

fn trim_leading_ascii_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some(&b) = bytes.first() {
        if b.is_ascii_whitespace() {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    bytes
}

fn encoding_for_ansicpg(codepage: i32) -> &'static Encoding {
    match codepage {
        65001 => encoding_rs::UTF_8,
        1250 => encoding_rs::WINDOWS_1250,
        1251 => encoding_rs::WINDOWS_1251,
        1252 => WINDOWS_1252,
        1253 => encoding_rs::WINDOWS_1253,
        1254 => encoding_rs::WINDOWS_1254,
        1255 => encoding_rs::WINDOWS_1255,
        1256 => encoding_rs::WINDOWS_1256,
        1257 => encoding_rs::WINDOWS_1257,
        1258 => encoding_rs::WINDOWS_1258,
        932 => encoding_rs::SHIFT_JIS,
        936 => encoding_rs::GBK,
        949 => encoding_rs::EUC_KR,
        950 => encoding_rs::BIG5,
        _ => WINDOWS_1252,
    }
}

fn is_skip_destination(word: &str) -> bool {
    matches!(
        word,
        "fonttbl"
            | "colortbl"
            | "stylesheet"
            | "info"
            | "pict"
            | "header"
            | "headerl"
            | "headerr"
            | "headerf"
            | "footer"
            | "footerl"
            | "footerr"
            | "footerf"
            | "filetbl"
            | "revtbl"
            | "listtable"
            | "listoverridetable"
            | "xmlnstbl"
            | "themedata"
            | "colorschememapping"
            | "latentstyles"
            | "object"
            | "objdata"
            | "objclass"
            | "pntext"
            | "pn"
            | "bkmkstart"
            | "bkmkend"
            | "fldinst"
            | "xe"
            | "tc"
            | "rxe"
            | "atnauthor"
            | "atnid"
            | "atnref"
            | "mmathPr"
            | "generator"
            | "operator"
            | "creatim"
            | "revtim"
            | "printim"
            | "buptim"
            | "userprops"
            | "docvar"
            | "rsidtbl"
            | "datastore"
            | "shpinst"
            | "formfield"
    )
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_rtf(bytes: &[u8]) -> Result<ParsedRtf, DocError> {
    let mut stack: Vec<RtfState> = vec![RtfState::default()];
    let mut depth_overflow = false;
    let mut unbalanced_braces = false;
    let mut had_lossy_sequences = false;
    let mut truncated = false;
    let mut encoding: &'static Encoding = WINDOWS_1252;

    let mut blocks: Vec<ContentBlock> = Vec::new();
    let mut para = RtfParagraph::new();
    let mut pending_hex: Vec<u8> = Vec::new();
    let mut pending_surrogate: Option<u16> = None;
    let mut skip_fallback: usize = 0;
    let mut total_chars: usize = 0;
    let mut line_number: u64 = 1;
    let mut consecutive_empty: usize = 0;

    let flush_surrogate = |para: &mut RtfParagraph,
                           state: &RtfState,
                           pending_surrogate: &mut Option<u16>,
                           total_chars: &mut usize,
                           had_lossy_sequences: &mut bool| {
        if pending_surrogate.take().is_some() {
            para.push_char('\u{FFFD}', state);
            *total_chars = total_chars.saturating_add(1);
            *had_lossy_sequences = true;
        }
    };

    let flush_hex = |para: &mut RtfParagraph,
                     state: &RtfState,
                     pending_hex: &mut Vec<u8>,
                     encoding: &'static Encoding,
                     total_chars: &mut usize,
                     had_lossy_sequences: &mut bool| {
        if pending_hex.is_empty() {
            return;
        }
        if !state.skip_destination && !state.hidden {
            let (decoded, _, had_errors) = encoding.decode(pending_hex);
            if had_errors {
                *had_lossy_sequences = true;
            }
            *total_chars = total_chars.saturating_add(decoded.chars().count());
            para.push_str(&decoded, state);
        }
        pending_hex.clear();
    };

    let flush_paragraph = |para: &mut RtfParagraph,
                           blocks: &mut Vec<ContentBlock>,
                           line_number: &mut u64,
                           consecutive_empty: &mut usize,
                           truncated: &mut bool,
                           force: bool| {
        if blocks.len() >= MAX_BLOCKS {
            *truncated = true;
            return;
        }
        if para.is_empty() {
            if force && !blocks.is_empty() && *consecutive_empty < 1 {
                *consecutive_empty += 1;
                blocks.push(para.finish(*line_number));
                *line_number += 1;
            }
            return;
        }
        *consecutive_empty = 0;
        blocks.push(para.finish(*line_number));
        *line_number += 1;
    };

    let mut i = 0usize;
    while i < bytes.len() {
        if total_chars >= MAX_DECODED_CHARS || blocks.len() >= MAX_BLOCKS {
            truncated = true;
            break;
        }

        let b = bytes[i];
        match b {
            b'{' => {
                skip_fallback = 0;
                let state = stack.last().cloned().unwrap_or_default();
                flush_hex(
                    &mut para,
                    &state,
                    &mut pending_hex,
                    encoding,
                    &mut total_chars,
                    &mut had_lossy_sequences,
                );
                flush_surrogate(
                    &mut para,
                    &state,
                    &mut pending_surrogate,
                    &mut total_chars,
                    &mut had_lossy_sequences,
                );
                if stack.len() < MAX_RTF_DEPTH {
                    stack.push(state);
                } else {
                    depth_overflow = true;
                    had_lossy_sequences = true;
                }
                i += 1;
            }
            b'}' => {
                skip_fallback = 0;
                let state = stack.last().cloned().unwrap_or_default();
                flush_hex(
                    &mut para,
                    &state,
                    &mut pending_hex,
                    encoding,
                    &mut total_chars,
                    &mut had_lossy_sequences,
                );
                flush_surrogate(
                    &mut para,
                    &state,
                    &mut pending_surrogate,
                    &mut total_chars,
                    &mut had_lossy_sequences,
                );
                if stack.len() > 1 {
                    stack.pop();
                } else {
                    unbalanced_braces = true;
                }
                i += 1;
            }
            b'\r' | b'\n' => {
                // Unescaped CR/LF are ignored formatting whitespace in RTF.
                i += 1;
            }
            b'\\' => {
                i += 1;
                let Some(&next) = bytes.get(i) else {
                    had_lossy_sequences = true;
                    break;
                };

                // Hex escape: \'XX
                if next == b'\'' {
                    if let (Some(&h1), Some(&h2)) = (bytes.get(i + 1), bytes.get(i + 2)) {
                        if let (Some(hi), Some(lo)) =
                            (decode_hex_nibble(h1), decode_hex_nibble(h2))
                        {
                            i += 3;
                            if skip_fallback > 0 {
                                skip_fallback -= 1;
                            } else {
                                let state = stack.last().cloned().unwrap_or_default();
                                flush_surrogate(
                                    &mut para,
                                    &state,
                                    &mut pending_surrogate,
                                    &mut total_chars,
                                    &mut had_lossy_sequences,
                                );
                                pending_hex.push((hi << 4) | lo);
                            }
                            continue;
                        }
                    }
                    had_lossy_sequences = true;
                    i += 1;
                    continue;
                }

                // Escaped symbols or control symbols (non-ASCII-letter).
                if !next.is_ascii_alphabetic() {
                    skip_fallback = 0;
                    let state = stack.last().cloned().unwrap_or_default();
                    flush_hex(
                        &mut para,
                        &state,
                        &mut pending_hex,
                        encoding,
                        &mut total_chars,
                        &mut had_lossy_sequences,
                    );
                    flush_surrogate(
                        &mut para,
                        &state,
                        &mut pending_surrogate,
                        &mut total_chars,
                        &mut had_lossy_sequences,
                    );
                    match next {
                        b'\\' | b'{' | b'}' => {
                            para.push_char(next as char, &state);
                            total_chars = total_chars.saturating_add(1);
                        }
                        b'*' => {
                            if let Some(top) = stack.last_mut() {
                                top.skip_destination = true;
                            }
                        }
                        b'~' => {
                            para.push_char('\u{00A0}', &state);
                            total_chars = total_chars.saturating_add(1);
                        }
                        b'_' => {
                            para.push_char('-', &state);
                            total_chars = total_chars.saturating_add(1);
                        }
                        b'\r' | b'\n' => {
                            flush_paragraph(
                                &mut para,
                                &mut blocks,
                                &mut line_number,
                                &mut consecutive_empty,
                                &mut truncated,
                                true,
                            );
                        }
                        b'-' | b':' | b'|' => {}
                        _ => {}
                    }
                    i += 1;
                    continue;
                }

                // Control word: \[a-zA-Z]+(-?[0-9]+)?[ ]?
                let word_start = i;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let word = std::str::from_utf8(&bytes[word_start..i]).unwrap_or("");

                let mut param: Option<i32> = None;
                let num_start = i;
                if bytes.get(i) == Some(&b'-') {
                    i += 1;
                }
                let digits_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i > digits_start {
                    if let Ok(num_str) = std::str::from_utf8(&bytes[num_start..i]) {
                        param = num_str.parse::<i32>().ok();
                    }
                } else {
                    // Revert stray '-' if no digits followed.
                    i = num_start;
                }

                // Consume optional single space delimiter.
                if bytes.get(i) == Some(&b' ') {
                    i += 1;
                }

                // Binary payload escape: skip raw bytes safely so braces inside don't confuse parser.
                if word == "bin" {
                    skip_fallback = 0;
                    let skip_len = param.unwrap_or(0).max(0) as usize;
                    i = i.saturating_add(skip_len).min(bytes.len());
                    continue;
                }

                // Stop any pending \u fallback skipping before processing a new control word.
                skip_fallback = 0;

                let state_before = stack.last().cloned().unwrap_or_default();
                flush_hex(
                    &mut para,
                    &state_before,
                    &mut pending_hex,
                    encoding,
                    &mut total_chars,
                    &mut had_lossy_sequences,
                );

                // Handle \uN Unicode escapes (supports signed 16-bit and surrogate pairs).
                if word == "u" {
                    if let Some(n) = param {
                        if (-32768..=65535).contains(&n) {
                            let code_unit = if n < 0 {
                                (n + 65536) as u16
                            } else {
                                n as u16
                            };
                            if (0xD800..=0xDBFF).contains(&code_unit) {
                                flush_surrogate(
                                    &mut para,
                                    &state_before,
                                    &mut pending_surrogate,
                                    &mut total_chars,
                                    &mut had_lossy_sequences,
                                );
                                pending_surrogate = Some(code_unit);
                            } else if (0xDC00..=0xDFFF).contains(&code_unit) {
                                if let Some(hi) = pending_surrogate.take() {
                                    let decoded = char::decode_utf16([hi, code_unit])
                                        .next()
                                        .and_then(Result::ok)
                                        .unwrap_or('\u{FFFD}');
                                    para.push_char(decoded, &state_before);
                                    total_chars = total_chars.saturating_add(1);
                                } else {
                                    para.push_char('\u{FFFD}', &state_before);
                                    total_chars = total_chars.saturating_add(1);
                                    had_lossy_sequences = true;
                                }
                            } else {
                                flush_surrogate(
                                    &mut para,
                                    &state_before,
                                    &mut pending_surrogate,
                                    &mut total_chars,
                                    &mut had_lossy_sequences,
                                );
                                let ch = char::from_u32(code_unit as u32).unwrap_or('\u{FFFD}');
                                para.push_char(ch, &state_before);
                                total_chars = total_chars.saturating_add(1);
                            }
                            skip_fallback = state_before.uc;
                        } else {
                            had_lossy_sequences = true;
                        }
                    }
                    continue;
                }

                flush_surrogate(
                    &mut para,
                    &state_before,
                    &mut pending_surrogate,
                    &mut total_chars,
                    &mut had_lossy_sequences,
                );

                if is_skip_destination(word) {
                    if let Some(top) = stack.last_mut() {
                        top.skip_destination = true;
                    }
                    continue;
                }

                match word {
                    "ansicpg" => {
                        if let Some(cp) = param {
                            encoding = encoding_for_ansicpg(cp);
                        }
                    }
                    "uc" => {
                        if let Some(top) = stack.last_mut() {
                            top.uc = param.unwrap_or(1).clamp(0, 16) as usize;
                        }
                    }
                    "b" => {
                        if let Some(top) = stack.last_mut() {
                            top.bold = param != Some(0);
                        }
                    }
                    "i" => {
                        if let Some(top) = stack.last_mut() {
                            top.italic = param != Some(0);
                        }
                    }
                    "ul" | "uldb" | "ulw" | "uld" => {
                        if let Some(top) = stack.last_mut() {
                            top.underline = param != Some(0);
                        }
                    }
                    "ulnone" => {
                        if let Some(top) = stack.last_mut() {
                            top.underline = false;
                        }
                    }
                    "v" => {
                        if let Some(top) = stack.last_mut() {
                            top.hidden = param != Some(0);
                        }
                    }
                    "plain" => {
                        if let Some(top) = stack.last_mut() {
                            top.bold = false;
                            top.italic = false;
                            top.underline = false;
                            top.hidden = false;
                        }
                    }
                    "par" | "line" | "page" | "sect" | "row" => {
                        if !state_before.skip_destination {
                            flush_paragraph(
                                &mut para,
                                &mut blocks,
                                &mut line_number,
                                &mut consecutive_empty,
                                &mut truncated,
                                true,
                            );
                        }
                    }
                    "tab" | "cell" => {
                        para.push_char('\t', &state_before);
                        total_chars = total_chars.saturating_add(1);
                    }
                    "emdash" => {
                        para.push_char('\u{2014}', &state_before);
                        total_chars = total_chars.saturating_add(1);
                    }
                    "endash" => {
                        para.push_char('\u{2013}', &state_before);
                        total_chars = total_chars.saturating_add(1);
                    }
                    "emspace" => {
                        para.push_char('\u{2003}', &state_before);
                        total_chars = total_chars.saturating_add(1);
                    }
                    "enspace" => {
                        para.push_char('\u{2002}', &state_before);
                        total_chars = total_chars.saturating_add(1);
                    }
                    "lquote" => {
                        para.push_char('\u{2018}', &state_before);
                        total_chars = total_chars.saturating_add(1);
                    }
                    "rquote" => {
                        para.push_char('\u{2019}', &state_before);
                        total_chars = total_chars.saturating_add(1);
                    }
                    "ldblquote" => {
                        para.push_char('\u{201C}', &state_before);
                        total_chars = total_chars.saturating_add(1);
                    }
                    "rdblquote" => {
                        para.push_char('\u{201D}', &state_before);
                        total_chars = total_chars.saturating_add(1);
                    }
                    "bullet" => {
                        para.push_char('\u{2022}', &state_before);
                        total_chars = total_chars.saturating_add(1);
                    }
                    _ => {}
                }
            }
            _ => {
                if skip_fallback > 0 {
                    skip_fallback -= 1;
                    i += 1;
                    continue;
                }
                let state = stack.last().cloned().unwrap_or_default();
                flush_hex(
                    &mut para,
                    &state,
                    &mut pending_hex,
                    encoding,
                    &mut total_chars,
                    &mut had_lossy_sequences,
                );
                flush_surrogate(
                    &mut para,
                    &state,
                    &mut pending_surrogate,
                    &mut total_chars,
                    &mut had_lossy_sequences,
                );
                if b < 0x80 {
                    if b >= 0x20 || b == b'\t' {
                        para.push_char(b as char, &state);
                        total_chars = total_chars.saturating_add(1);
                    }
                    i += 1;
                } else {
                    // Raw high bytes (e.g., UTF-8 or Windows-1252 written directly without \'XX).
                    let start = i;
                    while i < bytes.len()
                        && bytes[i] >= 0x80
                        && !matches!(bytes[i], b'{' | b'}' | b'\\')
                    {
                        i += 1;
                    }
                    if !state.skip_destination && !state.hidden {
                        let raw = &bytes[start..i];
                        let decoded = if let Ok(s) = std::str::from_utf8(raw) {
                            s.to_string()
                        } else {
                            let (cow, _, err) = encoding.decode(raw);
                            if err {
                                had_lossy_sequences = true;
                            }
                            cow.into_owned()
                        };
                        total_chars = total_chars.saturating_add(decoded.chars().count());
                        para.push_str(&decoded, &state);
                    }
                }
            }
        }
    }

    let final_state = stack.last().cloned().unwrap_or_default();
    flush_hex(
        &mut para,
        &final_state,
        &mut pending_hex,
        encoding,
        &mut total_chars,
        &mut had_lossy_sequences,
    );
    flush_surrogate(
        &mut para,
        &final_state,
        &mut pending_surrogate,
        &mut total_chars,
        &mut had_lossy_sequences,
    );
    flush_paragraph(
        &mut para,
        &mut blocks,
        &mut line_number,
        &mut consecutive_empty,
        &mut truncated,
        false,
    );

    if stack.len() > 1 || depth_overflow {
        unbalanced_braces = true;
    }

    while matches!(blocks.last(), Some(ContentBlock::Text { text, .. }) if text.is_empty()) {
        blocks.pop();
    }

    Ok(ParsedRtf {
        blocks,
        encoding_label: encoding.name().to_string(),
        truncated,
        unbalanced_braces,
        had_lossy_sequences,
    })
}

// ===========================================================================
// Legacy DOC Reader (OLE2 Word 97-2003 FibBase + Piece Table / validated scan)
// ===========================================================================

const DOC_ENCRYPTED_MSG: &str = "This DOC file is password-protected or encrypted.";
const DOC_LOSSY_WARNING: &str =
    "Legacy DOC format: showing approximate extracted text without original layout.";

pub struct DocReader {
    title: String,
    file_size: u64,
    blocks: Vec<ContentBlock>,
    warning: String,
}

impl DocReader {
    pub fn open(
        file: File,
        title: String,
        fallback_cache_dir: Option<&str>,
    ) -> Result<Self, DocError> {
        let (file, file_size, _guard) = ensure_seekable_file(file, fallback_cache_dir, "doc")?;
        Self::from_reader(file, title, file_size)
    }

    pub fn from_reader<R: Read + Seek>(
        reader: R,
        title: String,
        file_size: u64,
    ) -> Result<Self, DocError> {
        if file_size == 0 {
            return Err(DocError::DamagedFile {
                detail: "This DOC file is empty.".into(),
            });
        }

        let mut comp = CompoundFile::open(reader).map_err(|e| DocError::DamagedFile {
            detail: format!("This DOC file is damaged or not a valid OLE2 document: {e}"),
        })?;

        if has_ole_encryption(&comp) {
            return Err(DocError::UnsupportedFormat {
                detail: DOC_ENCRYPTED_MSG.into(),
            });
        }

        let Some(word_path) = find_root_stream_path(&comp, "WordDocument") else {
            return Err(DocError::DamagedFile {
                detail: "This file does not contain a WordDocument stream.".into(),
            });
        };

        let word_stream = comp.open_stream(&word_path).map_err(|e| DocError::DamagedFile {
            detail: format!("Could not open WordDocument stream: {e}"),
        })?;
        let (word_doc, stream_truncated) = read_capped(word_stream, MAX_OLE_STREAM_BYTES)?;

        if word_doc.len() < 0x20 {
            return Err(DocError::DamagedFile {
                detail: "WordDocument header (FibBase) is truncated.".into(),
            });
        }

        // FibBase offset 0x0A: flags word.
        let flags = read_u16_le(&word_doc, 0x0A).unwrap_or(0);
        if (flags & 0x0100) != 0 {
            return Err(DocError::UnsupportedFormat {
                detail: DOC_ENCRYPTED_MSG.into(),
            });
        }

        let use_1table = (flags & 0x0200) != 0;
        let table_name = if use_1table { "1Table" } else { "0Table" };
        let table_bytes = find_root_stream_path(&comp, table_name).and_then(|path| {
            let stream = comp.open_stream(&path).ok()?;
            read_capped(stream, MAX_OLE_STREAM_BYTES).ok().map(|(b, _)| b)
        });

        let mut truncated = stream_truncated;
        let extracted = table_bytes
            .as_deref()
            .and_then(|tbl| extract_doc_piece_table(&word_doc, tbl))
            .filter(|(text, _)| has_meaningful_text(text))
            .map(|(text, t)| {
                truncated |= t;
                text
            })
            .or_else(|| {
                let (text, t) = scan_doc_fallback(&word_doc)?;
                truncated |= t;
                Some(text)
            });

        let Some(raw_text) = extracted else {
            return Err(DocError::UnsupportedFormat {
                detail: "Could not extract readable text from this legacy DOC file (it may be an older Word version or damaged).".into(),
            });
        };

        let cleaned = clean_word_text(&raw_text);
        if !has_meaningful_text(&cleaned) {
            return Err(DocError::UnsupportedFormat {
                detail: "No readable text was found in this legacy DOC file.".into(),
            });
        }

        let (blocks, blocks_truncated) = text_to_blocks(&cleaned, MAX_BLOCKS);
        truncated |= blocks_truncated;

        let warning = if truncated {
            format!("{DOC_LOSSY_WARNING} Output was truncated at safe size limits.")
        } else {
            DOC_LOSSY_WARNING.to_string()
        };

        Ok(Self {
            title,
            file_size,
            blocks,
            warning,
        })
    }
}

impl FormatReader for DocReader {
    fn metadata(&self) -> DocMetadata {
        DocMetadata {
            format: DocFormat::Doc,
            route: ViewerRoute::Document,
            title: self.title.clone(),
            display_label: DocFormat::Doc.display_label().to_string(),
            language: None,
            encoding: None,
            file_size: self.file_size,
            total_items: self.blocks.len() as u64,
            is_lossy: true,
            warning: Some(self.warning.clone()),
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        Ok(slice_window(&self.blocks, start_index, count))
    }
}

/// Parses Word 97-2003 FIB -> CLX (`Pcdt` / `PlcPcd`) piece table cleanly.
fn extract_doc_piece_table(word_doc: &[u8], table_stream: &[u8]) -> Option<(String, bool)> {
    // csw at 0x20, fibRgW of length 2*csw
    let csw = read_u16_le(word_doc, 0x20)? as usize;
    let rgw_end = 0x22usize.checked_add(csw.checked_mul(2)?)?;
    // cslw at rgw_end, fibRgLw of length 4*cslw
    let cslw = read_u16_le(word_doc, rgw_end)? as usize;
    let rglw_start = rgw_end.checked_add(2)?;
    let ccp_text = if cslw >= 4 {
        read_u32_le(word_doc, rglw_start.checked_add(12)?)
    } else {
        None
    };
    let rglw_end = rglw_start.checked_add(cslw.checked_mul(4)?)?;
    // cbRgFcLcb at rglw_end; pair index 33 is (fcClx, lcbClx).
    let cb_rg_fc_lcb = read_u16_le(word_doc, rglw_end)? as usize;
    if cb_rg_fc_lcb <= 33 {
        return None;
    }
    let clx_entry_off = rglw_end.checked_add(2)?.checked_add(33 * 8)?;
    let fc_clx = read_u32_le(word_doc, clx_entry_off)? as usize;
    let lcb_clx = read_u32_le(word_doc, clx_entry_off.checked_add(4)?)? as usize;
    if lcb_clx == 0 {
        return None;
    }
    let clx_end = fc_clx.checked_add(lcb_clx)?;
    let clx = table_stream.get(fc_clx..clx_end)?;

    // Walk optional Grpprl blocks (0x01) until Pcdt (0x02).
    let mut pos = 0usize;
    while pos < clx.len() {
        let clxt = clx[pos];
        pos += 1;
        match clxt {
            0x01 => {
                let cb = read_u16_le(clx, pos)? as usize;
                pos = pos.checked_add(2)?.checked_add(cb)?;
                if pos > clx.len() {
                    return None;
                }
            }
            0x02 => {
                let lcb = read_u32_le(clx, pos)? as usize;
                pos = pos.checked_add(4)?;
                let plc_end = pos.checked_add(lcb)?;
                let plc = clx.get(pos..plc_end)?;
                if lcb < 16 || (lcb - 4) % 12 != 0 {
                    return None;
                }
                let piece_count = (lcb - 4) / 12;
                if piece_count > MAX_DOC_PIECE_COUNT {
                    return None;
                }
                let pcd_table_start = (piece_count + 1) * 4;
                let max_cp = ccp_text.filter(|&v| v > 0);
                let mut out = String::new();
                let mut truncated = false;

                for idx in 0..piece_count {
                    let cp_start = read_u32_le(plc, idx * 4)?;
                    let mut cp_end = read_u32_le(plc, (idx + 1) * 4)?;
                    if let Some(limit) = max_cp {
                        if cp_start >= limit {
                            break;
                        }
                        if cp_end > limit {
                            cp_end = limit;
                        }
                    }
                    if cp_end <= cp_start {
                        continue;
                    }
                    let char_len = (cp_end - cp_start) as usize;
                    let fc_val = read_u32_le(plc, pcd_table_start + idx * 8 + 2)?;
                    let is_compressed = (fc_val & 0x4000_0000) != 0;
                    let fc_raw = (fc_val & 0x3FFF_FFFF) as usize;

                    let decoded = if is_compressed {
                        let byte_off = fc_raw / 2;
                        let byte_end = byte_off.checked_add(char_len)?;
                        let slice = word_doc.get(byte_off..byte_end)?;
                        WINDOWS_1252.decode(slice).0.into_owned()
                    } else {
                        let byte_len = char_len.checked_mul(2)?;
                        let byte_end = fc_raw.checked_add(byte_len)?;
                        let slice = word_doc.get(fc_raw..byte_end)?;
                        UTF_16LE.decode(slice).0.into_owned()
                    };

                    if out.chars().count().saturating_add(decoded.chars().count())
                        > MAX_DECODED_CHARS
                    {
                        let remain = MAX_DECODED_CHARS.saturating_sub(out.chars().count());
                        out.extend(decoded.chars().take(remain));
                        truncated = true;
                        break;
                    }
                    out.push_str(&decoded);
                }

                return Some((out, truncated));
            }
            _ => return None,
        }
    }
    None
}

/// Fallback scanner for older/simplified `.doc` files without a valid CLX piece table.
fn scan_doc_fallback(word_doc: &[u8]) -> Option<(String, bool)> {
    let fc_min = read_u32_le(word_doc, 0x18).unwrap_or(0) as usize;
    let fc_mac = read_u32_le(word_doc, 0x1C).unwrap_or(0) as usize;
    let region = if fc_min >= 0x20 && fc_min < fc_mac && fc_mac <= word_doc.len() {
        &word_doc[fc_min..fc_mac]
    } else if word_doc.len() > 0x200 {
        // Best-effort scan after standard FIB when fcMin/fcMac are missing.
        &word_doc[0x200..]
    } else {
        &word_doc[0x20..]
    };

    let (utf16_text, u16_trunc) = extract_utf16_runs(region, 4);
    let (ascii_text, asc_trunc) = extract_ascii_runs(region, 6);

    let u16_score = readable_char_count(&utf16_text);
    let asc_score = readable_char_count(&ascii_text);

    if u16_score >= asc_score && u16_score >= 4 {
        Some((utf16_text, u16_trunc))
    } else if asc_score >= 4 {
        Some((ascii_text, asc_trunc))
    } else {
        None
    }
}

fn is_plausible_text_char(ch: char) -> bool {
    ch.is_ascii_graphic()
        || ch == ' '
        || ch == '\t'
        || ch == '\n'
        || ch == '\r'
        || ('\u{00A0}'..='\u{024F}').contains(&ch)
        || ('\u{0370}'..='\u{05FF}').contains(&ch)
        || ('\u{0600}'..='\u{06FF}').contains(&ch)
        || ('\u{2000}'..='\u{206F}').contains(&ch)
        || ('\u{20AC}'..='\u{20AC}').contains(&ch)
}

fn extract_utf16_runs(bytes: &[u8], min_chars: usize) -> (String, bool) {
    let mut out = String::new();
    let mut run = String::new();
    let mut truncated = false;
    let mut i = 0usize;

    while i + 1 < bytes.len() {
        let cu = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        i += 2;
        if let Some(ch) = char::from_u32(cu as u32) {
            if is_plausible_text_char(ch) {
                run.push(ch);
                continue;
            }
        }
        if run.chars().count() >= min_chars {
            if !out.is_empty() {
                out.push('\n');
            }
            if out.len().saturating_add(run.len()) > MAX_DECODED_CHARS {
                truncated = true;
                break;
            }
            out.push_str(&run);
        }
        run.clear();
    }

    if !truncated && run.chars().count() >= min_chars {
        if !out.is_empty() {
            out.push('\n');
        }
        if out.len().saturating_add(run.len()) <= MAX_DECODED_CHARS {
            out.push_str(&run);
        } else {
            truncated = true;
        }
    }

    (out, truncated)
}

fn extract_ascii_runs(bytes: &[u8], min_chars: usize) -> (String, bool) {
    let mut out = String::new();
    let mut run = Vec::new();
    let mut truncated = false;

    for &b in bytes {
        let ok = (0x20..=0x7E).contains(&b) || matches!(b, b'\t' | b'\r' | b'\n');
        if ok {
            run.push(b);
        } else {
            if run.len() >= min_chars {
                if !out.is_empty() {
                    out.push('\n');
                }
                if out.len().saturating_add(run.len()) > MAX_DECODED_CHARS {
                    truncated = true;
                    break;
                }
                out.push_str(&String::from_utf8_lossy(&run));
            }
            run.clear();
        }
    }

    if !truncated && run.len() >= min_chars {
        if !out.is_empty() {
            out.push('\n');
        }
        if out.len().saturating_add(run.len()) <= MAX_DECODED_CHARS {
            out.push_str(&String::from_utf8_lossy(&run));
        } else {
            truncated = true;
        }
    }

    (out, truncated)
}

fn clean_word_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut field_depth: usize = 0;
    let mut in_field_instr = false;

    for ch in raw.chars() {
        match ch {
            '\u{0013}' => {
                // Word field begin: hide instruction text until separator \x14.
                field_depth = field_depth.saturating_add(1);
                in_field_instr = true;
            }
            '\u{0014}' => {
                if field_depth > 0 {
                    in_field_instr = false;
                }
            }
            '\u{0015}' => {
                field_depth = field_depth.saturating_sub(1);
                if field_depth == 0 {
                    in_field_instr = false;
                }
            }
            _ if in_field_instr => {}
            '\r' | '\u{000B}' | '\u{000C}' => out.push('\n'),
            '\n' | '\t' => out.push(ch),
            '\u{0007}' => out.push('\t'),
            '\u{00A0}' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn readable_char_count(s: &str) -> usize {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .count()
}

fn has_meaningful_text(s: &str) -> bool {
    let mut total = 0usize;
    let mut printable = 0usize;
    let mut alnum = 0usize;
    for ch in s.chars() {
        if ch.is_whitespace() {
            continue;
        }
        total += 1;
        if !ch.is_control() && ch != '\u{FFFD}' {
            printable += 1;
        }
        if ch.is_alphanumeric() {
            alnum += 1;
        }
    }
    alnum >= 2 && total >= 3 && printable * 10 >= total * 7
}

// ===========================================================================
// Legacy PPT Reader (OLE2 PowerPoint 97-2003 binary record stream)
// ===========================================================================

const PPT_RT_SLIDE: u16 = 0x03EE; // 1006: SlideContainer
const PPT_RT_MAIN_MASTER: u16 = 0x03F8; // 1016: MainMasterContainer
const PPT_RT_NOTES: u16 = 0x03F0; // 1008: NotesContainer
const PPT_RT_HANDOUT: u16 = 0x0FA4; // 4004: Handout
const PPT_RT_SLIDE_LIST_WITH_TEXT: u16 = 0x0FF0; // 4080
const PPT_RT_TEXT_HEADER_ATOM: u16 = 0x0F9F; // 3999
const PPT_RT_TEXT_CHARS_ATOM: u16 = 0x0FA0; // 4000 (UTF-16LE)
const PPT_RT_TEXT_BYTES_ATOM: u16 = 0x0FA8; // 4008 (Windows-1252)
const PPT_RT_CRYPT_SESSION_10: u16 = 0x2F14; // 12052: encrypted presentation marker

const PPT_LOSSY_WARNING: &str =
    "Legacy PPT format: showing approximate extracted slide text without layout or graphics.";

pub struct PptReader {
    title: String,
    file_size: u64,
    slides: Vec<Vec<ContentBlock>>,
    flat_blocks: Vec<ContentBlock>,
    warning: String,
}

impl PptReader {
    pub fn open(
        file: File,
        title: String,
        fallback_cache_dir: Option<&str>,
    ) -> Result<Self, DocError> {
        let (file, file_size, _guard) = ensure_seekable_file(file, fallback_cache_dir, "ppt")?;
        Self::from_reader(file, title, file_size)
    }

    pub fn from_reader<R: Read + Seek>(
        reader: R,
        title: String,
        file_size: u64,
    ) -> Result<Self, DocError> {
        if file_size == 0 {
            return Err(DocError::DamagedFile {
                detail: "This PPT file is empty.".into(),
            });
        }

        let mut comp = CompoundFile::open(reader).map_err(|e| DocError::DamagedFile {
            detail: format!("This PPT file is damaged or not a valid OLE2 document: {e}"),
        })?;

        if has_ole_encryption(&comp) {
            return Err(DocError::UnsupportedFormat {
                detail: "This PPT file is password-protected or encrypted.".into(),
            });
        }

        let Some(ppt_path) = find_root_stream_path(&comp, "PowerPoint Document") else {
            return Err(DocError::DamagedFile {
                detail: "This file does not contain a PowerPoint Document stream.".into(),
            });
        };

        let ppt_stream = comp.open_stream(&ppt_path).map_err(|e| DocError::DamagedFile {
            detail: format!("Could not open PowerPoint Document stream: {e}"),
        })?;
        let (stream_bytes, stream_truncated) = read_capped(ppt_stream, MAX_OLE_STREAM_BYTES)?;
        if stream_bytes.len() < 8 {
            return Err(DocError::DamagedFile {
                detail: "PowerPoint Document stream is empty or truncated.".into(),
            });
        }

        let mut state = PptWalkState::default();
        walk_ppt_records(&stream_bytes, 0, PptScope::Root, &mut state);

        if state.encrypted {
            return Err(DocError::UnsupportedFormat {
                detail: "This PPT file is password-protected or encrypted.".into(),
            });
        }

        let raw_slides = if state.slide_containers.iter().any(|s| !s.is_empty()) {
            state.slide_containers
        } else if !state.slwt_items.is_empty() {
            vec![state.slwt_items]
        } else if !state.orphan_items.is_empty() {
            vec![state.orphan_items]
        } else {
            return Err(if state.corrupt_records > 0 {
                DocError::DamagedFile {
                    detail: "PowerPoint Document record stream appears corrupt or truncated."
                        .into(),
                }
            } else {
                DocError::UnsupportedFormat {
                    detail: "No readable slide text was found in this legacy PPT file.".into(),
                }
            });
        };

        let mut slides: Vec<Vec<ContentBlock>> = Vec::new();
        let mut flat_blocks: Vec<ContentBlock> = Vec::new();
        let mut truncated = stream_truncated || state.truncated;
        let mut total_chars = 0usize;

        for items in raw_slides {
            if items.is_empty() {
                continue;
            }
            if slides.len() >= MAX_SLIDES {
                truncated = true;
                break;
            }
            let slide_idx = slides.len() as u32;
            let page = ContentBlock::Page {
                index: slide_idx,
                width_pt: 720.0,
                height_pt: 405.0,
                title: Some(format!("Slide {}", slide_idx + 1)),
            };
            let mut slide_blocks = vec![page];
            for item in items {
                if flat_blocks.len() + slide_blocks.len() >= MAX_BLOCKS
                    || total_chars >= MAX_DECODED_CHARS
                {
                    truncated = true;
                    break;
                }
                total_chars = total_chars.saturating_add(item.text.chars().count());
                let style = if item.is_title {
                    TextStyle::Heading
                } else {
                    TextStyle::Plain
                };
                let heading_level = if item.is_title { 2 } else { 0 };
                slide_blocks.push(ContentBlock::Text {
                    text: item.text,
                    style,
                    heading_level,
                    line_number: None,
                    spans: Vec::new(),
                });
            }
            flat_blocks.extend(slide_blocks.iter().cloned());
            slides.push(slide_blocks);
            if truncated {
                break;
            }
        }

        if slides.is_empty() {
            return Err(DocError::UnsupportedFormat {
                detail: "No readable slide text was found in this legacy PPT file.".into(),
            });
        }

        let mut notes = vec![PPT_LOSSY_WARNING.to_string()];
        if truncated {
            notes.push("Output was truncated at safe size limits.".into());
        } else if state.corrupt_records > 0 {
            notes.push("Some damaged PPT records were skipped.".into());
        }

        Ok(Self {
            title,
            file_size,
            slides,
            flat_blocks,
            warning: notes.join(" "),
        })
    }
}

impl FormatReader for PptReader {
    fn metadata(&self) -> DocMetadata {
        DocMetadata {
            format: DocFormat::Ppt,
            route: ViewerRoute::Slides,
            title: self.title.clone(),
            display_label: DocFormat::Ppt.display_label().to_string(),
            language: Some(format!("{} slides", self.slides.len())),
            encoding: None,
            file_size: self.file_size,
            total_items: self.flat_blocks.len() as u64,
            is_lossy: true,
            warning: Some(self.warning.clone()),
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        Ok(slice_window(&self.flat_blocks, start_index, count))
    }

    fn slide_count(&self) -> u32 {
        self.slides.len() as u32
    }

    fn read_slide_blocks(&self, index: u32) -> Result<Vec<ContentBlock>, DocError> {
        self.slides
            .get(index as usize)
            .cloned()
            .ok_or_else(|| DocError::Io {
                detail: format!("Slide index {index} is out of range."),
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PptScope {
    Root,
    Slide(usize),
    SlideListWithText,
    Ignored,
}

struct PptTextItem {
    text: String,
    is_title: bool,
}

#[derive(Default)]
struct PptWalkState {
    slide_containers: Vec<Vec<PptTextItem>>,
    slwt_items: Vec<PptTextItem>,
    orphan_items: Vec<PptTextItem>,
    last_tx_type: Option<u32>,
    records_seen: usize,
    corrupt_records: usize,
    encrypted: bool,
    truncated: bool,
}

fn clean_ppt_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\r' | '\u{000B}' => out.push('\n'),
            '\0' => {}
            c if c.is_control() && c != '\n' && c != '\t' => {}
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

fn walk_ppt_records(bytes: &[u8], depth: usize, scope: PptScope, state: &mut PptWalkState) {
    if depth > MAX_PPT_DEPTH || state.encrypted || state.truncated {
        return;
    }

    let mut offset = 0usize;
    while offset < bytes.len() {
        if state.records_seen >= MAX_PPT_RECORDS {
            state.truncated = true;
            return;
        }
        let Some(header_end) = offset.checked_add(8) else {
            state.corrupt_records += 1;
            return;
        };
        if header_end > bytes.len() {
            state.corrupt_records += 1;
            return;
        }

        let ver_inst = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
        let rec_ver = ver_inst & 0x000F;
        let rec_type = u16::from_le_bytes([bytes[offset + 2], bytes[offset + 3]]);
        let rec_len = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;

        let Some(payload_end) = header_end.checked_add(rec_len) else {
            state.corrupt_records += 1;
            return;
        };
        if payload_end > bytes.len() {
            state.corrupt_records += 1;
            return;
        }

        state.records_seen += 1;
        let payload = &bytes[header_end..payload_end];
        offset = payload_end;

        if rec_type == PPT_RT_CRYPT_SESSION_10 {
            state.encrypted = true;
            return;
        }

        let is_container = rec_ver == 0x0F;
        if is_container {
            let child_scope = match rec_type {
                PPT_RT_SLIDE => {
                    if state.slide_containers.len() >= MAX_SLIDES {
                        state.truncated = true;
                        PptScope::Ignored
                    } else {
                        let idx = state.slide_containers.len();
                        state.slide_containers.push(Vec::new());
                        state.last_tx_type = None;
                        PptScope::Slide(idx)
                    }
                }
                PPT_RT_MAIN_MASTER | PPT_RT_NOTES | PPT_RT_HANDOUT => PptScope::Ignored,
                PPT_RT_SLIDE_LIST_WITH_TEXT => {
                    if matches!(scope, PptScope::Ignored) {
                        PptScope::Ignored
                    } else {
                        PptScope::SlideListWithText
                    }
                }
                _ => scope,
            };
            if child_scope != PptScope::Ignored {
                walk_ppt_records(payload, depth + 1, child_scope, state);
            }
            continue;
        }

        if scope == PptScope::Ignored {
            continue;
        }

        match rec_type {
            PPT_RT_TEXT_HEADER_ATOM => {
                state.last_tx_type = read_u32_le(payload, 0);
            }
            PPT_RT_TEXT_CHARS_ATOM => {
                let even_len = payload.len() & !1;
                if even_len != payload.len() {
                    state.corrupt_records += 1;
                }
                let decoded = UTF_16LE.decode(&payload[..even_len]).0;
                let text = clean_ppt_text(&decoded);
                let is_title = matches!(state.last_tx_type.take(), Some(0) | Some(6));
                if !text.is_empty() {
                    push_ppt_text(scope, PptTextItem { text, is_title }, state);
                }
            }
            PPT_RT_TEXT_BYTES_ATOM => {
                let decoded = WINDOWS_1252.decode(payload).0;
                let text = clean_ppt_text(&decoded);
                let is_title = matches!(state.last_tx_type.take(), Some(0) | Some(6));
                if !text.is_empty() {
                    push_ppt_text(scope, PptTextItem { text, is_title }, state);
                }
            }
            _ => {}
        }
    }
}

fn push_ppt_text(scope: PptScope, item: PptTextItem, state: &mut PptWalkState) {
    match scope {
        PptScope::Slide(idx) => {
            if let Some(slide) = state.slide_containers.get_mut(idx) {
                slide.push(item);
            }
        }
        PptScope::SlideListWithText => state.slwt_items.push(item),
        PptScope::Root => state.orphan_items.push(item),
        PptScope::Ignored => {}
    }
}

// ===========================================================================
// Unit Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn make_cfb(streams: &[(&str, &[u8])]) -> Vec<u8> {
        let cursor = Cursor::new(Vec::new());
        let mut comp = cfb::OpenOptions::new().create_with(cursor).unwrap();
        for (name, data) in streams {
            let mut s = comp.create_stream(format!("/{name}")).unwrap();
            s.write_all(data).unwrap();
        }
        comp.into_inner().into_inner()
    }

    fn ppt_record(rec_ver: u16, rec_inst: u16, rec_type: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        let ver_inst = (rec_ver & 0x000F) | (rec_inst << 4);
        out.extend_from_slice(&ver_inst.to_le_bytes());
        out.extend_from_slice(&rec_type.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn rtf_skips_metadata_and_decodes_unicode_hex_and_spans() {
        let rtf = br#"{\rtf1\ansi\ansicpg1252{\fonttbl{\f0\fnil Arial;}}{\colortbl;\red0\green0\blue0;}{\*\generator DocsViewTest;}{\info{\title Ignored}}{\pict 01020304}{\header HeaderText}{\footer FooterText}\b Caf\'e9\b0  and {\i \u9829?\u-10179?\u-8576?}\par {\ul End} line}"#;
        let reader = RtfReader::from_bytes(rtf, "note.rtf".into(), rtf.len() as u64).unwrap();
        let meta = reader.metadata();
        assert_eq!(meta.format, DocFormat::Rtf);
        assert_eq!(meta.route, ViewerRoute::Document);
        assert_eq!(meta.total_items, 2);

        let win = reader.read_window(0, 10).unwrap();
        assert_eq!(win.blocks.len(), 2);

        match &win.blocks[0] {
            ContentBlock::Text { text, spans, .. } => {
                assert!(!text.contains("Arial"));
                assert!(!text.contains("DocsViewTest"));
                assert!(!text.contains("Ignored"));
                assert!(!text.contains("01020304"));
                assert!(!text.contains("HeaderText"));
                assert!(!text.contains("FooterText"));
                assert_eq!(text, "Café and ♥🚀");

                let units: Vec<u16> = text.encode_utf16().collect();
                let bold_span = spans.iter().find(|s| s.kind == SpanKind::Bold).unwrap();
                assert_eq!(
                    String::from_utf16(&units[bold_span.start as usize..bold_span.end as usize])
                        .unwrap(),
                    "Café"
                );
                let italic_span = spans.iter().find(|s| s.kind == SpanKind::Italic).unwrap();
                assert_eq!(
                    String::from_utf16(&units[italic_span.start as usize..italic_span.end as usize])
                        .unwrap(),
                    "♥🚀"
                );
            }
            _ => panic!("expected text block"),
        }

        match &win.blocks[1] {
            ContentBlock::Text { text, spans, .. } => {
                assert_eq!(text, "End line");
                let units: Vec<u16> = text.encode_utf16().collect();
                let ul = spans.iter().find(|s| s.kind == SpanKind::Underline).unwrap();
                assert_eq!(
                    String::from_utf16(&units[ul.start as usize..ul.end as usize]).unwrap(),
                    "End"
                );
            }
            _ => panic!("expected text block"),
        }
    }

    #[test]
    fn rtf_respects_uc_skip_count_and_rejects_corrupt_header() {
        let rtf = br#"{\rtf1\ansi\uc2\u233?\'e9OK\par Second}"#;
        let reader = RtfReader::from_bytes(rtf, "uc.rtf".into(), rtf.len() as u64).unwrap();
        let win = reader.read_window(0, 5).unwrap();
        match &win.blocks[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "éOK"),
            _ => panic!("expected text block"),
        }

        let err = RtfReader::from_bytes(b"not an rtf document", "bad.rtf".into(), 19);
        assert!(matches!(err, Err(DocError::DamagedFile { .. })));
    }

    #[test]
    fn ppt_extracts_unicode_and_ansi_text_grouped_by_slide() {
        let title_hdr = 0u32.to_le_bytes();
        let mut title_u16 = Vec::new();
        for cu in "Slide One".encode_utf16() {
            title_u16.extend_from_slice(&cu.to_le_bytes());
        }
        let body_ansi = b"Caf\xe9 bullet";

        let mut slide1_body = Vec::new();
        slide1_body.extend(ppt_record(0, 0, PPT_RT_TEXT_HEADER_ATOM, &title_hdr));
        slide1_body.extend(ppt_record(0, 0, PPT_RT_TEXT_CHARS_ATOM, &title_u16));
        slide1_body.extend(ppt_record(0, 0, PPT_RT_TEXT_BYTES_ATOM, body_ansi));
        let slide1 = ppt_record(0x0F, 0, PPT_RT_SLIDE, &slide1_body);

        let slide2_body = ppt_record(0, 0, PPT_RT_TEXT_BYTES_ATOM, b"Second slide text");
        let slide2 = ppt_record(0x0F, 0, PPT_RT_SLIDE, &slide2_body);

        // Master container text should be ignored.
        let master_body = ppt_record(0, 0, PPT_RT_TEXT_BYTES_ATOM, b"Ignored master");
        let master = ppt_record(0x0F, 0, PPT_RT_MAIN_MASTER, &master_body);

        let mut stream = Vec::new();
        stream.extend(master);
        stream.extend(slide1);
        stream.extend(slide2);

        let bytes = make_cfb(&[("PowerPoint Document", &stream)]);
        let reader = PptReader::from_reader(Cursor::new(&bytes), "deck.ppt".into(), bytes.len() as u64).unwrap();
        assert_eq!(reader.slide_count(), 2);
        assert!(reader.metadata().is_lossy);

        let s1 = reader.read_slide_blocks(0).unwrap();
        assert!(matches!(&s1[0], ContentBlock::Page { index: 0, title: Some(t), .. } if t == "Slide 1"));
        assert!(matches!(&s1[1], ContentBlock::Text { text, style: TextStyle::Heading, .. } if text == "Slide One"));
        assert!(matches!(&s1[2], ContentBlock::Text { text, .. } if text == "Café bullet"));

        let s2 = reader.read_slide_blocks(1).unwrap();
        assert!(matches!(&s2[1], ContentBlock::Text { text, .. } if text == "Second slide text"));
    }

    #[test]
    fn doc_extracts_piece_table_and_fallback_and_rejects_encrypted() {
        // 1) Synthetic DOC using FibBase + 0Table CLX piece table (compressed + UTF-16).
        let mut word_doc = vec![0u8; 0x200];
        word_doc[0x00..0x02].copy_from_slice(&0xA5ECu16.to_le_bytes());
        word_doc[0x0A..0x0C].copy_from_slice(&0x0000u16.to_le_bytes()); // fWhichTblStm = 0 -> 0Table
        word_doc[0x20..0x22].copy_from_slice(&14u16.to_le_bytes()); // csw
        word_doc[0x3E..0x40].copy_from_slice(&22u16.to_le_bytes()); // cslw
        word_doc[0x4C..0x50].copy_from_slice(&11u32.to_le_bytes()); // ccpText = 11 ("Hello \rCaf\xe9"?)
        word_doc[0x98..0x9A].copy_from_slice(&34u16.to_le_bytes()); // cbRgFcLcb (>= 34)

        let piece_text = b"Hello world";
        let fc_start = 0x100usize;
        word_doc[fc_start..fc_start + piece_text.len()].copy_from_slice(piece_text);

        // Build CLX: 0x02 + lcb(16) + [cp0=0, cp1=11] + pcd(8 bytes, fCompressed=1 at fc=0x100*2)
        let mut table = Vec::new();
        table.push(0x02);
        table.extend_from_slice(&16u32.to_le_bytes());
        table.extend_from_slice(&0u32.to_le_bytes());
        table.extend_from_slice(&(piece_text.len() as u32).to_le_bytes());
        table.extend_from_slice(&0u16.to_le_bytes()); // prm/flags
        let fc_compressed = 0x4000_0000u32 | ((fc_start as u32) * 2);
        table.extend_from_slice(&fc_compressed.to_le_bytes());
        table.extend_from_slice(&0u16.to_le_bytes()); // prm

        // fcClx = 0, lcbClx = table.len()
        word_doc[0x1A2..0x1A6].copy_from_slice(&0u32.to_le_bytes());
        word_doc[0x1A6..0x1AA].copy_from_slice(&(table.len() as u32).to_le_bytes());

        let doc_bytes = make_cfb(&[("WordDocument", &word_doc), ("0Table", &table)]);
        let reader = DocReader::from_reader(
            Cursor::new(&doc_bytes),
            "report.doc".into(),
            doc_bytes.len() as u64,
        )
        .unwrap();
        assert!(reader.metadata().is_lossy);
        assert!(reader.metadata().warning.unwrap().contains("Legacy DOC"));
        let win = reader.read_window(0, 10).unwrap();
        assert!(matches!(&win.blocks[0], ContentBlock::Text { text, .. } if text == "Hello world"));

        // 2) Synthetic encrypted DOC (fEncrypted = 0x0100 at offset 0x0A).
        let mut enc_doc = vec![0u8; 0x40];
        enc_doc[0x0A..0x0C].copy_from_slice(&0x0100u16.to_le_bytes());
        let enc_bytes = make_cfb(&[("WordDocument", &enc_doc)]);
        let err = DocReader::from_reader(
            Cursor::new(&enc_bytes),
            "secret.doc".into(),
            enc_bytes.len() as u64,
        );
        assert!(matches!(err, Err(DocError::UnsupportedFormat { ref detail }) if detail.contains("password-protected")));
    }

    #[test]
    fn doc_and_ppt_reject_corrupt_ole2_bytes() {
        let garbage = b"not an ole2 compound file at all";
        let doc_err = DocReader::from_reader(Cursor::new(garbage), "bad.doc".into(), garbage.len() as u64);
        assert!(matches!(doc_err, Err(DocError::DamagedFile { .. })));

        let ppt_err = PptReader::from_reader(Cursor::new(garbage), "bad.ppt".into(), garbage.len() as u64);
        assert!(matches!(ppt_err, Err(DocError::DamagedFile { .. })));
    }
}
