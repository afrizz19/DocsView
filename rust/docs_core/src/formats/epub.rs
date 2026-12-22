use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader as XmlReader;
use quick_xml::XmlVersion;
use zip::result::ZipError;
use zip::ZipArchive;

use crate::formats::FormatReader;
use crate::model::{
    ContentBlock, DocError, DocFormat, DocMetadata, DocWindow, EpubChapter, EpubResource,
    TextStyle, ViewerRoute,
};

const MAX_ARCHIVE_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 10_000;
const MAX_META_XML_BYTES: usize = 4 * 1024 * 1024;
const MAX_CHAPTER_BYTES: usize = 4 * 1024 * 1024;
const MAX_RESOURCE_BYTES: usize = 6 * 1024 * 1024;
const MAX_CHAPTERS: usize = 2_000;

/// Synthetic origin used by Android's locked-down WebView to resolve archive-local assets.
pub const EPUB_LOCAL_ORIGIN: &str = "https://epub.local/";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempGuard(Option<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

struct ManifestItem {
    href: String,
    media_type: String,
}

/// Offline, sandboxed reader for EPUB 2/3 books.
/// Keeps the ZIP archive open lazily behind a mutex, sanitizes chapter XHTML via
/// a strict allowlist, and serves only archive-local image/CSS/font assets.
pub struct EpubReader {
    title: String,
    file_size: u64,
    chapters: Vec<EpubChapter>,
    known_assets: HashSet<String>,
    archive: Mutex<ZipArchive<File>>,
    warning: Option<String>,
    _temp_guard: TempGuard,
}

impl EpubReader {
    pub fn open(
        mut file: File,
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
                    detail: "EPUB stream is not seekable and no cache directory provided.".into(),
                })?;
                let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let tmp_path = PathBuf::from(cache_dir)
                    .join(format!("docsview_epub_{}_{}.tmp", std::process::id(), id));
                let mut tmp = File::create(&tmp_path)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                let copied = io::copy(&mut file.take(MAX_ARCHIVE_FILE_BYTES + 1), &mut tmp)
                    .map_err(|e| DocError::Io { detail: e.to_string() })?;
                drop(tmp);
                if copied > MAX_ARCHIVE_FILE_BYTES {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(DocError::DamagedFile {
                        detail: "EPUB file exceeds the 256 MB safety limit.".into(),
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
                detail: "This EPUB file is empty.".into(),
            });
        }

        let mut archive = ZipArchive::new(file).map_err(|e| DocError::DamagedFile {
            detail: friendly_zip_error(&e),
        })?;

        if archive.len() > MAX_ZIP_ENTRIES {
            return Err(DocError::DamagedFile {
                detail: format!("EPUB archive contains too many entries ({}).", archive.len()),
            });
        }

        let container_xml =
            read_zip_text_required(&mut archive, "META-INF/container.xml", MAX_META_XML_BYTES)?;
        let opf_raw = parse_container_opf_path(&container_xml)?;
        let opf_path = normalize_archive_path(&opf_raw).ok_or_else(|| DocError::DamagedFile {
            detail: "EPUB container points to an invalid OPF path.".into(),
        })?;
        let opf_dir = parent_dir(&opf_path).to_string();

        let opf_xml = read_zip_text_required(&mut archive, &opf_path, MAX_META_XML_BYTES)?;
        let parsed_opf = parse_opf(&opf_xml, &opf_dir)?;

        let mut toc_titles: HashMap<String, String> = HashMap::new();
        // Prefer EPUB3 navigation document titles, then fill missing entries from NCX.
        if let Some(ref nav_path) = parsed_opf.nav_path {
            if let Ok(Some(nav_xml)) = read_zip_text_opt(&mut archive, nav_path, MAX_META_XML_BYTES)
            {
                let nav_dir = parent_dir(nav_path);
                for (path, label) in parse_epub3_nav_titles(&nav_xml, nav_dir) {
                    toc_titles.entry(path).or_insert(label);
                }
            }
        }
        if let Some(ref ncx_path) = parsed_opf.ncx_path {
            if let Ok(Some(ncx_xml)) = read_zip_text_opt(&mut archive, ncx_path, MAX_META_XML_BYTES)
            {
                let ncx_dir = parent_dir(ncx_path);
                for (path, label) in parse_ncx_titles(&ncx_xml, ncx_dir) {
                    toc_titles.entry(path).or_insert(label);
                }
            }
        }

        let mut chapters = Vec::new();
        let mut warning = None;
        for idref in parsed_opf.spine_idrefs {
            if chapters.len() >= MAX_CHAPTERS {
                warning = Some("Book chapter list was capped at 2,000 chapters.".into());
                break;
            }
            let Some(item) = parsed_opf.manifest.get(&idref) else {
                continue;
            };
            if !is_chapter_media_type(&item.media_type, &item.href) {
                continue;
            }
            let idx = chapters.len() as u32;
            let chap_title = toc_titles
                .get(&item.href)
                .cloned()
                .unwrap_or_else(|| format!("Chapter {}", idx + 1));
            chapters.push(EpubChapter {
                index: idx,
                title: chap_title,
                href: item.href.clone(),
            });
        }

        if chapters.is_empty() {
            return Err(DocError::DamagedFile {
                detail: "EPUB spine contains no readable chapters.".into(),
            });
        }

        let mut known_assets = HashSet::new();
        for name_res in archive.file_names() {
            if let Ok(name) = name_res {
                let s = name.as_ref();
                if allowlisted_resource_mime(&s.to_ascii_lowercase())
                    .map(|m| m.starts_with("image/"))
                    .unwrap_or(false)
                {
                    known_assets.insert(s.to_string());
                }
            }
        }

        let final_title = parsed_opf
            .title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or(title);

        Ok(Self {
            title: final_title,
            file_size,
            chapters,
            known_assets,
            archive: Mutex::new(archive),
            warning,
            _temp_guard: temp_guard,
        })
    }
}

impl FormatReader for EpubReader {
    fn metadata(&self) -> DocMetadata {
        DocMetadata {
            format: DocFormat::Epub,
            route: ViewerRoute::Book,
            title: self.title.clone(),
            display_label: DocFormat::Epub.display_label().to_string(),
            language: Some(format!("{} chapters", self.chapters.len())),
            encoding: Some("UTF-8".into()),
            file_size: self.file_size,
            total_items: self.chapters.len() as u64,
            is_lossy: false,
            warning: self.warning.clone(),
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        let total = self.chapters.len() as u64;
        if start_index >= total || count == 0 {
            return Ok(DocWindow {
                start_index,
                total_count: total,
                blocks: Vec::new(),
            });
        }
        let s = start_index as usize;
        let e = (s.saturating_add(count as usize)).min(self.chapters.len());
        let blocks = self.chapters[s..e]
            .iter()
            .map(|c| ContentBlock::Text {
                text: c.title.clone(),
                style: TextStyle::ListItem,
                heading_level: 0,
                line_number: Some(c.index as u64 + 1),
                spans: Vec::new(),
            })
            .collect();
        Ok(DocWindow {
            start_index,
            total_count: total,
            blocks,
        })
    }

    fn epub_chapters(&self) -> Vec<EpubChapter> {
        self.chapters.clone()
    }

    fn read_epub_chapter(&self, index: u32) -> Result<String, DocError> {
        let chapter = self.chapters.get(index as usize).ok_or_else(|| DocError::Io {
            detail: format!(
                "Chapter index {index} is out of range (total {}).",
                self.chapters.len()
            ),
        })?;

        let raw_xhtml = {
            let mut archive = self.archive.lock().map_err(|_| DocError::Internal {
                detail: "EPUB archive lock poisoned.".into(),
            })?;
            read_zip_text_required(&mut archive, &chapter.href, MAX_CHAPTER_BYTES)?
        };

        let chapter_dir = parent_dir(&chapter.href);
        Ok(sanitize_chapter_html(&raw_xhtml, chapter_dir, &self.known_assets))
    }

    fn read_epub_resource(&self, href: &str) -> Result<EpubResource, DocError> {
        let normalized = normalize_archive_path(href).ok_or_else(|| DocError::UnsupportedFormat {
            detail: "Blocked unsafe or invalid EPUB resource path.".into(),
        })?;

        // Never expose container metadata or active markup/script files as resources.
        let lower = normalized.to_ascii_lowercase();
        if lower.starts_with("meta-inf/") {
            return Err(DocError::UnsupportedFormat {
                detail: "Blocked access to EPUB metadata directory.".into(),
            });
        }

        let mime_type = allowlisted_resource_mime(&lower).ok_or_else(|| {
            DocError::UnsupportedFormat {
                detail: "Blocked non-asset EPUB resource type.".into(),
            }
        })?;

        let raw = {
            let mut archive = self.archive.lock().map_err(|_| DocError::Internal {
                detail: "EPUB archive lock poisoned.".into(),
            })?;
            read_zip_bytes_opt(&mut archive, &normalized, MAX_RESOURCE_BYTES)?
                .ok_or_else(|| DocError::Io {
                    detail: format!("EPUB resource not found: {normalized}"),
                })?
        };

        let data = if mime_type == "text/css" {
            let text = String::from_utf8_lossy(&raw);
            sanitize_css(&text).into_bytes()
        } else if mime_type == "image/svg+xml" {
            let text = String::from_utf8_lossy(&raw);
            sanitize_svg(&text)?.into_bytes()
        } else {
            raw
        };

        Ok(EpubResource {
            mime_type: mime_type.to_string(),
            data,
        })
    }
}

// ---------------------------------------------------------------------------
// Container / OPF / TOC parsing
// ---------------------------------------------------------------------------

fn parse_container_opf_path(xml: &str) -> Result<String, DocError> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "rootfile" {
                    if let Some(fp) = attr_value(&e, &["full-path"]) {
                        if !fp.trim().is_empty() {
                            return Ok(fp);
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(DocError::DamagedFile {
                    detail: format!("Malformed EPUB container.xml: {e}"),
                });
            }
            _ => {}
        }
    }

    Err(DocError::DamagedFile {
        detail: "EPUB container.xml does not specify a rootfile OPF path.".into(),
    })
}

struct ParsedOpf {
    title: Option<String>,
    manifest: HashMap<String, ManifestItem>,
    spine_idrefs: Vec<String>,
    ncx_path: Option<String>,
    nav_path: Option<String>,
}

fn parse_opf(xml: &str, opf_dir: &str) -> Result<ParsedOpf, DocError> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;

    let mut title: Option<String> = None;
    let mut in_title = false;
    let mut title_buf = String::new();
    let mut manifest: HashMap<String, ManifestItem> = HashMap::new();
    let mut spine_idrefs: Vec<String> = Vec::new();
    let mut spine_toc_id: Option<String> = None;
    let mut ncx_fallback: Option<String> = None;
    let mut nav_path: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "title" if title.is_none() => {
                        in_title = true;
                        title_buf.clear();
                    }
                    "item" => {
                        register_manifest_item(
                            &e,
                            opf_dir,
                            &mut manifest,
                            &mut ncx_fallback,
                            &mut nav_path,
                        );
                    }
                    "spine" => {
                        if spine_toc_id.is_none() {
                            spine_toc_id = attr_value(&e, &["toc"]);
                        }
                    }
                    "itemref" => {
                        if let Some(idref) = attr_value(&e, &["idref"]) {
                            if !idref.is_empty() {
                                spine_idrefs.push(idref);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "item" => {
                        register_manifest_item(
                            &e,
                            opf_dir,
                            &mut manifest,
                            &mut ncx_fallback,
                            &mut nav_path,
                        );
                    }
                    "spine" => {
                        if spine_toc_id.is_none() {
                            spine_toc_id = attr_value(&e, &["toc"]);
                        }
                    }
                    "itemref" => {
                        if let Some(idref) = attr_value(&e, &["idref"]) {
                            if !idref.is_empty() {
                                spine_idrefs.push(idref);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) if in_title => {
                title_buf.push_str(&t.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(r)) if in_title => {
                title_buf.push_str(&resolve_html_ref(&r));
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == "title" && in_title => {
                let trimmed = title_buf.trim();
                if !trimmed.is_empty() {
                    title = Some(trimmed.to_string());
                }
                in_title = false;
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(DocError::DamagedFile {
                    detail: format!("Malformed EPUB OPF package document: {e}"),
                });
            }
            _ => {}
        }
    }

    let ncx_path = spine_toc_id
        .and_then(|id| manifest.get(&id).map(|m| m.href.clone()))
        .or(ncx_fallback);

    Ok(ParsedOpf {
        title,
        manifest,
        spine_idrefs,
        ncx_path,
        nav_path,
    })
}

fn register_manifest_item(
    e: &BytesStart<'_>,
    opf_dir: &str,
    manifest: &mut HashMap<String, ManifestItem>,
    ncx_fallback: &mut Option<String>,
    nav_path: &mut Option<String>,
) {
    let Some(id) = attr_value(e, &["id"]) else {
        return;
    };
    let Some(raw_href) = attr_value(e, &["href"]) else {
        return;
    };
    let Some(href) = resolve_epub_relative(opf_dir, &raw_href) else {
        return;
    };
    let media_type = attr_value(e, &["media-type"]).unwrap_or_default();
    let properties = attr_value(e, &["properties"]).unwrap_or_default();

    if media_type.eq_ignore_ascii_case("application/x-dtbncx+xml") && ncx_fallback.is_none() {
        *ncx_fallback = Some(href.clone());
    }
    if properties
        .split_whitespace()
        .any(|p| p.eq_ignore_ascii_case("nav"))
        && nav_path.is_none()
    {
        *nav_path = Some(href.clone());
    }

    manifest.insert(
        id,
        ManifestItem {
            href,
            media_type,
        },
    );
}

fn is_chapter_media_type(media_type: &str, href: &str) -> bool {
    let mt = media_type.to_ascii_lowercase();
    if mt == "application/xhtml+xml" || mt == "text/html" {
        return true;
    }
    let lower = href.to_ascii_lowercase();
    mt.is_empty()
        && (lower.ends_with(".xhtml") || lower.ends_with(".html") || lower.ends_with(".htm"))
}

fn parse_ncx_titles(xml: &str, ncx_dir: &str) -> Vec<(String, String)> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;

    let mut out = Vec::new();
    let mut in_nav_label = false;
    let mut in_text = false;
    let mut current_label = String::new();
    let mut pending_label: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "navLabel" => {
                    in_nav_label = true;
                    current_label.clear();
                }
                "text" if in_nav_label => in_text = true,
                "content" => {
                    if let Some(src) = attr_value(&e, &["src"]) {
                        if let (Some(label), Some(path)) =
                            (pending_label.take(), resolve_epub_relative(ncx_dir, &src))
                        {
                            out.push((path, label));
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "content" {
                    if let Some(src) = attr_value(&e, &["src"]) {
                        if let (Some(label), Some(path)) =
                            (pending_label.take(), resolve_epub_relative(ncx_dir, &src))
                        {
                            out.push((path, label));
                        }
                    }
                }
            }
            Ok(Event::Text(t)) if in_text => {
                current_label.push_str(&t.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(r)) if in_text => {
                current_label.push_str(&resolve_html_ref(&r));
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "text" => in_text = false,
                "navLabel" => {
                    let trimmed = current_label.trim();
                    if !trimmed.is_empty() {
                        pending_label = Some(trimmed.to_string());
                    }
                    in_nav_label = false;
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    out
}

fn parse_epub3_nav_titles(xml: &str, nav_dir: &str) -> Vec<(String, String)> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;

    let mut out = Vec::new();
    let mut in_nav = false;
    let mut nav_depth = 0usize;
    let mut found_toc_nav = false;
    let mut current_href: Option<String> = None;
    let mut current_text = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "nav" => {
                    nav_depth += 1;
                    let is_toc = e
                        .attributes()
                        .flatten()
                        .filter(|a| a.key.local_name().as_ref() == "type")
                        .filter_map(|a| a.normalized_value(XmlVersion::Implicit1_0).ok())
                        .any(|v| v.split_whitespace().any(|t| t == "toc"));
                    if is_toc {
                        in_nav = true;
                        found_toc_nav = true;
                        out.clear();
                    } else if !found_toc_nav && nav_depth == 1 {
                        in_nav = true;
                    }
                }
                "a" if in_nav => {
                    current_href = attr_value(&e, &["href"])
                        .and_then(|h| resolve_epub_relative(nav_dir, &h));
                    current_text.clear();
                }
                _ => {}
            },
            Ok(Event::Text(t)) if in_nav && current_href.is_some() => {
                current_text.push_str(&t.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(r)) if in_nav && current_href.is_some() => {
                current_text.push_str(&resolve_html_ref(&r));
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "a" if in_nav => {
                    if let Some(href) = current_href.take() {
                        let label = current_text.trim();
                        if !label.is_empty() {
                            out.push((href, label.to_string()));
                        }
                    }
                    current_text.clear();
                }
                "nav" if nav_depth > 0 => {
                    nav_depth -= 1;
                    if nav_depth == 0 {
                        in_nav = false;
                        if found_toc_nav {
                            break;
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Strict XHTML / CSS / SVG sanitizers
// ---------------------------------------------------------------------------

fn is_drop_subtree_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "iframe"
            | "object"
            | "applet"
            | "embed"
            | "form"
            | "textarea"
            | "select"
            | "option"
            | "button"
            | "head"
            | "title"
            | "noscript"
            | "template"
            | "frameset"
            | "noframes"
            | "audio"
            | "video"
            | "canvas"
            | "foreignobject"
    )
}

fn is_drop_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "link" | "meta" | "base" | "embed" | "input" | "source" | "track" | "param" | "frame"
            | "area" | "map" | "keygen" | "isindex"
    )
}

fn is_void_allowed_tag(tag: &str) -> bool {
    matches!(tag, "br" | "hr" | "img" | "col" | "wbr")
}

fn is_allowed_body_tag(tag: &str) -> bool {
    matches!(
        tag,
        "div"
            | "span"
            | "p"
            | "br"
            | "hr"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "blockquote"
            | "pre"
            | "code"
            | "em"
            | "strong"
            | "i"
            | "b"
            | "u"
            | "s"
            | "del"
            | "ins"
            | "sub"
            | "sup"
            | "small"
            | "mark"
            | "abbr"
            | "cite"
            | "dfn"
            | "kbd"
            | "samp"
            | "var"
            | "q"
            | "time"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "th"
            | "td"
            | "caption"
            | "colgroup"
            | "col"
            | "figure"
            | "figcaption"
            | "img"
            | "a"
            | "section"
            | "article"
            | "aside"
            | "header"
            | "footer"
            | "main"
            | "nav"
            | "ruby"
            | "rt"
            | "rp"
            | "bdi"
            | "bdo"
            | "wbr"
            | "details"
            | "summary"
    )
}

/// Sanitizes chapter XHTML into a safe HTML body fragment suitable for a locked-down
/// WebView whose `shouldInterceptRequest` serves only `https://epub.local/`.
fn sanitize_chapter_html(
    raw: &str,
    chapter_dir: &str,
    known_assets: &HashSet<String>,
) -> String {
    let mut reader = XmlReader::from_str(raw);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;
    reader.config_mut().check_comments = false;

    let mut out = String::with_capacity(raw.len().min(64 * 1024));
    let mut skip_stack: Vec<String> = Vec::new();
    let mut open_allowed: Vec<String> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let tag = e.local_name().as_ref().to_ascii_lowercase();
                if !skip_stack.is_empty() {
                    if is_drop_subtree_tag(&tag) && !is_drop_void_tag(&tag) {
                        skip_stack.push(tag);
                    }
                    continue;
                }
                if is_drop_void_tag(&tag) {
                    continue;
                }
                if is_drop_subtree_tag(&tag) {
                    skip_stack.push(tag);
                    continue;
                }
                if tag == "image" {
                    // EPUB cover pages often wrap cover art in <svg><image xlink:href="..."/></svg>.
                    if let Some(img_html) = build_safe_img_tag(&e, chapter_dir, known_assets, true) {
                        out.push_str(&img_html);
                    }
                    continue;
                }
                if !is_allowed_body_tag(&tag) {
                    // Unwrap unknown/container tags (e.g., html, body, svg) while keeping safe text/children.
                    continue;
                }
                if tag == "img" {
                    if let Some(img_html) = build_safe_img_tag(&e, chapter_dir, known_assets, false) {
                        out.push_str(&img_html);
                    }
                    continue;
                }
                emit_safe_open_tag(&mut out, &tag, &e, false);
                if !is_void_allowed_tag(&tag) {
                    open_allowed.push(tag);
                }
            }
            Ok(Event::Empty(e)) => {
                if !skip_stack.is_empty() {
                    continue;
                }
                let tag = e.local_name().as_ref().to_ascii_lowercase();
                if is_drop_void_tag(&tag) || is_drop_subtree_tag(&tag) {
                    continue;
                }
                if tag == "image" {
                    if let Some(img_html) = build_safe_img_tag(&e, chapter_dir, known_assets, true) {
                        out.push_str(&img_html);
                    }
                    continue;
                }
                if !is_allowed_body_tag(&tag) {
                    continue;
                }
                if tag == "img" {
                    if let Some(img_html) = build_safe_img_tag(&e, chapter_dir, known_assets, false) {
                        out.push_str(&img_html);
                    }
                    continue;
                }
                emit_safe_open_tag(&mut out, &tag, &e, true);
            }
            Ok(Event::End(e)) => {
                let tag = e.local_name().as_ref().to_ascii_lowercase();
                if !skip_stack.is_empty() {
                    if skip_stack.last().map(|s| s.as_str()) == Some(tag.as_str()) {
                        skip_stack.pop();
                    }
                    continue;
                }
                if !is_allowed_body_tag(&tag) || is_void_allowed_tag(&tag) {
                    continue;
                }
                if let Some(pos) = open_allowed.iter().rposition(|t| t == &tag) {
                    while open_allowed.len() > pos {
                        let Some(closing) = open_allowed.pop() else {
                            break;
                        };
                        out.push_str("</");
                        out.push_str(&closing);
                        out.push('>');
                    }
                }
            }
            Ok(Event::Text(t)) if skip_stack.is_empty() => {
                push_escaped_html_text(&mut out, &t.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::CData(c)) if skip_stack.is_empty() => {
                push_escaped_html_text(&mut out, &c.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(r)) if skip_stack.is_empty() => {
                push_escaped_html_text(&mut out, &resolve_html_ref(&r));
            }
            Ok(Event::Eof) => break,
            Err(_) => {
                // Close any currently open tags safely and stop without leaking raw untrusted markup.
                break;
            }
            _ => {}
        }
    }

    while let Some(closing) = open_allowed.pop() {
        out.push_str("</");
        out.push_str(&closing);
        out.push('>');
    }

    out
}

fn build_safe_img_tag(
    e: &BytesStart<'_>,
    chapter_dir: &str,
    known_assets: &HashSet<String>,
    is_svg_image: bool,
) -> Option<String> {
    let raw_src = if is_svg_image {
        attr_value(e, &["xlink:href", "href"])
    } else {
        attr_value(e, &["src"])
    }?;
    // Reject external schemes, protocol-relative URLs, data URLs, and path escapes outright.
    let resolved = resolve_epub_relative(chapter_dir, &raw_src)?;
    if !known_assets.contains(&resolved) {
        return None;
    }
    let lower = resolved.to_ascii_lowercase();
    if allowlisted_resource_mime(&lower)
        .map(|m| !m.starts_with("image/"))
        .unwrap_or(true)
    {
        return None;
    }

    let mut out = String::from("<img src=\"");
    out.push_str(EPUB_LOCAL_ORIGIN);
    push_escaped_attr(&mut out, &encode_url_path(&resolved));
    out.push('"');

    if let Some(alt) = attr_value(e, &["alt"]) {
        out.push_str(" alt=\"");
        push_escaped_attr(&mut out, &alt);
        out.push('"');
    } else {
        out.push_str(" alt=\"\"");
    }
    if let Some(title) = attr_value(e, &["title"]) {
        out.push_str(" title=\"");
        push_escaped_attr(&mut out, &title);
        out.push('"');
    }
    out.push_str(" />");
    Some(out)
}

fn emit_safe_open_tag(out: &mut String, tag: &str, e: &BytesStart<'_>, self_closing: bool) {
    out.push('<');
    out.push_str(tag);

    for attr in e.attributes().flatten() {
        let key_lower = attr.key.as_ref().to_ascii_lowercase();
        // Drop all inline event handlers (on*), style, srcdoc, formaction, and unknown attributes.
        if key_lower.starts_with("on") {
            continue;
        }
        let Ok(val_cow) = attr.normalized_value(XmlVersion::Implicit1_0) else {
            continue;
        };
        let val = val_cow.trim();

        match key_lower.as_str() {
            "id" | "title" | "lang" | "dir" | "alt" => {
                out.push(' ');
                out.push_str(&key_lower);
                out.push_str("=\"");
                push_escaped_attr(out, val);
                out.push('"');
            }
            "colspan" | "rowspan" | "start" | "width" | "height"
                if !val.is_empty() && val.bytes().all(|b| b.is_ascii_digit()) =>
            {
                if matches!(tag, "td" | "th" | "ol" | "col" | "colgroup") {
                    out.push(' ');
                    out.push_str(&key_lower);
                    out.push_str("=\"");
                    out.push_str(val);
                    out.push('"');
                }
            }
            "href" if tag == "a" => {
                // Keep only safe in-page fragment anchors; drop external/javascript/data/file URLs.
                if val.starts_with('#') && val.len() > 1 && !val.contains('\0') {
                    out.push_str(" href=\"");
                    push_escaped_attr(out, val);
                    out.push('"');
                }
            }
            _ => {}
        }
    }

    if self_closing || is_void_allowed_tag(tag) {
        out.push_str(" />");
    } else {
        out.push('>');
    }
}

/// Strips `@import`, script/expression vectors, and non-local `url(...)` references from CSS.
fn sanitize_css(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let lower = css.to_ascii_lowercase();
    let mut i = 0usize;

    while i < css.len() {
        let rest_lower = &lower[i..];
        if rest_lower.starts_with("@import") {
            if let Some(semi) = css[i..].find(';') {
                i += semi + 1;
                continue;
            }
            break;
        }
        if rest_lower.starts_with("expression(") {
            if let Some(close) = css[i..].find(')') {
                i += close + 1;
                continue;
            }
            break;
        }
        if rest_lower.starts_with("url(") {
            if let Some(close) = css[i..].find(')') {
                let inner = css[i + 4..i + close]
                    .trim()
                    .trim_matches(['"', '\''])
                    .trim();
                if normalize_archive_path(inner).is_some()
                    && allowlisted_resource_mime(&inner.to_ascii_lowercase()).is_some()
                {
                    out.push_str(&css[i..i + close + 1]);
                } else {
                    out.push_str("none");
                }
                i += close + 1;
                continue;
            }
            break;
        }
        let Some(ch) = css[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Strips scripts, event handlers, foreignObject, and external references from archive SVG images.
fn sanitize_svg(raw: &str) -> Result<String, DocError> {
    let mut reader = XmlReader::from_str(raw);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;
    reader.config_mut().check_comments = false;

    let mut out = String::with_capacity(raw.len());
    let mut skip_stack: Vec<String> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let tag = e.local_name().as_ref().to_ascii_lowercase();
                if !skip_stack.is_empty() || is_unsafe_svg_tag(&tag) {
                    skip_stack.push(tag);
                    continue;
                }
                write_sanitized_svg_tag(&mut out, &e, false);
            }
            Ok(Event::Empty(e)) => {
                let tag = e.local_name().as_ref().to_ascii_lowercase();
                if !skip_stack.is_empty() || is_unsafe_svg_tag(&tag) {
                    continue;
                }
                write_sanitized_svg_tag(&mut out, &e, true);
            }
            Ok(Event::End(e)) => {
                let tag = e.local_name().as_ref().to_ascii_lowercase();
                if !skip_stack.is_empty() {
                    if skip_stack.last().map(|s| s.as_str()) == Some(tag.as_str()) {
                        skip_stack.pop();
                    }
                    continue;
                }
                out.push_str("</");
                out.push_str(e.name().as_ref());
                out.push('>');
            }
            Ok(Event::Text(t)) if skip_stack.is_empty() => {
                push_escaped_html_text(&mut out, &t.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(r)) if skip_stack.is_empty() => {
                push_escaped_html_text(&mut out, &resolve_html_ref(&r));
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(DocError::DamagedFile {
                    detail: format!("Malformed SVG resource: {e}"),
                });
            }
            _ => {}
        }
    }

    Ok(out)
}

fn is_unsafe_svg_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script" | "foreignobject" | "iframe" | "object" | "embed" | "animate" | "set" | "handler"
            | "style"
    )
}

fn write_sanitized_svg_tag(out: &mut String, e: &BytesStart<'_>, empty: bool) {
    out.push('<');
    out.push_str(e.name().as_ref());
    for attr in e.attributes().flatten() {
        let key = attr.key.as_ref();
        let key_lower = key.to_ascii_lowercase();
        let local_lower = attr.key.local_name().as_ref().to_ascii_lowercase();
        if key_lower.starts_with("on") || local_lower == "style" {
            continue;
        }
        let Ok(val_cow) = attr.normalized_value(XmlVersion::Implicit1_0) else {
            continue;
        };
        let val = val_cow.trim();
        if matches!(local_lower.as_str(), "href" | "src") {
            if !val.starts_with('#') {
                continue;
            }
        }
        let lower_val = val.to_ascii_lowercase();
        if lower_val.contains("javascript:")
            || lower_val.contains("http://")
            || lower_val.contains("https://")
            || lower_val.contains("data:")
        {
            continue;
        }
        out.push(' ');
        out.push_str(key);
        out.push_str("=\"");
        push_escaped_attr(out, val);
        out.push('"');
    }
    if empty {
        out.push_str(" />");
    } else {
        out.push('>');
    }
}

// ---------------------------------------------------------------------------
// Path sandboxing, MIME allowlisting & ZIP helpers
// ---------------------------------------------------------------------------

/// Strictly normalizes an archive-relative resource path.
/// Rejects leading `/`, `//`, `..`, backslashes, URL schemes (`:`), null bytes,
/// control characters, and encoded traversal sequences.
fn normalize_archive_path(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.contains('\\')
        || raw.contains('\0')
        || raw.contains("//")
    {
        return None;
    }
    if raw.chars().any(|c| c.is_control()) {
        return None;
    }
    let trimmed = raw.split(['#', '?']).next()?;
    if trimmed.is_empty() {
        return None;
    }
    // Reject any URL scheme (http:, https:, file:, javascript:, data:, C:, etc.) before first '/'.
    let head = trimmed.split('/').next().unwrap_or("");
    if head.contains(':') {
        return None;
    }

    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() {
            return None;
        }
        let decoded = percent_decode_strict(seg)?;
        if decoded.is_empty()
            || decoded == "."
            || decoded == ".."
            || decoded.contains('/')
            || decoded.contains('\\')
            || decoded.contains('\0')
            || decoded.chars().any(|c| c.is_control())
        {
            return None;
        }
        // Reject encoded colon in the first segment as well.
        if segments.is_empty() && decoded.contains(':') {
            return None;
        }
        segments.push(decoded);
    }

    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

/// Resolves a relative href from inside an EPUB OPF/chapter directory strictly
/// inside the archive root. Rejects schemes, leading `/`, backslashes, and escapes.
fn resolve_epub_relative(base_dir: &str, raw_href: &str) -> Option<String> {
    let raw = raw_href.trim();
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.starts_with('#')
        || raw.contains('\\')
        || raw.contains('\0')
        || raw.contains("//")
    {
        return None;
    }
    if raw.chars().any(|c| c.is_control()) {
        return None;
    }
    let trimmed = raw.split(['#', '?']).next()?;
    if trimmed.is_empty() {
        return None;
    }
    let head = trimmed.split('/').next().unwrap_or("");
    if head.contains(':') {
        return None;
    }

    let mut segments: Vec<String> = Vec::new();
    for seg in base_dir.split('/').filter(|s| !s.is_empty()) {
        segments.push(seg.to_string());
    }
    for seg in trimmed.split('/') {
        if seg.is_empty() {
            return None;
        }
        let decoded = percent_decode_strict(seg)?;
        if decoded.is_empty() || decoded == "." {
            continue;
        }
        if decoded == ".." {
            segments.pop()?;
            continue;
        }
        if decoded.contains('/')
            || decoded.contains('\\')
            || decoded.contains('\0')
            || decoded.chars().any(|c| c.is_control())
        {
            return None;
        }
        if segments.is_empty() && decoded.contains(':') {
            return None;
        }
        segments.push(decoded);
    }

    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

fn percent_decode_strict(input: &str) -> Option<String> {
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

fn encode_url_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push(hex_upper(b >> 4));
                out.push(hex_upper(b & 0x0F));
            }
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        _ => (b'A' + (nibble - 10)) as char,
    }
}

fn allowlisted_resource_mime(lower_path: &str) -> Option<&'static str> {
    if lower_path.ends_with(".png") {
        Some("image/png")
    } else if lower_path.ends_with(".jpg") || lower_path.ends_with(".jpeg") {
        Some("image/jpeg")
    } else if lower_path.ends_with(".gif") {
        Some("image/gif")
    } else if lower_path.ends_with(".webp") {
        Some("image/webp")
    } else if lower_path.ends_with(".bmp") {
        Some("image/bmp")
    } else if lower_path.ends_with(".svg") {
        Some("image/svg+xml")
    } else if lower_path.ends_with(".css") {
        Some("text/css")
    } else if lower_path.ends_with(".woff2") {
        Some("font/woff2")
    } else if lower_path.ends_with(".woff") {
        Some("font/woff")
    } else if lower_path.ends_with(".ttf") {
        Some("font/ttf")
    } else if lower_path.ends_with(".otf") {
        Some("font/otf")
    } else {
        None
    }
}

fn read_zip_text_required<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    max_bytes: usize,
) -> Result<String, DocError> {
    read_zip_text_opt(archive, name, max_bytes)?.ok_or_else(|| DocError::DamagedFile {
        detail: format!("Required EPUB entry is missing: {name}"),
    })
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
                detail: format!("EPUB archive entry is unsupported: {msg}"),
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
            detail: "This EPUB file is DRM-protected or encrypted.".into(),
        });
    }
    if zf.is_dir() {
        return Ok(None);
    }
    if zf.size() > max_bytes as u64 {
        return Err(DocError::DamagedFile {
            detail: format!("EPUB entry \"{name}\" exceeds the safety size limit."),
        });
    }

    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    zf.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| DocError::DamagedFile {
            detail: format!("Could not decompress EPUB entry \"{name}\": {e}"),
        })?;
    if buf.len() > max_bytes {
        return Err(DocError::DamagedFile {
            detail: format!("EPUB entry \"{name}\" exceeded the decompressed size limit."),
        });
    }
    Ok(Some(buf))
}

fn friendly_zip_error(err: &ZipError) -> String {
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    if lower.contains("could not find eocd")
        || lower.contains("central directory")
        || lower.contains("invalid zip archive")
        || lower.contains("invalid digital")
    {
        "This EPUB file appears incomplete or damaged.".into()
    } else {
        format!("Could not read EPUB archive: {raw}")
    }
}

fn parent_dir(path: &str) -> &str {
    path.rfind('/').map(|idx| &path[..idx]).unwrap_or("")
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

fn resolve_html_ref(r: &quick_xml::events::BytesRef<'_>) -> String {
    if let Ok(Some(ch)) = r.resolve_char_ref() {
        return ch.to_string();
    }
    let name = r.as_ref();
    if let Some(s) = resolve_predefined_entity(name) {
        return s.to_string();
    }
    match name {
        "nbsp" => "\u{00A0}",
        "ndash" => "\u{2013}",
        "mdash" => "\u{2014}",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "ldquo" => "\u{201C}",
        "rdquo" => "\u{201D}",
        "hellip" => "\u{2026}",
        "copy" => "\u{00A9}",
        "reg" => "\u{00AE}",
        "trade" => "\u{2122}",
        "deg" => "\u{00B0}",
        "times" => "\u{00D7}",
        "divide" => "\u{00F7}",
        "plusmn" => "\u{00B1}",
        "laquo" => "\u{00AB}",
        "raquo" => "\u{00BB}",
        "sect" => "\u{00A7}",
        "para" => "\u{00B6}",
        "bull" => "\u{2022}",
        "middot" => "\u{00B7}",
        _ => "",
    }
    .to_string()
}

fn push_escaped_html_text(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn push_escaped_attr(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn build_temp_epub(name: &str, entries: &[(&str, &[u8])]) -> (PathBuf, File) {
        let path = std::env::temp_dir().join(format!("docsview_epub_{}_{name}", std::process::id()));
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
    fn parses_epub_spine_toc_sanitizes_html_and_serves_local_assets() {
        let container = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;

        let opf = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>My Safe Book</dc:title></metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
    <item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="text/ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="img1" href="images/pic.png" media-type="image/png"/>
    <item id="css1" href="styles/book.css" media-type="text/css"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="c1"/>
    <itemref idref="c2"/>
  </spine>
</package>"#;

        let nav = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body><nav epub:type="toc"><ol>
    <li><a href="text/ch1.xhtml">Opening Chapter</a></li>
  </ol></nav></body>
</html>"#;

        let ch1 = br##"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <head>
    <title>Secret Head Title</title>
    <link rel="stylesheet" href="https://evil.example/a.css"/>
    <meta http-equiv="refresh" content="0;url=https://evil.example"/>
    <script>alert('xss');</script>
  </head>
  <body>
    <h1 onclick="steal()">Hello&nbsp;World</h1>
    <script>window.location='https://evil.example';</script>
    <iframe src="https://evil.example/frame"></iframe>
    <object data="https://evil.example/obj"></object>
    <embed src="https://evil.example/emb"/>
    <p>Read <a href="https://tracker.example/click" onmouseover="bad()">this safe text</a> and <a href="#sec1">local jump</a>.</p>
    <img src="../images/pic.png" alt="Local art" onerror="boom()"/>
    <img src="https://tracker.example/pixel.png" alt="Tracker"/>
    <img src="../../etc/passwd.png" alt="Missing"/>
    <img src="../../../etc/passwd.png" alt="Escape"/>
  </body>
</html>"##;

        let ch2 = br#"<html><body><p>Chapter two body.</p></body></html>"#;
        let css = br#"@import url("https://evil.example/x.css"); body { background: url("https://evil.example/bg.png"); color: #222; }"#;
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script><rect onclick="x()" width="10" height="10"/></svg>"#;

        let (path, file) = build_temp_epub(
            "safe.epub",
            &[
                ("mimetype", b"application/epub+zip"),
                ("META-INF/container.xml", container),
                ("OEBPS/content.opf", opf),
                ("OEBPS/nav.xhtml", nav),
                ("OEBPS/text/ch1.xhtml", ch1),
                ("OEBPS/text/ch2.xhtml", ch2),
                ("OEBPS/images/pic.png", TINY_PNG),
                ("OEBPS/styles/book.css", css),
                ("OEBPS/images/icon.svg", svg),
            ],
        );

        let reader = EpubReader::open(file, "fallback.epub".into(), None).unwrap();
        assert_eq!(reader.metadata().title, "My Safe Book");
        let chaps = reader.epub_chapters();
        assert_eq!(chaps.len(), 2);
        assert_eq!(chaps[0].title, "Opening Chapter");
        assert_eq!(chaps[1].title, "Chapter 2");

        let html = reader.read_epub_chapter(0).unwrap();
        assert!(html.contains("<h1>Hello\u{00A0}World</h1>"));
        assert!(html.contains("this safe text"));
        assert!(html.contains("href=\"#sec1\""));
        assert!(html.contains("src=\"https://epub.local/OEBPS/images/pic.png\""));
        assert!(!html.contains("<script"));
        assert!(!html.contains("<iframe"));
        assert!(!html.contains("<object"));
        assert!(!html.contains("<embed"));
        assert!(!html.contains("<link"));
        assert!(!html.contains("<meta"));
        assert!(!html.contains("onclick"));
        assert!(!html.contains("onmouseover"));
        assert!(!html.contains("onerror"));
        assert!(!html.contains("evil.example"));
        assert!(!html.contains("tracker.example"));
        assert!(!html.contains("etc/passwd"));

        let res = reader.read_epub_resource("OEBPS/images/pic.png").unwrap();
        assert_eq!(res.mime_type, "image/png");
        assert_eq!(res.data, TINY_PNG);

        let css_res = reader.read_epub_resource("OEBPS/styles/book.css").unwrap();
        let css_out = String::from_utf8(css_res.data).unwrap();
        assert!(!css_out.contains("@import"));
        assert!(!css_out.contains("evil.example"));
        assert!(css_out.contains("color: #222;"));

        let svg_res = reader.read_epub_resource("OEBPS/images/icon.svg").unwrap();
        let svg_out = String::from_utf8(svg_res.data).unwrap();
        assert!(!svg_out.contains("<script"));
        assert!(!svg_out.contains("onclick"));

        // Strict path-traversal and scheme rejection.
        for bad in [
            "../META-INF/container.xml",
            "OEBPS/../META-INF/container.xml",
            "OEBPS/%2e%2e/images/pic.png",
            "/OEBPS/images/pic.png",
            r"OEBPS\images\pic.png",
            "https://evil.example/a.png",
            "http://evil.example/a.png",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:image/png;base64,AAAA",
            "META-INF/container.xml",
            "OEBPS/text/ch1.xhtml",
            "OEBPS/content.opf",
        ] {
            assert!(
                reader.read_epub_resource(bad).is_err(),
                "expected rejection for {bad}"
            );
        }

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rejects_corrupt_epub_and_missing_container() {
        let bad_path = std::env::temp_dir().join(format!("docsview_bad_{}.epub", std::process::id()));
        std::fs::write(&bad_path, b"corrupt bytes").unwrap();
        let f = File::open(&bad_path).unwrap();
        match EpubReader::open(f, "bad.epub".into(), None) {
            Err(DocError::DamagedFile { detail }) => {
                assert_eq!(detail, "This EPUB file appears incomplete or damaged.");
                assert!(!detail.contains("EOCD"));
            }
            _ => panic!("expected friendly DamagedFile error"),
        }
        let _ = std::fs::remove_file(bad_path);

        let (no_cont_path, f2) = build_temp_epub("nocont.epub", &[("mimetype", b"application/epub+zip")]);
        assert!(matches!(
            EpubReader::open(f2, "nocont.epub".into(), None),
            Err(DocError::DamagedFile { .. })
        ));
        let _ = std::fs::remove_file(no_cont_path);
    }
}
