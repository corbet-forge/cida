//! Event-driven waiting for the watcher: inotify (via the safe `rustix` API, so this crate
//! writes no unsafe code) behind a small [`Waiter`] trait, plus a fake for tests.
//!
//! The real waiter polls one inotify fd with a blocking `poll` whose timeout is the next real
//! deadline (or none, when nothing is pending). There is no fixed interval anywhere.

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::inotify::{self, ReadFlags};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

/// One inotify event, distilled to what the watcher needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The path that was watched (for directory watches, the dir + file name).
    pub path: std::path::PathBuf,
    pub modify: bool,
    pub ignored: bool,
    pub create: bool,
    pub moved_to: bool,
    pub delete: bool,
    pub close_write: bool,
}

pub trait Waiter {
    /// Watch `path`; returns a watch id, or `None` when the watch could not be added.
    fn add_watch(&mut self, path: &Path) -> Option<i32>;
    fn remove_watch(&mut self, wd: i32);
    /// Block until an event arrives or `deadline` (a duration from now; `None` = forever)
    /// passes. Returns the events seen (empty on timeout). An `Err` is a real wait
    /// failure (never a timeout): the caller must stop, not treat it as "no events".
    fn wait(&mut self, deadline: Option<Duration>) -> Result<Vec<Event>, String>;
}

/// What one `poll` result means, distilled so the retry/error policy is testable
/// without a signal.
#[derive(Debug, PartialEq, Eq)]
enum PollOutcome {
    Ready,
    Timeout,
    Interrupted,
    Failed(String),
}

fn classify_poll(result: Result<usize, rustix::io::Errno>) -> PollOutcome {
    match result {
        Ok(0) => PollOutcome::Timeout,
        Ok(_) => PollOutcome::Ready,
        Err(e) if e == rustix::io::Errno::INTR => PollOutcome::Interrupted,
        Err(e) => PollOutcome::Failed(e.to_string()),
    }
}

/// Drain the inotify reader non-blockingly (the fd is NONBLOCK; `poll` gates the blocking).
fn drain(fd: &rustix::fd::OwnedFd, paths: &HashMap<i32, std::path::PathBuf>) -> Vec<Event> {
    let mut buf: Vec<std::mem::MaybeUninit<u8>> = vec![std::mem::MaybeUninit::uninit(); 8192];
    let mut reader = inotify::Reader::new(fd, &mut buf);
    let mut out = Vec::new();
    while let Ok(entry) = reader.next() {
        let flags = entry.events();
        let mut path = paths.get(&entry.wd()).cloned().unwrap_or_default();
        if let Some(name) = entry.file_name() {
            path = path.join(name.to_string_lossy().into_owned());
        }
        out.push(Event {
            path,
            modify: flags.contains(ReadFlags::MODIFY),
            ignored: flags.contains(ReadFlags::IGNORED),
            create: flags.contains(ReadFlags::CREATE),
            moved_to: flags.contains(ReadFlags::MOVED_TO),
            delete: flags.contains(ReadFlags::DELETE),
            close_write: flags.contains(ReadFlags::CLOSE_WRITE),
        });
        if reader.is_buffer_empty() {
            break;
        }
    }
    out
}

/// The real waiter: one inotify instance, blocking `poll` on it.
pub struct InotifyWaiter {
    fd: rustix::fd::OwnedFd,
    paths: HashMap<i32, std::path::PathBuf>,
}

impl InotifyWaiter {
    pub fn new() -> Result<InotifyWaiter, String> {
        let fd = inotify::init(inotify::CreateFlags::CLOEXEC | inotify::CreateFlags::NONBLOCK)
            .map_err(|e| format!("cannot create inotify: {e}"))?;
        Ok(InotifyWaiter {
            fd,
            paths: HashMap::new(),
        })
    }

    /// Whether any watch is registered.
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

impl Waiter for InotifyWaiter {
    fn add_watch(&mut self, path: &Path) -> Option<i32> {
        let flags = inotify::WatchFlags::MODIFY
            | inotify::WatchFlags::CREATE
            | inotify::WatchFlags::MOVED_TO
            | inotify::WatchFlags::DELETE
            | inotify::WatchFlags::CLOSE_WRITE
            | inotify::WatchFlags::DELETE_SELF
            | inotify::WatchFlags::MOVE_SELF;
        match inotify::add_watch(&self.fd, path, flags) {
            Ok(wd) => {
                self.paths.insert(wd, path.to_path_buf());
                Some(wd)
            }
            Err(_) => None,
        }
    }

    fn remove_watch(&mut self, wd: i32) {
        let _ = inotify::remove_watch(&self.fd, wd);
        self.paths.remove(&wd);
    }

    fn wait(&mut self, deadline: Option<Duration>) -> Result<Vec<Event>, String> {
        let started = std::time::Instant::now();
        loop {
            let timeout = deadline.map(|d| {
                let remaining = d.saturating_sub(started.elapsed());
                Timespec {
                    tv_sec: remaining.as_secs() as i64,
                    tv_nsec: remaining.subsec_nanos() as i64,
                }
            });
            let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
            match classify_poll(poll(&mut fds, timeout.as_ref())) {
                PollOutcome::Ready => return Ok(drain(&self.fd, &self.paths)),
                PollOutcome::Timeout => return Ok(Vec::new()),
                // EINTR: retry with the remaining timeout, never count it as elapsed.
                PollOutcome::Interrupted => continue,
                PollOutcome::Failed(e) => return Err(format!("poll failed: {e}")),
            }
        }
    }
}

impl std::fmt::Debug for InotifyWaiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InotifyWaiter")
            .field("watches", &self.paths.len())
            .finish()
    }
}

/// A fake waiter for tests: watches are recorded, `wait` replays queued batches (or times out
/// instantly when the queue is empty, unless `block` is set — never set in tests).
#[derive(Debug, Default)]
pub struct FakeWaiter {
    pub watches: HashMap<i32, std::path::PathBuf>,
    pub next_wd: i32,
    pub batches: std::collections::VecDeque<Vec<Event>>,
    pub wait_calls: Vec<Option<Duration>>,
}

impl FakeWaiter {
    pub fn new() -> Self {
        FakeWaiter {
            next_wd: 1,
            ..Default::default()
        }
    }

    pub fn push(&mut self, events: Vec<Event>) {
        self.batches.push_back(events);
    }

    pub fn watched_paths(&self) -> Vec<std::path::PathBuf> {
        self.watches.values().cloned().collect()
    }
}

impl Waiter for FakeWaiter {
    fn add_watch(&mut self, path: &Path) -> Option<i32> {
        let wd = self.next_wd;
        self.next_wd += 1;
        self.watches.insert(wd, path.to_path_buf());
        Some(wd)
    }

    fn remove_watch(&mut self, wd: i32) {
        self.watches.remove(&wd);
    }

    fn wait(&mut self, deadline: Option<Duration>) -> Result<Vec<Event>, String> {
        self.wait_calls.push(deadline);
        Ok(self.batches.pop_front().unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_waiter_records_and_replays() {
        let mut w = FakeWaiter::new();
        let wd = w.add_watch(Path::new("/x/memory.events")).expect("wd");
        w.push(vec![Event {
            path: Path::new("/x/memory.events").to_path_buf(),
            modify: true,
            ignored: false,
            create: false,
            moved_to: false,
            delete: false,
            close_write: false,
        }]);
        let evs = w.wait(Some(Duration::from_secs(1))).expect("wait");
        assert_eq!(evs.len(), 1);
        assert!(evs[0].modify);
        w.remove_watch(wd);
        assert!(w.watches.is_empty());
    }

    #[test]
    fn real_inotify_delivers_event_and_times_out() {
        let dir = std::env::temp_dir().join(format!("cida-admit-inotify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("memory.events");
        std::fs::write(&file, "").expect("write");
        let mut waiter = InotifyWaiter::new().expect("waiter");
        waiter.add_watch(&file).expect("watch");

        // No events and a 100 ms deadline: returns after the deadline with nothing.
        let started = std::time::Instant::now();
        let evs = waiter.wait(Some(Duration::from_millis(100))).expect("wait");
        assert!(evs.is_empty(), "{evs:?}");
        assert!(started.elapsed() >= Duration::from_millis(90));

        // A write from another thread wakes the wait with an event for the file.
        let file2 = file.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            std::fs::write(&file2, "high 1\n").expect("write2");
        });
        let evs = waiter.wait(Some(Duration::from_secs(2))).expect("wait");
        writer.join().expect("writer");
        assert!(evs.iter().any(|e| e.path == file && e.modify), "{evs:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_classification_distinguishes_eintr_from_timeout_and_error() {
        assert_eq!(classify_poll(Ok(0)), PollOutcome::Timeout);
        assert_eq!(classify_poll(Ok(1)), PollOutcome::Ready);
        // EINTR is its own outcome (retried), never Timeout and never Failed.
        assert_eq!(
            classify_poll(Err(rustix::io::Errno::INTR)),
            PollOutcome::Interrupted
        );
        assert_ne!(
            classify_poll(Err(rustix::io::Errno::INTR)),
            PollOutcome::Timeout
        );
        match classify_poll(Err(rustix::io::Errno::INVAL)) {
            PollOutcome::Failed(_) => {}
            other => panic!("EINVAL must be an error, got {other:?}"),
        }
    }
}
