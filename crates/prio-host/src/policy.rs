//! Capabilities: what a program asked for, and what the host grants.
//!
//! A subagent's contract *requests* capabilities. The host *grants* them. A
//! host function runs only when the capability it needs is covered by both:
//! a program cannot use what it did not declare, and declaring something
//! does not obtain it.

use std::path::{Component, Path, PathBuf};

use crate::error::HostError;

/// A set of capabilities.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Capabilities {
    items: Vec<(String, Option<String>)>,
}

/// Matches text against a pattern in which `*` stands for any run of
/// characters.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text;
    for (index, part) in parts.iter().enumerate() {
        if index == 0 {
            match rest.strip_prefix(part) {
                Some(after) => rest = after,
                None => return false,
            }
        } else if index == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    true
}

/// A path with `.` and `..` resolved textually. It does not touch the file
/// system; the caller resolves symbolic links first where they matter.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A capability with the directory of `fs.read`, when it is relative, read
/// as relative to `base` and normalised. Every other capability is returned
/// as it is.
///
/// A directory is relative to where it was written: a contract's to its
/// document, a command line's to the directory it was given in.
pub fn resolve_directory(capability: &str, base: &Path) -> String {
    match capability.split_once(':') {
        Some(("fs.read", directory)) if !Path::new(directory).is_absolute() => {
            format!(
                "fs.read:{}",
                normalize_path(&base.join(directory)).display()
            )
        }
        _ => capability.to_string(),
    }
}

impl Capabilities {
    pub fn parse<S: AsRef<str>>(list: &[S]) -> Capabilities {
        Capabilities {
            items: list
                .iter()
                .map(|capability| match capability.as_ref().split_once(':') {
                    Some((class, argument)) => (class.to_string(), Some(argument.to_string())),
                    None => (capability.as_ref().to_string(), None),
                })
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn to_strings(&self) -> Vec<String> {
        self.items
            .iter()
            .map(|(class, argument)| match argument {
                Some(argument) => format!("{class}:{argument}"),
                None => class.clone(),
            })
            .collect()
    }

    /// The directory of the `fs.read` capability that covers `path` most
    /// closely: the longest one that holds it. `fs.read` without a directory
    /// covers everything, from `/`.
    pub fn directory_covering(&self, path: &Path) -> Option<PathBuf> {
        let path = normalize_path(path);
        self.items
            .iter()
            .filter(|(class, _)| class == "fs.read")
            .map(|(_, directory)| match directory {
                Some(directory) => normalize_path(Path::new(directory)),
                None => PathBuf::from("/"),
            })
            .filter(|directory| directory.is_absolute() && path.starts_with(directory))
            .max_by_key(|directory| directory.components().count())
    }

    /// Whether the set covers a use of `class` on `argument`.
    pub fn covers(&self, class: &str, argument: Option<&str>) -> bool {
        self.items.iter().any(|(held_class, held_argument)| {
            if held_class != class {
                return false;
            }
            if class == "git.content" {
                return argument.is_some() && held_argument.as_deref() == argument;
            }
            match (held_argument, argument) {
                (None, _) => true,
                // A capability for one thing does not cover the whole class.
                (Some(_), None) => false,
                (Some(pattern), Some(argument)) => {
                    if class == "fs.read" {
                        let root = normalize_path(Path::new(pattern));
                        normalize_path(Path::new(argument)).starts_with(root)
                    } else {
                        wildcard_match(pattern, argument)
                    }
                }
            }
        })
    }
}

/// What a run may do.
#[derive(Debug, Clone, Default)]
pub struct Authority {
    pub requested: Capabilities,
    pub granted: Capabilities,
}

impl Authority {
    /// Checks one use. The error says which side is missing.
    pub fn require(&self, class: &str, argument: Option<&str>) -> Result<(), HostError> {
        let name = match argument {
            Some(argument) => format!("{class}:{argument}"),
            None => class.to_string(),
        };
        if !self.requested.covers(class, argument) {
            return Err(HostError::new(
                "capability.denied",
                format!("the subagent's contract does not request '{name}'"),
            )
            .with("capability", name)
            .with("missing", "request"));
        }
        if !self.granted.covers(class, argument) {
            return Err(HostError::new(
                "capability.denied",
                format!("the host has not granted '{name}' to this subagent"),
            )
            .with("capability", name)
            .with("missing", "grant"));
        }
        Ok(())
    }

    /// Requested capabilities that the grants do not cover in full.
    pub fn ungranted(&self) -> Vec<String> {
        self.requested
            .items
            .iter()
            .filter(|(class, argument)| !self.granted.covers(class, argument.as_deref()))
            .map(|(class, argument)| match argument {
                Some(argument) => format!("{class}:{argument}"),
                None => class.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards() {
        assert!(wildcard_match("example/*", "example/repo"));
        assert!(wildcard_match("*", "anything/at/all"));
        assert!(wildcard_match("a*c*e", "abcde"));
        assert!(!wildcard_match("example/*", "other/repo"));
        assert!(!wildcard_match("main", "main2"));
        assert!(!wildcard_match("a*c", "abcd"));
    }

    #[test]
    fn both_request_and_grant_are_needed() {
        let authority = Authority {
            requested: Capabilities::parse(&["db:main", "github.read:example/*", "clock"]),
            granted: Capabilities::parse(&["db:*", "github.read:example/public"]),
        };
        assert!(authority.require("db", Some("main")).is_ok());
        let not_requested = authority.require("db", Some("other")).unwrap_err();
        assert_eq!(not_requested.detail["missing"], "request");
        assert!(
            authority
                .require("github.read", Some("example/public"))
                .is_ok()
        );
        let not_granted = authority
            .require("github.read", Some("example/private"))
            .unwrap_err();
        assert_eq!(not_granted.detail["missing"], "grant");
        assert_eq!(
            authority.require("clock", None).unwrap_err().detail["missing"],
            "grant"
        );
        assert_eq!(
            authority.require("out.write", None).unwrap_err().kind,
            "capability.denied"
        );
        // A grant narrower than the request does not cover it.
        assert_eq!(authority.ungranted(), ["github.read:example/*", "clock"]);
    }

    #[test]
    fn file_capabilities_are_about_containment() {
        let held = Capabilities::parse(&["fs.read:/srv/docs"]);
        assert!(held.covers("fs.read", Some("/srv/docs")));
        assert!(held.covers("fs.read", Some("/srv/docs/a/b.md")));
        assert!(!held.covers("fs.read", Some("/srv/docs-private/a.md")));
        assert!(!held.covers("fs.read", Some("/srv/docs/../secret")));
        assert!(!held.covers("fs.read", Some("/etc/passwd")));
        // A relative directory covers nothing that is absolute.
        assert!(!Capabilities::parse(&["fs.read:docs"]).covers("fs.read", Some("/srv/docs")));
    }

    #[test]
    fn a_relative_directory_is_read_from_where_it_was_written() {
        let base = Path::new("/srv/agents/notes");
        assert_eq!(
            resolve_directory("fs.read:./docs", base),
            "fs.read:/srv/agents/notes/docs"
        );
        assert_eq!(
            resolve_directory("fs.read:../shared/./a", base),
            "fs.read:/srv/agents/shared/a"
        );
        assert_eq!(
            resolve_directory("fs.read:", base),
            "fs.read:/srv/agents/notes"
        );
        // An absolute directory, and every other capability, stay as they are.
        for unchanged in ["fs.read:/srv/x/../y", "db:main", "clock", "github.read:a/*"] {
            assert_eq!(resolve_directory(unchanged, base), unchanged);
        }
    }

    #[test]
    fn the_closest_directory_that_covers_a_path_is_found() {
        let held = Capabilities::parse(&[
            "fs.read:/srv",
            "fs.read:/srv/docs/",
            "fs.read:/srv/docs-private",
            "fs.read:relative",
            "db:main",
        ]);
        let covering = |path: &str| held.directory_covering(Path::new(path));
        assert_eq!(covering("/srv/docs/a"), Some(PathBuf::from("/srv/docs")));
        assert_eq!(covering("/srv/docs"), Some(PathBuf::from("/srv/docs")));
        assert_eq!(covering("/srv/other"), Some(PathBuf::from("/srv")));
        assert_eq!(covering("/etc"), None);
        assert_eq!(
            Capabilities::parse(&["fs.read"]).directory_covering(Path::new("/etc")),
            Some(PathBuf::from("/"))
        );
        assert_eq!(
            Capabilities::parse(&["clock"]).directory_covering(Path::new("/srv")),
            None
        );
    }
}
