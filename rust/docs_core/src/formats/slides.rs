use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader as XmlReader;
use quick_xml::XmlVersion;
use zip::result::ZipError;
use zip::ZipArchive;

use crate::formats::FormatReader;
use crate::model::{
    ContentBlock, DocError, DocFormat, DocMetadata, DocWindow, SpanKind, TextSpan, TextStyle,
    ViewerRoute,
};
use crate::text_index::utf16_index;

const MAX_ARCHIVE_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 10_000;
const MAX_XML_BYTES: usize = 16 * 1024 * 1024;
const MAX_META_XML_BYTES: usize = 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES: usize = 24 * 1024 * 1024;
const MAX_SLIDES: usize = 500;
const MAX_TABLE_ROWS: usize = 500;
const MAX_TABLE_COLS: usize = 64;
const MAX_CELL_CHARS: usize = 2048;
const MAX_BLOCKS_PER_SLIDE: usize = 500;
const MAX_TOTAL_BLOCKS: usize = 20_000;
const MAX_NOTES_CHARS: usize = 8000;

const DEFAULT_SLIDE_WIDTH_PT: f32 = 960.0;
const DEFAULT_SLIDE_HEIGHT_PT: f32 = 540.0;
const EMU_PER_POINT: f32 = 12_700.0;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempGuard(Option<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Default)]
struct ParseBudget {
    image_bytes_used: usize,
    total_blocks_used: usize,
    truncated: bool,
    warnings: Vec<String>,
}

impl ParseBudget {
    fn note_warning(&mut self, msg: &str) {
        self.truncated = true;
        if !self.warnings.iter().any(|w| w == msg) && self.warnings.len() < 4 {
            self.warnings.push(msg.to_string());
        }
    }
}

#[derive(Debug, Clone)]
struct RelEntry {
    target: String,
    rel_type: String,
    external: bool,
}

/// Reader for PPTX and ODP slide presentations.
/// Exposes both slide-by-slide reads (`slide_count` / `read_slide_blocks`) and
/// flat block windowing (`read_window`) backed by a compact `(slide, block)` index.
pub struct SlidesReader {
    title: String,
    format: DocFormat,
    file_size: u64,
    slides: Vec<Vec<ContentBlock>>,
    flat_index: Vec<(u32, u32)>,
    warning: Option<String>,
}

impl SlidesReader {
    pub fn open(
        mut file: File,
        format: DocFormat,
        title: String,
        fallback_cache_dir: Option<&str>,
    ) -> Result<Self, DocError> {
        let mut temp_guard = TempGuard(None);
        let file_size = match file.seek(SeekFrom::End(0)) {
            Ok(size) => {
                file.seek(SeekFrom::Start(0))
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                size
            }
            Err(_) => {
                let cache_dir = fallback_cache_dir.ok_or_else(|| DocError::Io {
                    detail: "Presentation stream is not seekable and no cache directory provided."
                        .into(),
                })?;
                let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let tmp_path = PathBuf::from(cache_dir)
                    .join(format!("docsview_slides_{}_{}.tmp", std::process::id(), id));
                let mut tmp = File::create(&tmp_path)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                let copied = io::copy(&mut file.take(MAX_ARCHIVE_FILE_BYTES + 1), &mut tmp)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                drop(tmp);
                if copied > MAX_ARCHIVE_FILE_BYTES {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(DocError::DamagedFile {
                        detail: "Presentation file exceeds the 256 MB safety limit.".into(),
                    });
                }
                file = File::open(&tmp_path)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                temp_guard = TempGuard(Some(tmp_path));
                copied
            }
        };

        if file_size == 0 {
            return Err(DocError::DamagedFile {
                detail: "This presentation file is empty.".into(),
            });
        }

        let mut archive = ZipArchive::new(file).map_err(|e| DocError::DamagedFile {
            detail: friendly_zip_error(&e),
        })?;

        if archive.len() > MAX_ZIP_ENTRIES {
            return Err(DocError::DamagedFile {
                detail: format!(
                    "Presentation archive contains too many entries ({}).",
                    archive.len()
                ),
            });
        }

        let mut budget = ParseBudget::default();
        let (detected_title, slides) = match format {
            DocFormat::Odp => parse_odp(&mut archive, &mut budget)?,
            _ => parse_pptx(&mut archive, &mut budget)?,
        };

        if slides.is_empty() {
            return Err(DocError::DamagedFile {
                detail: "No slides were found in this presentation.".into(),
            });
        }

        let mut flat_index = Vec::new();
        for (s_idx, blocks) in slides.iter().enumerate() {
            for b_idx in 0..blocks.len() {
                flat_index.push((s_idx as u32, b_idx as u32));
            }
        }

        let final_title = detected_title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or(title);

        let mut warn_parts =
            vec!["Approximate slide layout; animations, charts, and transitions are omitted.".into()];
        if budget.truncated {
            warn_parts.extend(budget.warnings);
        }
        let warning = Some(warn_parts.join(" "));

        // Explicit drop keeps temporary spool file alive until all ZIP reads finish.
        drop(archive);
        drop(temp_guard);

        Ok(Self {
            title: final_title,
            format,
            file_size,
            slides,
            flat_index,
            warning,
        })
    }
}

impl FormatReader for SlidesReader {
    fn metadata(&self) -> DocMetadata {
        DocMetadata {
            format: self.format,
            route: ViewerRoute::Slides,
            title: self.title.clone(),
            display_label: self.format.display_label().to_string(),
            language: Some(format!("{} slides", self.slides.len())),
            encoding: Some("UTF-8".into()),
            file_size: self.file_size,
            total_items: self.flat_index.len() as u64,
            is_lossy: true,
            warning: self.warning.clone(),
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        let total = self.flat_index.len() as u64;
        if start_index >= total || count == 0 {
            return Ok(DocWindow {
                start_index,
                total_count: total,
                blocks: Vec::new(),
            });
        }
        let s = start_index as usize;
        let e = (s.saturating_add(count as usize)).min(self.flat_index.len());
        let mut blocks = Vec::with_capacity(e - s);
        for &(slide_idx, block_idx) in &self.flat_index[s..e] {
            if let Some(block) = self
                .slides
                .get(slide_idx as usize)
                .and_then(|slide| slide.get(block_idx as usize))
            {
                blocks.push(block.clone());
            }
        }
        Ok(DocWindow {
            start_index,
            total_count: total,
            blocks,
        })
    }

    fn slide_count(&self) -> u32 {
        self.slides.len() as u32
    }

    fn read_slide_blocks(&self, index: u32) -> Result<Vec<ContentBlock>, DocError> {
        self.slides.get(index as usize).cloned().ok_or_else(|| {
            DocError::Io {
                detail: format!(
                    "Slide index {index} is out of range (total {}).",
                    self.slides.len()
                ),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// PPTX parsing
// ---------------------------------------------------------------------------

fn parse_pptx<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    budget: &mut ParseBudget,
) -> Result<(Option<String>, Vec<Vec<ContentBlock>>), DocError> {
    let title = read_zip_text_opt(archive, "docProps/core.xml", MAX_META_XML_BYTES)?
        .and_then(|xml| extract_dc_title(&xml));

    let pres_xml = read_zip_text_opt(archive, "ppt/presentation.xml", MAX_XML_BYTES)?;
    let pres_rels = read_zip_text_opt(archive, "ppt/_rels/presentation.xml.rels", MAX_META_XML_BYTES)?
        .map(|xml| parse_rels(&xml))
        .unwrap_or_default();

    let (width_pt, height_pt, ordered_rids) = match pres_xml.as_deref() {
        Some(xml) => parse_presentation_xml(xml)?,
        None => (DEFAULT_SLIDE_WIDTH_PT, DEFAULT_SLIDE_HEIGHT_PT, Vec::new()),
    };

    let mut slide_paths: Vec<String> = Vec::new();
    for rid in ordered_rids {
        if let Some(rel) = pres_rels.get(&rid) {
            if rel.external {
                continue;
            }
            if let Some(resolved) = resolve_zip_path("ppt", &rel.target) {
                if !slide_paths.contains(&resolved) {
                    slide_paths.push(resolved);
                }
            }
        }
    }

    // Fallback: discover ppt/slides/slideN.xml directly and naturally sort by N.
    if slide_paths.is_empty() {
        let mut discovered: Vec<(u64, String)> = Vec::new();
        for name_res in archive.file_names() {
            let Ok(name) = name_res else {
                continue;
            };
            let normalized = name.as_ref();
            if let Some(num) = parse_pptx_slide_number(normalized) {
                discovered.push((num, normalized.to_string()));
            }
        }
        discovered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        slide_paths = discovered.into_iter().map(|(_, p)| p).collect();
    }

    if slide_paths.len() > MAX_SLIDES {
        slide_paths.truncate(MAX_SLIDES);
        budget.note_warning("Some slides were omitted because the deck exceeds 500 slides.");
    }

    let mut slides = Vec::new();
    for path in slide_paths {
        if budget.total_blocks_used >= MAX_TOTAL_BLOCKS {
            budget.note_warning("Some slides were omitted because the content limit was reached.");
            break;
        }
        let Some(slide_xml) = read_zip_text_opt(archive, &path, MAX_XML_BYTES)? else {
            continue;
        };
        let rels_path = build_rels_path(&path);
        let base_dir = parent_dir(&path);
        let slide_rels = read_zip_text_opt(archive, &rels_path, MAX_META_XML_BYTES)?
            .map(|xml| parse_rels(&xml))
            .unwrap_or_default();

        let slide_index = slides.len() as u32;
        let blocks = parse_pptx_slide(
            &slide_xml,
            base_dir,
            &slide_rels,
            archive,
            slide_index,
            width_pt,
            height_pt,
            budget,
        )?;
        slides.push(blocks);
    }

    Ok((title, slides))
}

fn parse_pptx_slide_number(path: &str) -> Option<u64> {
    let lower = path.to_ascii_lowercase();
    let rest = lower.strip_prefix("ppt/slides/slide")?;
    let digits = rest.strip_suffix(".xml")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()
}

fn parse_presentation_xml(xml: &str) -> Result<(f32, f32, Vec<String>), DocError> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;

    let mut width_pt = DEFAULT_SLIDE_WIDTH_PT;
    let mut height_pt = DEFAULT_SLIDE_HEIGHT_PT;
    let mut rids = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "sldSz" => {
                        if let Some(cx) = attr_value(&e, &["cx"]).and_then(|v| v.parse::<f32>().ok())
                        {
                            let pt = cx / EMU_PER_POINT;
                            if pt.is_finite() && pt > 10.0 && pt < 10_000.0 {
                                width_pt = pt;
                            }
                        }
                        if let Some(cy) = attr_value(&e, &["cy"]).and_then(|v| v.parse::<f32>().ok())
                        {
                            let pt = cy / EMU_PER_POINT;
                            if pt.is_finite() && pt > 10.0 && pt < 10_000.0 {
                                height_pt = pt;
                            }
                        }
                    }
                    "sldId" => {
                        if let Some(rid) = attr_local_value(&e, "id") {
                            if !rid.is_empty() {
                                rids.push(rid);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(DocError::DamagedFile {
                    detail: format!("Malformed PPTX presentation.xml: {e}"),
                });
            }
            _ => {}
        }
    }

    Ok((width_pt, height_pt, rids))
}

fn parse_rels(xml: &str) -> HashMap<String, RelEntry> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;
    let mut map = HashMap::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "Relationship" {
                    let id = attr_value(&e, &["Id"]).unwrap_or_default();
                    let target = attr_value(&e, &["Target"]).unwrap_or_default();
                    let rel_type = attr_value(&e, &["Type"]).unwrap_or_default();
                    let external = attr_value(&e, &["TargetMode"])
                        .map(|m| m.eq_ignore_ascii_case("External"))
                        .unwrap_or(false);
                    if !id.is_empty() && !target.is_empty() {
                        map.insert(
                            id,
                            RelEntry {
                                target,
                                rel_type,
                                external,
                            },
                        );
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    map
}

#[derive(Default)]
struct PptxParagraph {
    text: String,
    spans: Vec<TextSpan>,
    level: u8,
    has_bullet: bool,
    bullet_none: bool,
}

#[derive(Default)]
struct PptxRunStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    link_url: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn parse_pptx_slide<R: Read + Seek>(
    xml: &str,
    base_dir: &str,
    rels: &HashMap<String, RelEntry>,
    archive: &mut ZipArchive<R>,
    slide_index: u32,
    width_pt: f32,
    height_pt: f32,
    budget: &mut ParseBudget,
) -> Result<Vec<ContentBlock>, DocError> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;

    let mut content_blocks: Vec<ContentBlock> = Vec::new();
    let mut slide_title: Option<String> = None;

    // Shape state
    let mut in_sp = false;
    let mut ph_type: Option<String> = None;
    let mut in_tx_body = false;

    // Table state
    let mut in_tbl = false;
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Option<Vec<String>> = None;
    let mut current_cell_paras: Vec<String> = Vec::new();
    let mut current_cell_text = String::new();
    let mut in_tc = false;

    // Paragraph / run state
    let mut in_para = false;
    let mut para = PptxParagraph::default();
    let mut in_run = false;
    let mut run_style = PptxRunStyle::default();
    let mut run_start_utf16 = 0u32;
    let mut in_t = false;

    // Picture state
    let mut in_pic = false;
    let mut pic_alt: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "sp" if !in_tbl => {
                        in_sp = true;
                        ph_type = None;
                    }
                    "ph" if in_sp => {
                        ph_type = attr_value(&e, &["type"]).or_else(|| Some("body".into()));
                    }
                    "txBody" if in_sp => {
                        in_tx_body = true;
                    }
                    "pic" => {
                        in_pic = true;
                        pic_alt = None;
                    }
                    "cNvPr" if in_pic => {
                        pic_alt = attr_value(&e, &["descr"])
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| attr_value(&e, &["name"]).filter(|s| !s.trim().is_empty()));
                    }
                    "blip" if in_pic || !in_tbl => {
                        if content_blocks.len() < MAX_BLOCKS_PER_SLIDE
                            && budget.total_blocks_used < MAX_TOTAL_BLOCKS
                        {
                            if let Some(rid) = attr_local_value(&e, "embed") {
                                if let Some(block) = load_rel_image(
                                    &rid,
                                    rels,
                                    base_dir,
                                    archive,
                                    pic_alt.clone(),
                                    budget,
                                ) {
                                    content_blocks.push(block);
                                    budget.total_blocks_used += 1;
                                }
                            }
                        }
                    }
                    "tbl" => {
                        in_tbl = true;
                        table_rows.clear();
                    }
                    "tr" if in_tbl => {
                        if table_rows.len() < MAX_TABLE_ROWS {
                            current_row = Some(Vec::new());
                        } else {
                            current_row = None;
                            budget.note_warning("Large slide table was truncated.");
                        }
                    }
                    "tc" if in_tbl && current_row.is_some() => {
                        in_tc = true;
                        current_cell_paras.clear();
                        current_cell_text.clear();
                    }
                    "p" if (in_tx_body || in_tc) => {
                        in_para = true;
                        para = PptxParagraph::default();
                    }
                    "pPr" if in_para => {
                        if let Some(lvl) =
                            attr_value(&e, &["lvl"]).and_then(|v| v.parse::<u8>().ok())
                        {
                            para.level = lvl.min(4);
                        }
                    }
                    "buNone" if in_para => {
                        para.bullet_none = true;
                    }
                    "buChar" | "buAutoNum" if in_para => {
                        para.has_bullet = true;
                    }
                    "r" if in_para => {
                        in_run = true;
                        run_style = PptxRunStyle::default();
                        run_start_utf16 = utf16_index(&para.text, para.text.len());
                    }
                    "rPr" if in_run => {
                        apply_pptx_rpr(&e, &mut run_style);
                    }
                    "hlinkClick" if in_run => {
                        if let Some(rid) = attr_local_value(&e, "id") {
                            if let Some(rel) = rels.get(&rid) {
                                run_style.link_url = sanitize_link_url(&rel.target);
                            }
                        }
                    }
                    "t" if in_para => {
                        in_t = true;
                    }
                    "br" if in_para => {
                        if in_tc {
                            current_cell_text.push(' ');
                        } else {
                            para.text.push('\n');
                        }
                    }
                    "tab" if in_para => {
                        if in_tc {
                            current_cell_text.push('\t');
                        } else {
                            para.text.push('\t');
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "ph" if in_sp => {
                        ph_type = attr_value(&e, &["type"]).or_else(|| Some("body".into()));
                    }
                    "cNvPr" if in_pic => {
                        pic_alt = attr_value(&e, &["descr"])
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| attr_value(&e, &["name"]).filter(|s| !s.trim().is_empty()));
                    }
                    "blip" => {
                        if content_blocks.len() < MAX_BLOCKS_PER_SLIDE
                            && budget.total_blocks_used < MAX_TOTAL_BLOCKS
                        {
                            if let Some(rid) = attr_local_value(&e, "embed") {
                                if let Some(block) = load_rel_image(
                                    &rid,
                                    rels,
                                    base_dir,
                                    archive,
                                    pic_alt.clone(),
                                    budget,
                                ) {
                                    content_blocks.push(block);
                                    budget.total_blocks_used += 1;
                                }
                            }
                        }
                    }
                    "pPr" if in_para => {
                        if let Some(lvl) =
                            attr_value(&e, &["lvl"]).and_then(|v| v.parse::<u8>().ok())
                        {
                            para.level = lvl.min(4);
                        }
                    }
                    "buNone" if in_para => {
                        para.bullet_none = true;
                    }
                    "buChar" | "buAutoNum" if in_para => {
                        para.has_bullet = true;
                    }
                    "rPr" if in_run => {
                        apply_pptx_rpr(&e, &mut run_style);
                    }
                    "hlinkClick" if in_run => {
                        if let Some(rid) = attr_local_value(&e, "id") {
                            if let Some(rel) = rels.get(&rid) {
                                run_style.link_url = sanitize_link_url(&rel.target);
                            }
                        }
                    }
                    "br" if in_para => {
                        if in_tc {
                            current_cell_text.push(' ');
                        } else {
                            para.text.push('\n');
                        }
                    }
                    "tab" if in_para => {
                        if in_tc {
                            current_cell_text.push('\t');
                        } else {
                            para.text.push('\t');
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) if in_t => {
                let s = t.xml_content(XmlVersion::Implicit1_0);
                if in_tc {
                    current_cell_text.push_str(&s);
                } else {
                    para.text.push_str(&s);
                }
            }
            Ok(Event::CData(c)) if in_t => {
                let s = c.xml_content(XmlVersion::Implicit1_0);
                if in_tc {
                    current_cell_text.push_str(&s);
                } else {
                    para.text.push_str(&s);
                }
            }
            Ok(Event::GeneralRef(r)) if in_t => {
                let resolved = resolve_xml_ref(&r);
                if in_tc {
                    current_cell_text.push_str(&resolved);
                } else {
                    para.text.push_str(&resolved);
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "t" => in_t = false,
                    "r" if in_run => {
                        if !in_tc {
                            let end_utf16 = utf16_index(&para.text, para.text.len());
                            push_run_spans(&mut para.spans, run_start_utf16, end_utf16, &run_style);
                        }
                        in_run = false;
                        run_style = PptxRunStyle::default();
                    }
                    "p" if in_para => {
                        if in_tc {
                            let trimmed = current_cell_text.trim().to_string();
                            if !trimmed.is_empty() {
                                current_cell_paras.push(trimmed);
                            }
                            current_cell_text.clear();
                        } else if in_tx_body {
                            if let Some(block) =
                                finalize_pptx_paragraph(para, ph_type.as_deref(), &mut slide_title)
                            {
                                if content_blocks.len() < MAX_BLOCKS_PER_SLIDE
                                    && budget.total_blocks_used < MAX_TOTAL_BLOCKS
                                {
                                    content_blocks.push(block);
                                    budget.total_blocks_used += 1;
                                } else {
                                    budget.note_warning("Slide content was truncated.");
                                }
                            }
                        }
                        para = PptxParagraph::default();
                        in_para = false;
                    }
                    "tc" if in_tc => {
                        if let Some(row) = current_row.as_mut() {
                            if row.len() < MAX_TABLE_COLS {
                                let cell = truncate_chars(
                                    current_cell_paras.join("\n"),
                                    MAX_CELL_CHARS,
                                );
                                row.push(cell);
                            } else {
                                budget.note_warning("Wide slide table columns were truncated.");
                            }
                        }
                        current_cell_paras.clear();
                        current_cell_text.clear();
                        in_tc = false;
                    }
                    "tr" if in_tbl => {
                        if let Some(row) = current_row.take() {
                            table_rows.push(row);
                        }
                    }
                    "tbl" if in_tbl => {
                        if let Some(table) = build_table_block(std::mem::take(&mut table_rows)) {
                            if content_blocks.len() < MAX_BLOCKS_PER_SLIDE
                                && budget.total_blocks_used < MAX_TOTAL_BLOCKS
                            {
                                content_blocks.push(table);
                                budget.total_blocks_used += 1;
                            }
                        }
                        in_tbl = false;
                    }
                    "txBody" => in_tx_body = false,
                    "sp" => {
                        in_sp = false;
                        in_tx_body = false;
                        ph_type = None;
                    }
                    "pic" => {
                        in_pic = false;
                        pic_alt = None;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(DocError::DamagedFile {
                    detail: format!("Malformed slide XML on slide {}: {e}", slide_index + 1),
                });
            }
            _ => {}
        }
    }

    // Optionally append speaker notes if linked via slide relationships.
    if content_blocks.len() < MAX_BLOCKS_PER_SLIDE && budget.total_blocks_used < MAX_TOTAL_BLOCKS {
        if let Some(notes_path) = find_notes_slide_path(rels, base_dir) {
            if let Ok(Some(notes_xml)) = read_zip_text_opt(archive, &notes_path, MAX_META_XML_BYTES)
            {
                let notes_text = extract_pptx_notes_text(&notes_xml);
                if !notes_text.is_empty() {
                    let prefix = "Speaker notes: ";
                    let full = format!("{prefix}{}", truncate_chars(notes_text, MAX_NOTES_CHARS));
                    let end = utf16_index(&full, prefix.len());
                    content_blocks.push(ContentBlock::Text {
                        text: full,
                        style: TextStyle::Quote,
                        heading_level: 0,
                        line_number: None,
                        spans: vec![TextSpan {
                            start: 0,
                            end,
                            kind: SpanKind::Bold,
                            url: None,
                        }],
                    });
                    budget.total_blocks_used += 1;
                }
            }
        }
    }

    let mut out = Vec::with_capacity(content_blocks.len() + 1);
    out.push(ContentBlock::Page {
        index: slide_index,
        width_pt,
        height_pt,
        title: slide_title,
    });
    budget.total_blocks_used += 1;
    out.extend(content_blocks);
    Ok(out)
}

fn apply_pptx_rpr(e: &BytesStart<'_>, style: &mut PptxRunStyle) {
    if let Some(b) = attr_value(e, &["b"]) {
        style.bold = b == "1" || b.eq_ignore_ascii_case("true");
    }
    if let Some(i) = attr_value(e, &["i"]) {
        style.italic = i == "1" || i.eq_ignore_ascii_case("true");
    }
    if let Some(u) = attr_value(e, &["u"]) {
        style.underline = !u.eq_ignore_ascii_case("none") && !u.is_empty();
    }
}

fn push_run_spans(spans: &mut Vec<TextSpan>, start: u32, end: u32, style: &PptxRunStyle) {
    if end <= start {
        return;
    }
    if style.bold {
        spans.push(TextSpan {
            start,
            end,
            kind: SpanKind::Bold,
            url: None,
        });
    }
    if style.italic {
        spans.push(TextSpan {
            start,
            end,
            kind: SpanKind::Italic,
            url: None,
        });
    }
    if style.underline {
        spans.push(TextSpan {
            start,
            end,
            kind: SpanKind::Underline,
            url: None,
        });
    }
    if let Some(ref url) = style.link_url {
        spans.push(TextSpan {
            start,
            end,
            kind: SpanKind::Link,
            url: Some(url.clone()),
        });
    }
}

fn finalize_pptx_paragraph(
    para: PptxParagraph,
    ph_type: Option<&str>,
    slide_title: &mut Option<String>,
) -> Option<ContentBlock> {
    // Skip slide number placeholders to avoid lone numbers cluttering every slide.
    if matches!(ph_type, Some("sldNum")) {
        return None;
    }
    if para.text.trim().is_empty() {
        return None;
    }

    let leading_ws_bytes = para.text.len() - para.text.trim_start().len();
    let trimmed = para.text.trim();
    let lead_u16 = utf16_index(&para.text, leading_ws_bytes);
    let trimmed_u16 = trimmed.encode_utf16().count() as u32;

    let mut adjusted_spans = shift_and_clamp_spans(para.spans, lead_u16, 0, trimmed_u16);

    let is_title = matches!(ph_type, Some("title") | Some("ctrTitle"));
    let is_subtitle = matches!(ph_type, Some("subTitle"));
    let is_list = !is_title
        && !is_subtitle
        && !para.bullet_none
        && (para.has_bullet || para.level > 0);

    if is_title {
        if slide_title.is_none() {
            *slide_title = Some(trimmed.to_string());
        }
        return Some(ContentBlock::Text {
            text: trimmed.to_string(),
            style: TextStyle::Heading,
            heading_level: 1,
            line_number: None,
            spans: adjusted_spans,
        });
    }
    if is_subtitle {
        return Some(ContentBlock::Text {
            text: trimmed.to_string(),
            style: TextStyle::Heading,
            heading_level: 2,
            line_number: None,
            spans: adjusted_spans,
        });
    }
    if is_list {
        let prefix = format!("{}• ", "  ".repeat(para.level as usize));
        let prefix_u16 = prefix.encode_utf16().count() as u32;
        for sp in &mut adjusted_spans {
            sp.start += prefix_u16;
            sp.end += prefix_u16;
        }
        return Some(ContentBlock::Text {
            text: format!("{prefix}{trimmed}"),
            style: TextStyle::ListItem,
            heading_level: 0,
            line_number: None,
            spans: adjusted_spans,
        });
    }

    Some(ContentBlock::Text {
        text: trimmed.to_string(),
        style: TextStyle::Plain,
        heading_level: 0,
        line_number: None,
        spans: adjusted_spans,
    })
}

fn find_notes_slide_path(rels: &HashMap<String, RelEntry>, base_dir: &str) -> Option<String> {
    for rel in rels.values() {
        if rel.external {
            continue;
        }
        if rel.rel_type.contains("notesSlide")
            || rel.target.to_ascii_lowercase().contains("notesslide")
        {
            return resolve_zip_path(base_dir, &rel.target);
        }
    }
    None
}

fn extract_pptx_notes_text(xml: &str) -> String {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;

    let mut in_sp = false;
    let mut skip_shape = false;
    let mut in_para = false;
    let mut in_t = false;
    let mut para_buf = String::new();
    let mut lines: Vec<String> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "sp" => {
                    in_sp = true;
                    skip_shape = false;
                }
                "ph" if in_sp => {
                    if let Some(t) = attr_value(&e, &["type"]) {
                        if matches!(t.as_str(), "sldNum" | "sldImg" | "hdr" | "ftr" | "dt") {
                            skip_shape = true;
                        }
                    }
                }
                "p" if in_sp && !skip_shape => {
                    in_para = true;
                    para_buf.clear();
                }
                "t" if in_para => in_t = true,
                _ => {}
            },
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "ph" && in_sp {
                    if let Some(t) = attr_value(&e, &["type"]) {
                        if matches!(t.as_str(), "sldNum" | "sldImg" | "hdr" | "ftr" | "dt") {
                            skip_shape = true;
                        }
                    }
                }
            }
            Ok(Event::Text(t)) if in_t => {
                para_buf.push_str(&t.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(r)) if in_t => {
                para_buf.push_str(&resolve_xml_ref(&r));
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "t" => in_t = false,
                "p" if in_para => {
                    let trimmed = para_buf.trim();
                    if !trimmed.is_empty() {
                        lines.push(trimmed.to_string());
                    }
                    para_buf.clear();
                    in_para = false;
                }
                "sp" => {
                    in_sp = false;
                    skip_shape = false;
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    lines.join("\n")
}

// ---------------------------------------------------------------------------
// ODP parsing
// ---------------------------------------------------------------------------

fn parse_odp<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    budget: &mut ParseBudget,
) -> Result<(Option<String>, Vec<Vec<ContentBlock>>), DocError> {
    let title = read_zip_text_opt(archive, "meta.xml", MAX_META_XML_BYTES)?
        .and_then(|xml| extract_dc_title(&xml));

    let (width_pt, height_pt) = read_zip_text_opt(archive, "styles.xml", MAX_META_XML_BYTES)?
        .map(|xml| extract_odp_page_size(&xml))
        .unwrap_or((DEFAULT_SLIDE_WIDTH_PT, DEFAULT_SLIDE_HEIGHT_PT));

    let content_xml = read_zip_text_opt(archive, "content.xml", MAX_XML_BYTES)?.ok_or_else(|| {
        DocError::DamagedFile {
            detail: "ODP presentation is missing content.xml.".into(),
        }
    })?;

    let mut reader = XmlReader::from_str(&content_xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;

    let mut slides: Vec<Vec<ContentBlock>> = Vec::new();
    let mut in_page = false;
    let mut page_name: Option<String> = None;
    let mut page_title: Option<String> = None;
    let mut page_blocks: Vec<ContentBlock> = Vec::new();
    let mut notes_lines: Vec<String> = Vec::new();

    let mut in_notes = false;
    let mut frame_depth = 0usize;
    let mut frame_class: Option<String> = None;
    let mut list_depth = 0usize;

    let mut in_table = false;
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Option<Vec<String>> = None;
    let mut row_repeat = 1usize;
    let mut in_cell = false;
    let mut cell_repeat = 1usize;
    let mut cell_paras: Vec<String> = Vec::new();

    let mut in_para = false;
    let mut para_is_heading = false;
    let mut para_heading_level = 1u8;
    let mut para_text = String::new();
    let mut para_spans: Vec<TextSpan> = Vec::new();
    let mut link_stack: Vec<(u32, String)> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "page" => {
                        if slides.len() >= MAX_SLIDES {
                            budget.note_warning(
                                "Some slides were omitted because the deck exceeds 500 slides.",
                            );
                            break;
                        }
                        in_page = true;
                        page_name = attr_value(&e, &["draw:name", "name"])
                            .filter(|s| !s.trim().is_empty());
                        page_title = None;
                        page_blocks.clear();
                        notes_lines.clear();
                    }
                    "notes" if in_page => {
                        in_notes = true;
                    }
                    "frame" if in_page && !in_notes => {
                        frame_depth += 1;
                        if frame_depth == 1 {
                            frame_class = attr_value(&e, &["presentation:class", "class"]);
                        }
                    }
                    "image" if in_page && !in_notes && frame_depth > 0 => {
                        if page_blocks.len() < MAX_BLOCKS_PER_SLIDE
                            && budget.total_blocks_used < MAX_TOTAL_BLOCKS
                        {
                            if let Some(href) = attr_value(&e, &["xlink:href", "href"]) {
                                if let Some(path) = resolve_zip_path("", &href) {
                                    if let Some(block) =
                                        load_zip_image(archive, &path, None, budget)
                                    {
                                        page_blocks.push(block);
                                        budget.total_blocks_used += 1;
                                    }
                                }
                            }
                        }
                    }
                    "list" if in_page => {
                        list_depth = list_depth.saturating_add(1);
                    }
                    "table" if in_page && !in_notes => {
                        in_table = true;
                        table_rows.clear();
                    }
                    "table-row" if in_table => {
                        row_repeat = attr_value(&e, &["table:number-rows-repeated"])
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(1)
                            .clamp(1, 32);
                        if table_rows.len() < MAX_TABLE_ROWS {
                            current_row = Some(Vec::new());
                        } else {
                            current_row = None;
                            budget.note_warning("Large slide table was truncated.");
                        }
                    }
                    "table-cell" if in_table && current_row.is_some() => {
                        in_cell = true;
                        cell_repeat = attr_value(&e, &["table:number-columns-repeated"])
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(1)
                            .clamp(1, MAX_TABLE_COLS);
                        cell_paras.clear();
                    }
                    "h" | "p" if in_page => {
                        in_para = true;
                        para_is_heading = local.as_ref() == "h";
                        para_heading_level = attr_value(&e, &["text:outline-level", "outline-level"])
                            .and_then(|v| v.parse::<u8>().ok())
                            .unwrap_or(1)
                            .clamp(1, 6);
                        para_text.clear();
                        para_spans.clear();
                        link_stack.clear();
                    }
                    "a" if in_para => {
                        if let Some(href) = attr_value(&e, &["xlink:href", "href"]) {
                            if let Some(safe) = sanitize_link_url(&href) {
                                link_stack.push((utf16_index(&para_text, para_text.len()), safe));
                            }
                        }
                    }
                    "s" if in_para => {
                        let count = attr_value(&e, &["text:c", "c"])
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(1)
                            .clamp(1, 64);
                        for _ in 0..count {
                            para_text.push(' ');
                        }
                    }
                    "tab" if in_para => para_text.push('\t'),
                    "line-break" if in_para => para_text.push('\n'),
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "image" if in_page && !in_notes && frame_depth > 0 => {
                        if page_blocks.len() < MAX_BLOCKS_PER_SLIDE
                            && budget.total_blocks_used < MAX_TOTAL_BLOCKS
                        {
                            if let Some(href) = attr_value(&e, &["xlink:href", "href"]) {
                                if let Some(path) = resolve_zip_path("", &href) {
                                    if let Some(block) =
                                        load_zip_image(archive, &path, None, budget)
                                    {
                                        page_blocks.push(block);
                                        budget.total_blocks_used += 1;
                                    }
                                }
                            }
                        }
                    }
                    "table-cell" if in_table && current_row.is_some() => {
                        let repeat = attr_value(&e, &["table:number-columns-repeated"])
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(1);
                        if let Some(row) = current_row.as_mut() {
                            let remain = MAX_TABLE_COLS.saturating_sub(row.len());
                            let add = repeat.min(remain);
                            row.extend(std::iter::repeat(String::new()).take(add));
                        }
                    }
                    "s" if in_para => {
                        let count = attr_value(&e, &["text:c", "c"])
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(1)
                            .clamp(1, 64);
                        for _ in 0..count {
                            para_text.push(' ');
                        }
                    }
                    "tab" if in_para => para_text.push('\t'),
                    "line-break" if in_para => para_text.push('\n'),
                    _ => {}
                }
            }
            Ok(Event::Text(t)) if in_para => {
                para_text.push_str(&t.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::CData(c)) if in_para => {
                para_text.push_str(&c.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(r)) if in_para => {
                para_text.push_str(&resolve_xml_ref(&r));
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "a" if in_para => {
                        if let Some((start, url)) = link_stack.pop() {
                            let end = utf16_index(&para_text, para_text.len());
                            if end > start {
                                para_spans.push(TextSpan {
                                    start,
                                    end,
                                    kind: SpanKind::Link,
                                    url: Some(url),
                                });
                            }
                        }
                    }
                    "h" | "p" if in_para => {
                        let raw = std::mem::take(&mut para_text);
                        let spans = std::mem::take(&mut para_spans);
                        let lead_bytes = raw.len() - raw.trim_start().len();
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() {
                            if in_cell {
                                cell_paras.push(trimmed.to_string());
                            } else if in_notes {
                                notes_lines.push(trimmed.to_string());
                            } else if page_blocks.len() < MAX_BLOCKS_PER_SLIDE
                                && budget.total_blocks_used < MAX_TOTAL_BLOCKS
                            {
                                let lead_u16 = utf16_index(&raw, lead_bytes);
                                let trim_u16 = trimmed.encode_utf16().count() as u32;
                                let mut adj = shift_and_clamp_spans(spans, lead_u16, 0, trim_u16);
                                let fc = frame_class.as_deref();
                                if matches!(fc, Some("title")) || (para_is_heading && para_heading_level == 1)
                                {
                                    if page_title.is_none() {
                                        page_title = Some(trimmed.to_string());
                                    }
                                    page_blocks.push(ContentBlock::Text {
                                        text: trimmed.to_string(),
                                        style: TextStyle::Heading,
                                        heading_level: 1,
                                        line_number: None,
                                        spans: adj,
                                    });
                                } else if matches!(fc, Some("subtitle")) || para_is_heading {
                                    let lvl = if matches!(fc, Some("subtitle")) {
                                        2
                                    } else {
                                        para_heading_level
                                    };
                                    page_blocks.push(ContentBlock::Text {
                                        text: trimmed.to_string(),
                                        style: TextStyle::Heading,
                                        heading_level: lvl,
                                        line_number: None,
                                        spans: adj,
                                    });
                                } else if list_depth > 0 {
                                    let indent = (list_depth - 1).min(4);
                                    let prefix = format!("{}• ", "  ".repeat(indent));
                                    let prefix_u16 = prefix.encode_utf16().count() as u32;
                                    for sp in &mut adj {
                                        sp.start += prefix_u16;
                                        sp.end += prefix_u16;
                                    }
                                    page_blocks.push(ContentBlock::Text {
                                        text: format!("{prefix}{trimmed}"),
                                        style: TextStyle::ListItem,
                                        heading_level: 0,
                                        line_number: None,
                                        spans: adj,
                                    });
                                } else {
                                    page_blocks.push(ContentBlock::Text {
                                        text: trimmed.to_string(),
                                        style: TextStyle::Plain,
                                        heading_level: 0,
                                        line_number: None,
                                        spans: adj,
                                    });
                                }
                                budget.total_blocks_used += 1;
                            }
                        }
                        in_para = false;
                        para_is_heading = false;
                        link_stack.clear();
                    }
                    "table-cell" if in_cell => {
                        let cell_text = truncate_chars(cell_paras.join("\n"), MAX_CELL_CHARS);
                        if let Some(row) = current_row.as_mut() {
                            let remain = MAX_TABLE_COLS.saturating_sub(row.len());
                            let add = cell_repeat.min(remain);
                            for _ in 0..add {
                                row.push(cell_text.clone());
                            }
                        }
                        cell_paras.clear();
                        in_cell = false;
                    }
                    "table-row" if in_table => {
                        if let Some(row) = current_row.take() {
                            let non_empty = row.iter().any(|c| !c.is_empty());
                            if non_empty {
                                let remain = MAX_TABLE_ROWS.saturating_sub(table_rows.len());
                                let add = row_repeat.min(remain);
                                for _ in 0..add {
                                    table_rows.push(row.clone());
                                }
                            }
                        }
                        row_repeat = 1;
                    }
                    "table" if in_table => {
                        if let Some(table) = build_table_block(std::mem::take(&mut table_rows)) {
                            if page_blocks.len() < MAX_BLOCKS_PER_SLIDE
                                && budget.total_blocks_used < MAX_TOTAL_BLOCKS
                            {
                                page_blocks.push(table);
                                budget.total_blocks_used += 1;
                            }
                        }
                        in_table = false;
                    }
                    "list" if in_page => {
                        list_depth = list_depth.saturating_sub(1);
                    }
                    "frame" if frame_depth > 0 => {
                        frame_depth -= 1;
                        if frame_depth == 0 {
                            frame_class = None;
                        }
                    }
                    "notes" => {
                        in_notes = false;
                    }
                    "page" if in_page => {
                        if !notes_lines.is_empty()
                            && page_blocks.len() < MAX_BLOCKS_PER_SLIDE
                            && budget.total_blocks_used < MAX_TOTAL_BLOCKS
                        {
                            let prefix = "Speaker notes: ";
                            let full = format!(
                                "{prefix}{}",
                                truncate_chars(notes_lines.join("\n"), MAX_NOTES_CHARS)
                            );
                            let end = utf16_index(&full, prefix.len());
                            page_blocks.push(ContentBlock::Text {
                                text: full,
                                style: TextStyle::Quote,
                                heading_level: 0,
                                line_number: None,
                                spans: vec![TextSpan {
                                    start: 0,
                                    end,
                                    kind: SpanKind::Bold,
                                    url: None,
                                }],
                            });
                            budget.total_blocks_used += 1;
                        }

                        let slide_index = slides.len() as u32;
                        let mut slide = Vec::with_capacity(page_blocks.len() + 1);
                        slide.push(ContentBlock::Page {
                            index: slide_index,
                            width_pt,
                            height_pt,
                            title: page_title.take().or_else(|| page_name.take()),
                        });
                        budget.total_blocks_used += 1;
                        slide.append(&mut page_blocks);
                        slides.push(slide);
                        in_page = false;
                        in_notes = false;
                        frame_depth = 0;
                        frame_class = None;
                        list_depth = 0;
                        notes_lines.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(DocError::DamagedFile {
                    detail: format!("Malformed ODP content.xml: {e}"),
                });
            }
            _ => {}
        }
    }

    Ok((title, slides))
}

fn extract_odp_page_size(xml: &str) -> (f32, f32) {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;
    let mut w = DEFAULT_SLIDE_WIDTH_PT;
    let mut h = DEFAULT_SLIDE_HEIGHT_PT;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "page-layout-properties" {
                    if let Some(pw) = attr_value(&e, &["fo:page-width", "page-width"])
                        .as_deref()
                        .and_then(parse_length_pt)
                    {
                        w = pw;
                    }
                    if let Some(ph) = attr_value(&e, &["fo:page-height", "page-height"])
                        .as_deref()
                        .and_then(parse_length_pt)
                    {
                        h = ph;
                    }
                    break;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    (w, h)
}

fn parse_length_pt(raw: &str) -> Option<f32> {
    let s = raw.trim();
    let (num, factor) = if let Some(v) = s.strip_suffix("cm") {
        (v, 28.346_457)
    } else if let Some(v) = s.strip_suffix("mm") {
        (v, 2.834_645_7)
    } else if let Some(v) = s.strip_suffix("in") {
        (v, 72.0)
    } else if let Some(v) = s.strip_suffix("pt") {
        (v, 1.0)
    } else {
        return None;
    };
    let val = num.trim().parse::<f32>().ok()?;
    let pt = val * factor;
    if pt.is_finite() && pt > 10.0 && pt < 10_000.0 {
        Some(pt)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Shared XML / ZIP / image helpers
// ---------------------------------------------------------------------------

fn build_table_block(mut rows: Vec<Vec<String>>) -> Option<ContentBlock> {
    // Drop trailing completely empty rows.
    while rows
        .last()
        .map(|r| r.iter().all(|c| c.is_empty()))
        .unwrap_or(false)
    {
        rows.pop();
    }
    if rows.is_empty() {
        return None;
    }
    // Ignore trailing empty cells (common in ODP where editors emit huge empty column repeats).
    let width = rows
        .iter()
        .map(|r| r.iter().rposition(|c| !c.is_empty()).map(|i| i + 1).unwrap_or(0))
        .max()
        .unwrap_or(0)
        .min(MAX_TABLE_COLS);
    if width == 0 {
        return None;
    }
    for row in &mut rows {
        row.resize(width, String::new());
    }
    let headers = rows.remove(0);
    Some(ContentBlock::Table { headers, rows })
}

fn load_rel_image<R: Read + Seek>(
    rid: &str,
    rels: &HashMap<String, RelEntry>,
    base_dir: &str,
    archive: &mut ZipArchive<R>,
    alt: Option<String>,
    budget: &mut ParseBudget,
) -> Option<ContentBlock> {
    let rel = rels.get(rid)?;
    if rel.external {
        return None;
    }
    let path = resolve_zip_path(base_dir, &rel.target)?;
    load_zip_image(archive, &path, alt, budget)
}

fn load_zip_image<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    path: &str,
    alt: Option<String>,
    budget: &mut ParseBudget,
) -> Option<ContentBlock> {
    let remaining = MAX_TOTAL_IMAGE_BYTES.saturating_sub(budget.image_bytes_used);
    if remaining == 0 {
        budget.note_warning("Some slide images were skipped to keep memory usage bounded.");
        return None;
    }
    let cap = remaining.min(MAX_IMAGE_BYTES);
    let data = match read_zip_bytes_opt(archive, path, cap) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return None,
        Err(_) => {
            budget.note_warning("Some oversized slide images were skipped.");
            return None;
        }
    };
    let mime = detect_raster_mime(&data, path)?;
    let (width_px, height_px) = probe_image_dimensions(&data, mime);
    budget.image_bytes_used = budget.image_bytes_used.saturating_add(data.len());
    Some(ContentBlock::Image {
        mime_type: mime.to_string(),
        data,
        alt,
        width_px,
        height_px,
    })
}

fn detect_raster_mime(data: &[u8], path: &str) -> Option<&'static str> {
    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if data.starts_with(b"BM") {
        return Some("image/bmp");
    }
    // Skip EMF/WMF/SVG/TIFF binaries that Android BitmapFactory cannot reliably decode.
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

fn probe_image_dimensions(data: &[u8], mime: &str) -> (Option<u32>, Option<u32>) {
    match mime {
        "image/png" if data.len() >= 24 && &data[12..16] == b"IHDR" => {
            let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
            let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
            (Some(w), Some(h))
        }
        "image/gif" if data.len() >= 10 => {
            let w = u16::from_le_bytes([data[6], data[7]]) as u32;
            let h = u16::from_le_bytes([data[8], data[9]]) as u32;
            (Some(w), Some(h))
        }
        "image/jpeg" => probe_jpeg_dimensions(data),
        _ => (None, None),
    }
}

fn probe_jpeg_dimensions(data: &[u8]) -> (Option<u32>, Option<u32>) {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return (None, None);
    }
    let mut i = 2usize;
    while i + 3 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if matches!(marker, 0xD8 | 0xD9 | 0x01) || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if i + 1 >= data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        if matches!(marker, 0xC0 | 0xC1 | 0xC2) && seg_len >= 7 {
            let h = u16::from_be_bytes([data[i + 3], data[i + 4]]) as u32;
            let w = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
            return (Some(w), Some(h));
        }
        i += seg_len;
    }
    (None, None)
}

fn read_zip_text_opt<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    max_bytes: usize,
) -> Result<Option<String>, DocError> {
    let Some(bytes) = read_zip_bytes_opt(archive, name, max_bytes)? else {
        return Ok(None);
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let (cow, _, _) = encoding_rs::UTF_8.decode(&bytes);
            cow.into_owned()
        }
    };
    Ok(Some(text))
}

fn read_zip_bytes_opt<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, DocError> {
    let zf = match archive.by_name(name) {
        Ok(f) => f,
        Err(ZipError::FileNotFound) => return Ok(None),
        Err(ZipError::UnsupportedArchive(msg)) => {
            return Err(DocError::UnsupportedFormat {
                detail: format!("Presentation archive entry is unsupported: {msg}"),
            });
        }
        Err(e) => {
            return Err(DocError::DamagedFile {
                detail: friendly_zip_error(&e),
            });
        }
    };

    if zf.encrypted() {
        return Err(DocError::UnsupportedFormat {
            detail: "This presentation file is password-protected or encrypted.".into(),
        });
    }
    if zf.is_dir() {
        return Ok(None);
    }
    if zf.size() > max_bytes as u64 {
        return Err(DocError::DamagedFile {
            detail: format!("Archive entry \"{name}\" exceeds the safety size limit."),
        });
    }

    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    zf.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| DocError::DamagedFile {
            detail: format!("Could not decompress \"{name}\": {e}"),
        })?;
    if buf.len() > max_bytes {
        return Err(DocError::DamagedFile {
            detail: format!("Archive entry \"{name}\" exceeded the decompressed size limit."),
        });
    }
    Ok(Some(buf))
}

fn extract_dc_title(xml: &str) -> Option<String> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;
    let mut in_title = false;
    let mut out = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "title" => {
                in_title = true;
                out.clear();
            }
            Ok(Event::Text(t)) if in_title => {
                out.push_str(&t.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(r)) if in_title => {
                out.push_str(&resolve_xml_ref(&r));
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == "title" => {
                let trimmed = out.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
                in_title = false;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    None
}

fn friendly_zip_error(err: &ZipError) -> String {
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    if lower.contains("could not find eocd")
        || lower.contains("central directory")
        || lower.contains("invalid zip archive")
        || lower.contains("invalid digital")
    {
        "This presentation archive appears incomplete or damaged.".into()
    } else {
        format!("Could not read presentation archive: {raw}")
    }
}

fn build_rels_path(part_path: &str) -> String {
    match part_path.rfind('/') {
        Some(idx) => {
            let dir = &part_path[..idx];
            let file = &part_path[idx + 1..];
            format!("{dir}/_rels/{file}.rels")
        }
        None => format!("_rels/{part_path}.rels"),
    }
}

fn parent_dir(path: &str) -> &str {
    path.rfind('/').map(|idx| &path[..idx]).unwrap_or("")
}

/// Resolves an archive-internal relative or rooted OOXML/ODP target path while
/// rejecting external schemes, backslashes, null bytes, and root escapes.
fn resolve_zip_path(base_dir: &str, target: &str) -> Option<String> {
    if target.is_empty() || target.contains('\0') || target.contains('\\') {
        return None;
    }
    let trimmed = target.split(['#', '?']).next()?;
    if trimmed.is_empty() || trimmed.starts_with("//") {
        return None;
    }
    // Reject any URL scheme (e.g., http:, https:, file:, javascript:, data:) before first '/'.
    let head = trimmed.split('/').next().unwrap_or("");
    if head.contains(':') {
        return None;
    }

    let mut segments: Vec<String> = Vec::new();
    if let Some(abs) = trimmed.strip_prefix('/') {
        for seg in abs.split('/') {
            if !push_safe_segment(&mut segments, seg) {
                return None;
            }
        }
    } else {
        for seg in base_dir.split('/').filter(|s| !s.is_empty()) {
            segments.push(seg.to_string());
        }
        for seg in trimmed.split('/') {
            if !push_safe_segment(&mut segments, seg) {
                return None;
            }
        }
    }

    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

fn push_safe_segment(segments: &mut Vec<String>, seg: &str) -> bool {
    if seg.is_empty() || seg == "." {
        return true;
    }
    if seg == ".." {
        return segments.pop().is_some();
    }
    let decoded = percent_decode_segment(seg);
    let Some(val) = decoded else {
        return false;
    };
    if val == ".." {
        return segments.pop().is_some();
    }
    if val == "." || val.is_empty() {
        return true;
    }
    if val.contains('/') || val.contains('\\') || val.contains('\0') {
        return false;
    }
    segments.push(val);
    true
}

fn percent_decode_segment(input: &str) -> Option<String> {
    if !input.contains('%') {
        return Some(input.to_string());
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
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

fn sanitize_link_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn attr_value(e: &BytesStart<'_>, names: &[&str]) -> Option<String> {
    for attr in e.attributes().flatten() {
        let key = attr.key.as_ref();
        if names.iter().any(|n| *n == key) {
            if let Ok(val) = attr.normalized_value(XmlVersion::Implicit1_0) {
                return Some(val.into_owned());
            }
        }
    }
    None
}

fn attr_local_value(e: &BytesStart<'_>, local_name: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.local_name().as_ref() == local_name {
            if let Ok(val) = attr.normalized_value(XmlVersion::Implicit1_0) {
                return Some(val.into_owned());
            }
        }
    }
    None
}

fn resolve_xml_ref(r: &quick_xml::events::BytesRef<'_>) -> String {
    if let Ok(Some(ch)) = r.resolve_char_ref() {
        return ch.to_string();
    }
    if let Some(s) = resolve_predefined_entity(r.as_ref()) {
        return s.to_string();
    }
    String::new()
}

fn shift_and_clamp_spans(
    spans: Vec<TextSpan>,
    lead_u16: u32,
    min_u16: u32,
    max_u16: u32,
) -> Vec<TextSpan> {
    spans
        .into_iter()
        .filter_map(|sp| {
            let start = sp.start.saturating_sub(lead_u16).clamp(min_u16, max_u16);
            let end = sp.end.saturating_sub(lead_u16).clamp(min_u16, max_u16);
            if end > start {
                Some(TextSpan {
                    start,
                    end,
                    kind: sp.kind,
                    url: sp.url,
                })
            } else {
                None
            }
        })
        .collect()
}

fn truncate_chars(mut s: String, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s;
    }
    let byte_end = s
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len());
    s.truncate(byte_end);
    s.push('…');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    // Valid 1x1 transparent PNG.
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn build_temp_zip(name: &str, entries: &[(&str, &[u8])]) -> (PathBuf, File) {
        let path = std::env::temp_dir().join(format!("docsview_slides_{}_{name}", std::process::id()));
        let file = File::create(&path).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (entry_name, bytes) in entries {
            zip.start_file(*entry_name, opts).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
        let reopen = File::open(&path).unwrap();
        (path, reopen)
    }

    #[test]
    fn parses_pptx_ordered_slides_table_image_and_notes() {
        let pres = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
                xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:sldIdLst>
    <p:sldId id="256" r:id="rId2"/>
    <p:sldId id="257" r:id="rId1"/>
  </p:sldIdLst>
  <p:sldSz cx="12192000" cy="6858000"/>
</p:presentation>"#;

        let pres_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide2.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
</Relationships>"#;

        let slide1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
       xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:cSld><p:spTree>
    <p:sp>
      <p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:rPr b="1"/><a:t>Welcome Deck</a:t></a:r></a:p></p:txBody>
    </p:sp>
    <p:sp>
      <p:nvSpPr><p:nvPr><p:ph type="body"/></p:nvPr></p:nvSpPr>
      <p:txBody>
        <a:p><a:pPr lvl="0"><a:buChar char="&#x2022;"/></a:pPr><a:r><a:t>First </a:t></a:r><a:r><a:rPr i="1"/><a:t>point</a:t></a:r></a:p>
      </p:txBody>
    </p:sp>
    <p:graphicFrame><a:graphic><a:graphicData><a:tbl>
      <a:tr><a:tc><a:txBody><a:p><a:r><a:t>Col A</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>Col B</a:t></a:r></a:p></a:txBody></a:tc></a:tr>
      <a:tr><a:tc><a:txBody><a:p><a:r><a:t>1</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>2</a:t></a:r></a:p></a:txBody></a:tc></a:tr>
    </a:tbl></a:graphicData></a:graphic></p:graphicFrame>
    <p:pic>
      <p:nvPicPr><p:cNvPr id="4" name="Logo" descr="Tiny logo"/></p:nvPicPr>
      <p:blipFill><a:blip r:embed="rImg1"/></p:blipFill>
    </p:pic>
  </p:spTree></p:cSld>
</p:sld>"#;

        let slide1_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/logo.png"/>
  <Relationship Id="rNote1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide1.xml"/>
</Relationships>"#;

        let notes1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:notes xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:sp><p:nvSpPr><p:nvPr><p:ph type="body"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Remember to pause.</a:t></a:r></a:p></p:txBody></p:sp>
  <p:sp><p:nvSpPr><p:nvPr><p:ph type="sldNum"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>1</a:t></a:r></a:p></p:txBody></p:sp>
</p:notes>"#;

        let slide2 = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Slide Two</a:t></a:r></a:p></p:txBody></p:sp>
</p:sld>"#;

        let (path, file) = build_temp_zip(
            "demo.pptx",
            &[
                ("ppt/presentation.xml", pres),
                ("ppt/_rels/presentation.xml.rels", pres_rels),
                ("ppt/slides/slide1.xml", slide1),
                ("ppt/slides/_rels/slide1.xml.rels", slide1_rels),
                ("ppt/notesSlides/notesSlide1.xml", notes1),
                ("ppt/slides/slide2.xml", slide2),
                ("ppt/media/logo.png", TINY_PNG),
            ],
        );

        let reader = SlidesReader::open(file, DocFormat::Pptx, "demo.pptx".into(), None).unwrap();
        assert_eq!(reader.slide_count(), 2);

        let s0 = reader.read_slide_blocks(0).unwrap();
        assert!(matches!(&s0[0], ContentBlock::Page { index: 0, title: Some(t), .. } if t == "Welcome Deck"));
        assert!(s0.iter().any(|b| matches!(b, ContentBlock::Text { style: TextStyle::Heading, heading_level: 1, text, .. } if text == "Welcome Deck")));
        assert!(s0.iter().any(|b| matches!(b, ContentBlock::Text { style: TextStyle::ListItem, text, spans, .. } if text == "• First point" && spans.iter().any(|sp| sp.kind == SpanKind::Italic))));
        assert!(s0.iter().any(|b| matches!(b, ContentBlock::Table { headers, rows } if headers == &["Col A", "Col B"] && rows.len() == 1)));
        assert!(s0.iter().any(|b| matches!(b, ContentBlock::Image { mime_type, width_px: Some(1), height_px: Some(1), alt: Some(a), .. } if mime_type == "image/png" && a == "Tiny logo")));
        assert!(s0.iter().any(|b| matches!(b, ContentBlock::Text { style: TextStyle::Quote, text, .. } if text.contains("Remember to pause.") && !text.ends_with('1'))));

        let s1 = reader.read_slide_blocks(1).unwrap();
        assert!(matches!(&s1[0], ContentBlock::Page { index: 1, title: Some(t), .. } if t == "Slide Two"));

        let win = reader.read_window(0, 3).unwrap();
        assert_eq!(win.blocks.len(), 3);
        assert!(win.total_count >= 7);
        assert!(reader.read_slide_blocks(2).is_err());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn parses_pptx_natural_sort_fallback_without_presentation_xml() {
        let make_slide = |t: &str| {
            format!(
                r#"<p:sld><p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>{t}</a:t></a:r></a:p></p:txBody></p:sp></p:sld>"#
            )
            .into_bytes()
        };
        let s10 = make_slide("Ten");
        let s2 = make_slide("Two");
        let s1 = make_slide("One");
        let (path, file) = build_temp_zip(
            "fallback.pptx",
            &[
                ("ppt/slides/slide10.xml", &s10),
                ("ppt/slides/slide2.xml", &s2),
                ("ppt/slides/slide1.xml", &s1),
            ],
        );
        let reader = SlidesReader::open(file, DocFormat::Pptx, "fallback.pptx".into(), None).unwrap();
        assert_eq!(reader.slide_count(), 3);
        assert!(matches!(&reader.read_slide_blocks(0).unwrap()[0], ContentBlock::Page { title: Some(t), .. } if t == "One"));
        assert!(matches!(&reader.read_slide_blocks(1).unwrap()[0], ContentBlock::Page { title: Some(t), .. } if t == "Two"));
        assert!(matches!(&reader.read_slide_blocks(2).unwrap()[0], ContentBlock::Page { title: Some(t), .. } if t == "Ten"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn parses_odp_pages_tables_and_images() {
        let content = br#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
                         xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
                         xmlns:presentation="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0"
                         xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
                         xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
                         xmlns:xlink="http://www.w3.org/1999/xlink">
  <office:body><office:presentation>
    <draw:page draw:name="Intro">
      <draw:frame presentation:class="title"><draw:text-box><text:p>ODP Title</text:p></draw:text-box></draw:frame>
      <draw:frame><draw:text-box><text:list><text:list-item><text:p>Bullet one</text:p></text:list-item></text:list></draw:text-box></draw:frame>
      <draw:frame><draw:image xlink:href="Pictures/pic.png"/></draw:frame>
      <table:table>
        <table:table-row><table:table-cell><text:p>K</text:p></table:table-cell><table:table-cell><text:p>V</text:p></table:table-cell></table:table-row>
        <table:table-row><table:table-cell><text:p>x</text:p></table:table-cell><table:table-cell table:number-columns-repeated="999999"/></table:table-row>
      </table:table>
    </draw:page>
  </office:presentation></office:body>
</office:document-content>"#;

        let (path, file) = build_temp_zip(
            "demo.odp",
            &[("content.xml", content), ("Pictures/pic.png", TINY_PNG)],
        );
        let reader = SlidesReader::open(file, DocFormat::Odp, "demo.odp".into(), None).unwrap();
        assert_eq!(reader.slide_count(), 1);
        let s0 = reader.read_slide_blocks(0).unwrap();
        assert!(matches!(&s0[0], ContentBlock::Page { title: Some(t), .. } if t == "ODP Title"));
        assert!(s0.iter().any(|b| matches!(b, ContentBlock::Text { style: TextStyle::ListItem, text, .. } if text == "• Bullet one")));
        assert!(s0.iter().any(|b| matches!(b, ContentBlock::Image { mime_type, .. } if mime_type == "image/png")));
        assert!(s0.iter().any(|b| matches!(b, ContentBlock::Table { headers, rows } if headers == &["K", "V"] && rows.len() == 1 && rows[0] == ["x", ""])));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rejects_corrupt_archive_and_traversal_paths() {
        let path = std::env::temp_dir().join(format!("docsview_bad_{}.pptx", std::process::id()));
        std::fs::write(&path, b"not a zip").unwrap();
        let file = File::open(&path).unwrap();
        match SlidesReader::open(file, DocFormat::Pptx, "bad.pptx".into(), None) {
            Err(DocError::DamagedFile { detail }) => {
                assert_eq!(
                    detail,
                    "This presentation archive appears incomplete or damaged."
                );
                assert!(!detail.contains("EOCD"));
            }
            _ => panic!("expected friendly DamagedFile error"),
        }
        let _ = std::fs::remove_file(path);

        assert_eq!(resolve_zip_path("ppt/slides", "../media/a.png"), Some("ppt/media/a.png".into()));
        assert_eq!(resolve_zip_path("ppt/slides", "../../../etc/passwd"), None);
        assert_eq!(resolve_zip_path("ppt", "http://evil.com/a.png"), None);
        assert_eq!(resolve_zip_path("ppt", r"media\a.png"), None);
    }
}
