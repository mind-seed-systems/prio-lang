//! Validation of values against schemas, where they cross a boundary: a
//! run's input and output, and wherever a program asks with `prio.check`.

use prio_lang::check::{is_decimal, is_timestamp};
use prio_lang::types::{Type, parse_type};
use serde_json::{Map, Value as Json};

/// The schemas of a program, as its manifest records them:
/// name → { field → type }.
pub struct Schemas<'a> {
    pub schemas: &'a Map<String, Json>,
}

fn describe(value: &Json) -> &'static str {
    match value {
        Json::Null => "nothing",
        Json::Bool(_) => "a boolean",
        Json::Number(n) if n.is_f64() => "a float",
        Json::Number(_) => "an integer",
        Json::String(_) => "a string",
        Json::Array(_) => "a list",
        Json::Object(_) => "a record",
    }
}

impl Schemas<'_> {
    /// Checks a value against a named schema. Returns the problems found;
    /// none means the value conforms.
    pub fn check(&self, schema: &str, value: &Json) -> Vec<String> {
        let mut problems = Vec::new();
        self.named(schema, value, "value", &mut problems, 0);
        problems
    }

    fn named(
        &self,
        schema: &str,
        value: &Json,
        path: &str,
        problems: &mut Vec<String>,
        depth: usize,
    ) {
        let Some(Json::Object(fields)) = self.schemas.get(schema) else {
            problems.push(format!("there is no schema '{schema}'"));
            return;
        };
        // An empty table arrives as an empty list; it is also an empty record.
        let empty = Map::new();
        let object = match value {
            Json::Object(object) => object,
            Json::Array(items) if items.is_empty() => &empty,
            other => {
                problems.push(format!(
                    "{} must be a {} record, not {}",
                    path,
                    schema,
                    describe(other)
                ));
                return;
            }
        };
        let mut rest = None;
        for (name, spelled) in fields {
            let Some(ty) = spelled.as_str().and_then(|text| parse_type(text).ok()) else {
                problems.push(format!(
                    "schema '{schema}' has an unreadable type for '{name}'"
                ));
                continue;
            };
            if name == "*" {
                rest = Some(ty);
                continue;
            }
            match object.get(name) {
                Some(item) => self.value(&ty, item, &format!("{path}.{name}"), problems, depth + 1),
                None => {
                    if !ty.is_optional() {
                        problems.push(format!("{path}.{name} is missing"));
                    }
                }
            }
        }
        for (name, item) in object {
            if fields.contains_key(name) {
                continue;
            }
            match &rest {
                Some(ty) => self.value(ty, item, &format!("{path}.{name}"), problems, depth + 1),
                None => problems.push(format!("{path}.{name} is not a field of {schema}")),
            }
        }
    }

    fn value(&self, ty: &Type, value: &Json, path: &str, problems: &mut Vec<String>, depth: usize) {
        if depth > 64 {
            problems.push(format!("{path} is nested too deeply to check"));
            return;
        }
        let mismatch = |problems: &mut Vec<String>| {
            problems.push(format!(
                "{} must be {}, not {}",
                path,
                ty.render(),
                describe(value)
            ));
        };
        match (ty, value) {
            (Type::Any, _) => {}
            (Type::Optional(_) | Type::Null, Json::Null) => {}
            (Type::Optional(inner), _) => self.value(inner, value, path, problems, depth),
            (Type::String, Json::String(_)) => {}
            (Type::Boolean, Json::Bool(_)) => {}
            (Type::Integer, Json::Number(n)) if !n.is_f64() => {}
            (Type::Float, Json::Number(n)) if n.is_f64() => {}
            (Type::Number, Json::Number(_)) => {}
            (Type::Timestamp, Json::String(text)) => {
                if !is_timestamp(text) {
                    problems.push(format!("{path} must be an RFC 3339 timestamp"));
                }
            }
            (Type::Decimal, Json::String(text)) => {
                if !is_decimal(text) {
                    problems.push(format!("{path} must be a decimal number written as text"));
                }
            }
            (Type::Literal(expected), Json::String(text)) if expected == text => {}
            (Type::List(inner), Json::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    self.value(
                        inner,
                        item,
                        &format!("{}[{}]", path, index + 1),
                        problems,
                        depth + 1,
                    );
                }
            }
            (Type::List(_), Json::Object(object)) if object.is_empty() => {}
            (Type::Map(inner), Json::Object(object)) => {
                for (key, item) in object {
                    self.value(inner, item, &format!("{path}.{key}"), problems, depth + 1);
                }
            }
            (Type::Map(_), Json::Array(items)) if items.is_empty() => {}
            (Type::Named(name), _) => self.named(name, value, path, problems, depth + 1),
            (Type::Union(members), _) => {
                let fits = members.iter().any(|member| {
                    let mut attempt = Vec::new();
                    self.value(member, value, path, &mut attempt, depth + 1);
                    attempt.is_empty()
                });
                if !fits {
                    mismatch(problems);
                }
            }
            _ => mismatch(problems),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schemas() -> Json {
        json!({
            "Finding": { "id": "string", "severity": "\"info\" | \"warning\"", "evidence": "[Evidence]", "score": "number?", "when": "timestamp?" },
            "Evidence": { "path": "string", "line": "integer?", "*": "string" },
        })
    }

    fn check(value: Json) -> Vec<String> {
        let schemas = schemas();
        Schemas {
            schemas: schemas.as_object().unwrap(),
        }
        .check("Finding", &value)
    }

    #[test]
    fn conforming_values_pass() {
        assert!(check(json!({"id": "a", "severity": "info", "evidence": []})).is_empty());
        assert!(check(json!({"id": "a", "severity": "warning", "score": 1.5, "when": "2026-01-02T03:04:05Z",
            "evidence": [{"path": "x", "line": 3, "note": "free text"}]}))
        .is_empty());
        // An empty table has no shape: it is an empty list and an empty record.
        assert!(check(json!({"id": "a", "severity": "info", "evidence": {}})).is_empty());
    }

    #[test]
    fn problems_name_the_path() {
        assert_eq!(
            check(json!({"severity": "info", "evidence": []})),
            ["value.id is missing"]
        );
        assert_eq!(
            check(json!({"id": 1, "severity": "info", "evidence": []})),
            ["value.id must be string, not an integer"]
        );
        assert_eq!(
            check(json!({"id": "a", "severity": "fatal", "evidence": []})),
            ["value.severity must be \"info\" | \"warning\", not a string"]
        );
        assert_eq!(
            check(json!({"id": "a", "severity": "info", "evidence": [{"path": "x", "line": 1.5}]})),
            ["value.evidence[1].line must be integer, not a float"]
        );
        assert_eq!(
            check(json!({"id": "a", "severity": "info", "evidence": [], "extra": 1})),
            ["value.extra is not a field of Finding"]
        );
        assert_eq!(
            check(json!({"id": "a", "severity": "info", "evidence": [{"path": "x", "note": 5}]})),
            ["value.evidence[1].note must be string, not an integer"]
        );
        assert_eq!(
            check(json!("text")),
            ["value must be a Finding record, not a string"]
        );
    }
}
