use crate::model::{DetectionResult, DocFormat, FormatCapability};

const OLE2_MAGIC: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const ZIP_MAGIC_LOCAL: &[u8] = &[0x50, 0x4B, 0x03, 0x04];
const ZIP_MAGIC_EMPTY: &[u8] = &[0x50, 0x4B, 0x05, 0x06];
const ZIP_MAGIC_SPANNED: &[u8] = &[0x50, 0x4B, 0x07, 0x08];

pub fn supported_formats() -> Vec<FormatCapability> {
    vec![
        FormatCapability {
            label: "PDF".into(),
            extensions: ".pdf".into(),
            phase: "Phase 3".into(),
            ready: true,
        },
        FormatCapability {
            label: "Text, Markdown & Code".into(),
            extensions: ".txt .md .kt .rs .py .js .json ...".into(),
            phase: "Phase 3".into(),
            ready: true,
        },
        FormatCapability {
            label: "Spreadsheets".into(),
            extensions: ".xlsx .xls .ods .csv".into(),
            phase: "Phase 4".into(),
            ready: true,
        },
        FormatCapability {
            label: "Word Documents".into(),
            extensions: ".docx .odt".into(),
            phase: "Phase 5".into(),
            ready: true,
        },
        FormatCapability {
            label: "Slides & Books".into(),
            extensions: ".pptx .odp .epub".into(),
            phase: "Phase 6".into(),
            ready: true,
        },
        FormatCapability {
            label: "Legacy Formats".into(),
            extensions: ".doc .ppt .rtf".into(),
            phase: "Phase 7".into(),
            ready: true,
        },
    ]
}

/// Detects document format using magic bytes, ZIP entry hints, MIME type, and file extension.
pub fn detect_format(
    file_name: Option<&str>,
    mime_type: Option<&str>,
    header: &[u8],
) -> DetectionResult {
    let ext = extract_extension(file_name);
    let mime = mime_type
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| !m.is_empty());

    if let Some((format, reason)) = detect_from_magic(header, ext.as_deref(), mime.as_deref()) {
        let language = if format == DocFormat::Code {
            detect_code_language(file_name, ext.as_deref(), header)
        } else {
            None
        };
        return build_result(format, language, reason);
    }

    if let Some(ext_str) = ext.as_deref() {
        if let Some(format) = format_from_extension(ext_str) {
            let language = if format == DocFormat::Code {
                detect_code_language(file_name, Some(ext_str), header)
            } else {
                None
            };
            return build_result(format, language, format!("extension .{ext_str}"));
        }
    }

    if let Some(mime_str) = mime.as_deref() {
        if let Some(format) = format_from_mime(mime_str) {
            let language = if format == DocFormat::Code {
                detect_code_language(file_name, ext.as_deref(), header)
            } else {
                None
            };
            return build_result(format, language, format!("MIME type {mime_str}"));
        }
    }

    if !header.is_empty() && looks_like_text(header) {
        if let Some(lang) = detect_shebang_language(header) {
            return build_result(
                DocFormat::Code,
                Some(lang.to_string()),
                "text shebang header".into(),
            );
        }
        return build_result(DocFormat::Txt, None, "plain text content heuristic".into());
    }

    build_result(
        DocFormat::Unknown,
        None,
        "unrecognized signature and extension".into(),
    )
}

fn build_result(format: DocFormat, language: Option<String>, reason: String) -> DetectionResult {
    let (supported_now, planned_phase) = match format {
        DocFormat::Pdf
        | DocFormat::Txt
        | DocFormat::Markdown
        | DocFormat::Code
        | DocFormat::Xlsx
        | DocFormat::Xls
        | DocFormat::Ods
        | DocFormat::Csv
        | DocFormat::Docx
        | DocFormat::Odt
        | DocFormat::Pptx
        | DocFormat::Odp
        | DocFormat::Epub
        | DocFormat::Doc
        | DocFormat::Ppt
        | DocFormat::Rtf => (true, None),
        DocFormat::Unknown => (false, None),
    };

    DetectionResult {
        format,
        route: format.route(),
        display_label: format.display_label().to_string(),
        language,
        supported_now,
        planned_phase,
        reason,
    }
}

fn extract_extension(file_name: Option<&str>) -> Option<String> {
    let name = file_name?.trim();
    if name.is_empty() {
        return None;
    }
    let dot = name.rfind('.')?;
    if dot == 0 || dot + 1 >= name.len() {
        return None;
    }
    let ext = &name[dot + 1..];
    if ext.contains('/') || ext.contains('\\') {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

fn detect_from_magic(
    header: &[u8],
    ext: Option<&str>,
    mime: Option<&str>,
) -> Option<(DocFormat, String)> {
    // Allow small leading whitespace/BOM before %PDF- per real-world PDFs.
    if header.len() >= 5 {
        let search_len = header.len().min(1024);
        if find_subslice(&header[..search_len], b"%PDF-").is_some() {
            return Some((DocFormat::Pdf, "PDF magic header (%PDF-)".into()));
        }
    }

    if header.starts_with(b"{\\rtf") {
        return Some((DocFormat::Rtf, "RTF magic header ({\\rtf)".into()));
    }

    if header.starts_with(OLE2_MAGIC) {
        let fmt = match ext {
            Some("doc") => DocFormat::Doc,
            Some("xls") => DocFormat::Xls,
            Some("ppt") => DocFormat::Ppt,
            _ => match mime {
                Some("application/msword") => DocFormat::Doc,
                Some("application/vnd.ms-excel") => DocFormat::Xls,
                Some("application/vnd.ms-powerpoint") => DocFormat::Ppt,
                _ => DocFormat::Unknown,
            },
        };
        if fmt != DocFormat::Unknown {
            return Some((fmt, "OLE2 container header + file type".into()));
        }
        return Some((DocFormat::Doc, "OLE2 compound document header".into()));
    }

    if header.starts_with(ZIP_MAGIC_LOCAL)
        || header.starts_with(ZIP_MAGIC_EMPTY)
        || header.starts_with(ZIP_MAGIC_SPANNED)
    {
        if let Some(fmt) = sniff_zip_format(header, ext, mime) {
            return Some(fmt);
        }
    }

    None
}

fn sniff_zip_format(
    header: &[u8],
    ext: Option<&str>,
    mime: Option<&str>,
) -> Option<(DocFormat, String)> {
    // EPUB places an uncompressed `mimetype` entry with `application/epub+zip` first.
    if find_subslice(header, b"application/epub+zip").is_some() {
        return Some((DocFormat::Epub, "ZIP mimetype application/epub+zip".into()));
    }
    if find_subslice(header, b"application/vnd.oasis.opendocument.text").is_some() {
        return Some((DocFormat::Odt, "OpenDocument text mimetype".into()));
    }
    if find_subslice(header, b"application/vnd.oasis.opendocument.spreadsheet").is_some() {
        return Some((DocFormat::Ods, "OpenDocument spreadsheet mimetype".into()));
    }
    if find_subslice(header, b"application/vnd.oasis.opendocument.presentation").is_some() {
        return Some((DocFormat::Odp, "OpenDocument presentation mimetype".into()));
    }

    // Check OOXML folder entries visible in the leading local headers.
    if find_subslice(header, b"word/").is_some() {
        return Some((DocFormat::Docx, "OOXML ZIP entry word/".into()));
    }
    if find_subslice(header, b"xl/").is_some() {
        return Some((DocFormat::Xlsx, "OOXML ZIP entry xl/".into()));
    }
    if find_subslice(header, b"ppt/").is_some() {
        return Some((DocFormat::Pptx, "OOXML ZIP entry ppt/".into()));
    }

    // Fall back to extension/MIME for ZIP-based containers whose first 8 KB only held [Content_Types].xml.
    if let Some(e) = ext {
        let fmt = match e {
            "docx" | "docm" => Some(DocFormat::Docx),
            "xlsx" | "xlsm" => Some(DocFormat::Xlsx),
            "pptx" | "pptm" => Some(DocFormat::Pptx),
            "odt" => Some(DocFormat::Odt),
            "ods" => Some(DocFormat::Ods),
            "odp" => Some(DocFormat::Odp),
            "epub" => Some(DocFormat::Epub),
            _ => None,
        };
        if let Some(f) = fmt {
            return Some((f, format!("ZIP container with .{e} extension")));
        }
    }

    if let Some(m) = mime {
        if let Some(f) = format_from_mime(m) {
            if matches!(
                f,
                DocFormat::Docx
                    | DocFormat::Xlsx
                    | DocFormat::Pptx
                    | DocFormat::Odt
                    | DocFormat::Ods
                    | DocFormat::Odp
                    | DocFormat::Epub
            ) {
                return Some((f, format!("ZIP container with MIME {m}")));
            }
        }
    }

    None
}

fn format_from_extension(ext: &str) -> Option<DocFormat> {
    Some(match ext {
        "pdf" => DocFormat::Pdf,
        "txt" | "text" | "log" | "nfo" | "cfg" | "conf" | "ini" | "env" => DocFormat::Txt,
        "md" | "markdown" | "mdown" | "mkd" | "mdx" => DocFormat::Markdown,
        "csv" | "tsv" => DocFormat::Csv,
        "xlsx" | "xlsm" => DocFormat::Xlsx,
        "xls" => DocFormat::Xls,
        "ods" => DocFormat::Ods,
        "docx" | "docm" => DocFormat::Docx,
        "odt" => DocFormat::Odt,
        "pptx" | "pptm" => DocFormat::Pptx,
        "odp" => DocFormat::Odp,
        "epub" => DocFormat::Epub,
        "doc" => DocFormat::Doc,
        "ppt" => DocFormat::Ppt,
        "rtf" => DocFormat::Rtf,
        "kt" | "kts" | "java" | "rs" | "py" | "pyi" | "js" | "mjs" | "cjs" | "jsx" | "ts"
        | "mts" | "cts" | "tsx" | "c" | "h" | "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx"
        | "cs" | "go" | "rb" | "php" | "swift" | "scala" | "lua" | "r" | "dart" | "zig"
        | "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd" | "gradle" | "groovy"
        | "json" | "jsonc" | "json5" | "xml" | "html" | "htm" | "css" | "scss" | "less"
        | "svg" | "yaml" | "yml" | "toml" | "sql" | "proto" | "graphql" | "gql" | "cmake"
        | "mk" | "diff" | "patch" | "properties" => DocFormat::Code,
        _ => return None,
    })
}

fn format_from_mime(mime: &str) -> Option<DocFormat> {
    if mime == "application/pdf" {
        return Some(DocFormat::Pdf);
    }
    if mime == "text/markdown" || mime == "text/x-markdown" {
        return Some(DocFormat::Markdown);
    }
    if mime == "text/csv" || mime == "text/tab-separated-values" || mime == "application/csv" {
        return Some(DocFormat::Csv);
    }
    if mime == "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" {
        return Some(DocFormat::Xlsx);
    }
    if mime == "application/vnd.ms-excel" {
        return Some(DocFormat::Xls);
    }
    if mime == "application/vnd.oasis.opendocument.spreadsheet" {
        return Some(DocFormat::Ods);
    }
    if mime == "application/vnd.openxmlformats-officedocument.wordprocessingml.document" {
        return Some(DocFormat::Docx);
    }
    if mime == "application/vnd.oasis.opendocument.text" {
        return Some(DocFormat::Odt);
    }
    if mime == "application/vnd.openxmlformats-officedocument.presentationml.presentation" {
        return Some(DocFormat::Pptx);
    }
    if mime == "application/vnd.oasis.opendocument.presentation" {
        return Some(DocFormat::Odp);
    }
    if mime == "application/epub+zip" {
        return Some(DocFormat::Epub);
    }
    if mime == "application/msword" {
        return Some(DocFormat::Doc);
    }
    if mime == "application/vnd.ms-powerpoint" {
        return Some(DocFormat::Ppt);
    }
    if mime == "application/rtf" || mime == "text/rtf" {
        return Some(DocFormat::Rtf);
    }
    if matches!(
        mime,
        "application/json"
            | "application/xml"
            | "text/xml"
            | "text/html"
            | "text/css"
            | "text/javascript"
            | "application/javascript"
            | "application/x-yaml"
            | "text/yaml"
            | "application/toml"
            | "text/x-kotlin"
            | "text/x-java-source"
            | "text/x-python"
            | "text/x-rust"
            | "text/x-c"
            | "text/x-c++src"
            | "text/x-shellscript"
            | "application/x-sh"
    ) {
        return Some(DocFormat::Code);
    }
    if mime.starts_with("text/") {
        return Some(DocFormat::Txt);
    }
    None
}

pub fn detect_code_language(
    file_name: Option<&str>,
    ext: Option<&str>,
    header: &[u8],
) -> Option<String> {
    if let Some(e) = ext {
        let lang = match e {
            "kt" | "kts" => "Kotlin",
            "java" => "Java",
            "rs" => "Rust",
            "py" | "pyi" => "Python",
            "js" | "mjs" | "cjs" | "jsx" => "JavaScript",
            "ts" | "mts" | "cts" | "tsx" => "TypeScript",
            "c" | "h" => "C",
            "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => "C++",
            "cs" => "C#",
            "go" => "Go",
            "rb" => "Ruby",
            "php" => "PHP",
            "swift" => "Swift",
            "scala" => "Scala",
            "lua" => "Lua",
            "r" => "R",
            "dart" => "Dart",
            "zig" => "Zig",
            "sh" | "bash" | "zsh" | "fish" => "Shell",
            "ps1" => "PowerShell",
            "bat" | "cmd" => "Batch",
            "gradle" | "groovy" => "Groovy",
            "json" | "jsonc" | "json5" => "JSON",
            "xml" | "svg" => "XML",
            "html" | "htm" => "HTML",
            "css" | "scss" | "less" => "CSS",
            "yaml" | "yml" => "YAML",
            "toml" => "TOML",
            "sql" => "SQL",
            "proto" => "Protobuf",
            "graphql" | "gql" => "GraphQL",
            "cmake" | "mk" => "Build",
            "diff" | "patch" => "Diff",
            "properties" => "Properties",
            _ => "",
        };
        if !lang.is_empty() {
            return Some(lang.to_string());
        }
    }

    if let Some(name) = file_name {
        let lower = name.to_ascii_lowercase();
        if lower == "makefile" || lower == "cmakelists.txt" {
            return Some("Build".into());
        }
        if lower == "dockerfile" {
            return Some("Dockerfile".into());
        }
    }

    detect_shebang_language(header).map(String::from)
}

fn detect_shebang_language(header: &[u8]) -> Option<&'static str> {
    if !header.starts_with(b"#!") {
        return None;
    }
    let line_end = header.iter().position(|&b| b == b'\n').unwrap_or(header.len().min(128));
    let first_line = std::str::from_utf8(&header[..line_end]).ok()?.to_ascii_lowercase();
    if first_line.contains("python") {
        Some("Python")
    } else if first_line.contains("node") {
        Some("JavaScript")
    } else if first_line.contains("bash") || first_line.contains("/sh") || first_line.contains("env sh") || first_line.contains("zsh") {
        Some("Shell")
    } else if first_line.contains("ruby") {
        Some("Ruby")
    } else if first_line.contains("perl") {
        Some("Perl")
    } else {
        None
    }
}

fn looks_like_text(header: &[u8]) -> bool {
    // Recognize UTF-16 LE / BE BOM and UTF-8 BOM.
    if header.starts_with(&[0xEF, 0xBB, 0xBF])
        || header.starts_with(&[0xFF, 0xFE])
        || header.starts_with(&[0xFE, 0xFF])
    {
        return true;
    }
    let sample = &header[..header.len().min(4096)];
    let mut control = 0usize;
    for &b in sample {
        if b == 0 {
            return false;
        }
        if b < 0x09 || (b > 0x0D && b < 0x20) {
            control += 1;
        }
    }
    control * 20 <= sample.len()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_pdf_even_with_wrong_extension() {
        let res = detect_format(Some("notes.txt"), Some("text/plain"), b"%PDF-1.7\n%");
        assert_eq!(res.format, DocFormat::Pdf);
        assert_eq!(res.route, crate::model::ViewerRoute::Pdf);
    }

    #[test]
    fn detects_docx_from_zip_entry_hint() {
        let mut bytes = Vec::from(ZIP_MAGIC_LOCAL);
        bytes.extend_from_slice(b"xxxxword/document.xml");
        let res = detect_format(Some("mystery.bin"), None, &bytes);
        assert_eq!(res.format, DocFormat::Docx);
        assert_eq!(res.route, crate::model::ViewerRoute::Document);
    }

    #[test]
    fn detects_epub_from_mimetype() {
        let mut bytes = Vec::from(ZIP_MAGIC_LOCAL);
        bytes.extend_from_slice(b"mimetypeapplication/epub+zip");
        let res = detect_format(Some("book.zip"), None, &bytes);
        assert_eq!(res.format, DocFormat::Epub);
        assert_eq!(res.route, crate::model::ViewerRoute::Book);
    }

    #[test]
    fn detects_markdown_and_code_languages() {
        let md = detect_format(Some("README.md"), Some("text/plain"), b"# Hello\n");
        assert_eq!(md.format, DocFormat::Markdown);
        assert_eq!(md.route, crate::model::ViewerRoute::Text);

        let rs = detect_format(Some("main.rs"), Some("application/octet-stream"), b"fn main() {}\n");
        assert_eq!(rs.format, DocFormat::Code);
        assert_eq!(rs.language.as_deref(), Some("Rust"));
    }

    #[test]
    fn detects_shebang_without_extension() {
        let res = detect_format(Some("script"), None, b"#!/usr/bin/env python3\nprint('hi')\n");
        assert_eq!(res.format, DocFormat::Code);
        assert_eq!(res.language.as_deref(), Some("Python"));
    }

    #[test]
    fn rejects_random_binary_as_unknown() {
        let bin = [0x00, 0x01, 0x02, 0xFF, 0xFE, 0x00, 0x07, 0x10];
        let res = detect_format(Some("blob.dat"), Some("application/octet-stream"), &bin);
        assert_eq!(res.format, DocFormat::Unknown);
        assert_eq!(res.route, crate::model::ViewerRoute::Unsupported);
    }
}
