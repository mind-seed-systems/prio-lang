//! The trusted Prio host.
//!
//! A compiled Prio program computes; everything else it asks its host to do.
//! This crate is that host: it starts the program in isolation, speaks the
//! host protocol with it, decides which requests the program may make and
//! performs the ones it allows. Credentials and connection settings live
//! here and never reach the program.

pub mod config;
pub mod effects;
pub mod error;
pub mod host;
pub mod index;
pub mod modules;
pub mod policy;
pub mod sandbox;
pub mod schema;

#[cfg(test)]
#[path = "../tests/support/scratch.rs"]
mod test_scratch;

pub use config::{ConnectionConfig, HostConfig};
pub use effects::{EffectRecord, EffectState, FileLedger, Ledger, MemoryLedger};
pub use error::HostError;
pub use host::{Host, Outcome, Report, RunOptions};
pub use policy::{Authority, Capabilities};
pub use sandbox::{Isolation, Limits};
