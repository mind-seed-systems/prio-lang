//! Host modules: the implementations of the host interface.

pub mod agent;
mod base64;
pub mod core;
pub mod db;
pub mod git_observation;
pub mod github;
pub mod index;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::Value as Json;

use crate::error::HostError;
use crate::policy::Authority;

/// What a module can see of the run it serves.
pub struct Context<'a> {
    pub authority: &'a Authority,
    /// The build manifest of the running program.
    pub manifest: &'a Json,
    pub run_id: &'a str,
    /// Where `out.write` puts documents, when the run has such a place.
    pub out_dir: Option<&'a PathBuf>,
    /// Number of database transactions open in this run.
    pub open_transactions: &'a mut usize,
    /// Set when the run is to stop: it was cancelled, or its time is up. A
    /// module in the middle of something long gives it up and fails the call
    /// with the kind `cancelled`.
    pub cancel: &'a Arc<AtomicBool>,
    /// The document the program was built from, when the host knows it: an
    /// absolute path with every symbolic link resolved. It comes from the
    /// person who started the run, never from the program.
    pub document: Option<&'a Path>,
}

/// The functions of one namespace of the host interface.
pub trait Module {
    /// The namespaces this module serves, for example `db`.
    fn namespaces(&self) -> &'static [&'static str];

    /// Performs a call. `function` is the full name, for example `db.query`.
    fn call(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError>;

    /// Called once when the run ends, however it ends.
    fn finish(&mut self) {}
}
