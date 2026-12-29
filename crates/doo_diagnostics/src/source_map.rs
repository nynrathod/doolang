//! Source Map — maps file IDs to source contents for error rendering.
//!
//! Single source of truth for all source file tracking during compilation.

use doo_core::span::LineIndex;
use doo_core::{FileId, Span};

#[derive(Debug)]
struct SourceFile {
    name: String,
    source: String,
    line_index: LineIndex,
    /// First GLOBAL span offset owned by this file. Files are laid out
    /// end to end in one program-wide span space: file N's spans start
    /// at the total length of files 0..N. The lexer of every module
    /// offsets its spans by the same base (see
    /// `Lexer::new_with_span_offset`), so a raw span identifies its
    /// file unambiguously — the whole-program analyses (types,
    /// ownership, borrow) can stay span-keyed without per-node file
    /// tags.
    span_base: u32,
}

/// Maps file IDs → source content for error rendering.
#[derive(Debug, Default)]
pub struct SourceMap {
    files: Vec<SourceFile>,
}

impl SourceMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_file(&mut self, name: impl Into<String>, source: impl Into<String>) -> FileId {
        let source = source.into();
        let line_index = LineIndex::new(&source);
        let id = self.files.len() as u32;
        let span_base = self
            .files
            .last()
            .map(|f| f.span_base.saturating_add(f.source.len() as u32))
            .unwrap_or(0);
        self.files.push(SourceFile {
            name: name.into(),
            source,
            line_index,
            span_base,
        });
        FileId(id)
    }

    /// Resolve a GLOBAL span to its (file, local span). The loader's
    /// parse-time bases and this map's bases are the same numbers —
    /// a mismatch is a compiler bug, caught by debug assertions at
    /// registration time.
    pub fn resolve_global_span(&self, span: Span) -> Option<(FileId, Span)> {
        // Files are sorted by span_base ascending (insertion order);
        // find the last file whose base is <= span.start.
        let idx = self.files.partition_point(|f| f.span_base <= span.start);
        let file = idx.checked_sub(1).and_then(|i| self.files.get(i))?;
        let base = file.span_base;
        let len = file.source.len() as u32;
        let local_start = span.start.saturating_sub(base);
        if local_start >= len && !(idx == 1 && local_start == 0 && len == 0) {
            // Past this file's end and it is the last file — the span
            // does not belong to any registered file.
            return None;
        }
        let local = Span::new(
            local_start,
            span.end.saturating_sub(base).min(len),
        );
        Some((FileId(idx as u32 - 1), local))
    }

    pub fn filename(&self, file_id: FileId) -> &str {
        self.files
            .get(file_id.0 as usize)
            .map(|f| f.name.as_str())
            .unwrap_or("<unknown>")
    }

    pub fn source(&self, file_id: FileId) -> &str {
        self.files
            .get(file_id.0 as usize)
            .map(|f| f.source.as_str())
            .unwrap_or("")
    }

    pub fn line_col(&self, file_id: FileId, offset: u32) -> (u32, u32) {
        self.files
            .get(file_id.0 as usize)
            .map(|f| f.line_index.line_col(offset))
            .unwrap_or((1, 1))
    }

    pub fn line_text(&self, file_id: FileId, line: u32) -> &str {
        let source = self.source(file_id);
        source
            .lines()
            .nth((line.saturating_sub(1)) as usize)
            .unwrap_or("")
    }

    pub fn span_text(&self, file_id: FileId, span: Span) -> &str {
        let source = self.source(file_id);
        let start = (span.start as usize).min(source.len());
        let end = (span.end as usize).min(source.len());
        if start <= end {
            &source[start..end]
        } else {
            ""
        }
    }

    pub fn span_context(&self, file_id: FileId, span: Span) -> SpanContext<'_> {
        let (line, col) = self.line_col(file_id, span.start);
        let source_line = self.line_text(file_id, line);
        let filename = self.filename(file_id);
        SpanContext {
            filename,
            source_line,
            line,
            col,
            span_len: span.len().max(1) as usize,
        }
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

/// Resolved context for a span — ready for rendering.
#[derive(Debug)]
pub struct SpanContext<'a> {
    pub filename: &'a str,
    pub source_line: &'a str,
    pub line: u32,
    pub col: u32,
    pub span_len: usize,
}
