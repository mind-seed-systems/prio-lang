//! Diagnostics of the Rust compiler, mapped back to Prio source.
//!
//! rustc analyses the generated code: which variables are never read, which
//! assignments are dead, which statements cannot be reached, which functions
//! are never called. Where such a finding falls on code that came from a
//! Prio statement or declaration, it is reported as a Prio warning in Prio's
//! terms. A finding on code that Prio added on its own (a trailing return, a
//! loop's bookkeeping) says nothing about the program and is not reported;
//! the compiler's full output is kept beside the build for inspection.

use prio_lang::{Diagnostic, Span};
use serde_json::Value as Json;

/// One diagnostic of the Rust compiler.
#[derive(Debug, Clone)]
pub struct RustcDiagnostic {
    pub level: String,
    /// The lint or error code, for example `unused_variables` or `E0308`.
    pub code: String,
    pub message: String,
    /// Line and column where the primary span starts, one-based.
    pub line: u32,
    pub column: u32,
}

/// Reads rustc's `--error-format json` output: one JSON object per line.
pub fn parse(raw: &str) -> Vec<RustcDiagnostic> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let Ok(json) = serde_json::from_str::<Json>(line) else {
            continue;
        };
        let level = json.get("level").and_then(Json::as_str).unwrap_or_default();
        if level != "warning" && level != "error" {
            continue;
        }
        let spans = json.get("spans").and_then(Json::as_array);
        let primary = spans.and_then(|spans| {
            spans
                .iter()
                .find(|span| span.get("is_primary").and_then(Json::as_bool) == Some(true))
        });
        let number = |key: &str| -> u32 {
            primary
                .and_then(|span| span.get(key))
                .and_then(Json::as_u64)
                .unwrap_or(0) as u32
        };
        out.push(RustcDiagnostic {
            level: level.to_string(),
            code: json
                .get("code")
                .and_then(|code| code.get("code"))
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string(),
            message: json
                .get("message")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string(),
            line: number("line_start"),
            column: number("column_start"),
        });
    }
    out
}

struct Origin {
    span: Span,
    kind: String,
    name: String,
}

/// The innermost mapped region that contains a position of the generated
/// code. A declaration or an assignment is preferred to the statement that
/// holds it.
fn origin(map: &Json, line: u32, column: u32) -> Option<Origin> {
    let mut best: Option<(u64, Origin)> = None;
    for entry in map.as_array()? {
        let rust = entry.get("rust")?.as_array()?;
        let at = |index: usize| rust.get(index).and_then(Json::as_u64).unwrap_or(0) as u32;
        let (line_start, col_start, line_end, col_end) = (at(0), at(1), at(2), at(3));
        let inside = if line_start == line_end {
            line == line_start && column >= col_start && column < col_end
        } else {
            line >= line_start && line <= line_end
        };
        if !inside {
            continue;
        }
        let kind = entry
            .get("kind")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string();
        // Smaller regions first; a statement is the widest kind.
        let size = (line_end - line_start) as u64 * 10_000
            + if line_start == line_end {
                (col_end - col_start) as u64
            } else {
                9_999
            }
            + if kind == "statement" { 1_000_000 } else { 0 };
        let span = entry.get("span")?.as_array()?;
        let found = Origin {
            span: Span {
                source: entry.get("source_id").and_then(Json::as_u64).unwrap_or(0) as u32,
                start: span.first().and_then(Json::as_u64).unwrap_or(0) as u32,
                end: span.get(1).and_then(Json::as_u64).unwrap_or(0) as u32,
            },
            kind,
            name: entry
                .get("name")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string(),
        };
        if best.as_ref().is_none_or(|(best_size, _)| size < *best_size) {
            best = Some((size, found));
        }
    }
    best.map(|(_, origin)| origin)
}

/// Prio warnings for the compiler findings that concern the program.
pub fn warnings(diagnostics: &[RustcDiagnostic], map: &Json, rust_file: &str) -> Vec<Diagnostic> {
    let mut out: Vec<Diagnostic> = Vec::new();
    for diagnostic in diagnostics {
        if diagnostic.level != "warning" {
            continue;
        }
        let Some(origin) = origin(map, diagnostic.line, diagnostic.column) else {
            continue;
        };
        let (code, message) = match (diagnostic.code.as_str(), origin.kind.as_str()) {
            ("unused_variables", "local") => {
                ("P9001", format!("local '{}' is never used", origin.name))
            }
            ("unused_assignments", "local" | "assignment") => (
                "P9002",
                format!("the value assigned to '{}' is never read", origin.name),
            ),
            ("unreachable_code", "statement") => ("P9003", "this code can never run".to_string()),
            ("dead_code", "function") => (
                "P9004",
                format!("function '{}' is never called", origin.name),
            ),
            ("dead_code", "module-variable") => (
                "P9004",
                format!("module variable '{}' is never read", origin.name),
            ),
            _ => continue,
        };
        let warning = Diagnostic::warning(code, origin.span, message).note(format!(
            "found by the Rust compiler ({}) at {}:{}:{}",
            diagnostic.code, rust_file, diagnostic.line, diagnostic.column
        ));
        if !out
            .iter()
            .any(|existing| existing.code == warning.code && existing.span == warning.span)
        {
            out.push(warning);
        }
    }
    out
}

/// The first error of a failed compilation, with the Prio source nearest to
/// it. An error here means Prio generated code the compiler does not accept.
pub fn first_error(diagnostics: &[RustcDiagnostic], map: &Json) -> (String, Option<Diagnostic>) {
    let Some(error) = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.level == "error")
    else {
        return (
            "the compiler failed without reporting an error".to_string(),
            None,
        );
    };
    let code = if error.code.is_empty() {
        String::new()
    } else {
        format!(" [{}]", error.code)
    };
    let message = format!(
        "rustc{}: {} (generated line {})",
        code, error.message, error.line
    );
    let nearest = origin(map, error.line, error.column)
        .map(|origin| Diagnostic::error("P9000", origin.span, "generated from this code"));
    (message, nearest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> Json {
        serde_json::json!([
            { "rust": [10, 1, 12, 20], "prio": [3, 1], "span": [40, 60], "kind": "statement", "name": null },
            { "rust": [10, 9, 10, 12], "prio": [3, 7], "span": [46, 47], "kind": "local", "name": "x" },
            { "rust": [20, 4, 20, 10], "prio": [8, 10], "span": [90, 94], "kind": "function", "name": "main" },
        ])
    }

    fn rustc(level: &str, code: &str, line: u32, column: u32) -> String {
        serde_json::json!({
            "level": level,
            "message": "m",
            "code": { "code": code },
            "spans": [
                { "is_primary": false, "line_start": 1, "column_start": 1 },
                { "is_primary": true, "line_start": line, "column_start": column },
            ],
        })
        .to_string()
    }

    #[test]
    fn findings_on_program_code_become_prio_warnings() {
        let raw = [
            rustc("warning", "unused_variables", 10, 9),
            rustc("warning", "unreachable_code", 11, 5),
            rustc("warning", "dead_code", 20, 4),
            // On code Prio added itself: not about the program.
            rustc("warning", "unreachable_code", 30, 5),
            // A lint Prio does not translate.
            rustc("warning", "unused_mut", 10, 9),
            "not json".to_string(),
        ]
        .join("\n");
        let found = warnings(&parse(&raw), &map(), "x.rs");
        let summary: Vec<(&str, u32)> = found.iter().map(|d| (d.code, d.span.start)).collect();
        assert_eq!(summary, [("P9001", 46), ("P9003", 40), ("P9004", 90)]);
        assert!(found[0].message.contains("'x'"));
        assert!(found[0].notes[0].contains("x.rs:10:9"));
    }

    #[test]
    fn an_error_is_reported_with_the_nearest_source() {
        let raw = [
            rustc("warning", "unused_variables", 10, 9),
            rustc("error", "E0308", 11, 3),
        ]
        .join("\n");
        let (message, nearest) = first_error(&parse(&raw), &map());
        assert!(message.contains("E0308") && message.contains("line 11"));
        assert_eq!(nearest.unwrap().span.start, 40);
        let (message, nearest) = first_error(&[], &map());
        assert!(message.contains("without reporting"));
        assert!(nearest.is_none());
    }
}
