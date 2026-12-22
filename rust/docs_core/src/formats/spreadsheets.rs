use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use calamine::{
    open_workbook_from_rs, Data, ExcelDateTime, Ods, OdsError, Range, Reader, Sheets, Xls,
    XlsError, Xlsx, XlsxError,
};
use encoding_rs::{UTF_16BE, UTF_16LE, WINDOWS_1252};
use zip::ZipArchive;

use crate::formats::FormatReader;
use crate::model::{
    ContentBlock, DocError, DocFormat, DocMetadata, DocWindow, SheetInfo, SheetWindow, ViewerRoute,
};

const OLE2_MAGIC: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const ZIP_MAGIC_LOCAL: &[u8] = &[0x50, 0x4B, 0x03, 0x04];
const ZIP_MAGIC_EMPTY: &[u8] = &[0x50, 0x4B, 0x05, 0x06];
const ZIP_MAGIC_SPANNED: &[u8] = &[0x50, 0x4B, 0x07, 0x08];

/// Maximum rendered length per cell in UTF-8 bytes (2 KB).
pub const MAX_CELL_BYTES: usize = 2048;
/// Maximum number of columns returned per row so abnormally wide sheets cannot OOM.
pub const MAX_RETURNED_COLS: usize = 256;
/// Maximum number of rows returned per window request.
pub const MAX_WINDOW_ROWS: u32 = 256;

/// Workbook safety limits for ZIP/OLE2 spreadsheets.
const MAX_WORKBOOK_FILE_SIZE: u64 = 128 * 1024 * 1024; // 128 MB
const LARGE_WORKBOOK_WARN_BYTES: u64 = 32 * 1024 * 1024; // 32 MB
const MAX_ZIP_ENTRIES: usize = 10_000;
const MAX_ZIP_ENTRY_BYTES: u64 = 64 * 1024 * 1024; // 64 MB
const MAX_ZIP_TOTAL_BYTES: u64 = 256 * 1024 * 1024; // 256 MB
const MAX_ZIP_RATIO_CHECK_MIN: u64 = 10 * 1024 * 1024; // 10 MB
const MAX_ZIP_COMPRESSION_RATIO: u64 = 200;

/// Streaming CSV/TSV sparse indexing limits.
const CSV_CHECKPOINT_STRIDE: usize = 128;
const CSV_SCAN_BUF_BYTES: usize = 64 * 1024;
const CSV_MAX_RECORD_BYTES: usize = 256 * 1024; // 256 KB guard against unclosed quotes
const CSV_SAMPLE_RECORDS: usize = 16;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempGuard(Option<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Ensures a file handle is seekable, spooling non-seekable streams (e.g. Android pipe FDs)
/// to a temporary file inside `fallback_cache_dir` that is deleted when dropped.
fn ensure_seekable(
    mut file: File,
    fallback_cache_dir: Option<&str>,
    prefix: &str,
) -> Result<(File, u64, TempGuard), DocError> {
    match file.seek(SeekFrom::End(0)) {
        Ok(size) => {
            file.seek(SeekFrom::Start(0))
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            Ok((file, size, TempGuard(None)))
        }
        Err(_) => {
            let cache_dir = fallback_cache_dir.ok_or_else(|| DocError::Io {
                detail: "Spreadsheet stream is not seekable and no cache directory provided."
                    .into(),
            })?;
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_path = PathBuf::from(cache_dir)
                .join(format!("docsview_{prefix}_{}_{}.tmp", std::process::id(), id));
            let mut tmp =
                File::create(&tmp_path).map_err(|e| DocError::Io { detail: e.to_string() })?;
            let copied = io::copy(&mut file, &mut tmp)
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
            drop(tmp);
            let reopened =
                File::open(&tmp_path).map_err(|e| DocError::Io { detail: e.to_string() })?;
            Ok((reopened, copied, TempGuard(Some(tmp_path))))
        }
    }
}

struct CachedSheet {
    index: usize,
    range: Range<Data>,
}

struct WorkbookState {
    workbook: Sheets<BufReader<File>>,
    cached: Option<CachedSheet>,
}

/// Reader for XLSX, XLSM, XLS, and ODS workbooks backed by `calamine`.
/// Only the active worksheet's range is materialized in memory at any time.
pub struct SpreadsheetReader {
    title: String,
    format: DocFormat,
    file_size: u64,
    sheet_names: Vec<String>,
    sheet_dims: Mutex<Vec<(u64, u32)>>,
    state: Mutex<WorkbookState>,
    cells_truncated: AtomicBool,
    cols_truncated: AtomicBool,
    _temp_guard: TempGuard,
}

impl SpreadsheetReader {
    pub fn open(
        file: File,
        format: DocFormat,
        title: String,
        fallback_cache_dir: Option<&str>,
    ) -> Result<Self, DocError> {
        let (mut file, file_size, temp_guard) =
            ensure_seekable(file, fallback_cache_dir, "sheet")?;

        if file_size == 0 {
            return Err(DocError::DamagedFile {
                detail: "This spreadsheet file is empty.".into(),
            });
        }
        if file_size > MAX_WORKBOOK_FILE_SIZE {
            return Err(DocError::UnsupportedFormat {
                detail: "This spreadsheet exceeds the 128 MB safe viewing limit.".into(),
            });
        }

        let mut header = [0u8; 8];
        let hread = file
            .read(&mut header)
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        file.seek(SeekFrom::Start(0))
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        let magic = &header[..hread];

        let is_zip = magic.starts_with(ZIP_MAGIC_LOCAL)
            || magic.starts_with(ZIP_MAGIC_EMPTY)
            || magic.starts_with(ZIP_MAGIC_SPANNED);
        let is_ole2 = magic.starts_with(OLE2_MAGIC);

        if is_zip {
            preflight_zip_archive(&mut file)?;
            file.seek(SeekFrom::Start(0))
                .map_err(|e| DocError::Io { detail: e.to_string() })?;
        }

        let (mut workbook, detected_format) = open_workbook_typed(file, format, is_zip, is_ole2)?;
        let sheet_names = workbook.sheet_names();
        if sheet_names.is_empty() {
            return Err(DocError::DamagedFile {
                detail: "This workbook contains no worksheets.".into(),
            });
        }

        let mut dims = vec![(0u64, 0u32); sheet_names.len()];
        let cols_truncated = AtomicBool::new(false);
        let first_range = workbook
            .worksheet_range(&sheet_names[0])
            .ok()
            .or_else(|| Some(Range::empty()));
        let cached = first_range.map(|range| {
            let (rows, raw_cols) = range.get_size();
            let clamped_cols = raw_cols.min(MAX_RETURNED_COLS);
            if raw_cols > MAX_RETURNED_COLS {
                cols_truncated.store(true, Ordering::Relaxed);
            }
            dims[0] = (rows as u64, clamped_cols as u32);
            CachedSheet { index: 0, range }
        });

        Ok(Self {
            title,
            format: detected_format,
            file_size,
            sheet_names,
            sheet_dims: Mutex::new(dims),
            state: Mutex::new(WorkbookState { workbook, cached }),
            cells_truncated: AtomicBool::new(false),
            cols_truncated,
            _temp_guard: temp_guard,
        })
    }

    /// Reads a row and column slice from a specific worksheet.
    pub fn read_sheet_window_range(
        &self,
        sheet_index: u32,
        row_start: u64,
        row_count: u32,
        col_start: u32,
        col_count: u32,
    ) -> Result<SheetWindow, DocError> {
        let idx = sheet_index as usize;
        let sheet_name = self
            .sheet_names
            .get(idx)
            .ok_or_else(|| DocError::UnsupportedFormat {
                detail: format!(
                    "Worksheet index {sheet_index} is out of range ({} sheet(s) available).",
                    self.sheet_names.len()
                ),
            })?;

        let mut guard = self.state.lock().map_err(|_| DocError::Internal {
            detail: "spreadsheet reader lock poisoned".into(),
        })?;

        let needs_load = guard.cached.as_ref().map(|c| c.index != idx).unwrap_or(true);
        if needs_load {
            let range = guard
                .workbook
                .worksheet_range(sheet_name)
                .map_err(map_calamine_error)?;
            let (rows, raw_cols) = range.get_size();
            let clamped_cols = raw_cols.min(MAX_RETURNED_COLS);
            if raw_cols > MAX_RETURNED_COLS {
                self.cols_truncated.store(true, Ordering::Relaxed);
            }
            if let Ok(mut dims) = self.sheet_dims.lock() {
                if let Some(slot) = dims.get_mut(idx) {
                    *slot = (rows as u64, clamped_cols as u32);
                }
            }
            guard.cached = Some(CachedSheet { index: idx, range });
        }

        let range = match guard.cached.as_ref() {
            Some(c) => &c.range,
            None => {
                return Err(DocError::Internal {
                    detail: "worksheet cache missing".into(),
                });
            }
        };

        let (total_rows_usize, raw_cols_usize) = range.get_size();
        let effective_cols = raw_cols_usize.min(MAX_RETURNED_COLS);
        let total_rows = total_rows_usize as u64;
        let col_count_out = effective_cols as u32;

        let capped_rows = row_count.min(MAX_WINDOW_ROWS);
        let c_start = (col_start as usize).min(effective_cols);
        let c_end = c_start
            .saturating_add((col_count as usize).min(MAX_RETURNED_COLS))
            .min(effective_cols);

        if row_start >= total_rows || capped_rows == 0 || c_start >= c_end {
            return Ok(SheetWindow {
                sheet_index,
                start_row: row_start,
                total_rows,
                col_count: col_count_out,
                rows: Vec::new(),
            });
        }

        let r_start = row_start as usize;
        let r_end = r_start
            .saturating_add(capped_rows as usize)
            .min(total_rows_usize);

        let mut rows_out = Vec::with_capacity(r_end - r_start);
        let mut any_cell_truncated = false;
        for r in r_start..r_end {
            let mut row_cells = Vec::with_capacity(c_end - c_start);
            for c in c_start..c_end {
                let (text, truncated) = range
                    .get((r, c))
                    .map(format_cell_checked)
                    .unwrap_or_else(|| (String::new(), false));
                if truncated {
                    any_cell_truncated = true;
                }
                row_cells.push(text);
            }
            rows_out.push(row_cells);
        }
        if any_cell_truncated {
            self.cells_truncated.store(true, Ordering::Relaxed);
        }

        Ok(SheetWindow {
            sheet_index,
            start_row: row_start,
            total_rows,
            col_count: col_count_out,
            rows: rows_out,
        })
    }
}

impl FormatReader for SpreadsheetReader {
    fn metadata(&self) -> DocMetadata {
        let first_rows = self
            .sheet_dims
            .lock()
            .ok()
            .and_then(|d| d.first().map(|x| x.0))
            .unwrap_or(0);

        let mut warnings = Vec::new();
        if self.format == DocFormat::Xls {
            warnings.push("Legacy XLS format: formulas show cached values only; styling is simplified.".to_string());
        } else {
            warnings.push("View-only grid; formulas show cached values.".to_string());
        }
        if self.file_size > LARGE_WORKBOOK_WARN_BYTES {
            warnings.push("Large workbook; switching sheets may take a moment.".to_string());
        }
        if self.cols_truncated.load(Ordering::Relaxed) {
            warnings.push(format!("Columns beyond {MAX_RETURNED_COLS} were omitted."));
        }
        if self.cells_truncated.load(Ordering::Relaxed) {
            warnings.push("Some cell values exceeded 2 KB and were truncated.".to_string());
        }

        DocMetadata {
            format: self.format,
            route: ViewerRoute::Spreadsheet,
            title: self.title.clone(),
            display_label: self.format.display_label().to_string(),
            language: Some(format!("{} sheets", self.sheet_names.len())),
            encoding: None,
            file_size: self.file_size,
            total_items: first_rows,
            is_lossy: true,
            warning: Some(warnings.join(" ")),
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        let sheet = self.read_sheet_window(0, start_index, count)?;
        let blocks = sheet_window_to_table_blocks(start_index, sheet.rows);
        Ok(DocWindow {
            start_index,
            total_count: sheet.total_rows,
            blocks,
        })
    }

    fn sheets(&self) -> Vec<SheetInfo> {
        let dims = self.sheet_dims.lock().ok();
        self.sheet_names
            .iter()
            .enumerate()
            .map(|(idx, name)| {
                let (row_count, col_count) = dims
                    .as_ref()
                    .and_then(|d| d.get(idx).copied())
                    .unwrap_or((0, 0));
                SheetInfo {
                    name: name.clone(),
                    row_count,
                    col_count,
                }
            })
            .collect()
    }

    fn read_sheet_window(
        &self,
        sheet_index: u32,
        start_row: u64,
        row_count: u32,
    ) -> Result<SheetWindow, DocError> {
        self.read_sheet_window_range(
            sheet_index,
            start_row,
            row_count,
            0,
            MAX_RETURNED_COLS as u32,
        )
    }
}

fn friendly_archive_error(prefix: &str, raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("could not find eocd")
        || lower.contains("central directory")
        || lower.contains("invalid zip archive")
        || lower.contains("invalid digital")
    {
        "This spreadsheet file appears incomplete or damaged.".to_string()
    } else {
        format!("{prefix}: {raw}")
    }
}

/// Validates ZIP central directory bounds before delegating to `calamine` to guard against
/// zip bombs and immediately surface encrypted ZIP archives with a clean error.
fn preflight_zip_archive(file: &mut File) -> Result<(), DocError> {
    let mut archive = ZipArchive::new(file).map_err(|e| DocError::DamagedFile {
        detail: friendly_archive_error(
            "Spreadsheet archive is corrupted or truncated",
            &e.to_string(),
        ),
    })?;

    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(DocError::UnsupportedFormat {
            detail: format!(
                "Spreadsheet archive contains too many entries ({}, max {MAX_ZIP_ENTRIES}).",
                archive.len()
            ),
        });
    }

    let mut total_uncompressed: u64 = 0;
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i).map_err(|e| DocError::DamagedFile {
            detail: friendly_archive_error(
                "Could not inspect spreadsheet archive entry",
                &e.to_string(),
            ),
        })?;
        if entry.encrypted() {
            return Err(DocError::UnsupportedFormat {
                detail: "This spreadsheet is password-protected or encrypted.".into(),
            });
        }
        let uncompressed = entry.size();
        let compressed = entry.compressed_size();
        if uncompressed > MAX_ZIP_ENTRY_BYTES {
            return Err(DocError::UnsupportedFormat {
                detail: "A worksheet inside this file exceeds the 64 MB safe limit.".into(),
            });
        }
        if uncompressed > MAX_ZIP_RATIO_CHECK_MIN
            && (compressed == 0 || uncompressed / compressed > MAX_ZIP_COMPRESSION_RATIO)
        {
            return Err(DocError::DamagedFile {
                detail: "Spreadsheet archive rejected due to unsafe compression ratio.".into(),
            });
        }
        total_uncompressed = total_uncompressed.saturating_add(uncompressed);
        if total_uncompressed > MAX_ZIP_TOTAL_BYTES {
            return Err(DocError::UnsupportedFormat {
                detail: "Spreadsheet unpacked size exceeds the 256 MB safe viewing limit.".into(),
            });
        }
    }

    Ok(())
}

/// Opens a workbook using explicit typed readers (avoiding `open_workbook_auto_from_rs`, which
/// swallows `Password` errors and requires `Clone` on the underlying reader).
fn open_workbook_typed(
    mut file: File,
    hint: DocFormat,
    is_zip: bool,
    is_ole2: bool,
) -> Result<(Sheets<BufReader<File>>, DocFormat), DocError> {
    let order: [DocFormat; 3] = if is_ole2 {
        match hint {
            DocFormat::Xlsx => [DocFormat::Xlsx, DocFormat::Xls, DocFormat::Ods],
            _ => [DocFormat::Xls, DocFormat::Xlsx, DocFormat::Ods],
        }
    } else if is_zip {
        match hint {
            DocFormat::Ods => [DocFormat::Ods, DocFormat::Xlsx, DocFormat::Xls],
            _ => [DocFormat::Xlsx, DocFormat::Ods, DocFormat::Xls],
        }
    } else {
        match hint {
            DocFormat::Xls => [DocFormat::Xls, DocFormat::Xlsx, DocFormat::Ods],
            DocFormat::Ods => [DocFormat::Ods, DocFormat::Xlsx, DocFormat::Xls],
            _ => [DocFormat::Xlsx, DocFormat::Ods, DocFormat::Xls],
        }
    };

    let mut last_err: Option<DocError> = None;
    for candidate in order {
        file.seek(SeekFrom::Start(0))
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        let attempt_file = file
            .try_clone()
            .map_err(|e| DocError::Io { detail: e.to_string() })?;

        let result: Result<Sheets<BufReader<File>>, DocError> = match candidate {
            DocFormat::Xlsx => open_workbook_from_rs::<Xlsx<_>, _>(BufReader::new(attempt_file))
                .map(Sheets::Xlsx)
                .map_err(map_xlsx_error),
            DocFormat::Xls => open_workbook_from_rs::<Xls<_>, _>(BufReader::new(attempt_file))
                .map(Sheets::Xls)
                .map_err(map_xls_error),
            DocFormat::Ods => open_workbook_from_rs::<Ods<_>, _>(BufReader::new(attempt_file))
                .map(Sheets::Ods)
                .map_err(map_ods_error),
            other => Err(DocError::UnsupportedFormat {
                detail: format!(
                    "Unsupported spreadsheet format ({}).",
                    other.display_label()
                ),
            }),
        };

        match result {
            Ok(wb) => return Ok((wb, candidate)),
            Err(err) => {
                // Immediately propagate password/encryption/limit errors instead of masking them
                // with a subsequent format-mismatch error.
                if matches!(err, DocError::UnsupportedFormat { .. }) {
                    return Err(err);
                }
                if last_err.is_none() {
                    last_err = Some(err);
                }
            }
        }
    }

    Err(last_err.unwrap_or_else(|| DocError::DamagedFile {
        detail: "Could not recognize or parse this spreadsheet file.".into(),
    }))
}

fn map_xlsx_error(err: XlsxError) -> DocError {
    match err {
        XlsxError::Password => DocError::UnsupportedFormat {
            detail: "This Excel workbook is password-protected or encrypted.".into(),
        },
        XlsxError::CellLimitExceeded { requested, max } => DocError::UnsupportedFormat {
            detail: format!("This worksheet exceeds safe cell limits ({requested} > {max})."),
        },
        other => DocError::DamagedFile {
            detail: friendly_archive_error("Could not read XLSX workbook", &other.to_string()),
        },
    }
}

fn map_xls_error(err: XlsError) -> DocError {
    match err {
        XlsError::Password => DocError::UnsupportedFormat {
            detail: "This Excel workbook is password-protected or encrypted.".into(),
        },
        XlsError::CellLimitExceeded { requested, max } => DocError::UnsupportedFormat {
            detail: format!("This worksheet exceeds safe cell limits ({requested} > {max})."),
        },
        other => DocError::DamagedFile {
            detail: friendly_archive_error("Could not read XLS workbook", &other.to_string()),
        },
    }
}

fn map_ods_error(err: OdsError) -> DocError {
    match err {
        OdsError::Password => DocError::UnsupportedFormat {
            detail: "This OpenDocument spreadsheet is password-protected or encrypted.".into(),
        },
        OdsError::CellLimitExceeded { requested, max } => DocError::UnsupportedFormat {
            detail: format!("This worksheet exceeds safe cell limits ({requested} > {max})."),
        },
        other => DocError::DamagedFile {
            detail: friendly_archive_error("Could not read ODS spreadsheet", &other.to_string()),
        },
    }
}

fn map_calamine_error(err: calamine::Error) -> DocError {
    match err {
        calamine::Error::Xlsx(e) => map_xlsx_error(e),
        calamine::Error::Xls(e) => map_xls_error(e),
        calamine::Error::Ods(e) => map_ods_error(e),
        other => DocError::DamagedFile {
            detail: format!("Could not read worksheet: {other}"),
        },
    }
}

fn sheet_window_to_table_blocks(start_index: u64, rows: Vec<Vec<String>>) -> Vec<ContentBlock> {
    if rows.is_empty() {
        return Vec::new();
    }
    let (headers, body) = if start_index == 0 {
        (rows[0].clone(), rows[1..].to_vec())
    } else {
        (Vec::new(), rows)
    };
    if headers.is_empty() && body.is_empty() {
        Vec::new()
    } else {
        vec![ContentBlock::Table {
            headers,
            rows: body,
        }]
    }
}

fn format_cell_checked(cell: &Data) -> (String, bool) {
    let raw = match cell {
        Data::Empty => return (String::new(), false),
        Data::String(s) => s.clone(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => format_float(*f),
        Data::Bool(b) => {
            if *b {
                "TRUE".into()
            } else {
                "FALSE".into()
            }
        }
        Data::DateTime(dt) => format_excel_datetime(dt),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => e.to_string(),
    };
    truncate_utf8_bytes(raw, MAX_CELL_BYTES)
}

fn format_float(v: f64) -> String {
    if !v.is_finite() {
        return v.to_string();
    }
    if v == 0.0 {
        return "0".into();
    }
    let abs = v.abs();
    if v.fract().abs() < 1e-12 && abs < 1e15 {
        return format!("{}", v.round() as i64);
    }
    if (1e-4..1e15).contains(&abs) {
        let formatted = format!("{v:.6}");
        let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
        if trimmed == "-0" || trimmed.is_empty() {
            "0".into()
        } else {
            trimmed.to_string()
        }
    } else {
        v.to_string()
    }
}

fn format_excel_datetime(dt: &ExcelDateTime) -> String {
    let value = dt.as_f64();
    if !value.is_finite() {
        return format_float(value);
    }
    if dt.is_duration() {
        let sign = if value < 0.0 { "-" } else { "" };
        let total_secs = (value.abs() * 86_400.0).round() as u64;
        let hh = total_secs / 3600;
        let mm = (total_secs % 3600) / 60;
        let ss = total_secs % 60;
        if ss == 0 {
            return format!("{sign}{hh}:{mm:02}");
        }
        return format!("{sign}{hh}:{mm:02}:{ss:02}");
    }

    // Pure time-of-day serial (0.0 <= serial < 1.0) reads cleaner without a dummy 1899/1904 date.
    if (0.0..1.0).contains(&value) && value > 0.0 {
        let (_y, _m, _d, hh, mm, ss, _ms) = dt.to_ymd_hms_milli();
        if ss == 0 {
            return format!("{hh:02}:{mm:02}");
        }
        return format!("{hh:02}:{mm:02}:{ss:02}");
    }

    let (y, m, d, hh, mm, ss, _ms) = dt.to_ymd_hms_milli();
    if hh == 0 && mm == 0 && ss == 0 {
        format!("{y:04}-{m:02}-{d:02}")
    } else if ss == 0 {
        format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
    } else {
        format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
    }
}

/// Truncates `s` to at most `max_bytes` UTF-8 bytes on a valid character boundary,
/// appending `…` when truncated. Returns `(text, was_truncated)`.
fn truncate_utf8_bytes(mut s: String, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let ellipsis_len = '…'.len_utf8();
    let target = max_bytes.saturating_sub(ellipsis_len);
    let mut cut = 0usize;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > target {
            break;
        }
        cut = next;
    }
    s.truncate(cut);
    s.push('…');
    (s, true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CsvEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

impl CsvEncoding {
    fn label(self) -> &'static str {
        match self {
            CsvEncoding::Utf8 => "UTF-8",
            CsvEncoding::Utf16Le => "UTF-16 LE",
            CsvEncoding::Utf16Be => "UTF-16 BE",
        }
    }
}

/// Streaming, bounded-memory RFC 4180 CSV/TSV reader with sparse record checkpoints.
/// Handles multi-line quoted fields, escaped `""` quotes, CRLF/LF/CR endings, UTF-8 BOM,
/// UTF-16 LE/BE BOM, and Windows-1252 fallback without loading the whole file into memory.
pub struct CsvReader {
    file: Mutex<File>,
    _temp_guard: TempGuard,
    title: String,
    sheet_name: String,
    encoding: CsvEncoding,
    delimiter: char,
    file_size: u64,
    data_start: u64,
    record_count: u64,
    checkpoints: Vec<u64>,
    observed_cols: AtomicU32,
    had_lossy_bytes: bool,
    had_unclosed_quote: bool,
    record_truncated: AtomicBool,
    cells_truncated: AtomicBool,
    cols_truncated: AtomicBool,
}

impl CsvReader {
    pub fn open(
        file: File,
        title: String,
        fallback_cache_dir: Option<&str>,
    ) -> Result<Self, DocError> {
        let (mut file, file_size, temp_guard) = ensure_seekable(file, fallback_cache_dir, "csv")?;

        let mut bom = [0u8; 4];
        let bread = file
            .read(&mut bom)
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        let bom_slice = &bom[..bread];
        let (encoding, data_start) = if bom_slice.starts_with(&[0xFF, 0xFE]) {
            (CsvEncoding::Utf16Le, 2u64)
        } else if bom_slice.starts_with(&[0xFE, 0xFF]) {
            (CsvEncoding::Utf16Be, 2u64)
        } else if bom_slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
            (CsvEncoding::Utf8, 3u64)
        } else {
            (CsvEncoding::Utf8, 0u64)
        };

        let (checkpoints, record_count, had_lossy_bytes, had_unclosed_quote) =
            build_csv_checkpoints(&mut file, encoding, data_start, file_size)?;

        let sample_records = read_csv_records_range(
            &mut file,
            encoding,
            data_start,
            &checkpoints,
            record_count,
            0,
            CSV_SAMPLE_RECORDS as u32,
        )?;

        let delimiter = if title.to_ascii_lowercase().ends_with(".tsv") {
            '\t'
        } else {
            detect_delimiter(
                &sample_records
                    .iter()
                    .map(|r| r.text.as_str())
                    .collect::<Vec<_>>(),
            )
        };

        let mut max_cols = 0u32;
        let mut cols_truncated = false;
        let mut cells_truncated = false;
        let mut record_truncated = false;
        for rec in &sample_records {
            if rec.truncated {
                record_truncated = true;
            }
            let parsed = parse_delimited_record(&rec.text, delimiter);
            if parsed.cols_truncated {
                cols_truncated = true;
            }
            if parsed.cells_truncated {
                cells_truncated = true;
            }
            max_cols = max_cols.max(parsed.cells.len() as u32);
        }

        let sheet_name = title
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&title)
            .rsplit_once('.')
            .map(|(stem, _)| stem)
            .filter(|s| !s.is_empty())
            .unwrap_or("Sheet1")
            .to_string();

        Ok(Self {
            file: Mutex::new(file),
            _temp_guard: temp_guard,
            title,
            sheet_name,
            encoding,
            delimiter,
            file_size,
            data_start,
            record_count,
            checkpoints,
            observed_cols: AtomicU32::new(max_cols),
            had_lossy_bytes,
            had_unclosed_quote,
            record_truncated: AtomicBool::new(record_truncated),
            cells_truncated: AtomicBool::new(cells_truncated),
            cols_truncated: AtomicBool::new(cols_truncated),
        })
    }

    /// Reads a row and column slice from the CSV sheet (sheet 0).
    pub fn read_sheet_window_range(
        &self,
        sheet_index: u32,
        row_start: u64,
        row_count: u32,
        col_start: u32,
        col_count: u32,
    ) -> Result<SheetWindow, DocError> {
        if sheet_index != 0 {
            return Err(DocError::UnsupportedFormat {
                detail: format!("CSV file only has 1 sheet (requested #{sheet_index})."),
            });
        }

        let capped_rows = row_count.min(MAX_WINDOW_ROWS);
        let col_start_usize = (col_start as usize).min(MAX_RETURNED_COLS);
        let col_limit = (col_count as usize).min(MAX_RETURNED_COLS);

        if row_start >= self.record_count || capped_rows == 0 || col_limit == 0 {
            return Ok(SheetWindow {
                sheet_index: 0,
                start_row: row_start,
                total_rows: self.record_count,
                col_count: self.observed_cols.load(Ordering::Relaxed),
                rows: Vec::new(),
            });
        }

        let mut guard = self.file.lock().map_err(|_| DocError::Internal {
            detail: "CSV reader lock poisoned".into(),
        })?;
        let raw_records = read_csv_records_range(
            &mut guard,
            self.encoding,
            self.data_start,
            &self.checkpoints,
            self.record_count,
            row_start,
            capped_rows,
        )?;
        drop(guard);

        let mut rows = Vec::with_capacity(raw_records.len());
        let mut max_cols = self.observed_cols.load(Ordering::Relaxed);
        let mut any_rec_trunc = false;
        let mut any_cell_trunc = false;
        let mut any_col_trunc = false;

        for rec in raw_records {
            if rec.truncated {
                any_rec_trunc = true;
            }
            let parsed = parse_delimited_record(&rec.text, self.delimiter);
            if parsed.cells_truncated {
                any_cell_trunc = true;
            }
            if parsed.cols_truncated {
                any_col_trunc = true;
            }
            max_cols = max_cols.max(parsed.cells.len() as u32);
            let slice_start = col_start_usize.min(parsed.cells.len());
            let slice_end = slice_start.saturating_add(col_limit).min(parsed.cells.len());
            let row = if slice_start < slice_end {
                parsed.cells[slice_start..slice_end].to_vec()
            } else {
                Vec::new()
            };
            rows.push(row);
        }

        self.observed_cols.fetch_max(max_cols, Ordering::Relaxed);
        if any_rec_trunc {
            self.record_truncated.store(true, Ordering::Relaxed);
        }
        if any_cell_trunc {
            self.cells_truncated.store(true, Ordering::Relaxed);
        }
        if any_col_trunc {
            self.cols_truncated.store(true, Ordering::Relaxed);
        }

        Ok(SheetWindow {
            sheet_index: 0,
            start_row: row_start,
            total_rows: self.record_count,
            col_count: max_cols,
            rows,
        })
    }
}

impl FormatReader for CsvReader {
    fn metadata(&self) -> DocMetadata {
        let delim_label = match self.delimiter {
            '\t' => "TSV (tab)",
            ';' => "CSV (;)",
            _ => "CSV (,)",
        };
        let mut warnings = Vec::new();
        if self.had_lossy_bytes {
            warnings.push("Non-UTF-8 bytes detected; decoded with Windows-1252 fallback.".into());
        }
        if self.had_unclosed_quote {
            warnings.push("Unclosed quoted field detected; trailing rows may be merged.".into());
        }
        if self.record_truncated.load(Ordering::Relaxed) {
            warnings.push("A very large row exceeded 256 KB and was truncated.".into());
        }
        if self.cols_truncated.load(Ordering::Relaxed) {
            warnings.push(format!("Columns beyond {MAX_RETURNED_COLS} were omitted."));
        }
        if self.cells_truncated.load(Ordering::Relaxed) {
            warnings.push("Some cell values exceeded 2 KB and were truncated.".into());
        }

        let is_lossy = !warnings.is_empty();
        let warning = if warnings.is_empty() {
            None
        } else {
            Some(warnings.join(" "))
        };
        let encoding_label = if self.encoding == CsvEncoding::Utf8 && self.had_lossy_bytes {
            "Windows-1252"
        } else {
            self.encoding.label()
        };

        DocMetadata {
            format: DocFormat::Csv,
            route: ViewerRoute::Spreadsheet,
            title: self.title.clone(),
            display_label: delim_label.to_string(),
            language: Some(delim_label.to_string()),
            encoding: Some(encoding_label.to_string()),
            file_size: self.file_size,
            total_items: self.record_count,
            is_lossy,
            warning,
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        let sheet = self.read_sheet_window(0, start_index, count)?;
        let blocks = sheet_window_to_table_blocks(start_index, sheet.rows);
        Ok(DocWindow {
            start_index,
            total_count: self.record_count,
            blocks,
        })
    }

    fn sheets(&self) -> Vec<SheetInfo> {
        vec![SheetInfo {
            name: self.sheet_name.clone(),
            row_count: self.record_count,
            col_count: self.observed_cols.load(Ordering::Relaxed),
        }]
    }

    fn read_sheet_window(
        &self,
        sheet_index: u32,
        start_row: u64,
        row_count: u32,
    ) -> Result<SheetWindow, DocError> {
        self.read_sheet_window_range(
            sheet_index,
            start_row,
            row_count,
            0,
            MAX_RETURNED_COLS as u32,
        )
    }
}

struct RawCsvRecord {
    text: String,
    truncated: bool,
}

/// Scans the CSV/TSV file once in constant memory to build sparse RFC 4180 record-boundary
/// checkpoints. Every checkpoint offset is guaranteed to be outside quotes.
fn build_csv_checkpoints(
    file: &mut File,
    encoding: CsvEncoding,
    data_start: u64,
    file_size: u64,
) -> Result<(Vec<u64>, u64, bool, bool), DocError> {
    if file_size <= data_start {
        return Ok((vec![data_start], 0, false, false));
    }

    file.seek(SeekFrom::Start(data_start))
        .map_err(|e| DocError::Io { detail: e.to_string() })?;

    match encoding {
        CsvEncoding::Utf8 => build_csv_checkpoints_utf8(file, data_start, file_size),
        CsvEncoding::Utf16Le | CsvEncoding::Utf16Be => {
            build_csv_checkpoints_utf16(file, encoding, data_start, file_size)
        }
    }
}

fn build_csv_checkpoints_utf8(
    file: &mut File,
    data_start: u64,
    file_size: u64,
) -> Result<(Vec<u64>, u64, bool, bool), DocError> {
    let mut checkpoints = vec![data_start];
    let mut buf = vec![0u8; CSV_SCAN_BUF_BYTES];
    let mut pos = data_start;
    let mut completed_records: u64 = 0;
    let mut in_quotes = false;
    let mut pending_cr = false;
    let mut record_has_bytes = false;
    let mut had_high_bytes = false;

    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        if n == 0 {
            break;
        }
        for (i, &b) in buf[..n].iter().enumerate() {
            let abs = pos + i as u64;
            if pending_cr {
                pending_cr = false;
                completed_records += 1;
                record_has_bytes = false;
                if b == b'\n' {
                    let next_offset = abs + 1;
                    if completed_records % CSV_CHECKPOINT_STRIDE as u64 == 0
                        && next_offset < file_size
                    {
                        checkpoints.push(next_offset);
                    }
                    continue;
                } else if completed_records % CSV_CHECKPOINT_STRIDE as u64 == 0 && abs < file_size {
                    checkpoints.push(abs);
                }
            }

            if b >= 0x80 {
                had_high_bytes = true;
            }
            if b == b'"' {
                in_quotes = !in_quotes;
                record_has_bytes = true;
            } else if !in_quotes && b == b'\r' {
                pending_cr = true;
                record_has_bytes = false;
            } else if !in_quotes && b == b'\n' {
                completed_records += 1;
                record_has_bytes = false;
                let next_offset = abs + 1;
                if completed_records % CSV_CHECKPOINT_STRIDE as u64 == 0
                    && next_offset < file_size
                {
                    checkpoints.push(next_offset);
                }
            } else {
                record_has_bytes = true;
            }
        }
        pos += n as u64;
    }

    if pending_cr || record_has_bytes {
        completed_records += 1;
    }

    let had_lossy = if had_high_bytes {
        file.seek(SeekFrom::Start(data_start))
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        let mut sample = [0u8; 4096];
        let sread = file
            .read(&mut sample)
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        match std::str::from_utf8(&sample[..sread]) {
            Ok(_) => false,
            Err(e) => e.error_len().is_some(),
        }
    } else {
        false
    };

    Ok((checkpoints, completed_records, had_lossy, in_quotes))
}

fn build_csv_checkpoints_utf16(
    file: &mut File,
    encoding: CsvEncoding,
    data_start: u64,
    file_size: u64,
) -> Result<(Vec<u64>, u64, bool, bool), DocError> {
    let mut checkpoints = vec![data_start];
    let mut buf = vec![0u8; CSV_SCAN_BUF_BYTES];
    let mut pos = data_start;
    let mut carry: Option<u8> = None;
    let mut completed_records: u64 = 0;
    let mut in_quotes = false;
    let mut pending_cr = false;
    let mut record_has_units = false;

    let decode_unit = |b0: u8, b1: u8| -> u16 {
        match encoding {
            CsvEncoding::Utf16Le => u16::from_le_bytes([b0, b1]),
            CsvEncoding::Utf16Be => u16::from_be_bytes([b0, b1]),
            CsvEncoding::Utf8 => b0 as u16,
        }
    };

    let mut feed_unit = |unit: u16, unit_start: u64, unit_end: u64| {
        if pending_cr {
            pending_cr = false;
            if unit == 0x000A {
                completed_records += 1;
                record_has_units = false;
                if completed_records % CSV_CHECKPOINT_STRIDE as u64 == 0 && unit_end < file_size {
                    checkpoints.push(unit_end);
                }
                return;
            } else {
                completed_records += 1;
                record_has_units = false;
                if completed_records % CSV_CHECKPOINT_STRIDE as u64 == 0 && unit_start < file_size {
                    checkpoints.push(unit_start);
                }
            }
        }

        if unit == 0x0022 {
            in_quotes = !in_quotes;
            record_has_units = true;
        } else if !in_quotes && unit == 0x000D {
            pending_cr = true;
            record_has_units = false;
        } else if !in_quotes && unit == 0x000A {
            completed_records += 1;
            record_has_units = false;
            if completed_records % CSV_CHECKPOINT_STRIDE as u64 == 0 && unit_end < file_size {
                checkpoints.push(unit_end);
            }
        } else {
            record_has_units = true;
        }
    };

    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| DocError::Io { detail: e.to_string() })?;
        if n == 0 {
            break;
        }
        let mut i = 0usize;
        if let Some(prev) = carry.take() {
            let unit = decode_unit(prev, buf[0]);
            feed_unit(unit, pos.saturating_sub(1), pos + 1);
            i = 1;
        }
        while i + 1 < n {
            let unit = decode_unit(buf[i], buf[i + 1]);
            feed_unit(unit, pos + i as u64, pos + i as u64 + 2);
            i += 2;
        }
        if i < n {
            carry = Some(buf[i]);
        }
        pos += n as u64;
    }

    drop(feed_unit);
    if pending_cr || record_has_units || carry.is_some() {
        completed_records += 1;
    }

    Ok((checkpoints, completed_records, false, in_quotes))
}

fn read_csv_records_range(
    file: &mut File,
    encoding: CsvEncoding,
    data_start: u64,
    checkpoints: &[u64],
    total_records: u64,
    start_row: u64,
    count: u32,
) -> Result<Vec<RawCsvRecord>, DocError> {
    if total_records == 0 || start_row >= total_records || count == 0 {
        return Ok(Vec::new());
    }

    let end_row = start_row.saturating_add(count as u64).min(total_records);
    let cp_idx = (start_row / CSV_CHECKPOINT_STRIDE as u64) as usize;
    let cp_row = (cp_idx as u64) * CSV_CHECKPOINT_STRIDE as u64;
    let cp_offset = checkpoints.get(cp_idx).copied().unwrap_or(data_start);

    file.seek(SeekFrom::Start(cp_offset))
        .map_err(|e| DocError::Io { detail: e.to_string() })?;
    let mut reader = BufReader::with_capacity(32 * 1024, file);

    let mut current = cp_row;
    while current < start_row {
        let skipped = match encoding {
            CsvEncoding::Utf8 => skip_one_csv_record_utf8(&mut reader),
            CsvEncoding::Utf16Le | CsvEncoding::Utf16Be => {
                skip_one_csv_record_utf16(&mut reader, encoding)
            }
        }
        .map_err(|e| DocError::Io { detail: e.to_string() })?;
        if !skipped {
            return Ok(Vec::new());
        }
        current += 1;
    }

    let mut out = Vec::with_capacity((end_row - start_row) as usize);
    while current < end_row {
        let next = match encoding {
            CsvEncoding::Utf8 => read_one_csv_record_utf8(&mut reader, CSV_MAX_RECORD_BYTES),
            CsvEncoding::Utf16Le | CsvEncoding::Utf16Be => {
                read_one_csv_record_utf16(&mut reader, encoding, CSV_MAX_RECORD_BYTES)
            }
        }
        .map_err(|e| DocError::Io { detail: e.to_string() })?;
        let Some(rec) = next else {
            break;
        };
        out.push(rec);
        current += 1;
    }

    Ok(out)
}

fn skip_one_csv_record_utf8<R: BufRead>(reader: &mut R) -> io::Result<bool> {
    let mut in_quotes = false;
    let mut any = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(any);
        }
        any = true;
        let mut i = 0usize;
        while i < buf.len() {
            let b = buf[i];
            if b == b'"' {
                in_quotes = !in_quotes;
            } else if !in_quotes && b == b'\n' {
                reader.consume(i + 1);
                return Ok(true);
            } else if !in_quotes && b == b'\r' {
                reader.consume(i + 1);
                let next_buf = reader.fill_buf()?;
                if next_buf.first() == Some(&b'\n') {
                    reader.consume(1);
                }
                return Ok(true);
            }
            i += 1;
        }
        let len = buf.len();
        reader.consume(len);
    }
}

fn read_one_csv_record_utf8<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<RawCsvRecord>> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut truncated = false;
    let mut any = false;

    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            if !any {
                return Ok(None);
            }
            break;
        }
        any = true;
        let mut i = 0usize;
        while i < buf.len() {
            let b = buf[i];
            if b == b'"' {
                in_quotes = !in_quotes;
                if out.len() < max_bytes {
                    out.push(b);
                } else {
                    truncated = true;
                }
            } else if !in_quotes && b == b'\n' {
                reader.consume(i + 1);
                return Ok(Some(finish_csv_record_utf8(out, truncated)));
            } else if !in_quotes && b == b'\r' {
                reader.consume(i + 1);
                let next_buf = reader.fill_buf()?;
                if next_buf.first() == Some(&b'\n') {
                    reader.consume(1);
                }
                return Ok(Some(finish_csv_record_utf8(out, truncated)));
            } else if out.len() < max_bytes {
                out.push(b);
            } else {
                truncated = true;
            }
            i += 1;
        }
        let len = buf.len();
        reader.consume(len);
    }

    Ok(Some(finish_csv_record_utf8(out, truncated)))
}

fn finish_csv_record_utf8(mut bytes: Vec<u8>, truncated: bool) -> RawCsvRecord {
    if truncated {
        trim_incomplete_utf8_tail(&mut bytes);
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(s) => s.to_string(),
        Err(_) => WINDOWS_1252.decode(&bytes).0.into_owned(),
    };
    RawCsvRecord { text, truncated }
}

fn trim_incomplete_utf8_tail(bytes: &mut Vec<u8>) {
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

fn read_utf16_unit<R: BufRead>(reader: &mut R, encoding: CsvEncoding) -> io::Result<Option<u16>> {
    let mut pair = [0u8; 2];
    match reader.read(&mut pair[..1])? {
        0 => return Ok(None),
        _ => {
            if reader.read(&mut pair[1..2])? == 0 {
                return Ok(None);
            }
        }
    }
    let unit = match encoding {
        CsvEncoding::Utf16Le => u16::from_le_bytes(pair),
        CsvEncoding::Utf16Be => u16::from_be_bytes(pair),
        CsvEncoding::Utf8 => pair[0] as u16,
    };
    Ok(Some(unit))
}

fn skip_one_csv_record_utf16<R: BufRead>(reader: &mut R, encoding: CsvEncoding) -> io::Result<bool> {
    let mut in_quotes = false;
    let mut any = false;

    loop {
        let Some(unit) = read_utf16_unit(reader, encoding)? else {
            return Ok(any);
        };
        any = true;
        if unit == 0x0022 {
            in_quotes = !in_quotes;
        } else if !in_quotes && unit == 0x000A {
            return Ok(true);
        } else if !in_quotes && unit == 0x000D {
            let peek = reader.fill_buf()?;
            let is_lf = if peek.len() >= 2 {
                let next_u = match encoding {
                    CsvEncoding::Utf16Le => u16::from_le_bytes([peek[0], peek[1]]),
                    CsvEncoding::Utf16Be => u16::from_be_bytes([peek[0], peek[1]]),
                    CsvEncoding::Utf8 => 0,
                };
                next_u == 0x000A
            } else {
                false
            };
            if is_lf {
                reader.consume(2);
            }
            return Ok(true);
        }
    }
}

fn read_one_csv_record_utf16<R: BufRead>(
    reader: &mut R,
    encoding: CsvEncoding,
    max_bytes: usize,
) -> io::Result<Option<RawCsvRecord>> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut truncated = false;
    let mut any = false;

    loop {
        let Some(unit) = read_utf16_unit(reader, encoding)? else {
            if !any {
                return Ok(None);
            }
            break;
        };
        any = true;
        if unit == 0x0022 {
            in_quotes = !in_quotes;
            append_utf16_unit(&mut out, unit, encoding, max_bytes, &mut truncated);
        } else if !in_quotes && unit == 0x000A {
            break;
        } else if !in_quotes && unit == 0x000D {
            // Peek without consuming when the next unit is not LF.
            let peek = reader.fill_buf()?;
            let is_lf = if peek.len() >= 2 {
                let next_u = match encoding {
                    CsvEncoding::Utf16Le => u16::from_le_bytes([peek[0], peek[1]]),
                    CsvEncoding::Utf16Be => u16::from_be_bytes([peek[0], peek[1]]),
                    CsvEncoding::Utf8 => 0,
                };
                next_u == 0x000A
            } else {
                false
            };
            if is_lf {
                reader.consume(2);
            }
            break;
        } else {
            append_utf16_unit(&mut out, unit, encoding, max_bytes, &mut truncated);
        }
    }

    let text = match encoding {
        CsvEncoding::Utf16Le => UTF_16LE.decode(&out).0.into_owned(),
        CsvEncoding::Utf16Be => UTF_16BE.decode(&out).0.into_owned(),
        CsvEncoding::Utf8 => String::new(),
    };
    Ok(Some(RawCsvRecord { text, truncated }))
}

fn append_utf16_unit(
    out: &mut Vec<u8>,
    unit: u16,
    encoding: CsvEncoding,
    max_bytes: usize,
    truncated: &mut bool,
) {
    if out.len() + 2 <= max_bytes {
        let bytes = match encoding {
            CsvEncoding::Utf16Le => unit.to_le_bytes(),
            CsvEncoding::Utf16Be => unit.to_be_bytes(),
            CsvEncoding::Utf8 => unit.to_le_bytes(),
        };
        out.extend_from_slice(&bytes);
    } else {
        *truncated = true;
    }
}

fn detect_delimiter(sample: &[&str]) -> char {
    let candidates = [',', ';', '\t'];
    let mut best = ',';
    let mut best_score = 0usize;
    for &delim in &candidates {
        let mut total = 0usize;
        for record in sample {
            total += count_unquoted(record, delim);
        }
        if total > best_score {
            best_score = total;
            best = delim;
        }
    }
    best
}

fn count_unquoted(text: &str, target: char) -> usize {
    let mut in_quotes = false;
    let mut count = 0usize;
    for ch in text.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && ch == target {
            count += 1;
        }
    }
    count
}

struct ParsedCsvRow {
    cells: Vec<String>,
    cells_truncated: bool,
    cols_truncated: bool,
}

fn parse_delimited_record(record: &str, delimiter: char) -> ParsedCsvRow {
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = record.chars().peekable();
    let mut in_quotes = false;
    let mut cell_truncated = false;
    let mut any_cell_truncated = false;
    let mut cols_truncated = false;
    let ellipsis_len = '…'.len_utf8();

    let push_char = |buf: &mut String, ch: char, trunc: &mut bool| {
        if *trunc {
            return;
        }
        if buf.len() + ch.len_utf8() <= MAX_CELL_BYTES {
            buf.push(ch);
        } else {
            while buf.len() + ellipsis_len > MAX_CELL_BYTES {
                if buf.pop().is_none() {
                    break;
                }
            }
            buf.push('…');
            *trunc = true;
        }
    };

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    push_char(&mut current, '"', &mut cell_truncated);
                } else {
                    in_quotes = false;
                }
            } else {
                push_char(&mut current, ch, &mut cell_truncated);
            }
        } else if ch == '"' && current.is_empty() && !cell_truncated {
            in_quotes = true;
        } else if ch == delimiter {
            if cell_truncated {
                any_cell_truncated = true;
            }
            if cells.len() < MAX_RETURNED_COLS {
                cells.push(std::mem::take(&mut current));
            } else {
                cols_truncated = true;
                current.clear();
            }
            cell_truncated = false;
        } else {
            push_char(&mut current, ch, &mut cell_truncated);
        }
    }

    if cell_truncated {
        any_cell_truncated = true;
    }
    if cells.len() < MAX_RETURNED_COLS {
        cells.push(current);
    } else {
        cols_truncated = true;
    }

    ParsedCsvRow {
        cells,
        cells_truncated: any_cell_truncated,
        cols_truncated,
    }
}

/// Convenience helper for parsing a single RFC 4180 CSV/TSV record into cells.
pub fn parse_delimited_row(line: &str, delimiter: char) -> Vec<String> {
    parse_delimited_record(line, delimiter).cells
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::{CellErrorType, ExcelDateTimeType};
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn unique_temp_path(label: &str) -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "docsview_sheets_test_{}_{}_{}",
            std::process::id(),
            id,
            label
        ))
    }

    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        fn new(label: &str, bytes: &[u8]) -> Self {
            let path = unique_temp_path(label);
            let mut f = File::create(&path).unwrap();
            f.write_all(bytes).unwrap();
            f.flush().unwrap();
            Self { path }
        }

        fn open(&self) -> File {
            File::open(&self.path).unwrap()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn build_synthetic_xlsx(long_cell: &str) -> Vec<u8> {
        let cursor = io::Cursor::new(Vec::new());
        let mut zip = ZipWriter::new(cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        let content_types = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#;

        let root_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;

        let workbook_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Summary" sheetId="1" r:id="rId1"/>
    <sheet name="Details" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#;

        let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

        let styles_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font/></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border/></borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="2">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
    <xf numFmtId="14" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>
  </cellXfs>
</styleSheet>"#;

        let sheet1_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>Item</t></is></c>
      <c r="B1" t="inlineStr"><is><t>Count</t></is></c>
      <c r="C1" t="inlineStr"><is><t>Price</t></is></c>
      <c r="D1" t="inlineStr"><is><t>Active</t></is></c>
    </row>
    <row r="2">
      <c r="A2" t="inlineStr"><is><t>Widget</t></is></c>
      <c r="B2"><v>42</v></c>
      <c r="C2"><v>3.141500</v></c>
      <c r="D2" t="b"><v>1</v></c>
    </row>
    <row r="3">
      <c r="A3" t="inlineStr"><is><t>Calc</t></is></c>
      <c r="B3"><f>B2*2</f><v>84</v></c>
      <c r="C3" s="1"><v>46000</v></c>
      <c r="D3" t="e"><v>#DIV/0!</v></c>
    </row>
    <row r="4">
      <c r="A4" t="inlineStr"><is><t>{long_cell}</t></is></c>
      <c r="C4" t="b"><v>0</v></c>
    </row>
  </sheetData>
</worksheet>"#
        );

        let sheet2_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>Region</t></is></c>
      <c r="B1" t="inlineStr"><is><t>Total</t></is></c>
    </row>
    <row r="2">
      <c r="A2" t="inlineStr"><is><t>North</t></is></c>
      <c r="B2"><v>123.5</v></c>
    </row>
  </sheetData>
</worksheet>"#;

        for (name, body) in [
            ("[Content_Types].xml", content_types.as_bytes()),
            ("_rels/.rels", root_rels.as_bytes()),
            ("xl/workbook.xml", workbook_xml.as_bytes()),
            ("xl/_rels/workbook.xml.rels", workbook_rels.as_bytes()),
            ("xl/styles.xml", styles_xml.as_bytes()),
            ("xl/worksheets/sheet1.xml", sheet1_xml.as_bytes()),
            ("xl/worksheets/sheet2.xml", sheet2_xml.as_bytes()),
        ] {
            zip.start_file(name, opts).unwrap();
            zip.write_all(body).unwrap();
        }

        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn opens_synthetic_multi_sheet_xlsx_and_formats_cells() {
        let long_text = "x".repeat(3000);
        let bytes = build_synthetic_xlsx(&long_text);
        let tmp = TempFile::new("multi.xlsx", &bytes);
        let reader =
            SpreadsheetReader::open(tmp.open(), DocFormat::Xlsx, "multi.xlsx".into(), None)
                .unwrap();

        let sheets = reader.sheets();
        assert_eq!(sheets.len(), 2);
        assert_eq!(sheets[0].name, "Summary");
        assert_eq!(sheets[0].row_count, 4);
        assert_eq!(sheets[0].col_count, 4);
        assert_eq!(sheets[1].name, "Details");

        let w0 = reader.read_sheet_window(0, 0, 10).unwrap();
        assert_eq!(w0.rows.len(), 4);
        assert_eq!(w0.rows[0], vec!["Item", "Count", "Price", "Active"]);
        assert_eq!(w0.rows[1], vec!["Widget", "42", "3.1415", "TRUE"]);
        assert_eq!(w0.rows[2], vec!["Calc", "84", "2025-12-09", "#DIV/0!"]);
        assert!(w0.rows[3][0].len() <= MAX_CELL_BYTES);
        assert!(w0.rows[3][0].ends_with('…'));
        assert_eq!(w0.rows[3][1], "");
        assert_eq!(w0.rows[3][2], "FALSE");
        assert_eq!(w0.rows[3][3], "");

        let warn = reader.metadata().warning.unwrap_or_default();
        assert!(warn.contains("2 KB"));

        // Column + row sub-slice bounds check.
        let slice = reader.read_sheet_window_range(0, 1, 2, 1, 2).unwrap();
        assert_eq!(slice.rows, vec![vec!["42", "3.1415"], vec!["84", "2025-12-09"]]);
        assert!(reader
            .read_sheet_window_range(0, 99, 5, 0, 4)
            .unwrap()
            .rows
            .is_empty());

        // Sheet switching to sheet 2 populates its dimensions cleanly.
        let w1 = reader.read_sheet_window(1, 0, 10).unwrap();
        assert_eq!(w1.rows, vec![vec!["Region", "Total"], vec!["North", "123.5"]]);
        let updated_sheets = reader.sheets();
        assert_eq!(updated_sheets[1].row_count, 2);
        assert_eq!(updated_sheets[1].col_count, 2);

        // Out-of-range sheet returns UnsupportedFormat.
        assert!(matches!(
            reader.read_sheet_window(2, 0, 10),
            Err(DocError::UnsupportedFormat { .. })
        ));

        // read_window emits Table block with headers on start_index=0.
        let win = reader.read_window(0, 2).unwrap();
        assert_eq!(win.blocks.len(), 1);
        match &win.blocks[0] {
            ContentBlock::Table { headers, rows } => {
                assert_eq!(headers, &vec!["Item", "Count", "Price", "Active"]);
                assert_eq!(rows.len(), 1);
            }
            _ => panic!("expected table block"),
        }
    }

    #[test]
    fn formats_numbers_dates_errors_and_truncates_utf8_safely() {
        assert_eq!(format_float(-0.0), "0");
        assert_eq!(format_float(42.0), "42");
        assert_eq!(format_float(3.141500), "3.1415");
        assert_eq!(format_float(0.1 + 0.2), "0.3");
        assert_eq!(format_float(1e-9), "0.000000001");
        assert_eq!(format_float(f64::NAN), "NaN");

        let dt_date = ExcelDateTime::new(46000.0, ExcelDateTimeType::DateTime, false);
        assert_eq!(format_excel_datetime(&dt_date), "2025-12-09");
        let dt_time = ExcelDateTime::new(0.5, ExcelDateTimeType::DateTime, false);
        assert_eq!(format_excel_datetime(&dt_time), "12:00");
        let dt_1904 = ExcelDateTime::new(0.0, ExcelDateTimeType::DateTime, true);
        assert_eq!(format_excel_datetime(&dt_1904), "1904-01-01");
        let dt_dur = ExcelDateTime::new(1.5, ExcelDateTimeType::TimeDelta, false);
        assert_eq!(format_excel_datetime(&dt_dur), "36:00");

        let (err_txt, err_trunc) = format_cell_checked(&Data::Error(CellErrorType::NA));
        assert_eq!(err_txt, "#N/A");
        assert!(!err_trunc);

        let emoji_str = "😀".repeat(600); // 2400 UTF-8 bytes
        let (cut, was_trunc) = truncate_utf8_bytes(emoji_str, MAX_CELL_BYTES);
        assert!(was_trunc);
        assert!(cut.len() <= MAX_CELL_BYTES);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn rejects_empty_corrupt_and_password_workbook_errors() {
        let empty = TempFile::new("empty.xlsx", b"");
        assert!(matches!(
            SpreadsheetReader::open(empty.open(), DocFormat::Xlsx, "empty.xlsx".into(), None),
            Err(DocError::DamagedFile { .. })
        ));

        let bad_xlsx = TempFile::new("bad.xlsx", b"not a valid xlsx zip");
        assert!(matches!(
            SpreadsheetReader::open(bad_xlsx.open(), DocFormat::Xlsx, "bad.xlsx".into(), None),
            Err(DocError::DamagedFile { .. })
        ));

        let bad_xls = TempFile::new("bad.xls", b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1corrupt");
        assert!(matches!(
            SpreadsheetReader::open(bad_xls.open(), DocFormat::Xls, "bad.xls".into(), None),
            Err(DocError::DamagedFile { .. })
        ));

        let mut empty_zip_buf = io::Cursor::new(Vec::new());
        let mut zw = ZipWriter::new(&mut empty_zip_buf);
        zw.start_file("hello.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"not a workbook").unwrap();
        zw.finish().unwrap();
        let fake_zip = TempFile::new("fake.xlsx", empty_zip_buf.get_ref());
        assert!(matches!(
            SpreadsheetReader::open(fake_zip.open(), DocFormat::Xlsx, "fake.xlsx".into(), None),
            Err(DocError::DamagedFile { .. })
        ));

        assert!(matches!(
            map_xlsx_error(XlsxError::Password),
            DocError::UnsupportedFormat { .. }
        ));
        assert!(matches!(
            map_xls_error(XlsError::Password),
            DocError::UnsupportedFormat { .. }
        ));
        assert!(matches!(
            map_ods_error(OdsError::Password),
            DocError::UnsupportedFormat { .. }
        ));

        for raw in [
            "invalid Zip archive: Could not find EOCD",
            "Corrupt central directory offset",
            "Invalid Zip archive header",
            "invalid digital signature header",
        ] {
            assert_eq!(
                friendly_archive_error("Could not read XLSX workbook", raw),
                "This spreadsheet file appears incomplete or damaged."
            );
        }
    }

    #[test]
    fn csv_handles_quotes_multiline_crlf_utf8_and_bounds() {
        let data = "\u{FEFF}Name,Note,Score\r\n\"Smith, Alice\",\"Line 1\r\nLine \"\"2\"\"\",98.5\r\nمرحبا,😀🎉,100\r\n";
        let tmp = TempFile::new("sample.csv", data.as_bytes());
        let reader = CsvReader::open(tmp.open(), "sample.csv".into(), None).unwrap();

        let sheets = reader.sheets();
        assert_eq!(sheets.len(), 1);
        assert_eq!(sheets[0].name, "sample");
        assert_eq!(sheets[0].row_count, 3);
        assert_eq!(sheets[0].col_count, 3);

        let win = reader.read_sheet_window(0, 0, 10).unwrap();
        assert_eq!(win.rows.len(), 3);
        assert_eq!(win.rows[0], vec!["Name", "Note", "Score"]);
        assert_eq!(win.rows[1], vec!["Smith, Alice", "Line 1\r\nLine \"2\"", "98.5"]);
        assert_eq!(win.rows[2], vec!["مرحبا", "😀🎉", "100"]);

        let sub = reader.read_sheet_window_range(0, 1, 2, 1, 1).unwrap();
        assert_eq!(sub.rows, vec![vec!["Line 1\r\nLine \"2\""], vec!["😀🎉"]]);
        assert!(reader.read_sheet_window(0, 10, 5).unwrap().rows.is_empty());
        assert!(reader.read_sheet_window(0, 0, 0).unwrap().rows.is_empty());
        assert!(matches!(
            reader.read_sheet_window(1, 0, 5),
            Err(DocError::UnsupportedFormat { .. })
        ));
    }

    #[test]
    fn csv_handles_checkpoints_unclosed_quote_tsv_utf16_and_empty() {
        // Many rows crossing multiple sparse checkpoints.
        let mut big = String::from("id,label\n");
        for i in 1..=350 {
            big.push_str(&format!("{i},row-{i}\n"));
        }
        let big_tmp = TempFile::new("big.csv", big.as_bytes());
        let big_reader = CsvReader::open(big_tmp.open(), "big.csv".into(), None).unwrap();
        assert_eq!(big_reader.sheets()[0].row_count, 351);
        let mid = big_reader.read_sheet_window(0, 260, 3).unwrap();
        assert_eq!(mid.rows[0], vec!["260", "row-260"]);
        assert_eq!(mid.rows[2], vec!["262", "row-262"]);

        // Unclosed quote warns cleanly instead of panicking.
        let broken = TempFile::new("broken.csv", b"a,b\n\"unterminated,field\nstill inside");
        let broken_reader = CsvReader::open(broken.open(), "broken.csv".into(), None).unwrap();
        assert!(broken_reader
            .metadata()
            .warning
            .unwrap_or_default()
            .contains("Unclosed quoted field"));

        // TSV detection.
        let tsv = TempFile::new("data.tsv", b"a\tb\tc\n1\t2\t3\n");
        let tsv_reader = CsvReader::open(tsv.open(), "data.tsv".into(), None).unwrap();
        assert_eq!(
            tsv_reader.read_sheet_window(0, 0, 5).unwrap().rows,
            vec![vec!["a", "b", "c"], vec!["1", "2", "3"]]
        );

        // UTF-16 LE BOM CSV.
        let mut u16_bytes = vec![0xFF, 0xFE];
        for cu in "col1,col2\r\ncafé,42\r\n".encode_utf16() {
            u16_bytes.extend_from_slice(&cu.to_le_bytes());
        }
        let u16_tmp = TempFile::new("u16.csv", &u16_bytes);
        let u16_reader = CsvReader::open(u16_tmp.open(), "u16.csv".into(), None).unwrap();
        assert_eq!(u16_reader.metadata().encoding.as_deref(), Some("UTF-16 LE"));
        assert_eq!(
            u16_reader.read_sheet_window(0, 0, 5).unwrap().rows,
            vec![vec!["col1", "col2"], vec!["café", "42"]]
        );

        // Empty CSV.
        let empty = TempFile::new("empty.csv", b"");
        let empty_reader = CsvReader::open(empty.open(), "empty.csv".into(), None).unwrap();
        assert_eq!(empty_reader.sheets()[0].row_count, 0);
        assert!(empty_reader.read_sheet_window(0, 0, 5).unwrap().rows.is_empty());

        // Long UTF-8 cell truncation in CSV sets warning.
        let long_csv = format!("h\n{}\n", "😀".repeat(600));
        let long_tmp = TempFile::new("long.csv", long_csv.as_bytes());
        let long_reader = CsvReader::open(long_tmp.open(), "long.csv".into(), None).unwrap();
        let row = &long_reader.read_sheet_window(0, 1, 1).unwrap().rows[0][0];
        assert!(row.len() <= MAX_CELL_BYTES);
        assert!(row.ends_with('…'));
        assert!(long_reader
            .metadata()
            .warning
            .unwrap_or_default()
            .contains("2 KB"));
    }
}
