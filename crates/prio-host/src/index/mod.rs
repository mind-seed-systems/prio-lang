//! The index: what the host reads from documents, and how.
//!
//! This module holds the parts that read: the walk over a directory, the
//! patterns that select files, the readers of structured text and the
//! extractors. None of them executes anything or stores anything.

pub mod extract;
pub mod glob;
pub mod scan_fs;
pub mod structured;
