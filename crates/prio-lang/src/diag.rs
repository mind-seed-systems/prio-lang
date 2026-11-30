//! Diagnostics.

use crate::source::{SourceFile, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// A message about a place in a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    /// A stable identifier such as `P2001`. See `docs/diagnostics.md`.
    pub code: &'static str,
    pub message: String,
    pub span: Span,
    pub notes: Vec<String>,
}

impl Diagnostic {
    pub fn error(code: &'static str, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            severity: Severity::Error,
            code,
            message: message.into(),
            span,
            notes: Vec::new(),
        }
    }

    pub fn warning(code: &'static str, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            severity: Severity::Warning,
            code,
            message: message.into(),
            span,
            notes: Vec::new(),
        }
    }

    pub fn note(mut self, note: impl Into<String>) -> Diagnostic {
        self.notes.push(note.into());
        self
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }

    /// The diagnostic as text, with the source line it refers to.
    pub fn render(&self, file: &SourceFile) -> String {
        let (line, column) = file.line_col(self.span.start);
        let label = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let source = file.line_text(line);
        let gutter = line.to_string().len();
        let width = {
            let end = self.span.end.max(self.span.start + 1);
            let (end_line, end_column) = file.line_col(end);
            if end_line == line {
                (end_column - column).max(1) as usize
            } else {
                1
            }
        };
        let mut out = format!("{}[{}]: {}\n", label, self.code, self.message);
        out.push_str(&format!(
            "{:gutter$}--> {}:{}:{}\n",
            "", file.name, line, column
        ));
        out.push_str(&format!("{:gutter$} |\n", ""));
        out.push_str(&format!("{line} | {source}\n"));
        let pad: String = source
            .chars()
            .take(column as usize - 1)
            .map(|c| if c == '\t' { '\t' } else { ' ' })
            .collect();
        out.push_str(&format!("{:gutter$} | {}{}\n", "", pad, "^".repeat(width)));
        for note in &self.notes {
            out.push_str(&format!("{:gutter$} = note: {}\n", "", note));
        }
        out
    }
}

/// Whether any diagnostic is an error.
pub fn has_errors(diagnostics: &[Diagnostic]) -> bool {
    diagnostics.iter().any(Diagnostic::is_error)
}
