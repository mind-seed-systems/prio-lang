//! The explicit, operator-only administration entry point for The Index.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use prio_host::HostConfig;
use prio_host::index::maintenance;
use prio_lang::diag::printable;
use serde_json::{Value as Json, json};

use crate::commands::{CommandResult, Options};

const MAX_INPUT_BYTES: u64 = 65_536;
const OPERATIONS: &[&str] = &["policy", "pin", "unpin", "preview", "expire", "replay"];

pub fn run(args: &[String], out: &mut dyn Write, cancel: Arc<AtomicBool>) -> CommandResult {
    let options = Options::parse(
        args,
        &["config", "connection", "scope", "input", "input-file"],
        &[],
    )?;
    let [operation] = options.positional.as_slice() else {
        return Err(format!(
            "index-admin needs one operation: {}",
            OPERATIONS.join(", ")
        ));
    };
    if !OPERATIONS.contains(&operation.as_str()) {
        return Err(format!(
            "unknown Index maintenance operation '{}'",
            printable(operation)
        ));
    }
    let required = |name| match options.all(name).as_slice() {
        [value] => Ok(*value),
        _ => Err(format!("index-admin requires exactly one --{name}")),
    };
    let config_file = required("config")?;
    let connection = required("connection")?;
    let scope = required("scope")?;
    let input = match (
        options.all("input").as_slice(),
        options.all("input-file").as_slice(),
    ) {
        ([], []) => json!({}),
        ([inline], []) => parse_input(inline.as_bytes())?,
        ([], [path]) => {
            let mut bytes = Vec::new();
            std::fs::File::open(path)
                .and_then(|file| file.take(MAX_INPUT_BYTES + 1).read_to_end(&mut bytes))
                .map_err(|error| format!("cannot read the Index maintenance input: {error}"))?;
            parse_input(&bytes)?
        }
        _ => return Err("index-admin accepts one --input or --input-file".to_string()),
    };
    let config = HostConfig::load(Path::new(config_file))?;
    if config
        .index
        .as_ref()
        .is_none_or(|index| index.connection != connection)
    {
        return Err(
            "index-admin --connection must name the reserved [index] connection".to_string(),
        );
    }
    let config = config
        .index_connection()
        .ok_or_else(|| "the Index maintenance connection is not configured".to_string())?;
    let result = maintenance::execute(config, &cancel, scope, operation, &input)
        .map_err(|error| format!("{}: {}", error.kind, printable(&error.message)))?;
    writeln!(out, "{result}").map_err(|error| error.to_string())?;
    Ok(0)
}

fn parse_input(bytes: &[u8]) -> Result<Json, String> {
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err("Index maintenance input exceeds 64 KiB".to_string());
    }
    let input: Json = serde_json::from_slice(bytes)
        .map_err(|error| format!("invalid Index maintenance JSON: {error}"))?;
    if !input.is_object() {
        return Err("Index maintenance input must be an object".to_string());
    }
    Ok(input)
}
