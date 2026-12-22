use crate::formats::FormatReader;
use crate::model::{
    ContentBlock, DocError, DocFormat, DocMetadata, DocWindow, TextStyle, ViewerRoute,
};
use crate::text_index::TextIndex;

pub struct TxtReader {
    index: TextIndex,
    title: String,
}

impl TxtReader {
    pub fn new(index: TextIndex, title: String) -> Self {
        Self { index, title }
    }
}

impl FormatReader for TxtReader {
    fn metadata(&self) -> DocMetadata {
        let warning = if self.index.had_lossy_bytes() {
            Some("Non-UTF-8 bytes detected; decoded with Windows-1252 fallback.".into())
        } else {
            None
        };
        DocMetadata {
            format: DocFormat::Txt,
            route: ViewerRoute::Text,
            title: self.title.clone(),
            display_label: DocFormat::Txt.display_label().to_string(),
            language: None,
            encoding: Some(self.index.encoding().label().to_string()),
            file_size: self.index.file_size(),
            total_items: self.index.line_count(),
            is_lossy: self.index.had_lossy_bytes(),
            warning,
        }
    }

    fn read_window(&self, start_index: u64, count: u32) -> Result<DocWindow, DocError> {
        let lines = self.index.read_lines(start_index, count)?;
        let blocks = lines
            .into_iter()
            .map(|line| {
                let text = if line.truncated {
                    format!("{} … (line truncated, {} bytes)", line.text, line.raw_bytes)
                } else {
                    line.text
                };
                ContentBlock::Text {
                    text,
                    style: TextStyle::Plain,
                    heading_level: 0,
                    line_number: Some(line.line_number),
                    spans: Vec::new(),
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
