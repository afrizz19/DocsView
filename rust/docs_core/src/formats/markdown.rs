use crate::formats::code::highlight_line;
use crate::formats::FormatReader;
use crate::model::{
    ContentBlock, DocError, DocFormat, DocMetadata, DocWindow, SpanKind, TextSpan, TextStyle,
    ViewerRoute,
};
use crate::text_index::{utf16_index, TextIndex, CHECKPOINT_STRIDE};

/// Markdown files up to 2 MB use full block parsing (including multi-row tables).
/// Larger Markdown files switch seamlessly to sparse-checkpointed windowed line parsing.
const FULL_PARSE_LIMIT_BYTES: usize = 2 * 1024 * 1024;

enum MarkdownBacking {
    Blocks(Vec<ContentBlock>),
    Windowed {
        index: TextIndex,
        /// Fence state (language if inside a fenced code block) at each checkpoint line.
        fence_at_checkpoint: Vec<Option<String>>,
    },
}

pub struct MarkdownReader {
    title: String,
    file_size: u64,
    encoding: String,
    backing: MarkdownBacking,
}

impl MarkdownReader {
    pub fn new(index: TextIndex, title: String) -> Result<Self, DocError> {
        let file_size = index.file_size();
        let encoding = index.encoding().label().to_string();
        if file_size <= FULL_PARSE_LIMIT_BYTES as u64 {
            let source = index.read_all_utf8_capped(FULL_PARSE_LIMIT_BYTES)?;
            let blocks = parse_markdown_blocks(&source);
            Ok(Self {
                title,
                file_size,
                encoding,
                backing: MarkdownBacking::Blocks(blocks),
            })
        } else {
            let fence_at_checkpoint = compute_fence_checkpoints(&index)?;
            Ok(Self {
                title,
                file_size,
                encoding,
                backing: MarkdownBacking::Windowed {
                    index,
                    fence_at_checkpoint,
                },
            })
        }
    }
}

impl FormatReader for MarkdownReader {
    fn metadata(&self) -> DocMetadata {
        let (total_items, warning) = match &self.backing {
            MarkdownBacking::Blocks(blocks) => (blocks.len() as u64, None),
            MarkdownBacking::Windowed { index, .. } => (
                index.line_count(),
                Some("Large Markdown file: using fast windowed line rendering.".into()),
            ),
        };
        DocMetadata {
            format: DocFormat::Markdown,
            route: ViewerRoute::Text,
            title: self.title.clone(),
            display_label: DocFormat::Markdown.display_label().to_string(),
            language: Some("Markdown".into()),
            encoding: Some(self.encoding.clone()),
            file_size: self.file_size,
            total_items,
            is_lossy: false,
            warning,
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        match &self.backing {
            MarkdownBacking::Blocks(blocks) => {
                let total = blocks.len() as u64;
                if start_index >= total || count == 0 {
                    return Ok(DocWindow {
                        start_index,
                        total_count: total,
                        blocks: Vec::new(),
                    });
                }
                let s = start_index as usize;
                let e = (s.saturating_add(count as usize)).min(blocks.len());
                Ok(DocWindow {
                    start_index,
                    total_count: total,
                    blocks: blocks[s..e].to_vec(),
                })
            }
            MarkdownBacking::Windowed {
                index,
                fence_at_checkpoint,
            } => {
                let cp_idx = (start_index / CHECKPOINT_STRIDE as u64) as usize;
                let cp_line = (cp_idx as u64) * CHECKPOINT_STRIDE as u64;
                let mut fence_lang = fence_at_checkpoint
                    .get(cp_idx)
                    .cloned()
                    .flatten();

                // Advance fence state from checkpoint line to start_index.
                let lead_count = (start_index - cp_line) as u32;
                if lead_count > 0 {
                    for line in index.read_lines(cp_line, lead_count)? {
                        update_fence_state(&line.text, &mut fence_lang);
                    }
                }

                let lines = index.read_lines(start_index, count)?;
                let mut blocks = Vec::with_capacity(lines.len());
                for line in lines {
                    let block = parse_single_md_line(
                        &line.text,
                        line.line_number,
                        &mut fence_lang,
                        line.truncated,
                    );
                    blocks.push(block);
                }
                Ok(DocWindow {
                    start_index,
                    total_count: index.line_count(),
                    blocks,
                })
            }
        }
    }
}

fn compute_fence_checkpoints(index: &TextIndex) -> Result<Vec<Option<String>>, DocError> {
    let total_cps = index.checkpoints().len();
    let mut states = Vec::with_capacity(total_cps);
    let mut fence: Option<String> = None;
    for cp_idx in 0..total_cps {
        states.push(fence.clone());
        let start = index.checkpoints()[cp_idx];
        let lines = index.read_raw_lines_at(start, CHECKPOINT_STRIDE)?;
        for line in lines {
            update_fence_state(&line, &mut fence);
        }
    }
    Ok(states)
}

fn update_fence_state(line: &str, fence_lang: &mut Option<String>) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        let marker = &trimmed[..3];
        if fence_lang.is_some() {
            *fence_lang = None;
        } else {
            let lang = trimmed[marker.len()..]
                .split_whitespace()
                .next()
                .map(normalize_fence_lang)
                .unwrap_or_else(|| "Text".into());
            *fence_lang = Some(lang);
        }
        return true;
    }
    false
}

fn normalize_fence_lang(token: &str) -> String {
    match token.to_ascii_lowercase().as_str() {
        "rs" | "rust" => "Rust",
        "kt" | "kotlin" => "Kotlin",
        "java" => "Java",
        "py" | "python" => "Python",
        "js" | "javascript" => "JavaScript",
        "ts" | "typescript" => "TypeScript",
        "c" => "C",
        "cpp" | "cc" | "c++" => "C++",
        "go" => "Go",
        "sh" | "bash" | "zsh" | "shell" => "Shell",
        "json" => "JSON",
        "xml" | "html" => "XML",
        "css" => "CSS",
        "yaml" | "yml" => "YAML",
        "toml" => "TOML",
        "sql" => "SQL",
        _ => "Code",
    }
    .to_string()
}

pub fn parse_markdown_blocks(source: &str) -> Vec<ContentBlock> {
    let lines: Vec<&str> = source.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0usize;
    let mut fence_lang: Option<String> = None;

    while i < lines.len() {
        let line = lines[i].trim_end_matches('\r');

        // Fenced code blocks.
        if update_fence_state(line, &mut fence_lang) {
            i += 1;
            continue;
        }
        if let Some(ref lang) = fence_lang {
            let spans = highlight_line(line, Some(lang));
            blocks.push(ContentBlock::Text {
                text: line.to_string(),
                style: TextStyle::Code,
                heading_level: 0,
                line_number: Some((i + 1) as u64),
                spans,
            });
            i += 1;
            continue;
        }

        // GFM pipe tables: header row + delimiter row (| --- | --- |) + body rows.
        if i + 1 < lines.len()
            && looks_like_table_row(line)
            && is_table_delimiter(lines[i + 1].trim_end_matches('\r'))
        {
            let headers = split_table_row(line);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && looks_like_table_row(lines[i].trim_end_matches('\r')) {
                let mut cells = split_table_row(lines[i].trim_end_matches('\r'));
                if cells.len() < headers.len() {
                    cells.resize(headers.len(), String::new());
                } else if cells.len() > headers.len() {
                    cells.truncate(headers.len());
                }
                rows.push(cells);
                i += 1;
            }
            blocks.push(ContentBlock::Table { headers, rows });
            continue;
        }

        blocks.push(parse_non_fence_line(line, (i + 1) as u64));
        i += 1;
    }

    blocks
}

fn parse_single_md_line(
    line: &str,
    line_number: u64,
    fence_lang: &mut Option<String>,
    truncated: bool,
) -> ContentBlock {
    let was_fenced = fence_lang.is_some();
    if update_fence_state(line, fence_lang) {
        return ContentBlock::Text {
            text: if was_fenced { "" } else { line }.to_string(),
            style: TextStyle::Rule,
            heading_level: 0,
            line_number: Some(line_number),
            spans: Vec::new(),
        };
    }
    if let Some(ref lang) = fence_lang {
        let text = if truncated {
            format!("{line} …")
        } else {
            line.to_string()
        };
        let spans = highlight_line(&text, Some(lang));
        return ContentBlock::Text {
            text,
            style: TextStyle::Code,
            heading_level: 0,
            line_number: Some(line_number),
            spans,
        };
    }
    parse_non_fence_line(line, line_number)
}

fn parse_non_fence_line(line: &str, line_number: u64) -> ContentBlock {
    let trimmed = line.trim();
    if is_horizontal_rule(trimmed) {
        return ContentBlock::Text {
            text: String::new(),
            style: TextStyle::Rule,
            heading_level: 0,
            line_number: Some(line_number),
            spans: Vec::new(),
        };
    }

    if let Some((level, body)) = parse_heading(line.trim_start()) {
        let (clean, spans) = parse_inline_spans(body);
        return ContentBlock::Text {
            text: clean,
            style: TextStyle::Heading,
            heading_level: level,
            line_number: Some(line_number),
            spans,
        };
    }

    if let Some(rest) = line.trim_start().strip_prefix('>') {
        let body = rest.strip_prefix(' ').unwrap_or(rest);
        let (clean, spans) = parse_inline_spans(body);
        return ContentBlock::Text {
            text: clean,
            style: TextStyle::Quote,
            heading_level: 0,
            line_number: Some(line_number),
            spans,
        };
    }

    if let Some(list_text) = parse_list_item(line) {
        let (clean, spans) = parse_inline_spans(&list_text);
        return ContentBlock::Text {
            text: clean,
            style: TextStyle::ListItem,
            heading_level: 0,
            line_number: Some(line_number),
            spans,
        };
    }

    let (clean, spans) = parse_inline_spans(line);
    ContentBlock::Text {
        text: clean,
        style: TextStyle::Plain,
        heading_level: 0,
        line_number: Some(line_number),
        spans,
    }
}

fn parse_heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &line[hashes..];
        if rest.starts_with(' ') || rest.is_empty() {
            return Some((hashes as u8, rest.trim()));
        }
    }
    None
}

fn parse_list_item(line: &str) -> Option<String> {
    let indent_bytes = line.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
    let indent_level = (indent_bytes / 2).min(4);
    let prefix_pad = "  ".repeat(indent_level);
    let trimmed = &line[indent_bytes..];

    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        if let Some(todo) = rest.strip_prefix("[ ] ") {
            return Some(format!("{prefix_pad}☐ {todo}"));
        }
        if let Some(done) = rest
            .strip_prefix("[x] ")
            .or_else(|| rest.strip_prefix("[X] "))
        {
            return Some(format!("{prefix_pad}☑ {done}"));
        }
        return Some(format!("{prefix_pad}• {rest}"));
    }

    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 && digits <= 5 {
        let after_num = &trimmed[digits..];
        if let Some(rest) = after_num.strip_prefix(". ").or_else(|| after_num.strip_prefix(") ")) {
            return Some(format!("{prefix_pad}{}. {rest}", &trimmed[..digits]));
        }
    }
    None
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let ch = trimmed.bytes().next().unwrap();
    if !matches!(ch, b'-' | b'*' | b'_') {
        return false;
    }
    let count = trimmed.bytes().filter(|&b| b == ch).count();
    count >= 3 && trimmed.bytes().all(|b| b == ch || b == b' ')
}

fn looks_like_table_row(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && t.contains('|') && t.chars().any(|c| c != '|' && c != '-' && c != ':' && c != ' ')
}

fn is_table_delimiter(line: &str) -> bool {
    let t = line.trim();
    if !t.contains('-') || !t.contains('|') {
        return false;
    }
    split_table_row(t)
        .iter()
        .all(|cell| {
            let c = cell.trim().trim_start_matches(':').trim_end_matches(':');
            c.len() >= 1 && c.bytes().all(|b| b == b'-')
        })
}

fn split_table_row(line: &str) -> Vec<String> {
    let mut t = line.trim();
    if let Some(stripped) = t.strip_prefix('|') {
        t = stripped;
    }
    if let Some(stripped) = t.strip_suffix('|') {
        t = stripped;
    }
    t.split('|').map(|c| c.trim().to_string()).collect()
}

/// Parses inline Markdown (`**bold**`, `*italic*`, `` `code` ``, `[label](url)`)
/// and outputs clean display text alongside UTF-16 span indices.
pub fn parse_inline_spans(input: &str) -> (String, Vec<TextSpan>) {
    let mut out = String::with_capacity(input.len());
    let mut spans = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(rel_end) = input[i + 1..].find('`') {
                let start = utf16_index(&out, out.len());
                out.push_str(&input[i + 1..i + 1 + rel_end]);
                let end = utf16_index(&out, out.len());
                if end > start {
                    spans.push(TextSpan {
                        start,
                        end,
                        kind: SpanKind::Code,
                        url: None,
                    });
                }
                i += rel_end + 2;
                continue;
            }
        }

        // Bold: **...** or __...__
        if i + 1 < bytes.len()
            && ((bytes[i] == b'*' && bytes[i + 1] == b'*')
                || (bytes[i] == b'_' && bytes[i + 1] == b'_'))
        {
            let marker = &input[i..i + 2];
            if let Some(rel_end) = input[i + 2..].find(marker) {
                if rel_end > 0 {
                    let start = utf16_index(&out, out.len());
                    out.push_str(&input[i + 2..i + 2 + rel_end]);
                    let end = utf16_index(&out, out.len());
                    spans.push(TextSpan {
                        start,
                        end,
                        kind: SpanKind::Bold,
                        url: None,
                    });
                    i += rel_end + 4;
                    continue;
                }
            }
        }

        // Italic: *...*
        if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] != b' ' {
            if let Some(rel_end) = input[i + 1..].find('*') {
                if rel_end > 0 {
                    let start = utf16_index(&out, out.len());
                    out.push_str(&input[i + 1..i + 1 + rel_end]);
                    let end = utf16_index(&out, out.len());
                    spans.push(TextSpan {
                        start,
                        end,
                        kind: SpanKind::Italic,
                        url: None,
                    });
                    i += rel_end + 2;
                    continue;
                }
            }
        }

        // Link: [label](url)
        if bytes[i] == b'[' {
            if let Some(close_bracket) = input[i + 1..].find("](") {
                let label_end = i + 1 + close_bracket;
                if let Some(close_paren) = input[label_end + 2..].find(')') {
                    let label = &input[i + 1..label_end];
                    let url = &input[label_end + 2..label_end + 2 + close_paren];
                    let start = utf16_index(&out, out.len());
                    out.push_str(label);
                    let end = utf16_index(&out, out.len());
                    if end > start {
                        spans.push(TextSpan {
                            start,
                            end,
                            kind: SpanKind::Link,
                            url: Some(url.to_string()),
                        });
                    }
                    i = label_end + 2 + close_paren + 1;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_lists_and_tables() {
        let md = "# Title\n\n- [x] Done item\n\n| Key | Val |\n| --- | --- |\n| a | 1 |\n| b | 2 |\n";
        let blocks = parse_markdown_blocks(md);
        assert!(matches!(&blocks[0], ContentBlock::Text { style: TextStyle::Heading, heading_level: 1, text, .. } if text == "Title"));
        assert!(blocks.iter().any(|b| matches!(b, ContentBlock::Text { style: TextStyle::ListItem, text, .. } if text.contains("☑ Done item"))));
        assert!(blocks.iter().any(|b| matches!(b, ContentBlock::Table { headers, rows } if headers == &["Key", "Val"] && rows.len() == 2)));
    }

    #[test]
    fn inline_spans_use_utf16_offsets_with_emoji() {
        let (text, spans) = parse_inline_spans("🚀 **bold** and `code`");
        assert_eq!(text, "🚀 bold and code");
        assert_eq!(spans.len(), 2);
        let units: Vec<u16> = text.encode_utf16().collect();
        let bold = String::from_utf16(&units[spans[0].start as usize..spans[0].end as usize]).unwrap();
        let code = String::from_utf16(&units[spans[1].start as usize..spans[1].end as usize]).unwrap();
        assert_eq!(bold, "bold");
        assert_eq!(code, "code");
    }
}
