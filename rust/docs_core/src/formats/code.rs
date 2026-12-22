use crate::formats::FormatReader;
use crate::model::{
    ContentBlock, DocError, DocFormat, DocMetadata, DocWindow, SpanKind, TextSpan, TextStyle,
    ViewerRoute,
};
use crate::text_index::{utf16_index, TextIndex};

pub struct CodeReader {
    index: TextIndex,
    title: String,
    language: Option<String>,
}

impl CodeReader {
    pub fn new(index: TextIndex, title: String, language: Option<String>) -> Self {
        Self {
            index,
            title,
            language,
        }
    }
}

impl FormatReader for CodeReader {
    fn metadata(&self) -> DocMetadata {
        let warning = if self.index.had_lossy_bytes() {
            Some("Non-UTF-8 bytes detected; decoded with Windows-1252 fallback.".into())
        } else {
            None
        };
        DocMetadata {
            format: DocFormat::Code,
            route: ViewerRoute::Text,
            title: self.title.clone(),
            display_label: DocFormat::Code.display_label().to_string(),
            language: self.language.clone(),
            encoding: Some(self.index.encoding().label().to_string()),
            file_size: self.index.file_size(),
            total_items: self.index.line_count(),
            is_lossy: self.index.had_lossy_bytes(),
            warning,
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        let lines = self.index.read_lines(start_index, count)?;
        let lang = self.language.as_deref();
        let blocks = lines
            .into_iter()
            .map(|line| {
                let text = if line.truncated {
                    format!("{} … (truncated, {} bytes)", line.text, line.raw_bytes)
                } else {
                    line.text
                };
                // Skip tokenizing extremely wide lines to guarantee 60 fps scrolling.
                let spans = if line.truncated || text.len() > 2048 {
                    Vec::new()
                } else {
                    highlight_line(&text, lang)
                };
                ContentBlock::Text {
                    text,
                    style: TextStyle::Code,
                    heading_level: 0,
                    line_number: Some(line.line_number),
                    spans,
                }
            })
            .collect();

        Ok(DocWindow {
            start_index,
            total_count: self.index.line_count(),
            blocks,
        })
    }
}

#[derive(Clone, Copy)]
enum LangStyle {
    CLike,
    HashScript,
    Json,
    Markup,
    Sql,
    Plain,
}

fn lang_style(lang: Option<&str>) -> LangStyle {
    match lang {
        Some(
            "Kotlin" | "Java" | "Rust" | "JavaScript" | "TypeScript" | "C" | "C++" | "C#" | "Go"
            | "Swift" | "Scala" | "Dart" | "Zig" | "Groovy" | "PHP" | "CSS" | "Protobuf",
        ) => LangStyle::CLike,
        Some("Python" | "Shell" | "PowerShell" | "YAML" | "TOML" | "Ruby" | "R" | "Build" | "Dockerfile" | "Properties") => {
            LangStyle::HashScript
        }
        Some("JSON") => LangStyle::Json,
        Some("HTML" | "XML") => LangStyle::Markup,
        Some("SQL") => LangStyle::Sql,
        _ => LangStyle::Plain,
    }
}

/// Fast single-pass line highlighter returning UTF-16-indexed `TextSpan`s.
pub fn highlight_line(line: &str, lang: Option<&str>) -> Vec<TextSpan> {
    let style = lang_style(lang);
    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;

    let push_span = |spans: &mut Vec<TextSpan>, byte_start: usize, byte_end: usize, kind: SpanKind| {
        if byte_end <= byte_start {
            return;
        }
        spans.push(TextSpan {
            start: utf16_index(line, byte_start),
            end: utf16_index(line, byte_end),
            kind,
            url: None,
        });
    };

    if matches!(style, LangStyle::Plain) {
        return spans;
    }

    // Leading preprocessor/annotation line check.
    let trimmed_start = line.len() - line.trim_start().len();
    if matches!(style, LangStyle::CLike)
        && (line[trimmed_start..].starts_with("#include")
            || line[trimmed_start..].starts_with("#define")
            || line[trimmed_start..].starts_with("#ifdef")
            || line[trimmed_start..].starts_with("#endif")
            || line[trimmed_start..].starts_with("#pragma"))
    {
        push_span(&mut spans, trimmed_start, line.len(), SpanKind::Preprocessor);
        return spans;
    }

    while i < bytes.len() {
        let b = bytes[i];

        // Line comments.
        if matches!(style, LangStyle::CLike) && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            push_span(&mut spans, i, line.len(), SpanKind::Comment);
            break;
        }
        if matches!(style, LangStyle::CLike | LangStyle::Sql)
            && b == b'/'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'*'
        {
            let end = line[i + 2..].find("*/").map(|p| i + 2 + p + 2).unwrap_or(line.len());
            push_span(&mut spans, i, end, SpanKind::Comment);
            i = end;
            continue;
        }
        if matches!(style, LangStyle::HashScript) && b == b'#' {
            push_span(&mut spans, i, line.len(), SpanKind::Comment);
            break;
        }
        if matches!(style, LangStyle::Sql) && b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            push_span(&mut spans, i, line.len(), SpanKind::Comment);
            break;
        }
        if matches!(style, LangStyle::Markup) && line[i..].starts_with("<!--") {
            let end = line[i + 4..].find("-->").map(|p| i + 4 + p + 3).unwrap_or(line.len());
            push_span(&mut spans, i, end, SpanKind::Comment);
            i = end;
            continue;
        }

        // Markup tag names.
        if matches!(style, LangStyle::Markup) && b == b'<' {
            let mut j = i + 1;
            if j < bytes.len() && (bytes[j] == b'/' || bytes[j] == b'?' || bytes[j] == b'!') {
                j += 1;
            }
            let name_start = j;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b':' | b'_' | b'-')) {
                j += 1;
            }
            if j > name_start {
                push_span(&mut spans, name_start, j, SpanKind::Keyword);
                i = j;
                continue;
            }
        }

        // Strings.
        if b == b'"' || b == b'\'' || (matches!(style, LangStyle::CLike) && b == b'`') {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            // In JSON, highlight object keys differently from values.
            let is_json_key = matches!(style, LangStyle::Json)
                && line[i..].trim_start().starts_with(':');
            push_span(
                &mut spans,
                start,
                i,
                if is_json_key {
                    SpanKind::TypeName
                } else {
                    SpanKind::StringLit
                },
            );
            continue;
        }

        // Annotations / attributes (@Override, #[derive]).
        if matches!(style, LangStyle::CLike | LangStyle::HashScript) && b == b'@' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if i > start + 1 {
                push_span(&mut spans, start, i, SpanKind::Preprocessor);
                continue;
            }
        }

        // Numbers.
        if b.is_ascii_digit()
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_hexdigit()
                    || matches!(bytes[i], b'.' | b'_' | b'x' | b'X' | b'b' | b'B' | b'o' | b'O' | b'f' | b'F' | b'L' | b'u' | b'i'))
            {
                i += 1;
            }
            push_span(&mut spans, start, i, SpanKind::Number);
            continue;
        }

        // Identifiers, keywords, and PascalCase type names.
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            if is_keyword(word, lang) {
                push_span(&mut spans, start, i, SpanKind::Keyword);
            } else if matches!(style, LangStyle::CLike | LangStyle::HashScript)
                && word.len() > 1
                && word.as_bytes()[0].is_ascii_uppercase()
                && word.chars().any(|c| c.is_ascii_lowercase())
            {
                push_span(&mut spans, start, i, SpanKind::TypeName);
            }
            continue;
        }

        let ch = line[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    spans
}

fn is_keyword(word: &str, lang: Option<&str>) -> bool {
    match lang {
        Some("JSON") => matches!(word, "true" | "false" | "null"),
        Some("SQL") => matches!(
            word.to_ascii_uppercase().as_str(),
            "SELECT"
                | "FROM"
                | "WHERE"
                | "INSERT"
                | "INTO"
                | "VALUES"
                | "UPDATE"
                | "SET"
                | "DELETE"
                | "CREATE"
                | "TABLE"
                | "DROP"
                | "ALTER"
                | "JOIN"
                | "LEFT"
                | "RIGHT"
                | "INNER"
                | "ON"
                | "GROUP"
                | "BY"
                | "ORDER"
                | "LIMIT"
                | "AND"
                | "OR"
                | "NOT"
                | "NULL"
                | "AS"
                | "DISTINCT"
                | "UNION"
                | "INDEX"
                | "PRIMARY"
                | "KEY"
        ),
        Some("Python") => matches!(
            word,
            "def" | "class" | "import" | "from" | "as" | "return" | "if" | "elif" | "else"
                | "for" | "while" | "break" | "continue" | "try" | "except" | "finally" | "with"
                | "yield" | "lambda" | "pass" | "raise" | "async" | "await" | "in" | "is" | "and"
                | "or" | "not" | "True" | "False" | "None" | "self"
        ),
        Some("Rust") => matches!(
            word,
            "fn" | "let" | "mut" | "const" | "static" | "pub" | "struct" | "enum" | "impl"
                | "trait" | "use" | "mod" | "crate" | "super" | "self" | "Self" | "match" | "if"
                | "else" | "loop" | "while" | "for" | "in" | "return" | "break" | "continue"
                | "where" | "as" | "ref" | "move" | "async" | "await" | "unsafe" | "type"
                | "true" | "false" | "Some" | "None" | "Ok" | "Err"
        ),
        Some("Kotlin" | "Java") => matches!(
            word,
            "package" | "import" | "class" | "interface" | "object" | "fun" | "val" | "var"
                | "override" | "open" | "abstract" | "sealed" | "data" | "enum" | "private"
                | "protected" | "public" | "internal" | "companion" | "static" | "final" | "void"
                | "new" | "return" | "if" | "else" | "when" | "switch" | "case" | "for" | "while"
                | "do" | "break" | "continue" | "try" | "catch" | "finally" | "throw" | "throws"
                | "null" | "true" | "false" | "this" | "super" | "extends" | "implements" | "in"
                | "is" | "as" | "suspend" | "lateinit"
        ),
        Some("Shell" | "PowerShell") => matches!(
            word,
            "if" | "then" | "else" | "elif" | "fi" | "for" | "in" | "do" | "done" | "while"
                | "case" | "esac" | "function" | "return" | "exit" | "export" | "local" | "echo"
                | "true" | "false"
        ),
        Some("YAML" | "TOML") => matches!(word, "true" | "false" | "null" | "yes" | "no"),
        _ => matches!(
            word,
            "fn" | "func" | "function" | "def" | "class" | "struct" | "enum" | "interface"
                | "type" | "import" | "export" | "from" | "package" | "const" | "let" | "var"
                | "return" | "if" | "else" | "switch" | "case" | "match" | "for" | "while"
                | "break" | "continue" | "try" | "catch" | "finally" | "throw" | "async" | "await"
                | "true" | "false" | "null" | "nil" | "none" | "new" | "this" | "self" | "pub"
                | "public" | "private" | "static" | "int" | "float" | "double" | "bool" | "char"
                | "void" | "sizeof" | "defer" | "go" | "select"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_rust_keywords_strings_and_comments() {
        let line = r#"let msg = "hi"; // note"#;
        let spans = highlight_line(line, Some("Rust"));
        assert!(spans.iter().any(|s| s.kind == SpanKind::Keyword));
        assert!(spans.iter().any(|s| s.kind == SpanKind::StringLit));
        assert!(spans.iter().any(|s| s.kind == SpanKind::Comment));
    }

    #[test]
    fn highlights_json_keys_separately_from_values() {
        let line = r#"  "name": "DocsView", "count": 3"#;
        let spans = highlight_line(line, Some("JSON"));
        assert!(spans.iter().any(|s| s.kind == SpanKind::TypeName));
        assert!(spans.iter().any(|s| s.kind == SpanKind::StringLit));
        assert!(spans.iter().any(|s| s.kind == SpanKind::Number));
    }
}
