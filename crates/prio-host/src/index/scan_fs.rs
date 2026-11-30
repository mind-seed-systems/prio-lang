//! Reading a directory tree for an `fs` index declaration.
//!
//! The walk reports every entry it meets, in a fixed order, and says at the
//! end whether it saw the whole tree. That last fact is what lets a scan
//! conclude that a file which is no longer there was deleted: a tree that
//! could not be read to the end proves nothing about what is missing from
//! it.
//!
//! The walk never follows a symbolic link and never leaves the root. A link
//! is reported as an entry that was not read. This holds also against a tree
//! that is changed while it is walked: nothing is ever opened by a path from
//! the root, only by a name inside a directory that is already open.

use std::fs;
use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, fstat, openat, statat};
use rustix::io::Errno;

use super::glob::Filter;

/// Directories that are not content: the databases of version control
/// systems. They are not walked, whatever the patterns say.
pub const SKIPPED_DIRECTORIES: &[&str] = &[".git", ".hg", ".svn", ".jj"];

/// Why an entry has no content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unread {
    /// Larger than the declaration's `max-file-bytes`.
    TooLarge,
    /// A symbolic link. Links are not followed.
    SymbolicLink,
    /// Neither a file nor a directory: a socket, a device, a pipe.
    Special,
    /// The operating system refused, with its reason.
    Error(String),
}

impl Unread {
    /// The status an index records.
    pub fn status(&self) -> &'static str {
        match self {
            Unread::TooLarge => "too-large",
            Unread::SymbolicLink | Unread::Special => "unsupported",
            Unread::Error(_) => "unreadable",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Unread::TooLarge => "larger than the limit of the declaration".to_string(),
            Unread::SymbolicLink => "a symbolic link; links are not followed".to_string(),
            Unread::Special => "not a regular file".to_string(),
            Unread::Error(message) => message.clone(),
        }
    }
}

/// One file the walk met.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the root, with `/` between its parts.
    pub path: String,
    pub bytes: u64,
    pub content: Result<Vec<u8>, Unread>,
}

/// What a walk established.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Walk {
    /// Entries reported.
    pub seen: u64,
    /// Whether every directory under the root was listed to its end. When
    /// this is false, an entry that was not seen may still exist.
    pub complete: bool,
    /// What kept the walk from being complete, for people.
    pub problems: Vec<String>,
}

/// What the visitor wants next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Continue,
    /// Stop the walk. It is then not complete.
    Stop,
}

/// How deeply directories are followed into each other. The walk holds one
/// open directory per level; a tree nested more deeply is not read to its
/// end, and the walk says so.
pub const MAX_DIRECTORY_DEPTH: usize = 256;

/// A directory being read: itself, opened, and the directories in it that
/// are still to read, in reverse order.
struct Level {
    directory: OwnedFd,
    /// Relative to the root; empty for the root.
    path: String,
    pending: Vec<String>,
}

/// Flags for opening something that is in a directory: for reading, never
/// through a symbolic link, never becoming the controlling terminal and
/// never waiting for the other end of a pipe.
fn open_flags() -> OFlags {
    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY
}

/// Walks the files under `root` that `filter` selects and gives each to
/// `visit`: the files of a directory in the order of their names, then its
/// directories, each in the same way.
///
/// The root must be a directory; it is the caller's business to have decided
/// that it may be read. A file that cannot be read is reported with the
/// reason and the walk goes on. A directory that cannot be listed makes the
/// walk incomplete.
///
/// Every file and every directory is opened by its name inside the open
/// directory that holds it, and never through a symbolic link. A tree that
/// changes while it is read, by whoever can write to it, can make the walk
/// miss a file or report one that is gone; it cannot make the walk read
/// something outside the root.
pub fn walk(
    root: &Path,
    filter: &Filter,
    max_file_bytes: u64,
    visit: &mut dyn FnMut(Entry) -> Next,
) -> Result<Walk, String> {
    let directory =
        openat(CWD, root, open_flags() | OFlags::DIRECTORY, Mode::empty()).map_err(|error| {
            match error {
                Errno::NOTDIR | Errno::LOOP => "the root is not a directory".to_string(),
                other => format!("cannot read the root: {other}"),
            }
        })?;
    let mut state = Walk {
        seen: 0,
        complete: true,
        problems: Vec::new(),
    };
    let mut levels: Vec<Level> = Vec::new();
    let mut next = Some((directory, String::new()));
    loop {
        // A directory that was just opened: its files now, its directories
        // after them.
        if let Some((directory, path)) = next.take() {
            let pending = match files(&directory, &path, filter, max_file_bytes, &mut state, visit)
            {
                Ok(Some(directories)) => directories,
                Ok(None) => return Ok(stopped(state)),
                Err(message) => {
                    state.complete = false;
                    state.problems.push(format!("{}: {message}", shown(&path)));
                    Vec::new()
                }
            };
            levels.push(Level {
                directory,
                path,
                pending,
            });
        }
        let Some(level) = levels.last_mut() else {
            break;
        };
        let Some(name) = level.pending.pop() else {
            levels.pop();
            continue;
        };
        let path = join(&level.path, &name);
        if levels.len() >= MAX_DIRECTORY_DEPTH {
            state.complete = false;
            state.problems.push(format!(
                "{}: nested more than {MAX_DIRECTORY_DEPTH} directories deep; not read",
                shown(&path)
            ));
            continue;
        }
        let parent = &levels[levels.len() - 1].directory;
        match openat(
            parent,
            name.as_str(),
            open_flags() | OFlags::DIRECTORY,
            Mode::empty(),
        ) {
            Ok(directory) => next = Some((directory, path)),
            Err(error) => {
                // It was a directory when it was listed. Whatever it is now,
                // what was under it is unknown.
                state.complete = false;
                state.problems.push(format!("{}: {error}", shown(&path)));
            }
        }
    }
    Ok(state)
}

fn shown(path: &str) -> &str {
    if path.is_empty() { "." } else { path }
}

fn join(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_string()
    } else {
        format!("{directory}/{name}")
    }
}

fn stopped(mut state: Walk) -> Walk {
    state.complete = false;
    state.problems.push("the walk was stopped".to_string());
    state
}

/// Reports the files of an open directory and returns the names of its
/// directories, last first. `Ok(None)` when the visitor stopped the walk;
/// an error when the directory could not be listed to its end.
fn files(
    directory: &OwnedFd,
    path: &str,
    filter: &Filter,
    max_file_bytes: u64,
    state: &mut Walk,
    visit: &mut dyn FnMut(Entry) -> Next,
) -> Result<Option<Vec<String>>, String> {
    let mut names = Vec::new();
    let mut unnamed = 0usize;
    for entry in Dir::read_from(directory).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        match entry.file_name().to_str() {
            Ok("." | "..") => {}
            Ok(name) => names.push((name.to_string(), entry.file_type())),
            Err(_) => unnamed += 1,
        }
    }
    if unnamed > 0 {
        state.complete = false;
        state.problems.push(format!(
            "{}: {unnamed} entries whose names are not UTF-8 were not read",
            shown(path)
        ));
    }
    names.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut directories = Vec::new();
    for (name, listed) in names {
        let entry_path = join(path, &name);
        // What the listing says an entry is decides only what is not even
        // opened: a link, a device, a pipe, a socket. What is opened is
        // looked at again through its descriptor, which cannot be swapped.
        let listed = match listed {
            FileType::Unknown => statat(directory, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map(|stat| FileType::from_raw_mode(stat.st_mode)),
            known => Ok(known),
        };
        let content = match listed {
            Ok(FileType::Directory) => {
                if !SKIPPED_DIRECTORIES.contains(&name.as_str()) {
                    directories.push(name);
                }
                continue;
            }
            _ if !filter.selects(&entry_path) => continue,
            Ok(FileType::Symlink) => (0, Err(Unread::SymbolicLink)),
            Ok(FileType::RegularFile) => read(directory, &name, max_file_bytes),
            Ok(_) => (0, Err(Unread::Special)),
            Err(error) => (0, Err(Unread::Error(error.to_string()))),
        };
        state.seen += 1;
        let entry = Entry {
            path: entry_path,
            bytes: content.0,
            content: content.1,
        };
        if visit(entry) == Next::Stop {
            return Ok(None);
        }
    }
    directories.reverse();
    Ok(Some(directories))
}

/// Opens a file by its name in an open directory and reads it. Returns its
/// size and its content, or why there is none.
///
/// What is read is what was opened: the kind and the size come from the
/// descriptor, not from the name, so nothing can be put in the file's place
/// between the look and the read.
fn read(directory: &OwnedFd, name: &str, max_file_bytes: u64) -> (u64, Result<Vec<u8>, Unread>) {
    use std::io::Read;
    let file = match openat(directory, name, open_flags(), Mode::empty()) {
        Ok(file) => file,
        // With no-follow, this is what opening a symbolic link says.
        Err(Errno::LOOP) => return (0, Err(Unread::SymbolicLink)),
        Err(error) => return (0, Err(Unread::Error(error.to_string()))),
    };
    let stat = match fstat(&file) {
        Ok(stat) => stat,
        Err(error) => return (0, Err(Unread::Error(error.to_string()))),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return (0, Err(Unread::Special));
    }
    let bytes = u64::try_from(stat.st_size).unwrap_or(0);
    if bytes > max_file_bytes {
        return (bytes, Err(Unread::TooLarge));
    }
    // It may grow while it is read; the read stops at the limit and reports
    // it as too large rather than taking a part for the whole.
    let mut content = Vec::new();
    match fs::File::from(file)
        .take(max_file_bytes.saturating_add(1))
        .read_to_end(&mut content)
    {
        Ok(_) if content.len() as u64 > max_file_bytes => (bytes, Err(Unread::TooLarge)),
        Ok(_) => (content.len() as u64, Ok(content)),
        Err(error) => (bytes, Err(Unread::Error(error.to_string()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn tree(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/prio-tests/scan-fs")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn write(root: &Path, path: &str, content: &str) {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }

    fn collect(root: &Path, filter: &Filter, limit: u64) -> (Vec<Entry>, Walk) {
        let mut entries = Vec::new();
        let walk = walk(root, filter, limit, &mut |entry| {
            entries.push(entry);
            Next::Continue
        })
        .unwrap();
        (entries, walk)
    }

    fn paths(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.path.as_str()).collect()
    }

    #[test]
    fn a_walk_reports_every_file_in_order() {
        let root = tree("order");
        write(&root, "b.txt", "b");
        write(&root, "a/z.txt", "z");
        write(&root, "a/b/c.txt", "c");
        write(&root, "a.txt", "a");
        write(&root, "c/d.txt", "d");
        fs::create_dir_all(root.join("empty")).unwrap();
        let (entries, walk) = collect(&root, &Filter::default(), 1024);
        // Files of a directory in the order of their names, then its
        // directories, each in the same way.
        assert_eq!(
            paths(&entries),
            ["a.txt", "b.txt", "a/z.txt", "a/b/c.txt", "c/d.txt"]
        );
        assert!(walk.complete, "{walk:?}");
        assert_eq!(walk.seen, 5);
        assert_eq!(entries[0].content, Ok(b"a".to_vec()));
        assert_eq!(entries[0].bytes, 1);
        // The same tree walks the same way twice.
        assert_eq!(collect(&root, &Filter::default(), 1024).0, entries);
    }

    #[test]
    fn patterns_select_files_and_version_control_is_never_content() {
        let root = tree("filter");
        write(&root, "README.md", "x");
        write(&root, "src/main.rs", "x");
        write(&root, "src/notes.md", "x");
        write(&root, "drafts/idea.md", "x");
        write(&root, ".git/config", "x");
        write(&root, "sub/.git/HEAD", "x");
        write(&root, ".github/workflows/ci.yml", "x");
        let filter = Filter::new(&["**/*.md".to_string()], &["drafts/**".to_string()]).unwrap();
        let (entries, walk) = collect(&root, &filter, 1024);
        assert_eq!(paths(&entries), ["README.md", "src/notes.md"]);
        assert!(walk.complete);
        let (all, _) = collect(&root, &Filter::default(), 1024);
        assert_eq!(
            paths(&all),
            [
                "README.md",
                ".github/workflows/ci.yml",
                "drafts/idea.md",
                "src/main.rs",
                "src/notes.md"
            ]
        );
    }

    #[test]
    fn what_cannot_be_read_is_reported_and_not_guessed() {
        let root = tree("unread");
        write(&root, "small.txt", "12345");
        write(&root, "large.txt", "123456");
        write(&root, "secret.txt", "x");
        fs::set_permissions(root.join("secret.txt"), fs::Permissions::from_mode(0o000)).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", root.join("link-out")).unwrap();
        std::os::unix::fs::symlink("small.txt", root.join("link-in")).unwrap();
        std::os::unix::fs::symlink("/", root.join("link-dir")).unwrap();
        let (entries, walk) = collect(&root, &Filter::default(), 5);
        let found: Vec<(&str, Result<usize, &'static str>)> = entries
            .iter()
            .map(|entry| {
                (
                    entry.path.as_str(),
                    entry.content.as_ref().map(Vec::len).map_err(Unread::status),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("large.txt", Err("too-large")),
                ("link-dir", Err("unsupported")),
                ("link-in", Err("unsupported")),
                ("link-out", Err("unsupported")),
                ("secret.txt", Err("unreadable")),
                ("small.txt", Ok(5)),
            ]
        );
        // Every entry was seen, so the walk is complete: a file that could
        // not be read is still known to exist.
        assert!(walk.complete, "{walk:?}");
        fs::set_permissions(root.join("secret.txt"), fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn a_directory_that_cannot_be_listed_makes_the_walk_incomplete() {
        let root = tree("incomplete");
        write(&root, "open/a.txt", "a");
        write(&root, "closed/b.txt", "b");
        let closed = root.join("closed");
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        let (entries, walk) = collect(&root, &Filter::default(), 1024);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
        // What could be read was read; what is under the closed directory is
        // unknown, and the walk says so.
        assert_eq!(paths(&entries), ["open/a.txt"]);
        assert!(!walk.complete);
        assert_eq!(walk.problems.len(), 1, "{walk:?}");
        assert!(walk.problems[0].starts_with("closed: "), "{walk:?}");
    }

    #[test]
    fn a_stopped_walk_is_not_complete() {
        let root = tree("stopped");
        write(&root, "a.txt", "a");
        write(&root, "b.txt", "b");
        write(&root, "c.txt", "c");
        let mut seen = Vec::new();
        let walk = walk(&root, &Filter::default(), 1024, &mut |entry| {
            seen.push(entry.path);
            if seen.len() == 2 {
                Next::Stop
            } else {
                Next::Continue
            }
        })
        .unwrap();
        assert_eq!(seen, ["a.txt", "b.txt"]);
        assert!(!walk.complete);
        assert_eq!(walk.seen, 2);
    }

    #[test]
    fn a_link_is_never_a_way_in_or_out() {
        let root = tree("links");
        write(&root, "real/inside.txt", "inside");
        let outside = tree("links-outside");
        write(&outside, "secret.txt", "secret");
        // A link to a directory of the tree, one to a directory outside it,
        // and one to a file outside it.
        std::os::unix::fs::symlink("real", root.join("alias")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("real/peek")).unwrap();
        let (entries, walk) = collect(&root, &Filter::default(), 1024);
        let found: Vec<(&str, Option<&[u8]>)> = entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.content.as_deref().ok()))
            .collect();
        // Each link is an entry that was not read. Nothing is reported from
        // behind one, and the file in the tree is read once, under its name.
        assert_eq!(
            found,
            [
                ("alias", None),
                ("escape", None),
                ("real/inside.txt", Some(&b"inside"[..])),
                ("real/peek", None),
            ]
        );
        assert!(walk.complete);
        assert!(
            entries
                .iter()
                .all(|entry| entry.content != Ok(b"secret".to_vec()))
        );
    }

    #[test]
    fn a_tree_is_followed_to_a_stated_depth() {
        let root = tree("deep");
        // Deeper than the limit, built level by level so that no path is
        // longer than the system allows.
        let mut at = fs::File::open(&root).unwrap();
        let levels = MAX_DIRECTORY_DEPTH + 5;
        for _ in 0..levels {
            rustix::fs::mkdirat(&at, "d", Mode::from_raw_mode(0o755)).unwrap();
            at = fs::File::from(
                openat(&at, "d", open_flags() | OFlags::DIRECTORY, Mode::empty()).unwrap(),
            );
        }
        let file = openat(
            &at,
            "bottom.txt",
            OFlags::WRONLY | OFlags::CREATE | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o644),
        )
        .unwrap();
        drop(file);
        write(&root, "top.txt", "top");
        let (entries, walk) = collect(&root, &Filter::default(), 1024);
        // The file at the top is read. The one below the limit is not
        // reached, and the walk does not claim to have seen everything.
        assert_eq!(paths(&entries), ["top.txt"]);
        assert!(!walk.complete);
        assert_eq!(walk.problems.len(), 1, "{:?}", walk.problems.len());
        assert!(walk.problems[0].contains("nested more than 256 directories deep"));
        // Take the tree down again from the bottom, the way it was built.
        let mut chain = vec![fs::File::open(&root).unwrap()];
        for _ in 0..levels {
            let next = openat(
                chain.last().unwrap(),
                "d",
                open_flags() | OFlags::DIRECTORY,
                Mode::empty(),
            )
            .unwrap();
            chain.push(fs::File::from(next));
        }
        rustix::fs::unlinkat(chain.last().unwrap(), "bottom.txt", AtFlags::empty()).unwrap();
        while chain.len() > 1 {
            chain.pop();
            rustix::fs::unlinkat(chain.last().unwrap(), "d", AtFlags::REMOVEDIR).unwrap();
        }
    }

    #[test]
    fn the_root_must_be_a_directory() {
        let root = tree("root");
        write(&root, "file.txt", "x");
        let filter = Filter::default();
        let mut ignore = |_| Next::Continue;
        assert!(walk(&root.join("file.txt"), &filter, 10, &mut ignore).is_err());
        assert!(walk(&root.join("missing"), &filter, 10, &mut ignore).is_err());
        // A link to a directory is not a directory to walk.
        std::os::unix::fs::symlink(&root, root.join("self")).unwrap();
        assert!(walk(&root.join("self"), &filter, 10, &mut ignore).is_err());
    }
}
