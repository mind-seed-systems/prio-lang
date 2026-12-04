//! Operator maintenance uses a PostgreSQL login explicitly provisioned for
//! the Index. The compiled-program host interface has no route to this module.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::Value as Json;

use crate::config::ConnectionConfig;
use crate::error::HostError;
use crate::modules::db::Session;

/// The maintainer connection is deliberately explicit and already installed.
/// Do not run automatic migrations under a maintenance login.
pub fn execute(
    connection: &ConnectionConfig,
    cancel: &Arc<AtomicBool>,
    scope: &str,
    operation: &str,
    input: &Json,
) -> Result<Json, HostError> {
    if scope.len() > 512
        || !scope.split_once('/').is_some_and(|(namespace, binding)| {
            prio_lang::doc::is_name(namespace)
                && !binding.is_empty()
                && binding
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.-@:".contains(&byte))
        })
    {
        return Err(HostError::new(
            "host.bad_argument",
            "maintenance scope must have the form namespace/source",
        ));
    }
    let mut session = Session::open(connection)?;
    session.run(cancel, |client| {
        Ok(client
            .query_one(
                "select prio_index.maintain($1, $2, $3)",
                &[&scope, &operation, input],
            )?
            .try_get(0)?)
    })
}
