//! The index: what the host reads from documents, how, and where it keeps
//! it.
//!
//! The parts that read are the walk over a directory, the patterns that
//! select files, the readers of structured text and the extractors. None of
//! them executes anything or stores anything. The store keeps what they
//! produce in PostgreSQL, in the tables of [`schema`].

pub mod extract;
pub mod glob;
pub(crate) mod query;
mod related;
pub mod scan_fs;
pub mod schema;
pub mod store;
pub mod structured;

pub mod maintenance;
pub mod watch;
pub mod worker;

pub mod catalogue_capture;
pub mod catalogue_git;
pub mod catalogue_publish;
