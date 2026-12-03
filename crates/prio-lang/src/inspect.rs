//! What a document declares, as data. Nothing is executed to produce it.

use crate::check::Checked;
use crate::data::{Data, from_value};
use crate::diag::printable;
use crate::doc::SectionKind;
use crate::hir::{ROOT, VarKind};
use crate::source::SourceFile;

/// A description of a checked document.
pub fn describe(file: &SourceFile, checked: &Checked) -> Data {
    let module = &checked.module;
    let mut declared: Vec<&crate::hir::Var> = module
        .vars
        .iter()
        .filter(|var| var.module && var.kind == VarKind::Function)
        .collect();
    declared.sort_by_key(|var| var.span.start);
    let functions: Vec<Data> = declared
        .into_iter()
        .filter_map(|var| {
            let function = module.func(var.function?);
            Some(Data::record(vec![
                ("name", Data::str(&var.name)),
                ("parameters", Data::Int(function.params.len() as i64)),
                ("line", Data::Int(file.line_col(var.span.start).0 as i64)),
            ]))
        })
        .collect();
    let variables: Vec<Data> = module
        .vars
        .iter()
        .filter(|var| var.module && var.kind != VarKind::Function && var.func == ROOT)
        .map(|var| Data::str(&var.name))
        .collect();
    let mut host_functions: Vec<&str> = module
        .host_uses
        .iter()
        .map(|host_use| host_use.function.name)
        .collect();
    host_functions.sort_unstable();
    host_functions.dedup();
    let sections: Vec<Data> = checked
        .document
        .sections_of(SectionKind::Script)
        .map(|section| Data::str(&section.name.text))
        .collect();
    Data::record(vec![
        ("file", Data::str(&file.name)),
        ("title", Data::str(&checked.title)),
        ("language", Data::str(checked.language_version)),
        ("namespace", Data::str(&checked.namespace)),
        ("records", checked.records_data()),
        (
            "imports",
            Data::List(sections_data(checked, SectionKind::Import)),
        ),
        (
            "exports",
            Data::List(sections_data(checked, SectionKind::Export)),
        ),
        ("schemas", checked.schemas_data()),
        (
            "indexes",
            Data::List(
                checked
                    .indexes
                    .iter()
                    .map(|index| index.to_data())
                    .collect(),
            ),
        ),
        (
            "subagents",
            Data::List(
                checked
                    .subagents
                    .iter()
                    .map(|agent| agent.to_data(&checked.namespace))
                    .collect(),
            ),
        ),
        (
            "scripts",
            Data::record(vec![
                ("sections", Data::List(sections)),
                ("functions", Data::List(functions)),
                ("module_variables", Data::List(variables)),
                (
                    "host_functions",
                    Data::List(host_functions.into_iter().map(Data::str).collect()),
                ),
            ]),
        ),
    ])
}

fn sections_data(checked: &Checked, kind: SectionKind) -> Vec<Data> {
    checked
        .document
        .sections_of(kind)
        .map(|section| {
            let mut fields = vec![("name", Data::str(&section.name.text))];
            fields.extend(section.fields.iter().map(|field| {
                (
                    field.key.text.as_str(),
                    from_value(&field.value, &checked.namespace),
                )
            }));
            Data::record(fields)
        })
        .collect()
}

fn list(data: Option<&Data>) -> &[Data] {
    match data {
        Some(Data::List(items)) => items,
        _ => &[],
    }
}

/// A string field, safe to show: what a document says is data, and reaches
/// the reader with every control character made visible.
fn text(data: &Data, key: &str) -> String {
    printable(data.get(key).and_then(Data::as_str).unwrap_or(""))
}

/// The first line of a string field, safe to show.
fn first_line(data: &Data, key: &str) -> String {
    let raw = data.get(key).and_then(Data::as_str).unwrap_or("");
    printable(raw.lines().next().unwrap_or(""))
}

fn optional(data: &Data, key: &str) -> String {
    match data.get(key).and_then(Data::as_str) {
        Some(value) => printable(value),
        None => "none".to_string(),
    }
}

fn joined(data: Option<&Data>) -> String {
    let items: Vec<String> = list(data)
        .iter()
        .filter_map(Data::as_str)
        .map(printable)
        .collect();
    if items.is_empty() {
        "none".to_string()
    } else {
        items.join(", ")
    }
}

/// The description as text for people.
pub fn render(description: &Data) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} — {}\n  namespace {}  language {}\n",
        text(description, "file"),
        text(description, "title"),
        text(description, "namespace"),
        text(description, "language")
    ));
    for import in list(description.get("imports")) {
        out.push_str(&format!(
            "  import {} from {} / {}\n",
            text(import, "name"),
            text(import, "package"),
            text(import, "module")
        ));
    }
    for export in list(description.get("exports")) {
        out.push_str(&format!(
            "  export functions {}\n",
            joined(export.get("functions"))
        ));
    }
    let records = list(description.get("records"));
    out.push_str(&format!("\nrecords ({})\n", records.len()));
    for record in records {
        let fields = match record.get("data") {
            Some(Data::Record(fields)) => fields.len(),
            _ => 0,
        };
        let schema = match record.get("schema") {
            Some(Data::Str(schema)) => format!(" : {}", printable(schema)),
            _ => String::new(),
        };
        out.push_str(&format!(
            "  {}{}  ({} fields)\n",
            text(record, "id"),
            schema,
            fields
        ));
    }
    if let Some(Data::Record(schemas)) = description.get("schemas") {
        out.push_str(&format!("\nschemas ({})\n", schemas.len()));
        for (name, fields) in schemas {
            let names: Vec<String> = match fields {
                Data::Record(fields) => fields.iter().map(|(field, _)| printable(field)).collect(),
                _ => Vec::new(),
            };
            out.push_str(&format!(
                "  {}  {{{}}}\n",
                printable(name),
                names.join(", ")
            ));
        }
    }
    let indexes = list(description.get("indexes"));
    out.push_str(&format!("\nindex declarations ({})\n", indexes.len()));
    for index in indexes {
        let target = match text(index, "source").as_str() {
            "github" => format!("{} [{}]", text(index, "owner"), joined(index.get("repos"))),
            _ => text(index, "root"),
        };
        out.push_str(&format!(
            "  {}  {} {}  extract: {}  visibility: {}\n",
            text(index, "name"),
            text(index, "source"),
            target,
            joined(index.get("extract")),
            text(index, "visibility")
        ));
    }
    let subagents = list(description.get("subagents"));
    out.push_str(&format!("\nsubagents ({})\n", subagents.len()));
    for agent in subagents {
        out.push_str(&format!(
            "  {}/{} {}\n    purpose: {}\n    entry: {}  input: {}  output: {}\n    requests: {}\n    lifecycle: {}  cancellation: {}  errors: {}\n",
            text(agent, "namespace"),
            text(agent, "name"),
            text(agent, "version"),
            first_line(agent, "purpose"),
            text(agent, "entry"),
            optional(agent, "input"),
            optional(agent, "output"),
            joined(agent.get("capabilities")),
            text(agent, "lifecycle"),
            text(agent, "cancellation"),
            joined(agent.get("errors")),
        ));
    }
    if let Some(scripts) = description.get("scripts") {
        let functions = list(scripts.get("functions"));
        out.push_str(&format!(
            "\nscripts ({} sections, {} functions)\n",
            list(scripts.get("sections")).len(),
            functions.len()
        ));
        for function in functions {
            let parameters = match function.get("parameters") {
                Some(Data::Int(n)) => *n,
                _ => 0,
            };
            let line = match function.get("line") {
                Some(Data::Int(n)) => *n,
                _ => 0,
            };
            out.push_str(&format!(
                "  function {}  ({} parameters, line {})\n",
                text(function, "name"),
                parameters,
                line
            ));
        }
        out.push_str(&format!(
            "  host functions called: {}\n",
            joined(scripts.get("host_functions"))
        ));
    }
    // Every value above went through `printable`. This pass is the backstop
    // for one that did not: nothing but line breaks leaves here unescaped.
    crate::diag::printable_lines(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::check;

    #[test]
    fn a_document_is_described_without_running_it() {
        let text = "# Example\nprio: 0.0.1\nnamespace: example.inspect\n## schema Note\ntext: string\n## record n.one : Note\ntext: hello\n## index docs\nsource: fs\nroot: ./docs\n## subagent worker\nversion: 1.2.3\npurpose: Works\nentry: main\ninput: Note\ncapabilities: [clock]\n## script s\n```lua\nlocal limit = 3\nlocal function helper(a, b) return a end\nfunction main(note)\n  error(\"never reached while inspecting\")\n  return helper(clock.now(), limit)\nend\n```\n";
        let file = SourceFile::new("example.prio", text.to_string());
        let (checked, diagnostics) = check(&file);
        let checked = checked.unwrap_or_else(|| panic!("{diagnostics:?}"));
        let description = describe(&file, &checked);
        assert_eq!(text_of(&description, &["namespace"]), "example.inspect");
        let json = description.to_json();
        assert!(
            json.contains(r#""records":[{"id":"n.one","schema":"Note","data":{"text":"hello"}}]"#),
            "{json}"
        );
        assert!(
            json.contains(r#""schemas":{"Note":{"text":"string"}}"#),
            "{json}"
        );
        assert!(
            json.contains(r#""name":"worker","version":"1.2.3""#),
            "{json}"
        );
        assert!(
            json.contains(r#""functions":[{"name":"helper","parameters":2,"line":20},{"name":"main","parameters":1,"line":21}]"#),
            "{json}"
        );
        assert!(json.contains(r#""module_variables":["limit"]"#), "{json}");
        assert!(json.contains(r#""host_functions":["clock.now"]"#), "{json}");
        let rendered = render(&description);
        assert!(
            rendered.contains("example.inspect/worker 1.2.3"),
            "{rendered}"
        );
        assert!(rendered.contains("requests: clock"), "{rendered}");
        assert!(
            rendered.contains("function main  (1 parameters, line 21)"),
            "{rendered}"
        );
    }

    fn text_of(data: &Data, path: &[&str]) -> String {
        let mut current = data;
        for key in path {
            current = current.get(key).unwrap();
        }
        current.as_str().unwrap().to_string()
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;
    use crate::check::check;

    /// The same data with every string made hostile: a terminal escape, a
    /// line break followed by text that would read as a line of its own, a
    /// carriage return, a bidirectional override, an invisible tag character
    /// and a variation selector.
    fn poison(data: &Data, keys_too: bool) -> Data {
        let bad = |text: &str| format!("{text}\u{1b}[2J\nINJECTED LINE\r\u{202e}\u{e0041}\u{fe0f}");
        match data {
            Data::Str(text) => Data::Str(bad(text)),
            Data::List(items) => {
                Data::List(items.iter().map(|item| poison(item, keys_too)).collect())
            }
            Data::Record(fields) => Data::Record(
                fields
                    .iter()
                    .map(|(key, value)| {
                        let key_out = if keys_too { bad(key) } else { key.clone() };
                        // Schema names and field names are keys of records.
                        (key_out, poison(value, keys_too || key == "schemas"))
                    })
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    #[test]
    fn hostile_text_cannot_add_lines_or_control_the_terminal() {
        let text = "# Example\nprio: 0.0.1\nnamespace: example.inspect\n## schema Note\ntext: string\n## record n.one : Note\ntext: hello\n## index docs\nsource: fs\nroot: ./docs\n## index org\nsource: github\nowner: example-org\nrepos: [alpha]\n## subagent worker\nversion: 1.2.3\npurpose: Works\nentry: main\ninput: Note\noutput: Note\ncapabilities: [clock]\nerrors: [some.kind]\n## script s\n```lua\nfunction main(note)\n  clock.now()\n  return note\nend\n```\n";
        let file = SourceFile::new("example.prio", text.to_string());
        let (checked, diagnostics) = check(&file);
        let checked = checked.unwrap_or_else(|| panic!("{diagnostics:?}"));
        let description = describe(&file, &checked);
        let benign = render(&description);
        let hostile = render(&poison(&description, false));
        assert!(
            hostile.chars().all(|c| c == '\n' || !c.is_control()),
            "{hostile:?}"
        );
        // Nor a character that reorders text, or one that is invisible.
        for hidden in ['\u{202e}', '\u{e0041}', '\u{fe0f}'] {
            assert!(!hostile.contains(hidden), "{hostile:?}");
        }
        // No value added a line, and no line begins with injected text.
        assert_eq!(hostile.lines().count(), benign.lines().count(), "{hostile}");
        assert!(
            !hostile.lines().any(|line| line.starts_with("INJECTED")),
            "{hostile}"
        );
        assert!(hostile.contains("\\u{1b}[2J"), "{hostile}");
    }
}
