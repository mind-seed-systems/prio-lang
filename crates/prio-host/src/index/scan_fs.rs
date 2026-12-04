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
//!
//! The root itself can be opened the same way, from a directory that holds
//! it ([`open_root`]): that is how a scan stays inside the directory it was
//! granted, even when what lies between the two is changed.

use std::fs;
use std::os::fd::OwnedFd;
use std::path::{Component, Path};

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, fstat, openat, statat};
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
    /// A Git submodule. Its repository is not followed.
    Submodule,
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
            Unread::SymbolicLink | Unread::Submodule | Unread::Special => "unsupported",
            Unread::Error(_) => "unreadable",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Unread::TooLarge => "larger than the limit of the declaration".to_string(),
            Unread::SymbolicLink => "a symbolic link; links are not followed".to_string(),
            Unread::Submodule => "a Git submodule; submodules are not followed".to_string(),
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

// Bound the directory names retained for bytewise traversal, including
// entries outside the filter and pending names at ancestor levels.
const WALK_ENTRY_LIMIT: usize = 100_000;

/// A directory being read: itself, opened, and the directories in it that
/// are still to read, in reverse order.
struct Level {
    directory: OwnedFd,
    before: Option<Stat>,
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
    Ok(walk_open(directory, filter, max_file_bytes, visit))
}

/// Opens a scan root within its granted absolute directory. Each component
/// is opened relative to its parent descriptor, starting at /. A link
/// anywhere in the granted path or below it is refused. Intermediate
/// directories need only be searchable. The root is opened for reading.
pub fn open_root(base: &Path, root: &Path) -> Result<OwnedFd, String> {
    if !base.is_absolute() || !root.starts_with(base) {
        return Err("the root is not inside the granted directory".to_string());
    }
    let mut names = Vec::new();
    for component in root.components().skip(1) {
        match component {
            Component::Normal(name) => names.push(name),
            _ => return Err("the root is not a normalised path".to_string()),
        }
    }
    let refused = |what: &Path, error: Errno| match error {
        Errno::NOTDIR | Errno::LOOP => format!(
            "{}: not a directory; a symbolic link is not followed",
            what.display()
        ),
        other => format!("{}: {other}", what.display()),
    };
    let start = Path::new("/");
    let Some((last, through)) = names.split_last() else {
        return openat(CWD, start, open_flags() | OFlags::DIRECTORY, Mode::empty())
            .map_err(|error| refused(start, error));
    };
    let searchable = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut directory =
        openat(CWD, start, searchable, Mode::empty()).map_err(|error| refused(start, error))?;
    let mut path = start.to_path_buf();
    for name in through {
        path.push(name);
        directory = openat(
            &directory,
            *name,
            searchable | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|error| refused(&path, error))?;
    }
    path.push(last);
    openat(
        &directory,
        *last,
        open_flags() | OFlags::DIRECTORY,
        Mode::empty(),
    )
    .map_err(|error| refused(&path, error))
}

/// Walks a directory that is open already, the way [`walk`] walks its root.
pub fn walk_open(
    directory: OwnedFd,
    filter: &Filter,
    max_file_bytes: u64,
    visit: &mut dyn FnMut(Entry) -> Next,
) -> Walk {
    walk_open_until(directory, filter, max_file_bytes, &|| false, visit)
}

/// The index can stop enumeration even when the current directory has no
/// selected files to give to the visitor.
pub(crate) fn walk_open_until(
    directory: OwnedFd,
    filter: &Filter,
    max_file_bytes: u64,
    cancelled: &dyn Fn() -> bool,
    visit: &mut dyn FnMut(Entry) -> Next,
) -> Walk {
    let mut state = Walk {
        seen: 0,
        complete: true,
        problems: Vec::new(),
    };
    let mut levels: Vec<Level> = Vec::new();
    let mut remaining = WALK_ENTRY_LIMIT;
    let mut next = Some((directory, String::new()));
    loop {
        if cancelled() {
            return stopped(state);
        }
        // A directory that was just opened: its files now, its directories
        // after them.
        if let Some((directory, path)) = next.take() {
            let before = fstat(&directory).ok();
            let pending = match files(
                &directory,
                &path,
                filter,
                max_file_bytes,
                (&mut state, &mut remaining),
                cancelled,
                visit,
            ) {
                Ok(Some(directories)) => directories,
                Ok(None) => return stopped(state),
                Err(message) => {
                    state.complete = false;
                    state.problems.push(format!("{}: {message}", shown(&path)));
                    Vec::new()
                }
            };
            levels.push(Level {
                directory,
                before,
                path,
                pending,
            });
        }
        let Some(level) = levels.last_mut() else {
            break;
        };
        let Some(name) = level.pending.pop() else {
            let stable = level.before.as_ref().is_some_and(|before| {
                fstat(&level.directory).is_ok_and(|after| same_timestamps(before, &after))
            });
            if !stable {
                state.complete = false;
                state.problems.push(format!(
                    "{}: directory changed or could not be verified during the walk",
                    shown(&level.path)
                ));
            }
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
    state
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
    (state, remaining): (&mut Walk, &mut usize),
    cancelled: &dyn Fn() -> bool,
    visit: &mut dyn FnMut(Entry) -> Next,
) -> Result<Option<Vec<String>>, String> {
    let mut names = Vec::new();
    let mut unnamed = 0usize;
    for entry in Dir::read_from(directory).map_err(|e| e.to_string())? {
        if cancelled() {
            return Ok(None);
        }
        let entry = entry.map_err(|e| e.to_string())?;
        match entry.file_name().to_str() {
            Ok("." | "..") => continue,
            Ok(name) => names.push((name.to_string(), entry.file_type())),
            Err(_) => unnamed += 1,
        }
        if *remaining == 0 {
            return Err(format!(
                "the walk exceeded its {WALK_ENTRY_LIMIT}-entry directory budget"
            ));
        }
        *remaining -= 1;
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
        if cancelled() {
            return Ok(None);
        }
        let entry_path = join(path, &name);
        // What the listing says an entry is decides only what is not even
        // opened: a link, a device, a pipe, a socket. What is opened is
        // looked at again through its descriptor, which cannot be swapped.
        let listed = match listed {
            FileType::Unknown => statat(directory, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map(|stat| FileType::from_raw_mode(stat.st_mode)),
            known => Ok(known),
        };
        if let Err(error) = &listed {
            // This entry could be a directory. Its unseen descendants
            // cannot be treated as absent.
            state.complete = false;
            state.problems.push(format!("{entry_path}: {error}"));
        }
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

fn same_timestamps(before: &Stat, after: &Stat) -> bool {
    before.st_mtime == after.st_mtime
        && before.st_mtime_nsec == after.st_mtime_nsec
        && before.st_ctime == after.st_ctime
        && before.st_ctime_nsec == after.st_ctime_nsec
}

fn same_read(before: &Stat, after: &Stat, bytes: usize) -> bool {
    before.st_dev == after.st_dev
        && before.st_ino == after.st_ino
        && before.st_size == after.st_size
        && u64::try_from(after.st_size).ok() == Some(bytes as u64)
        && same_timestamps(before, after)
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
    let file = fs::File::from(file);
    let mut content = Vec::new();
    match (&file)
        .take(max_file_bytes.saturating_add(1))
        .read_to_end(&mut content)
    {
        Ok(_) if content.len() as u64 > max_file_bytes => (bytes, Err(Unread::TooLarge)),
        Ok(_) => match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(after) if same_read(&stat, &after, content.len()) => {
                (content.len() as u64, Ok(content))
            }
            Ok(_) => (
                bytes,
                Err(Unread::Error(
                    "the file changed during acquisition".to_string(),
                )),
            ),
            Err(error) => (bytes, Err(Unread::Error(error.to_string()))),
        },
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
    fn verification_rejects_a_same_size_edit_and_directory_entry_replacement() {
        let root = tree("file-read-verification");
        let path = root.join("page.txt");
        write(&root, "page.txt", "old!");
        let original = fs::File::open(&path).unwrap();
        let mut before = fstat(&original).unwrap();
        assert!(same_read(&before, &before, 4));
        assert!(!same_read(&before, &before, 3));
        let verified = before;
        before.st_mtime_nsec ^= 1;
        assert!(!same_read(&before, &verified, 4));

        fs::rename(&path, root.join("retained.txt")).unwrap();
        write(&root, "page.txt", "new!");
        let replacement = fs::File::open(&path).unwrap();
        assert!(!same_read(&verified, &fstat(&replacement).unwrap(), 4));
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

    fn walked(directory: OwnedFd) -> Vec<String> {
        let mut found = Vec::new();
        let walk = walk_open(directory, &Filter::default(), 1024, &mut |entry| {
            found.push(entry.path);
            Next::Continue
        });
        assert!(walk.complete, "{walk:?}");
        found
    }

    #[test]
    fn a_root_is_opened_from_its_base_and_never_through_a_link() {
        let base = tree("open-root");
        write(&base, "real/inner/file.txt", "inside");
        let outside = tree("open-root-outside");
        write(&outside, "inner/file.txt", "outside");
        std::os::unix::fs::symlink(&outside, base.join("alias")).unwrap();

        // The base itself, where the link is an entry that is not read, and
        // a directory inside it.
        assert_eq!(
            walked(open_root(&base, &base).unwrap()),
            ["alias", "real/inner/file.txt"]
        );
        assert_eq!(
            walked(open_root(&base, &base.join("real/inner")).unwrap()),
            ["file.txt"]
        );
        // A link below the base is no way anywhere: not as the root, and not
        // on the way to it.
        for root in ["alias", "alias/inner"] {
            let error = open_root(&base, &base.join(root)).unwrap_err();
            assert!(error.contains("a symbolic link is not followed"), "{error}");
        }
        // Nor is the base itself a link.
        let error = open_root(&base.join("alias"), &base.join("alias/inner")).unwrap_err();
        assert!(error.contains("a symbolic link is not followed"), "{error}");
        // A link in an ancestor of the granted directory is refused too.
        let above = base.with_file_name("open-root-above");
        let _ = fs::remove_file(&above);
        std::os::unix::fs::symlink(&base, &above).unwrap();
        let error = open_root(&above.join("real"), &above.join("real/inner")).unwrap_err();
        assert!(error.contains("a symbolic link is not followed"), "{error}");
        // The directories on the way to the root are only looked through.
        fs::set_permissions(base.join("real"), fs::Permissions::from_mode(0o111)).unwrap();
        let through = open_root(&base, &base.join("real/inner")).map(walked);
        let listed = open_root(&base, &base.join("real"));
        fs::set_permissions(base.join("real"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(through.unwrap(), ["file.txt"]);
        assert!(listed.is_err());
        // A root that is not inside the base, or not there, is refused.
        assert!(open_root(&base.join("real"), &base).is_err());
        assert!(open_root(&base, &base.join("missing")).is_err());
        assert!(open_root(&base, &base.join("real/inner/file.txt")).is_err());
    }

    #[test]
    fn additions_during_listing_make_coverage_incomplete() {
        let base = tree("changed-directory");
        write(&base, "before.txt", "before");
        let walk = walk(&base, &Filter::default(), 100, &mut |entry| {
            assert_eq!(entry.path, "before.txt");
            write(&base, "after.txt", "after");
            Next::Continue
        })
        .unwrap();
        assert_eq!(walk.seen, 1);
        assert!(!walk.complete);
        assert!(
            walk.problems
                .iter()
                .any(|message| message.contains("directory changed"))
        );
    }
}
