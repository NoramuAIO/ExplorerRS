//! Search coordinator with generation-based stale-keystroke cancellation and backend routing.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Sender, unbounded};
use explorer_fs::ExtInterner;
use parking_lot::{Mutex, RwLock};

use crate::{
    HotMemoryIndexBackend, ParallelWin32Backend, SearchBackend, SearchError, SearchHit,
    SearchStats, parse_query,
};

/// Handle to an active or completed search issued by [`SearchCoordinator::start_search`].
#[derive(Debug)]
pub struct SearchHandle {
    generation: u64,
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<SearchStats, SearchError>>>,
}

impl SearchHandle {
    /// Returns the monotonically increasing generation number assigned to this search.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns `true` if cancellation has been requested for this search generation.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// Requests cancellation of this search generation.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// Returns a shared handle to this search generation's cancellation token.
    #[must_use]
    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// Waits for the background search worker to finish and returns its [`SearchStats`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError`] if the underlying backend failed or the worker panicked.
    pub fn wait(mut self) -> Result<SearchStats, SearchError> {
        let Some(handle) = self.worker.take() else {
            return Ok(SearchStats {
                cancelled: self.is_cancelled(),
                ..SearchStats::default()
            });
        };

        match handle.join() {
            Ok(result) => result,
            Err(_) => Err(SearchError::Cancelled),
        }
    }
}

/// Coordinates hybrid search routing across priority backends, [`HotMemoryIndexBackend`], and
/// [`ParallelWin32Backend`], cancelling any prior in-flight search when a new keystroke arrives.
pub struct SearchCoordinator {
    hot_index: Arc<HotMemoryIndexBackend>,
    fallback: Arc<ParallelWin32Backend>,
    priority_backends: RwLock<Vec<Arc<dyn SearchBackend>>>,
    generation: AtomicU64,
    active_cancel: Mutex<Option<Arc<AtomicBool>>>,
    indexer_tx: Mutex<Option<Sender<PathBuf>>>,
    indexer_thread: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for SearchCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchCoordinator")
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .field(
                "priority_backends_count",
                &self.priority_backends.read().len(),
            )
            .finish_non_exhaustive()
    }
}

impl SearchCoordinator {
    /// Creates a new [`SearchCoordinator`] with a lazy [`HotMemoryIndexBackend`] capped at
    /// `index_max_bytes` and a bounded [`ParallelWin32Backend`] fallback.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::ThreadPool`] if the fallback parallel search pool cannot be
    /// initialized.
    pub fn new(interner: Arc<ExtInterner>, index_max_bytes: usize) -> Result<Self, SearchError> {
        let hot_index = Arc::new(HotMemoryIndexBackend::new(
            Arc::clone(&interner),
            index_max_bytes,
        ));
        let fallback = Arc::new(ParallelWin32Backend::new(interner, 8)?);

        Ok(Self {
            hot_index,
            fallback,
            priority_backends: RwLock::new(Vec::new()),
            generation: AtomicU64::new(0),
            active_cancel: Mutex::new(None),
            indexer_tx: Mutex::new(None),
            indexer_thread: Mutex::new(None),
        })
    }

    /// Registers a high-priority [`SearchBackend`] (such as an external MFT/Everything index)
    /// checked before [`HotMemoryIndexBackend`] and [`ParallelWin32Backend`].
    pub fn register_priority_backend(&self, backend: Arc<dyn SearchBackend>) {
        self.priority_backends.write().push(backend);
    }

    /// Returns a reference to the coordinator's lazy [`HotMemoryIndexBackend`].
    #[must_use]
    pub const fn hot_index(&self) -> &Arc<HotMemoryIndexBackend> {
        &self.hot_index
    }

    /// Cancels any previous in-flight search generation and starts a new search for `query_str`
    /// under `root`, streaming [`SearchHit`] items into `sink`.
    pub fn start_search(
        &self,
        query_str: &str,
        root: &Path,
        sink: Sender<SearchHit>,
    ) -> SearchHandle {
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut prev_guard = self.active_cancel.lock();
            if let Some(prev) = prev_guard.replace(Arc::clone(&cancel)) {
                prev.store(true, Ordering::Release);
            }
        }
        self.spawn_search(query_str, root, sink, cancel)
    }

    /// Starts a search for `query_str` under `root` using a caller-owned cancellation token
    /// `cancel`, streaming [`SearchHit`] items into `sink`.
    ///
    /// Unlike [`Self::start_search`], this does not cancel other callers' searches, making it
    /// safe for independent windows sharing one [`SearchCoordinator`].
    pub fn start_search_with_cancel(
        &self,
        query_str: &str,
        root: &Path,
        sink: Sender<SearchHit>,
        cancel: Arc<AtomicBool>,
    ) -> SearchHandle {
        self.spawn_search(query_str, root, sink, cancel)
    }

    fn spawn_search(
        &self,
        query_str: &str,
        root: &Path,
        sink: Sender<SearchHit>,
        cancel: Arc<AtomicBool>,
    ) -> SearchHandle {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_nanos()).ok())
            .unwrap_or(0);
        let parsed = parse_query(query_str, now_ns);
        let backend = self.select_backend(root);
        let root_buf = root.to_path_buf();
        let worker_cancel = Arc::clone(&cancel);

        let worker = match thread::Builder::new()
            .name(format!("explorer-search-gen-{generation}"))
            .spawn(move || backend.search(&parsed, &root_buf, &worker_cancel, &sink))
        {
            Ok(handle) => Some(handle),
            Err(err) => {
                tracing::warn!(?err, generation, "failed to spawn search worker thread");
                None
            }
        };

        SearchHandle {
            generation,
            cancel,
            worker,
        }
    }

    /// Cancels any currently active in-flight search without starting a new one.
    pub fn cancel_active(&self) {
        if let Some(active) = self.active_cancel.lock().take() {
            active.store(true, Ordering::Release);
        }
    }

    /// Notifies the coordinator that the user navigated to `root`, lazily queuing it for
    /// background hot-index caching (or refreshing its LRU timestamp if already cached).
    pub fn notify_visited(&self, root: &Path) {
        if self.hot_index.touch_root(root) {
            return;
        }
        let tx = self.ensure_indexer_worker();
        let _ = tx.send(root.to_path_buf());
    }

    fn select_backend(&self, root: &Path) -> Arc<dyn SearchBackend> {
        {
            let guard = self.priority_backends.read();
            for backend in guard.iter() {
                if backend.supports_scope(root) {
                    return Arc::clone(backend);
                }
            }
        }

        if self.hot_index.supports_scope(root) {
            return Arc::clone(&self.hot_index) as Arc<dyn SearchBackend>;
        }

        Arc::clone(&self.fallback) as Arc<dyn SearchBackend>
    }

    fn ensure_indexer_worker(&self) -> Sender<PathBuf> {
        let mut tx_guard = self.indexer_tx.lock();
        if let Some(existing) = tx_guard.as_ref() {
            return existing.clone();
        }

        let (tx, rx) = unbounded::<PathBuf>();
        *tx_guard = Some(tx.clone());

        let hot_index = Arc::clone(&self.hot_index);
        if let Ok(handle) = thread::Builder::new()
            .name("explorer-hot-index-worker".to_owned())
            .spawn(move || {
                while let Ok(root) = rx.recv() {
                    if !hot_index.touch_root(&root) {
                        let _ = hot_index.index_root(&root);
                    }
                }
            })
        {
            *self.indexer_thread.lock() = Some(handle);
        }

        tx
    }
}

impl Drop for SearchCoordinator {
    fn drop(&mut self) {
        if let Some(active) = self.active_cancel.lock().take() {
            active.store(true, Ordering::Release);
        }
        drop(self.indexer_tx.lock().take());
        if let Some(handle) = self.indexer_thread.lock().take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ParsedQuery;
    use explorer_fs::EntryFlags;

    struct StubPriorityBackend {
        scope_root: PathBuf,
    }

    impl SearchBackend for StubPriorityBackend {
        fn name(&self) -> &'static str {
            "stub-priority"
        }

        fn supports_scope(&self, root: &Path) -> bool {
            root == self.scope_root
        }

        fn search(
            &self,
            _query: &ParsedQuery,
            root: &Path,
            _cancel: &AtomicBool,
            sink: &Sender<SearchHit>,
        ) -> Result<SearchStats, SearchError> {
            let _ = sink.send(SearchHit {
                path: root.join("priority_hit.txt"),
                name: compact_str::CompactString::new("priority_hit.txt"),
                size: 1,
                modified_ns: 0,
                flags: EntryFlags::EMPTY,
                score: 999,
            });
            Ok(SearchStats {
                scanned: 1,
                matched: 1,
                elapsed_ms: 0,
                cancelled: false,
            })
        }
    }

    #[test]
    fn priority_backend_takes_precedence_over_hot_index_and_fallback() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("tempdir");
        };
        let interner = Arc::new(ExtInterner::new());
        let Ok(coord) = SearchCoordinator::new(interner, 1024 * 1024) else {
            panic!("coordinator");
        };
        coord.register_priority_backend(Arc::new(StubPriorityBackend {
            scope_root: dir.path().to_path_buf(),
        }));

        let (tx, rx) = unbounded();
        let handle = coord.start_search("anything", dir.path(), tx);
        let Ok(stats) = handle.wait() else {
            panic!("wait");
        };
        assert_eq!(stats.matched, 1);
        let hits: Vec<SearchHit> = rx.iter().collect();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name.as_str(), "priority_hit.txt");
    }

    #[test]
    fn notify_visited_lazily_indexes_directory() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("tempdir");
        };
        assert!(
            std::fs::write(dir.path().join("visited_doc.txt"), b"ok").is_ok(),
            "write"
        );

        let interner = Arc::new(ExtInterner::new());
        let Ok(coord) = SearchCoordinator::new(interner, 1024 * 1024) else {
            panic!("coordinator");
        };
        assert_eq!(coord.hot_index().estimated_bytes(), 0);

        coord.notify_visited(dir.path());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !coord.hot_index().supports_scope(dir.path()) {
            assert!(
                std::time::Instant::now() < deadline,
                "lazy indexing timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(coord.hot_index().estimated_bytes() > 0);
    }

    #[test]
    fn cancel_active_sets_in_flight_handle_cancelled() {
        struct BlockingBackend;

        impl SearchBackend for BlockingBackend {
            fn name(&self) -> &'static str {
                "blocking"
            }

            fn supports_scope(&self, _root: &Path) -> bool {
                true
            }

            fn search(
                &self,
                _query: &ParsedQuery,
                _root: &Path,
                cancel: &AtomicBool,
                _sink: &Sender<SearchHit>,
            ) -> Result<SearchStats, SearchError> {
                while !cancel.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Ok(SearchStats {
                    cancelled: true,
                    ..SearchStats::default()
                })
            }
        }

        let interner = Arc::new(ExtInterner::new());
        let Ok(coord) = SearchCoordinator::new(interner, 1024 * 1024) else {
            panic!("coordinator");
        };
        coord.register_priority_backend(Arc::new(BlockingBackend));

        let (tx, _rx) = unbounded();
        let handle = coord.start_search("anything", Path::new(r"C:\"), tx);
        assert!(!handle.is_cancelled());

        coord.cancel_active();
        assert!(handle.is_cancelled());

        let Ok(stats) = handle.wait() else {
            panic!("wait");
        };
        assert!(stats.cancelled);
    }
}
