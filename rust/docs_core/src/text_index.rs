use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use encoding_rs::WINDOWS_1252;

use crate::model::DocError;

/// Sparse checkpoint interval: one byte offset stored per 128 lines.
/// A 100 MB log with 2M lines keeps only ~125 KB of index metadata in memory.
pub const CHECKPOINT_STRIDE: usize = 128;

/// Maximum raw bytes decoded per single line so giant minified files never OOM
/// or freeze Android's text layout engine.
pub const MAX_LINE_BYTES: usize = 16 * 1024;

const SCAN_BUF_BYTES: usize = 64 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

impl TextEncoding {
    pub fn label(self) -> &'static str {
        match self {
            TextEncoding::Utf8 => "UTF-8",
            TextEncoding::Utf16Le => "UTF-16 LE",
            TextEncoding::Utf16Be => "UTF-16 BE",
        }
    }

    pub fn bom_len(self, header: &[u8]) -> u64 {
        match self {
            TextEncoding::Utf8 if header.starts_with(&[0xEF, 0xBB, 0xBF]) => 3,
            TextEncoding::Utf16Le if header.starts_with(&[0xFF, 0xFE]) => 2,
            TextEncoding::Utf16Be if header.starts_with(&[0xFE, 0xFF]) => 2,
            _ => 0,
        }
    }
}

/// Optional temporary backing file used only when a provider returns a non-seekable pipe FD.
struct TempGuard(Option<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Windowed, thread-safe line reader backed by a sparse byte-offset index.
pub struct TextIndex {
    file: Mutex<File>,
    _temp_guard: TempGuard,
    encoding: TextEncoding,
    file_size: u64,
    line_count: u64,
    checkpoints: Vec<u64>,
    had_lossy_bytes: bool,
}

#[derive(Debug, Clone)]
pub struct IndexedLine {
    pub line_number: u64, // 1-based
    pub text: String,
    pub truncated: bool,
    pub raw_bytes: u64,
}

impl TextIndex {
    pub fn from_file(mut file: File, fallback_cache_dir: Option<&str>) -> Result<Self, DocError> {
        let mut temp_guard = TempGuard(None);
        let file_size = match file.seek(SeekFrom::End(0)) {
            Ok(size) => {
                file.seek(SeekFrom::Start(0))
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                size
            }
            Err(_) => {
                let cache_dir = fallback_cache_dir.ok_or_else(|| DocError::Io {
                    detail: "File stream is not seekable and no cache directory was provided."
                        .into(),
                })?;
                let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let tmp_path = PathBuf::from(cache_dir)
                    .join(format!("docsview_stream_{}_{}.tmp", std::process::id(), id));
                let mut tmp = File::create(&tmp_path)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                let copied = io::copy(&mut file, &mut tmp)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                tmp.seek(SeekFrom::Start(0))
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                file = File::open(&tmp_path)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                temp_guard = TempGuard(Some(tmp_path));
                copied
            }
        };

        let mut header = [0u8; 4];
        let header_read = file
            .read(&mut header)
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        let header_slice = &header[..header_read];

        let encoding = if header_slice.starts_with(&[0xFF, 0xFE]) {
            TextEncoding::Utf16Le
        } else if header_slice.starts_with(&[0xFE, 0xFF]) {
            TextEncoding::Utf16Be
        } else {
            TextEncoding::Utf8
        };
        let bom_len = encoding.bom_len(header_slice);

        file.seek(SeekFrom::Start(bom_len))
            .map_err(|e| DocError::Io { detail: e.to_string() })?;

        let (checkpoints, line_count, had_lossy_bytes) =
            build_checkpoints(&mut file, encoding, bom_len, file_size)?;

        Ok(Self {
            file: Mutex::new(file),
            _temp_guard: temp_guard,
            encoding,
            file_size,
            line_count,
            checkpoints,
            had_lossy_bytes,
        })
    }

    pub fn encoding(&self) -> TextEncoding {
        self.encoding
    }

    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    pub fn line_count(&self) -> u64 {
        self.line_count
    }

    pub fn checkpoints(&self) -> &[u64] {
        &self.checkpoints
    }

    pub fn had_lossy_bytes(&self) -> bool {
        self.had_lossy_bytes
    }

    pub fn read_all_utf8_capped(&self, max_bytes: usize) -> Result<String, DocError> {
        let mut guard = self.file.lock().map_err(|_| DocError::Internal {
            detail: "text reader lock poisoned".into(),
        })?;
        let start = self.checkpoints.first().copied().unwrap_or(0);
        guard
            .seek(SeekFrom::Start(start))
            .map_err(|e| DocError::Io { detail: e.to_string() })?;

        let to_read = (self.file_size.saturating_sub(start)).min(max_bytes as u64) as usize;
        let mut buf = vec![0u8; to_read];
        guard
            .read_exact(&mut buf)
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        Ok(decode_bytes(&buf, self.encoding).0)
    }

    pub fn read_lines(&self, start_line: u64, count: u32) -> Result<Vec<IndexedLine>, DocError> {
        if self.line_count == 0 || start_line >= self.line_count || count == 0 {
            return Ok(Vec::new());
        }

        let end_line = (start_line.saturating_add(count as u64)).min(self.line_count);
        let cp_idx = (start_line / CHECKPOINT_STRIDE as u64) as usize;
        let cp_line = (cp_idx as u64) * CHECKPOINT_STRIDE as u64;
        let cp_offset = self
            .checkpoints
            .get(cp_idx)
            .copied()
            .unwrap_or_else(|| self.checkpoints.first().copied().unwrap_or(0));

        let mut guard = self.file.lock().map_err(|_| DocError::Internal {
            detail: "text reader lock poisoned".into(),
        })?;
        guard
            .seek(SeekFrom::Start(cp_offset))
            .map_err(|e| DocError::Io { detail: e.to_string() })?;

        let mut reader = BufReader::with_capacity(32 * 1024, &mut *guard);
        let mut current = cp_line;
        while current < start_line {
            let skipped = skip_one_line(&mut reader, self.encoding)
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            if !skipped {
                return Ok(Vec::new());
            }
            current += 1;
        }

        let mut out = Vec::with_capacity((end_line - start_line) as usize);
        while current < end_line {
            let Some((raw, raw_bytes, truncated)) =
                read_one_line_capped(&mut reader, self.encoding, MAX_LINE_BYTES)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?
            else {
                break;
            };
            let (mut text, _) = decode_bytes(&raw, self.encoding);
            if text.ends_with('\r') {
                text.pop();
            }
            out.push(IndexedLine {
                line_number: current + 1,
                text,
                truncated,
                raw_bytes,
            });
            current += 1;
        }

        Ok(out)
    }

    /// Reads line bytes from byte offset `offset` up to `line_count` lines, used by
    /// checkpointed Markdown state tracking.
    pub fn read_raw_lines_at(
        &self,
        offset: u64,
        count: usize,
    ) -> Result<Vec<String>, DocError> {
        let mut guard = self.file.lock().map_err(|_| DocError::Internal {
            detail: "text reader lock poisoned".into(),
        })?;
        guard
            .seek(SeekFrom::Start(offset))
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        let mut reader = BufReader::with_capacity(16 * 1024, &mut *guard);
        let mut lines = Vec::with_capacity(count);
        for _ in 0..count {
            let Some((raw, _, _)) = read_one_line_capped(&mut reader, self.encoding, 4096)
                .map_err(|e| DocError::Io { detail: e.to_string() })?
            else {
                break;
            };
            let (mut text, _) = decode_bytes(&raw, self.encoding);
            if text.ends_with('\r') {
                text.pop();
            }
            lines.push(text);
        }
        Ok(lines)
    }
}

fn build_checkpoints(
    file: &mut File,
    encoding: TextEncoding,
    data_start: u64,
    file_size: u64,
) -> Result<(Vec<u64>, u64, bool), DocError> {
    if file_size <= data_start {
        return Ok((vec![data_start], 0, false));
    }

    let mut checkpoints = vec![data_start];
    let mut buf = vec![0u8; SCAN_BUF_BYTES];
    let mut pos = data_start;
    let mut completed_lines: u64 = 0;
    let mut last_was_newline = true;
    let mut had_high_bytes = false;

    match encoding {
        TextEncoding::Utf8 => {
            loop {
                let n = file
                    .read(&mut buf)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                if n == 0 {
                    break;
                }
                let slice = &buf[..n];
                for (i, &b) in slice.iter().enumerate() {
                    if b == b'\n' {
                        completed_lines += 1;
                        let next_offset = pos + i as u64 + 1;
                        if completed_lines % CHECKPOINT_STRIDE as u64 == 0 && next_offset < file_size
                        {
                            checkpoints.push(next_offset);
                        }
                        last_was_newline = true;
                    } else {
                        if b >= 0x80 {
                            had_high_bytes = true;
                        }
                        last_was_newline = false;
                    }
                }
                pos += n as u64;
            }
        }
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => {
            let mut carry: Option<u8> = None;
            loop {
                let n = file
                    .read(&mut buf)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                if n == 0 {
                    break;
                }
                let mut i = 0usize;
                if let Some(prev) = carry.take() {
                    let b0 = prev;
                    let b1 = buf[0];
                    let is_nl = match encoding {
                        TextEncoding::Utf16Le => b0 == 0x0A && b1 == 0x00,
                        TextEncoding::Utf16Be => b0 == 0x00 && b1 == 0x0A,
                        TextEncoding::Utf8 => false,
                    };
                    if is_nl {
                        completed_lines += 1;
                        let next_offset = pos + 1;
                        if completed_lines % CHECKPOINT_STRIDE as u64 == 0 && next_offset < file_size
                        {
                            checkpoints.push(next_offset);
                        }
                        last_was_newline = true;
                    } else {
                        last_was_newline = false;
                    }
                    i = 1;
                }
                while i + 1 < n {
                    let b0 = buf[i];
                    let b1 = buf[i + 1];
                    let is_nl = match encoding {
                        TextEncoding::Utf16Le => b0 == 0x0A && b1 == 0x00,
                        TextEncoding::Utf16Be => b0 == 0x00 && b1 == 0x0A,
                        TextEncoding::Utf8 => false,
                    };
                    if is_nl {
                        completed_lines += 1;
                        let next_offset = pos + i as u64 + 2;
                        if completed_lines % CHECKPOINT_STRIDE as u64 == 0 && next_offset < file_size
                        {
                            checkpoints.push(next_offset);
                        }
                        last_was_newline = true;
                    } else {
                        last_was_newline = false;
                    }
                    i += 2;
                }
                if i < n {
                    carry = Some(buf[i]);
                    last_was_newline = false;
                }
                pos += n as u64;
            }
        }
    }

    let line_count = if last_was_newline {
        completed_lines
    } else {
        completed_lines + 1
    };

    // Quick heuristic: sample first 4 KB to flag non-UTF-8 encoding fallback cleanly.
    let had_lossy = if encoding == TextEncoding::Utf8 && had_high_bytes {
        file.seek(SeekFrom::Start(data_start))
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        let mut sample = [0u8; 4096];
        let sread = file
            .read(&mut sample)
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        let slice = &sample[..sread];
        match std::str::from_utf8(slice) {
            Ok(_) => false,
            Err(err) => err.error_len().is_some(),
        }
    } else {
        false
    };

    Ok((checkpoints, line_count, had_lossy))
}

fn skip_one_line<R: BufRead>(reader: &mut R, encoding: TextEncoding) -> io::Result<bool> {
    match encoding {
        TextEncoding::Utf8 => {
            let mut any = false;
            loop {
                let buf = reader.fill_buf()?;
                if buf.is_empty() {
                    return Ok(any);
                }
                any = true;
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    return Ok(true);
                }
                let len = buf.len();
                reader.consume(len);
            }
        }
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => {
            let Some((_, _, _)) = read_one_line_utf16(reader, encoding, 0)? else {
                return Ok(false);
            };
            Ok(true)
        }
    }
}

fn read_one_line_capped<R: BufRead>(
    reader: &mut R,
    encoding: TextEncoding,
    max_bytes: usize,
) -> io::Result<Option<(Vec<u8>, u64, bool)>> {
    match encoding {
        TextEncoding::Utf8 => {
            let mut out = Vec::new();
            let mut raw_bytes: u64 = 0;
            let mut truncated = false;
            let mut any = false;
            loop {
                let buf = reader.fill_buf()?;
                if buf.is_empty() {
                    if !any {
                        return Ok(None);
                    }
                    return Ok(Some((out, raw_bytes, truncated)));
                }
                any = true;
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let take = &buf[..pos];
                    raw_bytes += take.len() as u64;
                    if out.len() < max_bytes {
                        let remain = max_bytes - out.len();
                        let copy_len = take.len().min(remain);
                        out.extend_from_slice(&take[..copy_len]);
                        if copy_len < take.len() {
                            truncated = true;
                        }
                    } else if !take.is_empty() {
                        truncated = true;
                    }
                    reader.consume(pos + 1);
                    if truncated {
                        trim_to_utf8_boundary(&mut out);
                    }
                    return Ok(Some((out, raw_bytes, truncated)));
                } else {
                    raw_bytes += buf.len() as u64;
                    if out.len() < max_bytes {
                        let remain = max_bytes - out.len();
                        let copy_len = buf.len().min(remain);
                        out.extend_from_slice(&buf[..copy_len]);
                        if copy_len < buf.len() {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                    let len = buf.len();
                    reader.consume(len);
                }
            }
        }
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => {
            read_one_line_utf16(reader, encoding, max_bytes)
        }
    }
}

fn read_one_line_utf16<R: BufRead>(
    reader: &mut R,
    encoding: TextEncoding,
    max_bytes: usize,
) -> io::Result<Option<(Vec<u8>, u64, bool)>> {
    let mut out = Vec::new();
    let mut raw_bytes: u64 = 0;
    let mut truncated = false;
    let mut any = false;
    let mut pair = [0u8; 2];

    loop {
        match reader.read(&mut pair[..1])? {
            0 => {
                if !any {
                    return Ok(None);
                }
                return Ok(Some((out, raw_bytes, truncated)));
            }
            _ => {
                any = true;
                if reader.read(&mut pair[1..2])? == 0 {
                    raw_bytes += 1;
                    return Ok(Some((out, raw_bytes, truncated)));
                }
            }
        }
        let is_nl = match encoding {
            TextEncoding::Utf16Le => pair[0] == 0x0A && pair[1] == 0x00,
            TextEncoding::Utf16Be => pair[0] == 0x00 && pair[1] == 0x0A,
            TextEncoding::Utf8 => false,
        };
        if is_nl {
            return Ok(Some((out, raw_bytes, truncated)));
        }
        raw_bytes += 2;
        if out.len() + 2 <= max_bytes {
            out.extend_from_slice(&pair);
        } else if max_bytes > 0 {
            truncated = true;
        }
    }
}

fn trim_to_utf8_boundary(bytes: &mut Vec<u8>) {
    // Only trim trailing incomplete UTF-8 sequence bytes if the data looks like UTF-8.
    let mut back = 0usize;
    while back < 3 && back < bytes.len() {
        let b = bytes[bytes.len() - 1 - back];
        if (b & 0xC0) == 0x80 {
            back += 1;
        } else if b >= 0xC0 {
            let expected = if b >= 0xF0 {
                4
            } else if b >= 0xE0 {
                3
            } else {
                2
            };
            if back + 1 < expected {
                bytes.truncate(bytes.len() - 1 - back);
            }
            break;
        } else {
            break;
        }
    }
}

/// Decodes UTF-8 strictly, falling back to Windows-1252 when legacy 8-bit bytes appear.
pub fn decode_bytes(bytes: &[u8], encoding: TextEncoding) -> (String, bool) {
    match encoding {
        TextEncoding::Utf8 => {
            if let Ok(s) = std::str::from_utf8(bytes) {
                (s.to_string(), false)
            } else {
                let (cow, _, had_errors) = WINDOWS_1252.decode(bytes);
                (cow.into_owned(), had_errors)
            }
        }
        TextEncoding::Utf16Le => {
            let (cow, _, had_errors) = encoding_rs::UTF_16LE.decode(bytes);
            (cow.into_owned(), had_errors)
        }
        TextEncoding::Utf16Be => {
            let (cow, _, had_errors) = encoding_rs::UTF_16BE.decode(bytes);
            (cow.into_owned(), had_errors)
        }
    }
}

/// Converts a UTF-8 byte offset within `s` into a UTF-16 code-unit index for Android Spans.
pub fn utf16_index(s: &str, byte_offset: usize) -> u32 {
    let clamped = byte_offset.min(s.len());
    s[..clamped].encode_utf16().count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_temp(bytes: &[u8], name: &str) -> File {
        let path = std::env::temp_dir().join(format!("docsview_test_{}_{name}", std::process::id()));
        let mut f = File::create(&path).unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        File::open(&path).unwrap()
    }

    #[test]
    fn indexes_across_multiple_checkpoints() {
        let mut content = String::new();
        for i in 1..=350 {
            content.push_str(&format!("line-{i}\r\n"));
        }
        let idx = TextIndex::from_file(write_temp(content.as_bytes(), "cp.txt"), None).unwrap();
        assert_eq!(idx.line_count(), 350);
        assert!(idx.checkpoints().len() >= 3);

        let slice = idx.read_lines(255, 5).unwrap();
        assert_eq!(slice.len(), 5);
        assert_eq!(slice[0].line_number, 256);
        assert_eq!(slice[0].text, "line-256");
        assert_eq!(slice[4].text, "line-260");
    }

    #[test]
    fn decodes_utf16_le_with_bom() {
        let sample = "alpha\nbeta\ngamma";
        let mut bytes = vec![0xFF, 0xFE];
        for cu in sample.encode_utf16() {
            bytes.extend_from_slice(&cu.to_le_bytes());
        }
        let idx = TextIndex::from_file(write_temp(&bytes, "u16.txt"), None).unwrap();
        assert_eq!(idx.encoding(), TextEncoding::Utf16Le);
        assert_eq!(idx.line_count(), 3);
        let lines = idx.read_lines(0, 3).unwrap();
        assert_eq!(lines[0].text, "alpha");
        assert_eq!(lines[1].text, "beta");
        assert_eq!(lines[2].text, "gamma");
    }

    #[test]
    fn falls_back_to_windows_1252_on_legacy_bytes() {
        let bytes = b"Caf\xe9 \x93hello\x94\nsecond line";
        let idx = TextIndex::from_file(write_temp(bytes, "cp1252.txt"), None).unwrap();
        let lines = idx.read_lines(0, 2).unwrap();
        assert_eq!(lines[0].text, "Café \u{201C}hello\u{201D}");
        assert_eq!(lines[1].text, "second line");
    }
}
