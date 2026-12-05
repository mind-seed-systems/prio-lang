//! Functions that need no external system: parsing and encoding, hashing,
//! schema checks, the program's own declarations, the clock and the run's
//! output documents.

use std::time::{SystemTime, UNIX_EPOCH};

use prio_lang::SourceFile;
use prio_lang::check::inspect_parsed_declarations;
use prio_lang::data::Data;
use prio_lang::doc::{SectionKind, Value, ValueKind, parse_document};
use serde_json::{Map, Value as Json, json};
use sha2::{Digest, Sha256};

use super::{Context, Module};
use crate::error::{HostError, arg_record, arg_str, bad_argument};
use crate::index::structured;
use crate::schema::Schemas;

pub struct Core {
    /// A fixed clock, for runs that must be reproducible.
    pub fixed_time: Option<u64>,
}

/// Days since 1970-01-01 as a civil date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u32;
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

/// Seconds since the Unix epoch as an RFC 3339 UTC timestamp.
pub fn rfc3339(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let seconds = unix % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        month,
        day,
        seconds / 3_600,
        (seconds % 3_600) / 60,
        seconds % 60
    )
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

fn schemas(manifest: &Json) -> Map<String, Json> {
    manifest
        .get("schemas")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default()
}

const MAX_PRIO_PARSE_BYTES: usize = 256 << 10;
const MAX_PRIO_REFERENCE_BYTES: usize = 1 << 20;
const MAX_PRIO_RECORD_CHECK_WORK: usize = 2_000_000;

fn parse_prio(text: &str) -> Result<Json, HostError> {
    if text.len() > MAX_PRIO_PARSE_BYTES {
        return Err(HostError::new(
            "parse.error",
            format!("Prio text exceeds {MAX_PRIO_PARSE_BYTES} bytes"),
        ));
    }
    let file = SourceFile::load("document.prio", text.as_bytes())
        .map_err(|error| HostError::new("parse.error", format!("not valid Prio: {error}")))?;
    prio_lang::with_deep_stack(|| checked_prio_data(&file))
}

fn checked_prio_data(file: &SourceFile) -> Result<Json, HostError> {
    let (document, diagnostics) = parse_document(file);
    let namespace_bytes = document.namespace().map_or(0, str::len);
    let mut reference_budget = MAX_PRIO_REFERENCE_BYTES;
    for record in document.sections_of(SectionKind::Record) {
        for field in &record.fields {
            check_wire_value(&field.value, namespace_bytes, &mut reference_budget)?;
        }
    }
    let (checked, diagnostics) =
        inspect_parsed_declarations(document, diagnostics, MAX_PRIO_RECORD_CHECK_WORK).map_err(
            |_| HostError::new("parse.error", "Prio record checking exceeds its work limit"),
        )?;
    let Some(checked) = checked else {
        let mut error = HostError::new("parse.error", "not valid Prio");
        if let Some(first) = diagnostics.iter().find(|diagnostic| diagnostic.is_error()) {
            let (line, column) = file.line_col(first.span.start);
            let reason: String = first.message.chars().take(512).collect();
            error = error
                .with("code", first.code)
                .with("line", line)
                .with("column", column)
                .with("reason", reason);
        }
        return Err(error);
    };
    let data = Data::record(vec![
        ("namespace", Data::str(&checked.namespace)),
        ("language", Data::str(checked.language_version)),
        ("records", checked.records_data()),
        ("schemas", checked.schemas_data()),
    ]);
    serde_json::from_str(&data.to_json())
        .map_err(|_| HostError::new("parse.error", "Prio data cannot be encoded for the host"))
}

fn check_wire_value(
    value: &Value,
    namespace_bytes: usize,
    reference_budget: &mut usize,
) -> Result<(), HostError> {
    match &value.kind {
        ValueKind::Ref(reference) if reference.namespace.is_none() => {
            // Projection copies the namespace into each local reference.
            *reference_budget = reference_budget
                .checked_sub(namespace_bytes)
                .ok_or_else(|| {
                    HostError::new(
                        "parse.error",
                        "Prio reference expansion exceeds its byte limit",
                    )
                })?;
        }
        ValueKind::List(items) => {
            for item in items {
                check_wire_value(item, namespace_bytes, reference_budget)?;
            }
        }
        ValueKind::Record(fields) => {
            for (key, item) in fields {
                if key.text == "$prio" {
                    return Err(HostError::new(
                        "parse.error",
                        "the wire key '$prio' is reserved",
                    ));
                }
                check_wire_value(item, namespace_bytes, reference_budget)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Headings and links of a Markdown text, with the lines they are on.
pub fn markdown_outline(text: &str) -> Json {
    let mut headings = Vec::new();
    let mut links = Vec::new();
    let mut fence: Option<String> = None;
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let trimmed = line.trim_start();
        let ticks: String = trimmed
            .chars()
            .take_while(|c| *c == '`' || *c == '~')
            .collect();
        if ticks.len() >= 3 {
            match &fence {
                Some(open) if trimmed.starts_with(open.as_str()) => fence = None,
                Some(_) => {}
                None => fence = Some(ticks),
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            let title = trimmed[hashes..].trim().trim_end_matches('#').trim();
            headings.push(
                json!({ "level": hashes, "text": title, "line": number, "anchor": anchor(title) }),
            );
        }
        links_in_line(line, number, &mut links);
    }
    json!({ "headings": headings, "links": links })
}

/// The anchor GitHub derives from a heading.
pub fn anchor(title: &str) -> String {
    title
        .chars()
        .filter_map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                Some(c.to_lowercase().next().unwrap_or(c))
            } else if c == ' ' {
                Some('-')
            } else {
                None
            }
        })
        .collect()
}

fn links_in_line(line: &str, number: usize, links: &mut Vec<Json>) {
    let bytes = line.as_bytes();
    let mut at = 0;
    let mut in_code = false;
    while at < bytes.len() {
        match bytes[at] {
            b'`' => in_code = !in_code,
            b'[' if !in_code => {
                // [text](target) — text may hold balanced brackets.
                let mut depth = 0;
                let mut close = None;
                for (offset, &b) in bytes[at..].iter().enumerate() {
                    match b {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                close = Some(at + offset);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(close) = close
                    && bytes.get(close + 1) == Some(&b'(')
                    && let Some(end) = line[close + 2..].find(')')
                {
                    let text = &line[at + 1..close];
                    let inside = line[close + 2..close + 2 + end].trim();
                    // <target with spaces> or target "title"
                    let target = match inside
                        .strip_prefix('<')
                        .and_then(|rest| rest.split_once('>'))
                    {
                        Some((bracketed, _)) => bracketed,
                        None => inside.split_whitespace().next().unwrap_or(""),
                    };
                    if !target.is_empty() {
                        let image = at > 0 && bytes[at - 1] == b'!';
                        links.push(json!({ "text": text, "target": target, "line": number, "image": image }));
                    }
                    at = close + 2 + end;
                }
            }
            _ => {}
        }
        at += 1;
    }
}

impl Module for Core {
    fn namespaces(&self) -> &'static [&'static str] {
        &["parse", "encode", "hash", "prio", "clock", "out"]
    }

    fn call(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError> {
        match function {
            "parse.json" => {
                let text = arg_str(args, 0, function)?;
                serde_json::from_str::<Json>(text)
                    .map(|value| vec![value])
                    .map_err(|e| HostError::new("parse.error", format!("not valid JSON: {e}")))
            }
            "parse.yaml" => {
                let text = arg_str(args, 0, function)?;
                structured::parse_yaml(text)
                    .map(|value| vec![value])
                    .map_err(|e| HostError::new("parse.error", format!("not valid YAML: {e}")))
            }
            "parse.toml" => {
                let text = arg_str(args, 0, function)?;
                structured::parse_toml(text)
                    .map(|value| vec![value])
                    .map_err(|e| HostError::new("parse.error", format!("not valid TOML: {e}")))
            }
            "parse.markdown" => Ok(vec![markdown_outline(arg_str(args, 0, function)?)]),
            "parse.prio" => parse_prio(arg_str(args, 0, function)?).map(|value| vec![value]),
            "encode.json" => {
                let value = args.first().unwrap_or(&Json::Null);
                let pretty = arg_record(args, 1, function)?
                    .and_then(|options| options.get("pretty"))
                    .and_then(Json::as_bool)
                    .unwrap_or(false);
                let text = if pretty {
                    serde_json::to_string_pretty(value)
                } else {
                    serde_json::to_string(value)
                };
                text.map(|text| vec![Json::String(text)])
                    .map_err(|e| HostError::new("encode.error", e.to_string()))
            }
            "hash.sha256" => Ok(vec![Json::String(sha256_hex(
                arg_str(args, 0, function)?.as_bytes(),
            ))]),
            "prio.check" => {
                let schema = arg_str(args, 0, function)?;
                let value = args.get(1).unwrap_or(&Json::Null);
                let schemas = schemas(context.manifest);
                let problems = Schemas { schemas: &schemas }.check(schema, value);
                if problems.is_empty() {
                    Ok(vec![value.clone()])
                } else {
                    Err(HostError::new(
                        "schema.mismatch",
                        format!("the value is not a {}: {}", schema, problems.join("; ")),
                    )
                    .with("schema", schema)
                    .with("problems", problems))
                }
            }
            "prio.records" => {
                let filter = match args.first() {
                    None | Some(Json::Null) => None,
                    Some(Json::String(schema)) => Some(schema.as_str()),
                    Some(_) => return Err(bad_argument(function, 0, "a schema name")),
                };
                let records = context
                    .manifest
                    .get("records")
                    .and_then(Json::as_array)
                    .cloned()
                    .unwrap_or_default();
                Ok(vec![Json::Array(
                    records
                        .into_iter()
                        .filter(|record| match filter {
                            Some(schema) => {
                                record.get("schema").and_then(Json::as_str) == Some(schema)
                            }
                            None => true,
                        })
                        .collect(),
                )])
            }
            "prio.run" => {
                let program = context
                    .manifest
                    .get("program")
                    .cloned()
                    .unwrap_or(Json::Null);
                Ok(vec![json!({
                    "run_id": context.run_id,
                    "namespace": program.get("namespace"),
                    "subagent": program.get("subagent").and_then(|s| s.get("name")),
                    "version": program.get("subagent").and_then(|s| s.get("version")),
                    "build": context.manifest.get("build_key"),
                })])
            }
            "clock.now" => {
                context.authority.require("clock", None)?;
                let unix = match self.fixed_time {
                    Some(unix) => unix,
                    None => SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|elapsed| elapsed.as_secs())
                        .unwrap_or(0),
                };
                Ok(vec![json!({ "unix": unix, "iso": rfc3339(unix) })])
            }
            "out.write" => {
                context.authority.require("out.write", None)?;
                let name = arg_str(args, 0, function)?;
                let text = arg_str(args, 1, function)?;
                let Some(dir) = context.out_dir else {
                    return Err(HostError::new(
                        "out.unavailable",
                        "this run has no output directory; start it with --out",
                    ));
                };
                let safe = !name.is_empty()
                    && !name.starts_with('/')
                    && name.split('/').all(|part| {
                        !part.is_empty()
                            && part != "."
                            && part != ".."
                            && part
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                    });
                if !safe {
                    return Err(HostError::new(
                        "out.bad_name",
                        "an output name is a relative path of letters, digits, '-', '_' and '.'",
                    ));
                }
                let path = dir.join(name);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        HostError::new(
                            "out.error",
                            format!("cannot create the output directory: {e}"),
                        )
                    })?;
                }
                std::fs::write(&path, text).map_err(|e| {
                    HostError::new("out.error", format!("cannot write '{name}': {e}"))
                })?;
                Ok(vec![
                    json!({ "name": name, "bytes": text.len(), "sha256": sha256_hex(text.as_bytes()) }),
                ])
            }
            other => Err(HostError::new(
                "host.unavailable",
                format!("this host does not provide '{other}'"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prio_parsing_bounds_text_reference_expansion_and_schema_work() {
        let oversized = "x".repeat(MAX_PRIO_PARSE_BYTES + 1);
        assert!(
            parse_prio(&oversized)
                .unwrap_err()
                .message
                .contains("text exceeds")
        );

        let namespace = "n".repeat(8192);
        let references = "@previous, ".repeat(129);
        let expanded = format!(
            "# Reference data\nprio: 0.0.3\nnamespace: {namespace}\n\n## record previous\n\n## record next\nlinks: [{references}@previous]\n"
        );
        assert!(
            parse_prio(&expanded)
                .unwrap_err()
                .message
                .contains("reference expansion")
        );

        let nested = format!("{}false{}", "{a: ".repeat(28), "}".repeat(28));
        let recursive = format!(
            "# Schema data\nprio: 0.0.3\nnamespace: sample\n\n## schema Loop\na: Loop | Loop\n\n## record item : Loop\na: {nested}\n"
        );
        assert!(
            parse_prio(&recursive)
                .unwrap_err()
                .message
                .contains("work limit")
        );
    }

    #[test]
    fn prio_parsing_rejects_reserved_wire_keys() {
        let text = concat!(
            "# Data\nprio: 0.0.3\nnamespace: sample\n\n## record item\n",
            "payload: {nested: [{\"$prio\": reserved}]}\n",
        );
        assert_eq!(
            parse_prio(text).unwrap_err().message,
            "the wire key '$prio' is reserved"
        );
    }

    #[test]
    fn timestamps() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_796_004_245), "2026-11-30T02:04:05Z");
        assert_eq!(rfc3339(4_102_444_799), "2099-12-31T23:59:59Z");
    }

    #[test]
    fn markdown_headings_and_links() {
        let outline = markdown_outline(
            "# Title\n\nSee [the guide](docs/guide.md#setup \"t\") and ![img](a.png).\n```\n# not a heading [x](y)\n```\n## Sub Section!\n`[code](skip)` [a [nested] label](<b c.md>)\n",
        );
        assert_eq!(
            outline["headings"][0],
            json!({"level": 1, "text": "Title", "line": 1, "anchor": "title"})
        );
        assert_eq!(outline["headings"][1]["anchor"], "sub-section");
        let targets: Vec<&str> = outline["links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["target"].as_str().unwrap())
            .collect();
        assert_eq!(targets, ["docs/guide.md#setup", "a.png", "b c.md"]);
        assert_eq!(outline["links"][1]["image"], true);
        assert_eq!(outline["links"][2]["text"], "a [nested] label");
    }
}
