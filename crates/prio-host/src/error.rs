//! Errors a host function reports to the program.

use serde_json::{Map, Value as Json};

/// An error value. The program receives it as a record with `kind`,
/// `message` and `retryable`, plus whatever `detail` holds.
#[derive(Debug, Clone, PartialEq)]
pub struct HostError {
    /// A dotted name such as `db.unavailable` or `capability.denied`.
    pub kind: String,
    pub message: String,
    /// Whether the same call may succeed if it is simply made again.
    pub retryable: bool,
    /// Further fields of the error record. Boxed to keep results small.
    pub detail: Box<Map<String, Json>>,
}

impl HostError {
    pub fn new(kind: &str, message: impl Into<String>) -> HostError {
        HostError {
            kind: kind.to_string(),
            message: message.into(),
            retryable: false,
            detail: Box::default(),
        }
    }

    pub fn retryable(mut self) -> HostError {
        self.retryable = true;
        self
    }

    pub fn with(mut self, key: &str, value: impl Into<Json>) -> HostError {
        self.detail.insert(key.to_string(), value.into());
        self
    }

    pub fn to_json(&self) -> Json {
        let mut object = Map::new();
        object.insert("kind".to_string(), Json::String(self.kind.clone()));
        object.insert("message".to_string(), Json::String(self.message.clone()));
        object.insert("retryable".to_string(), Json::Bool(self.retryable));
        for (key, value) in self.detail.iter() {
            object.insert(key.clone(), value.clone());
        }
        Json::Object(object)
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

/// A malformed call: the wrong kind of argument.
pub fn bad_argument(function: &str, index: usize, expected: &str) -> HostError {
    HostError::new(
        "host.bad_argument",
        format!(
            "argument {} of '{}' must be {}",
            index + 1,
            function,
            expected
        ),
    )
}

pub fn arg_str<'a>(args: &'a [Json], index: usize, function: &str) -> Result<&'a str, HostError> {
    args.get(index)
        .and_then(Json::as_str)
        .ok_or_else(|| bad_argument(function, index, "a string"))
}

pub fn arg_i64(args: &[Json], index: usize, function: &str) -> Result<i64, HostError> {
    args.get(index)
        .and_then(Json::as_i64)
        .ok_or_else(|| bad_argument(function, index, "an integer"))
}

/// An optional record argument. An empty list counts as an empty record,
/// because an empty Prio table has no shape of its own.
pub fn arg_record<'a>(
    args: &'a [Json],
    index: usize,
    function: &str,
) -> Result<Option<&'a Map<String, Json>>, HostError> {
    match args.get(index) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(object)) => Ok(Some(object)),
        Some(Json::Array(items)) if items.is_empty() => Ok(None),
        Some(_) => Err(bad_argument(function, index, "a record")),
    }
}

/// An optional list argument. An empty record counts as an empty list.
pub fn arg_list<'a>(
    args: &'a [Json],
    index: usize,
    function: &str,
) -> Result<&'a [Json], HostError> {
    match args.get(index) {
        None | Some(Json::Null) => Ok(&[]),
        Some(Json::Array(items)) => Ok(items),
        Some(Json::Object(object)) if object.is_empty() => Ok(&[]),
        Some(_) => Err(bad_argument(function, index, "a list")),
    }
}
