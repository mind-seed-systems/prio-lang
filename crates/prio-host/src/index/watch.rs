//! Filesystem notifications are hints. Only an authorized reconciliation
//! establishes coverage, state and deletion. The schedule works even when
//! the watched volume or the kernel subscription is unavailable.

use std::collections::{BTreeMap, BTreeSet};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::fs::{Dir, FileType, Mode, OFlags, fstat, openat};
use rustix::io::Errno;

use super::{glob::Filter, scan_fs, worker};
use crate::config::ConnectionConfig;
use crate::error::HostError;

const MAX_DIRECTORIES: usize = 8_192;
const MAX_EVENTS_PER_DRAIN: usize = 4_096;
const CANCEL_POLL: Duration = Duration::from_secs(1);

pub struct Watch {
    fd: OwnedFd,
    directories: BTreeMap<i32, String>,
    filter: Filter,
}

#[derive(Default)]
pub struct Hint {
    pub dirty: bool,
    pub topology: bool,
}

/// Start a subscription using the currently provisioned filesystem grant.
/// Permission and lifetime of the physical volume remain independent of it.
pub fn subscribe(
    config: &ConnectionConfig,
    binding: &worker::Binding<'_>,
    root: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<Watch>, HostError> {
    subscribe_selected(config, binding, root, &Filter::default(), cancel)
}

pub fn subscribe_selected(
    config: &ConnectionConfig,
    binding: &worker::Binding<'_>,
    root: &Path,
    filter: &Filter,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<Watch>, HostError> {
    let ticket = worker::authorize(config, binding, cancel)?;
    let base = ticket
        .capabilities
        .directory_covering(root)
        .ok_or_else(|| {
            HostError::new(
                "index.policy_denied",
                "the worker has no read grant for this filesystem root",
            )
        })?;
    Ok(scan_fs::open_root(&base, root)
        .ok()
        .and_then(|directory| open(directory, filter.clone(), cancel).ok()))
}

fn open(root: OwnedFd, filter: Filter, cancel: &AtomicBool) -> rustix::io::Result<Watch> {
    let watcher = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    let mut pending = vec![(String::new(), root)];
    let mut seen = BTreeSet::new();
    let mut directories = BTreeMap::new();
    while let Some((relative, directory)) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Errno::INTR);
        }
        let stat = fstat(&directory)?;
        if !seen.insert((stat.st_dev, stat.st_ino)) {
            continue;
        }
        let descriptor = inotify::add_watch(
            &watcher,
            format!("/proc/self/fd/{}", directory.as_raw_fd()),
            WatchFlags::ONLYDIR
                | WatchFlags::MODIFY
                | WatchFlags::ATTRIB
                | WatchFlags::CLOSE_WRITE
                | WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF,
        )?;
        directories.insert(descriptor, relative.clone());
        for entry in Dir::read_from(&directory)? {
            if cancel.load(Ordering::Relaxed) {
                return Err(Errno::INTR);
            }
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..")
                || scan_fs::SKIPPED_DIRECTORIES
                    .iter()
                    .any(|skip| name.to_bytes() == skip.as_bytes())
                || !matches!(entry.file_type(), FileType::Directory | FileType::Unknown)
            {
                continue;
            }
            match openat(
                &directory,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(child) => {
                    if seen.len() + pending.len() >= MAX_DIRECTORIES {
                        return Err(Errno::NOSPC);
                    }
                    let name = name.to_str().map_err(|_| Errno::INVAL)?;
                    pending.push((join(&relative, name), child));
                }
                Err(Errno::NOTDIR | Errno::LOOP) => continue,
                Err(error) => return Err(error),
            }
        }
    }
    Ok(Watch {
        fd: watcher,
        directories,
        filter,
    })
}

fn join(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_string()
    } else {
        format!("{directory}/{name}")
    }
}

impl Watch {
    /// Drain a bounded batch, treating overflow and lost directory coverage
    /// as a dirty topology hint. Event names never leave the observer.
    pub fn drain(&self) -> Hint {
        let mut buffer = [MaybeUninit::uninit(); 8_192];
        let mut reader = inotify::Reader::new(&self.fd, &mut buffer);
        let mut result = Hint::default();
        for _ in 0..MAX_EVENTS_PER_DRAIN {
            match reader.next() {
                Ok(event) => {
                    if event.file_name().is_some_and(|name| {
                        scan_fs::SKIPPED_DIRECTORIES
                            .iter()
                            .any(|skip| name.to_bytes() == skip.as_bytes())
                    }) {
                        continue;
                    }
                    let flags = event.events();
                    let topology = flags.intersects(
                        ReadFlags::QUEUE_OVERFLOW
                            | ReadFlags::IGNORED
                            | ReadFlags::UNMOUNT
                            | ReadFlags::DELETE_SELF
                            | ReadFlags::MOVE_SELF,
                    ) || (flags.contains(ReadFlags::ISDIR)
                        && flags.intersects(
                            ReadFlags::CREATE
                                | ReadFlags::DELETE
                                | ReadFlags::MOVED_FROM
                                | ReadFlags::MOVED_TO,
                        ));
                    if topology {
                        result.dirty = true;
                        result.topology = true;
                    } else if !flags.contains(ReadFlags::ISDIR) {
                        let path = self
                            .directories
                            .get(&event.wd())
                            .zip(event.file_name().and_then(|name| name.to_str().ok()));
                        result.dirty |=
                            path.is_none_or(|(dir, name)| self.filter.selects(&join(dir, name)));
                    }
                }
                Err(Errno::WOULDBLOCK) => return result,
                Err(Errno::INTR) => continue,
                Err(_) => {
                    return Hint {
                        dirty: true,
                        topology: true,
                    };
                }
            }
        }
        // A producer faster than the bounded drain is treated like overflow.
        Hint {
            dirty: true,
            topology: true,
        }
    }
}

pub fn pending(watcher: &Watch) -> bool {
    let mut descriptors = [PollFd::new(&watcher.fd, PollFlags::IN)];
    match poll(
        &mut descriptors,
        Some(&Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }),
    ) {
        Ok(count) => count > 0,
        Err(_) => true,
    }
}

/// Sleep until a notification, the scheduled deadline, or cancellation.
/// The heartbeat checks only the process's cancellation flag; no source or
/// database is read merely because the heartbeat elapsed.
pub fn wait(watcher: Option<&Watch>, seconds: u64, cancel: &AtomicBool) -> Hint {
    wait_authorized(watcher, None, seconds, cancel, || Ok(()))
        .expect("no policy failure in local wait")
}

pub fn wait_authorized(
    watcher: Option<&Watch>,
    external: Option<&worker::Wake>,
    seconds: u64,
    cancel: &AtomicBool,
    confirm: impl Fn() -> Result<(), HostError>,
) -> Result<Hint, HostError> {
    let deadline = Instant::now() + Duration::from_secs(seconds.min(604_800));
    loop {
        if cancel.load(Ordering::Relaxed)
            || external.is_some_and(worker::Wake::pending)
            || Instant::now() >= deadline
        {
            return Ok(Hint::default());
        }
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CANCEL_POLL);
        if let Some(watcher) = watcher {
            let mut fds = [PollFd::new(&watcher.fd, PollFlags::IN)];
            let timeout = Timespec {
                tv_sec: timeout.as_secs() as i64,
                tv_nsec: i64::from(timeout.subsec_nanos()),
            };
            match poll(&mut fds, Some(&timeout)) {
                Ok(n) if n > 0 => {
                    confirm()?;
                    let hint = watcher.drain();
                    if hint.dirty {
                        return Ok(hint);
                    }
                }
                Ok(_) | Err(Errno::INTR) => continue,
                Err(_) => {
                    confirm()?;
                    return Ok(Hint {
                        dirty: true,
                        topology: true,
                    });
                }
            }
        } else {
            std::thread::sleep(timeout);
        }
    }
}
