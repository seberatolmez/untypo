//! Non-blocking directory snapshot cache with strict timeouts and truncation markers.
//!
//! Directory reads run on a dedicated background worker so hung network mounts
//! (such as NFS or sshfs) never freeze the interactive terminal.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Default maximum directory entries read per directory snapshot.
pub const MAX_DIR_ENTRIES: usize = 5_000;

/// Default time-to-live for cached directory snapshots.
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(2);

/// Latency budget while typing live keystrokes.
pub const LIVE_READ_TIMEOUT: Duration = Duration::from_millis(30);

/// Latency budget on explicit `Tab` completion.
pub const TAB_READ_TIMEOUT: Duration = Duration::from_millis(150);

const MAX_STUCK_WORKERS: usize = 4;

/// Status of a directory snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotCompleteness {
    /// Every entry in the directory was read successfully.
    Complete,
    /// Directory could not be fully read (permission denied, entry cap, or I/O timeout).
    Incomplete(IncompleteReason),
}

/// Reason a directory snapshot is incomplete; suppresses typo correction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompleteReason {
    /// `EACCES` / `EPERM` while reading the directory.
    PermissionDenied,
    /// Directory exceeded [`MAX_DIR_ENTRIES`].
    Truncated,
    /// Background `readdir` exceeded the latency budget.
    Timeout,
    /// Directory did not exist or could not be opened.
    IoError,
}

/// Lightweight metadata for a single directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryMeta {
    /// Entry name without parent path.
    pub name: String,
    /// Whether this entry resolves to a directory.
    pub is_dir: bool,
}

/// Cached listing of a single directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirSnapshot {
    /// Canonical or logical path of the directory.
    pub path: PathBuf,
    /// Collected entries (capped at [`MAX_DIR_ENTRIES`]).
    pub entries: Vec<DirEntryMeta>,
    /// Completeness flag; typo correction must be suppressed unless `Complete`.
    pub completeness: SnapshotCompleteness,
}

/// Abstraction for listing directory contents, enabling deterministic mock testing.
pub trait DirReader {
    /// Reads a bounded snapshot of `dir`.
    fn read_dir(&self, dir: &Path) -> DirSnapshot;

    /// Checks whether `dir` exists and is traversable (e.g. `0711` parent directories).
    fn dir_exists(&self, dir: &Path) -> bool {
        !matches!(
            self.read_dir(dir).completeness,
            SnapshotCompleteness::Incomplete(IncompleteReason::IoError)
        )
    }

    /// Checks whether `path` is an executable regular file.
    fn is_executable_file(&self, _path: &Path) -> bool {
        true
    }
}

/// Checks whether `path` is a regular file with executable permission bits.
#[cfg(unix)]
#[must_use]
pub fn is_path_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

/// Checks whether `path` is an existing regular file.
#[cfg(not(unix))]
#[must_use]
pub fn is_path_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Synchronous bounded directory reader capped at [`MAX_DIR_ENTRIES`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SyncFsDirReader;

impl DirReader for SyncFsDirReader {
    fn read_dir(&self, dir: &Path) -> DirSnapshot {
        read_dir_bounded(dir, MAX_DIR_ENTRIES)
    }

    fn dir_exists(&self, dir: &Path) -> bool {
        dir.is_dir()
    }

    fn is_executable_file(&self, path: &Path) -> bool {
        is_path_executable(path)
    }
}

/// Reads up to `max_entries` from `dir`, preserving completeness flags.
#[must_use]
pub fn read_dir_bounded(dir: &Path, max_entries: usize) -> DirSnapshot {
    let iter = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(err) => {
            let reason = if err.kind() == ErrorKind::PermissionDenied {
                IncompleteReason::PermissionDenied
            } else {
                IncompleteReason::IoError
            };
            return DirSnapshot {
                path: dir.to_path_buf(),
                entries: Vec::new(),
                completeness: SnapshotCompleteness::Incomplete(reason),
            };
        }
    };

    let mut entries = Vec::new();
    let mut completeness = SnapshotCompleteness::Complete;

    for item in iter {
        let Ok(entry) = item else {
            completeness = SnapshotCompleteness::Incomplete(IncompleteReason::IoError);
            continue;
        };
        if entries.len() >= max_entries {
            completeness = SnapshotCompleteness::Incomplete(IncompleteReason::Truncated);
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().is_ok_and(|ft| {
            ft.is_dir()
                || (ft.is_symlink() && fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()))
        });
        entries.push(DirEntryMeta { name, is_dir });
    }

    entries.sort_by(|a, b| a.name.cmp(&b.name));

    DirSnapshot {
        path: dir.to_path_buf(),
        entries,
        completeness,
    }
}

#[derive(Debug, Clone)]
struct CachedSnapshot {
    snapshot: DirSnapshot,
    inserted_at: Instant,
    generation: u64,
}

#[derive(Debug, Clone, Copy)]
struct CachedExists {
    exists: bool,
    inserted_at: Instant,
    generation: u64,
}

enum WorkerMsg {
    ReadDir {
        dir: PathBuf,
        generation: u64,
        reply: mpsc::Sender<DirSnapshot>,
    },
    DirExists {
        dir: PathBuf,
        reply: mpsc::Sender<bool>,
    },
    IsExecutable {
        path: PathBuf,
        reply: mpsc::Sender<bool>,
    },
}

type BackendReadFn = Arc<dyn Fn(&Path) -> DirSnapshot + Send + Sync>;
type BackendExistsFn = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// Non-blocking TTL directory cache backed by a dedicated worker thread.
pub struct AsyncDirCache {
    ttl: Duration,
    generation: Arc<AtomicU64>,
    cache: Arc<Mutex<HashMap<PathBuf, CachedSnapshot>>>,
    exists_cache: Arc<Mutex<HashMap<PathBuf, CachedExists>>>,
    exec_cache: Arc<Mutex<HashMap<PathBuf, CachedExists>>>,
    worker_tx: Mutex<Option<mpsc::Sender<WorkerMsg>>>,
    worker_busy: Arc<AtomicU64>,
    active_workers: Arc<AtomicU64>,
    backend_read: BackendReadFn,
    backend_exists: BackendExistsFn,
    backend_exec: BackendExistsFn,
}

impl std::fmt::Debug for AsyncDirCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncDirCache")
            .field("ttl", &self.ttl)
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Default for AsyncDirCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncDirCache {
    /// Creates an async cache backed by the local filesystem with default TTL.
    #[must_use]
    pub fn new() -> Self {
        Self::with_backends(
            DEFAULT_CACHE_TTL,
            Arc::new(|dir| read_dir_bounded(dir, MAX_DIR_ENTRIES)),
            Arc::new(Path::is_dir),
            Arc::new(is_path_executable),
        )
    }

    /// Creates an async cache with custom TTL and I/O backends (for testing).
    #[must_use]
    pub fn with_backends(
        ttl: Duration,
        backend_read: BackendReadFn,
        backend_exists: BackendExistsFn,
        backend_exec: BackendExistsFn,
    ) -> Self {
        let generation = Arc::new(AtomicU64::new(1));
        let worker_busy = Arc::new(AtomicU64::new(0));
        let active_workers = Arc::new(AtomicU64::new(0));
        let tx = spawn_worker(
            Arc::clone(&generation),
            Arc::clone(&worker_busy),
            Arc::clone(&active_workers),
            Arc::clone(&backend_read),
            Arc::clone(&backend_exists),
            Arc::clone(&backend_exec),
        );

        Self {
            ttl,
            generation,
            cache: Arc::new(Mutex::new(HashMap::new())),
            exists_cache: Arc::new(Mutex::new(HashMap::new())),
            exec_cache: Arc::new(Mutex::new(HashMap::new())),
            worker_tx: Mutex::new(Some(tx)),
            worker_busy,
            active_workers,
            backend_read,
            backend_exists,
            backend_exec,
        }
    }

    /// Invalidates all cached snapshots (e.g. after a command executes).
    pub fn invalidate_all(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.cache.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.exists_cache.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.exec_cache.lock() {
            guard.clear();
        }
    }

    /// Returns a [`DirReader`] view bounded by `timeout`.
    #[must_use]
    pub const fn reader_with_timeout(&self, timeout: Duration) -> TimeoutDirReader<'_> {
        TimeoutDirReader {
            cache: self,
            timeout,
        }
    }

    /// Reads `dir` from cache or background worker within `timeout`.
    ///
    /// On timeout, caches and returns `Incomplete(Timeout)` so hung mounts
    /// never block subsequent keystrokes.
    #[must_use]
    pub fn read_dir_with_timeout(&self, dir: &Path, timeout: Duration) -> DirSnapshot {
        let gen = self.generation.load(Ordering::SeqCst);
        let now = Instant::now();

        if let Ok(guard) = self.cache.lock() {
            if let Some(entry) = guard.get(dir) {
                if entry.generation == gen && now.duration_since(entry.inserted_at) <= self.ttl {
                    return entry.snapshot.clone();
                }
            }
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        if !self.dispatch(WorkerMsg::ReadDir {
            dir: dir.to_path_buf(),
            generation: gen,
            reply: reply_tx,
        }) {
            return DirSnapshot {
                path: dir.to_path_buf(),
                entries: Vec::new(),
                completeness: SnapshotCompleteness::Incomplete(IncompleteReason::Timeout),
            };
        }

        if let Ok(snapshot) = reply_rx.recv_timeout(timeout) {
            if self.generation.load(Ordering::SeqCst) == gen {
                if let Ok(mut guard) = self.cache.lock() {
                    guard.insert(
                        dir.to_path_buf(),
                        CachedSnapshot {
                            snapshot: snapshot.clone(),
                            inserted_at: Instant::now(),
                            generation: gen,
                        },
                    );
                }
            }
            snapshot
        } else {
            let timeout_snapshot = DirSnapshot {
                path: dir.to_path_buf(),
                entries: Vec::new(),
                completeness: SnapshotCompleteness::Incomplete(IncompleteReason::Timeout),
            };
            if self.generation.load(Ordering::SeqCst) == gen {
                if let Ok(mut guard) = self.cache.lock() {
                    guard.insert(
                        dir.to_path_buf(),
                        CachedSnapshot {
                            snapshot: timeout_snapshot.clone(),
                            inserted_at: Instant::now(),
                            generation: gen,
                        },
                    );
                }
            }
            timeout_snapshot
        }
    }

    /// Checks whether `dir` exists within `timeout`, returning `false` on timeout.
    #[must_use]
    pub fn dir_exists_with_timeout(&self, dir: &Path, timeout: Duration) -> bool {
        let gen = self.generation.load(Ordering::SeqCst);
        let now = Instant::now();

        if let Ok(guard) = self.cache.lock() {
            if let Some(entry) = guard.get(dir) {
                if entry.generation == gen && now.duration_since(entry.inserted_at) <= self.ttl {
                    return !matches!(
                        entry.snapshot.completeness,
                        SnapshotCompleteness::Incomplete(
                            IncompleteReason::IoError | IncompleteReason::Timeout
                        )
                    );
                }
            }
        }

        if let Ok(guard) = self.exists_cache.lock() {
            if let Some(entry) = guard.get(dir) {
                if entry.generation == gen && now.duration_since(entry.inserted_at) <= self.ttl {
                    return entry.exists;
                }
            }
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        if !self.dispatch(WorkerMsg::DirExists {
            dir: dir.to_path_buf(),
            reply: reply_tx,
        }) {
            return false;
        }

        let exists = reply_rx.recv_timeout(timeout).unwrap_or(false);
        if self.generation.load(Ordering::SeqCst) == gen {
            if let Ok(mut guard) = self.exists_cache.lock() {
                guard.insert(
                    dir.to_path_buf(),
                    CachedExists {
                        exists,
                        inserted_at: Instant::now(),
                        generation: gen,
                    },
                );
            }
        }
        exists
    }

    /// Checks whether `path` is an executable regular file within `timeout`,
    /// returning `false` on timeout.
    #[must_use]
    pub fn is_executable_with_timeout(&self, path: &Path, timeout: Duration) -> bool {
        let gen = self.generation.load(Ordering::SeqCst);
        let now = Instant::now();

        if let Ok(guard) = self.exec_cache.lock() {
            if let Some(entry) = guard.get(path) {
                if entry.generation == gen && now.duration_since(entry.inserted_at) <= self.ttl {
                    return entry.exists;
                }
            }
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        if !self.dispatch(WorkerMsg::IsExecutable {
            path: path.to_path_buf(),
            reply: reply_tx,
        }) {
            return false;
        }

        let is_exec = reply_rx.recv_timeout(timeout).unwrap_or(false);
        if self.generation.load(Ordering::SeqCst) == gen {
            if let Ok(mut guard) = self.exec_cache.lock() {
                guard.insert(
                    path.to_path_buf(),
                    CachedExists {
                        exists: is_exec,
                        inserted_at: Instant::now(),
                        generation: gen,
                    },
                );
            }
        }
        is_exec
    }

    fn dispatch(&self, msg: WorkerMsg) -> bool {
        let Ok(mut tx_guard) = self.worker_tx.lock() else {
            return false;
        };

        // If the current worker is blocked on a hung mount, rotate in a fresh worker
        // (up to MAX_STUCK_WORKERS) so local paths never stall behind hung NFS mounts.
        if self.worker_busy.load(Ordering::SeqCst) > 0
            && self.active_workers.load(Ordering::SeqCst) < MAX_STUCK_WORKERS as u64
        {
            let new_tx = spawn_worker(
                Arc::clone(&self.generation),
                Arc::clone(&self.worker_busy),
                Arc::clone(&self.active_workers),
                Arc::clone(&self.backend_read),
                Arc::clone(&self.backend_exists),
                Arc::clone(&self.backend_exec),
            );
            *tx_guard = Some(new_tx);
        }

        if let Some(tx) = tx_guard.as_ref() {
            if tx.send(msg).is_ok() {
                return true;
            }
        }
        false
    }
}

fn spawn_worker(
    generation: Arc<AtomicU64>,
    worker_busy: Arc<AtomicU64>,
    active_workers: Arc<AtomicU64>,
    backend_read: BackendReadFn,
    backend_exists: BackendExistsFn,
    backend_exec: BackendExistsFn,
) -> mpsc::Sender<WorkerMsg> {
    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    active_workers.fetch_add(1, Ordering::SeqCst);

    thread::spawn(move || {
        while let Ok(msg) = rx.recv() {
            worker_busy.fetch_add(1, Ordering::SeqCst);
            match msg {
                WorkerMsg::ReadDir {
                    dir,
                    generation: req_gen,
                    reply,
                } => {
                    if generation.load(Ordering::SeqCst) == req_gen {
                        let snap = backend_read(&dir);
                        let _ = reply.send(snap);
                    }
                }
                WorkerMsg::DirExists { dir, reply } => {
                    let exists = backend_exists(&dir);
                    let _ = reply.send(exists);
                }
                WorkerMsg::IsExecutable { path, reply } => {
                    let is_exec = backend_exec(&path);
                    let _ = reply.send(is_exec);
                }
            }
            worker_busy.fetch_sub(1, Ordering::SeqCst);
        }
        active_workers.fetch_sub(1, Ordering::SeqCst);
    });

    tx
}

/// Scoped [`DirReader`] adapter applying a fixed latency budget on [`AsyncDirCache`].
#[derive(Debug, Clone, Copy)]
pub struct TimeoutDirReader<'a> {
    cache: &'a AsyncDirCache,
    timeout: Duration,
}

impl DirReader for TimeoutDirReader<'_> {
    fn read_dir(&self, dir: &Path) -> DirSnapshot {
        self.cache.read_dir_with_timeout(dir, self.timeout)
    }

    fn dir_exists(&self, dir: &Path) -> bool {
        self.cache.dir_exists_with_timeout(dir, self.timeout)
    }

    fn is_executable_file(&self, path: &Path) -> bool {
        self.cache.is_executable_with_timeout(path, self.timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_timeout_without_blocking_and_respects_ttl_and_invalidation() {
        let calls = Arc::new(AtomicU64::new(0));
        let calls_ref = Arc::clone(&calls);

        let cache = AsyncDirCache::with_backends(
            Duration::from_secs(2),
            Arc::new(move |dir| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                if dir == Path::new("/mnt/hung") {
                    thread::sleep(Duration::from_millis(120));
                }
                DirSnapshot {
                    path: dir.to_path_buf(),
                    entries: vec![DirEntryMeta {
                        name: "repos".to_string(),
                        is_dir: true,
                    }],
                    completeness: SnapshotCompleteness::Complete,
                }
            }),
            Arc::new(|_| true),
            Arc::new(|_| true),
        );

        let start = Instant::now();
        let hung = cache.read_dir_with_timeout(Path::new("/mnt/hung"), Duration::from_millis(25));
        assert!(start.elapsed() < Duration::from_millis(100));
        assert_eq!(
            hung.completeness,
            SnapshotCompleteness::Incomplete(IncompleteReason::Timeout)
        );

        // Even while `/mnt/hung` worker is busy, `/opt/fast` completes immediately via rotated worker.
        let fast = cache.read_dir_with_timeout(Path::new("/opt/fast"), Duration::from_millis(100));
        assert_eq!(fast.completeness, SnapshotCompleteness::Complete);
        let calls_before_cache_hit = calls.load(Ordering::SeqCst);

        // Second read hits TTL cache without invoking backend.
        let fast_cached =
            cache.read_dir_with_timeout(Path::new("/opt/fast"), Duration::from_millis(20));
        assert_eq!(fast_cached.completeness, SnapshotCompleteness::Complete);
        assert_eq!(calls.load(Ordering::SeqCst), calls_before_cache_hit);

        // Invalidation clears cache and triggers fresh read.
        cache.invalidate_all();
        let _ = cache.read_dir_with_timeout(Path::new("/opt/fast"), Duration::from_millis(100));
        assert!(calls.load(Ordering::SeqCst) > calls_before_cache_hit);
    }
}
