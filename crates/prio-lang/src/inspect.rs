//! What a document declares, as data. Nothing is executed to produce it.

use crate::check::Checked;
use crate::data::Data;
use crate::doc::{LANGUAGE_VERSION, SectionKind};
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
        ("language", Data::str(LANGUAGE_VERSION)),
        ("namespace", Data::str(&checked.namespace)),
        ("records", checked.records_data()),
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

fn list(data: Option<&Data>) -> &[Data] {
    match data {
        Some(Data::List(items)) => items,
        _ => &[],
    }
}

fn text<'a>(data: &'a Data, key: &str) -> &'a str {
    data.get(key).and_then(Data::as_str).unwrap_or("")
}

fn joined(data: Option<&Data>) -> String {
    let items: Vec<&str> = list(data).iter().filter_map(Data::as_str).collect();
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
    let records = list(description.get("records"));
    out.push_str(&format!("\nrecords ({})\n", records.len()));
    for record in records {
        let fields = match record.get("data") {
            Some(Data::Record(fields)) => fields.len(),
            _ => 0,
        };
        let schema = match record.get("schema") {
            Some(Data::Str(schema)) => format!(" : {schema}"),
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
            let names: Vec<&str> = match fields {
                Data::Record(fields) => fields.iter().map(|(field, _)| field.as_str()).collect(),
                _ => Vec::new(),
            };
            out.push_str(&format!("  {}  {{{}}}\n", name, names.join(", ")));
        }
    }
    let indexes = list(description.get("indexes"));
    out.push_str(&format!("\nindex declarations ({})\n", indexes.len()));
    for index in indexes {
        let target = match text(index, "source") {
            "github" => format!("{} [{}]", text(index, "owner"), joined(index.get("repos"))),
            _ => text(index, "root").to_string(),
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
            text(agent, "purpose").lines().next().unwrap_or(""),
            text(agent, "entry"),
            agent.get("input").and_then(Data::as_str).unwrap_or("none"),
            agent.get("output").and_then(Data::as_str).unwrap_or("none"),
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
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::check;

    #[test]
    fn a_document_is_described_without_running_it() {
        let text = "# Example\nprio: 0.1\nnamespace: example.inspect\n## schema Note\ntext: string\n## record n.one : Note\ntext: hello\n## index docs\nsource: fs\nroot: ./docs\n## subagent worker\nversion: 1.2.3\npurpose: Works\nentry: main\ninput: Note\ncapabilities: [clock]\n## script s\n```lua\nlocal limit = 3\nlocal function helper(a, b) return a end\nfunction main(note)\n  error(\"never reached while inspecting\")\n  return helper(clock.now(), limit)\nend\n```\n";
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
