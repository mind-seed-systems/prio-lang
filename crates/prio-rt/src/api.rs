//! The host interface: every function a Prio program can ask its host to
//! perform, with the capability it needs and the kind of effect it has.
//!
//! This table is the single definition of the interface. The compiler checks
//! programs against it, the runtime routes calls with it and the host must
//! implement exactly these functions.

/// Version of the host interface. A program records the table it was
/// checked against. Hosts accept versions whose contracts they can serve.
pub const INTERFACE_VERSION: &str = "0.0.7";

/// Whether the host can serve a program checked against this interface.
pub fn accepts_interface_version(version: &str) -> bool {
    matches!(
        version,
        INTERFACE_VERSION | "0.0.6" | "0.0.5" | "0.0.4" | "0.0.3" | "0.0.2" | "0.2"
    )
}

/// What a host function does to the world outside the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Computes a result from its arguments only.
    Pure,
    /// Reads state outside the program.
    Read,
    /// Changes state the Prio host owns or a database transaction can undo.
    Write,
    /// Changes a system that no database rollback can undo. Refused while a
    /// database transaction is open.
    External,
}

/// A host function.
#[derive(Debug, Clone, Copy)]
pub struct HostFn {
    pub name: &'static str,
    pub min_args: u8,
    pub max_args: u8,
    /// The capability class a caller must hold, or `""` when the function
    /// needs none. The host derives the full capability from the arguments,
    /// for example `db:main` from `db.connect("main")`.
    pub capability: &'static str,
    pub effect: Effect,
    /// The guest-side function that shapes this call, when there is one.
    pub wrapper: Option<&'static str>,
}

const fn host(
    name: &'static str,
    min_args: u8,
    max_args: u8,
    capability: &'static str,
    effect: Effect,
) -> HostFn {
    HostFn {
        name,
        min_args,
        max_args,
        capability,
        effect,
        wrapper: None,
    }
}

const fn wrapped(function: HostFn, wrapper: &'static str) -> HostFn {
    HostFn {
        wrapper: Some(wrapper),
        ..function
    }
}

/// Every host function of the current interface.
pub const HOST_FUNCTIONS: &[HostFn] = &[
    // Databases. `db:<connection>` names a connection the host configures.
    host("db.connect", 1, 1, "db", Effect::Read),
    wrapped(host("db.query", 2, 3, "db", Effect::Read), "db_query"),
    host("db.exec", 2, 3, "db", Effect::Write),
    host("db.begin", 1, 1, "db", Effect::Write),
    host("db.commit", 1, 1, "db", Effect::Write),
    host("db.rollback", 1, 1, "db", Effect::Write),
    wrapped(
        host("db.transaction", 2, 3, "db", Effect::Write),
        "db_transaction",
    ),
    host("db.migrate", 3, 3, "db", Effect::Write),
    host("db.close", 1, 1, "db", Effect::Write),
    // The index: sources, documents, extracts, declared records.
    host("index.scan", 1, 1, "index.write", Effect::Write),
    host("index.reconcile", 2, 2, "index.write", Effect::Write),
    host("index.apply", 0, 0, "index.write", Effect::Write),
    host("index.sources", 0, 0, "index.read", Effect::Read),
    host("index.documents", 0, 1, "index.read", Effect::Read),
    host("index.read", 2, 2, "index.read", Effect::Read),
    host("index.search", 1, 2, "index.read", Effect::Read),
    host("index.extracts", 0, 1, "index.read", Effect::Read),
    host("index.observations", 0, 1, "index.read", Effect::Read),
    host("index.records", 0, 1, "index.read", Effect::Read),
    host("index.rebuild", 0, 1, "index.write", Effect::Write),
    host("index.get", 2, 2, "index.query", Effect::Read),
    host("index.payload", 2, 2, "index.query", Effect::Read),
    host("index.query", 1, 2, "index.query", Effect::Read),
    host("index.resolve", 1, 2, "index.query", Effect::Read),
    host("index.status", 1, 2, "index.query", Effect::Read),
    host("index.related", 2, 3, "index.query", Effect::Read),
    host("index.history", 1, 2, "index.history", Effect::Read),
    host("index.provenance", 1, 2, "index.history", Effect::Read),
    host("git.observe", 1, 1, "git.read", Effect::Read),
    host("git.content", 1, 1, "git.content", Effect::Read),
    // GitHub, read side.
    host("github.repos", 1, 1, "github.read", Effect::Read),
    host("github.repo", 1, 1, "github.read", Effect::Read),
    host("github.issues", 1, 2, "github.read", Effect::Read),
    host("github.issue", 2, 2, "github.read", Effect::Read),
    host("github.pulls", 1, 2, "github.read", Effect::Read),
    host("github.pull", 2, 2, "github.read", Effect::Read),
    host("github.branches", 1, 1, "github.read", Effect::Read),
    host("github.runs", 1, 2, "github.read", Effect::Read),
    host("github.releases", 1, 1, "github.read", Effect::Read),
    host("github.milestones", 1, 1, "github.read", Effect::Read),
    host("github.projects", 1, 1, "github.read", Effect::Read),
    host("github.file", 2, 3, "github.read", Effect::Read),
    host("github.tree", 1, 2, "github.read", Effect::Read),
    // GitHub, write side. Every call carries an idempotency key.
    host(
        "github.issue_create",
        2,
        2,
        "github.issues",
        Effect::External,
    ),
    host(
        "github.issue_update",
        3,
        3,
        "github.issues",
        Effect::External,
    ),
    host(
        "github.issue_comment",
        3,
        3,
        "github.issues",
        Effect::External,
    ),
    host("github.pull_create", 2, 2, "github.pulls", Effect::External),
    host("github.pull_update", 3, 3, "github.pulls", Effect::External),
    // The ledger of external effects.
    host("effects.get", 1, 1, "", Effect::Read),
    host("effects.settle", 2, 2, "", Effect::Write),
    // Parsing primitives.
    host("parse.json", 1, 1, "", Effect::Pure),
    host("parse.yaml", 1, 1, "", Effect::Pure),
    host("parse.toml", 1, 1, "", Effect::Pure),
    host("parse.markdown", 1, 1, "", Effect::Pure),
    host("parse.prio", 1, 1, "", Effect::Pure),
    host("encode.json", 1, 2, "", Effect::Pure),
    host("hash.sha256", 1, 1, "", Effect::Pure),
    // The program's own document and run.
    host("prio.check", 2, 2, "", Effect::Pure),
    host("prio.records", 0, 1, "", Effect::Pure),
    host("prio.run", 0, 0, "", Effect::Pure),
    // Time is an external input.
    host("clock.now", 0, 0, "clock", Effect::Read),
    // Output documents of the run.
    host("out.write", 2, 2, "out.write", Effect::Write),
    // Other subagents, through the host's adapter.
    host("agent.discover", 0, 0, "subagent.discover", Effect::Read),
    host("agent.invoke", 2, 2, "subagent.invoke", Effect::External),
];

/// Methods of host handles: `handle:method(...)` calls the host function
/// with the handle as its first argument.
pub const HANDLE_METHODS: &[(&str, &str, &str)] = &[
    ("db.conn", "query", "db.query"),
    ("db.conn", "exec", "db.exec"),
    ("db.conn", "transaction", "db.transaction"),
    ("db.conn", "migrate", "db.migrate"),
    ("db.conn", "close", "db.close"),
];

/// The host function with a name.
pub fn host_function(name: &str) -> Option<&'static HostFn> {
    HOST_FUNCTIONS.iter().find(|function| function.name == name)
}

/// The namespaces host functions live in, for example `db`.
pub fn host_namespaces() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = HOST_FUNCTIONS
        .iter()
        .filter_map(|function| {
            function
                .name
                .split_once('.')
                .map(|(namespace, _)| namespace)
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_previous_read_contract_remains_compatible() {
        assert!(accepts_interface_version(INTERFACE_VERSION));
        assert!(accepts_interface_version("0.0.2"));
        assert!(accepts_interface_version("0.0.3"));
        assert!(accepts_interface_version("0.0.4"));
        assert!(accepts_interface_version("0.0.5"));
        assert!(accepts_interface_version("0.0.6"));
        assert!(accepts_interface_version("0.2"));
        for version in ["0.0.1", "0.1", "0.0.8", "0.3", "0.2.0"] {
            assert!(!accepts_interface_version(version));
        }
    }

    #[test]
    fn names_are_unique_and_namespaced() {
        let mut names: Vec<&str> = HOST_FUNCTIONS.iter().map(|f| f.name).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total);
        for function in HOST_FUNCTIONS {
            assert!(function.name.split_once('.').is_some(), "{}", function.name);
            assert!(function.min_args <= function.max_args, "{}", function.name);
        }
    }

    #[test]
    fn handle_methods_name_real_functions() {
        for (_, _, function) in HANDLE_METHODS {
            assert!(host_function(function).is_some(), "{function}");
        }
    }
}
