//! Plain data: what records, contracts and manifests are made of.

use crate::doc::{Value, ValueKind};

/// A JSON-shaped value. Record fields keep their order.
#[derive(Debug, Clone, PartialEq)]
pub enum Data {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<Data>),
    Record(Vec<(String, Data)>),
}

impl Data {
    pub fn str(text: impl Into<String>) -> Data {
        Data::Str(text.into())
    }

    pub fn record(fields: Vec<(&str, Data)>) -> Data {
        Data::Record(
            fields
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    pub fn list_of_strings(items: &[String]) -> Data {
        Data::List(items.iter().map(|item| Data::Str(item.clone())).collect())
    }

    pub fn get(&self, key: &str) -> Option<&Data> {
        match self {
            Data::Record(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Data::Str(text) => Some(text),
            _ => None,
        }
    }

    /// Compact JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, None, 0);
        out
    }

    /// JSON with two-space indentation and a final newline.
    pub fn to_json_pretty(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, Some(2), 0);
        out.push('\n');
        out
    }

    fn write(&self, out: &mut String, indent: Option<usize>, level: usize) {
        let newline = |out: &mut String, level: usize| {
            if let Some(width) = indent {
                out.push('\n');
                out.push_str(&" ".repeat(width * level));
            }
        };
        match self {
            Data::Null => out.push_str("null"),
            Data::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Data::Int(i) => out.push_str(&i.to_string()),
            Data::Float(f) => {
                if f.is_finite() {
                    out.push_str(&format!("{f:?}"));
                } else {
                    out.push_str("null");
                }
            }
            Data::Str(text) => prio_rt::wire::encode_text(text, out),
            Data::List(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, level + 1);
                    item.write(out, indent, level + 1);
                }
                newline(out, level);
                out.push(']');
            }
            Data::Record(fields) => {
                if fields.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                for (i, (key, item)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, level + 1);
                    prio_rt::wire::encode_text(key, out);
                    out.push(':');
                    if indent.is_some() {
                        out.push(' ');
                    }
                    item.write(out, indent, level + 1);
                }
                newline(out, level);
                out.push('}');
            }
        }
    }
}

/// The data a document value denotes. A reference becomes
/// `{"$ref": "namespace/id"}`, qualified with `namespace` when it has none.
pub fn from_value(value: &Value, namespace: &str) -> Data {
    match &value.kind {
        ValueKind::Null => Data::Null,
        ValueKind::Bool(b) => Data::Bool(*b),
        ValueKind::Int(i) => Data::Int(*i),
        ValueKind::Float(f) => Data::Float(*f),
        ValueKind::Str(text) => Data::Str(text.clone()),
        ValueKind::Ref(reference) => Data::Record(vec![(
            "$ref".to_string(),
            Data::Str(format!(
                "{}/{}",
                reference.namespace.as_deref().unwrap_or(namespace),
                reference.id
            )),
        )]),
        ValueKind::List(items) => Data::List(
            items
                .iter()
                .map(|item| from_value(item, namespace))
                .collect(),
        ),
        ValueKind::Record(fields) => Data::Record(
            fields
                .iter()
                .map(|(key, item)| (key.text.clone(), from_value(item, namespace)))
                .collect(),
        ),
        ValueKind::Type(parsed) => Data::Str(parsed.render()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_is_stable_and_ordered() {
        let data = Data::record(vec![
            ("b", Data::Int(1)),
            (
                "a",
                Data::List(vec![Data::Float(1.0), Data::Null, Data::str("x\"y")]),
            ),
            ("e", Data::Record(vec![])),
        ]);
        assert_eq!(data.to_json(), r#"{"b":1,"a":[1.0,null,"x\"y"],"e":{}}"#);
        assert_eq!(
            data.to_json_pretty(),
            "{\n  \"b\": 1,\n  \"a\": [\n    1.0,\n    null,\n    \"x\\\"y\"\n  ],\n  \"e\": {}\n}\n"
        );
    }
}
