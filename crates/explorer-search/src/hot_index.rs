//! Lazy, byte-capped, live-updated in-memory hot search index.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{SendTimeoutError, Sender, unbounded};
use explorer_fs::{
    DirWatcher, EntryFlags, ExtId, ExtInterner, FileEntry, ReadOptions, WatchEvent,
    stream_directory,
};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use parking_lot::{Mutex, RwLock};

use crate::{
    FileKind, ParsedQuery, SearchBackend, SearchError, SearchHit, SearchStats, fold_search_text,
    should_descend,
};

/// Default RAM budget for [`HotMemoryIndexBackend`] (8 MiB).
pub const DEFAULT_HOT_INDEX_MAX_BYTES: usize = 8 * 1024 * 1024;

const WATCH_DEBOUNCE: Duration = Duration::from_millis(50);
const SINK_SEND_POLL_INTERVAL: Duration = Duration::from_millis(10);
const CANCEL_CHECK_STRIDE: usize = 1024;

#[derive(Debug, Clone, Copy)]
struct CompactRecord {
    rel_path_off: u32,
    rel_path_len: u16,
    folded_off: u32,
    folded_len: u16,
    name_offset_in_rel: u16,
    ext_id: ExtId,
    flags: EntryFlags,
    deleted: bool,
    size: u64,
    modified_ns: i64,
}

#[derive(Debug)]
struct SubtreeIndex {
    root: PathBuf,
    last_used: Instant,
    string_arena: String,
    records: Vec<CompactRecord>,
    deleted_count: usize,
    approx_bytes: usize,
}

struct RecordInput<'a> {
    rel_path: &'a str,
    name: &'a str,
    folded_name: &'a str,
    ext_id: ExtId,
    flags: EntryFlags,
    size: u64,
    modified_ns: i64,
}

impl SubtreeIndex {
    fn new(root: PathBuf) -> Self {
        let approx_bytes = size_of::<Self>() + root.as_os_str().len();
        Self {
            root,
            last_used: Instant::now(),
            string_arena: String::new(),
            records: Vec::new(),
            deleted_count: 0,
            approx_bytes,
        }
    }

    fn recalculate_bytes(&mut self) -> usize {
        self.approx_bytes = size_of::<Self>()
            + self.root.as_os_str().len()
            + self.string_arena.capacity()
            + self.records.capacity() * size_of::<CompactRecord>();
        self.approx_bytes
    }

    fn push_record(&mut self, input: &RecordInput<'_>) -> Option<u32> {
        let prev_arena_cap = self.string_arena.capacity();
        let prev_records_cap = self.records.capacity();

        let rel_path_off = u32::try_from(self.string_arena.len()).ok()?;
        let rel_path_len = u16::try_from(input.rel_path.len()).ok()?;
        self.string_arena.push_str(input.rel_path);

        let folded_off = u32::try_from(self.string_arena.len()).ok()?;
        let folded_len = u16::try_from(input.folded_name.len()).ok()?;
        self.string_arena.push_str(input.folded_name);

        let name_offset = input.rel_path.len().saturating_sub(input.name.len());
        let name_offset_in_rel = u16::try_from(name_offset).ok()?;
        let idx = u32::try_from(self.records.len()).ok()?;

        self.records.push(CompactRecord {
            rel_path_off,
            rel_path_len,
            folded_off,
            folded_len,
            name_offset_in_rel,
            ext_id: input.ext_id,
            flags: input.flags,
            deleted: false,
            size: input.size,
            modified_ns: input.modified_ns,
        });

        let arena_delta = self.string_arena.capacity().saturating_sub(prev_arena_cap);
        let records_delta = self
            .records
            .capacity()
            .saturating_sub(prev_records_cap)
            .saturating_mul(size_of::<CompactRecord>());
        self.approx_bytes = self
            .approx_bytes
            .saturating_add(arena_delta)
            .saturating_add(records_delta);
        Some(idx)
    }

    fn record_rel_path(&self, rec: &CompactRecord) -> &str {
        let start = rec.rel_path_off as usize;
        let end = start + usize::from(rec.rel_path_len);
        &self.string_arena[start..end]
    }

    fn record_name(&self, rec: &CompactRecord) -> &str {
        let rel = self.record_rel_path(rec);
        &rel[usize::from(rec.name_offset_in_rel)..]
    }

    fn record_folded_name(&self, rec: &CompactRecord) -> &str {
        let start = rec.folded_off as usize;
        let end = start + usize::from(rec.folded_len);
        &self.string_arena[start..end]
    }

    fn mark_deleted(&mut self, rel_path: &str) {
        let mut target_idx = None;
        for (idx, rec) in self.records.iter().enumerate() {
            if !rec.deleted && self.record_rel_path(rec) == rel_path {
                target_idx = Some(idx);
                break;
            }
        }
        if let Some(idx) = target_idx {
            self.records[idx].deleted = true;
            self.deleted_count += 1;
        }
    }

    fn compact_if_needed(&mut self) {
        if self.deleted_count == 0 || self.deleted_count.saturating_mul(4) < self.records.len() {
            return;
        }

        let mut new_arena = String::with_capacity(self.string_arena.len());
        let mut new_records =
            Vec::with_capacity(self.records.len().saturating_sub(self.deleted_count));

        for rec in &self.records {
            if rec.deleted {
                continue;
            }
            let rel_path = self.record_rel_path(rec);
            let folded = self.record_folded_name(rec);

            let Ok(rel_path_off) = u32::try_from(new_arena.len()) else {
                continue;
            };
            new_arena.push_str(rel_path);

            let Ok(folded_off) = u32::try_from(new_arena.len()) else {
                continue;
            };
            new_arena.push_str(folded);

            new_records.push(CompactRecord {
                rel_path_off,
                rel_path_len: rec.rel_path_len,
                folded_off,
                folded_len: rec.folded_len,
                name_offset_in_rel: rec.name_offset_in_rel,
                ext_id: rec.ext_id,
                flags: rec.flags,
                deleted: false,
                size: rec.size,
                modified_ns: rec.modified_ns,
            });
        }

        new_arena.shrink_to_fit();
        new_records.shrink_to_fit();
        self.string_arena = new_arena;
        self.records = new_records;
        self.deleted_count = 0;
        let _ = self.recalculate_bytes();
    }

    fn active_count(&self) -> usize {
        self.records.iter().filter(|rec| !rec.deleted).count()
    }
}

/// Lazy, byte-capped, live-updated in-memory search backend.
///
/// On construction, zero directories are indexed (`estimated_bytes() == 0`). Subtrees are indexed
/// only when [`HotMemoryIndexBackend::index_root`] is called, and total heap usage is strictly
/// bounded by `max_bytes` via LRU subtree eviction.
#[derive(Debug)]
pub struct HotMemoryIndexBackend {
    interner: Arc<ExtInterner>,
    max_bytes: usize,
    subtrees: Arc<RwLock<Vec<SubtreeIndex>>>,
    watchers: Arc<Mutex<HashMap<PathBuf, DirWatcher>>>,
    watch_tx: Mutex<Option<Sender<WatchEvent>>>,
    watch_thread: Mutex<Option<JoinHandle<()>>>,
}

impl HotMemoryIndexBackend {
    /// Creates a new empty [`HotMemoryIndexBackend`] with the given RAM ceiling in bytes.
    ///
    /// No background indexing or filesystem scanning occurs until
    /// [`HotMemoryIndexBackend::index_root`] is called.
    #[must_use]
    pub fn new(interner: Arc<ExtInterner>, max_bytes: usize) -> Self {
        Self {
            interner,
            max_bytes,
            subtrees: Arc::new(RwLock::new(Vec::new())),
            watchers: Arc::new(Mutex::new(HashMap::new())),
            watch_tx: Mutex::new(None),
            watch_thread: Mutex::new(None),
        }
    }

    /// Returns the estimated heap memory currently consumed by all indexed subtrees in bytes.
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        self.subtrees
            .read()
            .iter()
            .map(|subtree| subtree.approx_bytes)
            .sum()
    }

    /// Evicts the least-recently-used subtree from the hot index.
    ///
    /// Returns `true` if a subtree was evicted, or `false` if the index was already empty.
    pub fn evict_lru_subtree(&self) -> bool {
        let evicted_root = {
            let mut guard = self.subtrees.write();
            let Some((oldest_idx, _)) = guard
                .iter()
                .enumerate()
                .min_by_key(|(_, subtree)| subtree.last_used)
            else {
                return false;
            };
            let removed = guard.swap_remove(oldest_idx);
            removed.root
        };

        let _ = self.watchers.lock().remove(&evicted_root);
        true
    }

    /// Touches `root` if it is already indexed, updating its LRU timestamp.
    ///
    /// Returns `true` if `root` was found in the hot index.
    #[must_use]
    pub fn touch_root(&self, root: &Path) -> bool {
        let mut guard = self.subtrees.write();
        if let Some(subtree) = guard.iter_mut().find(|s| s.root == root) {
            subtree.last_used = Instant::now();
            return true;
        }
        false
    }

    /// Lazily indexes `root` into hot memory, skipping reparse/symlink directories and respecting
    /// `max_bytes`.
    ///
    /// If `root` alone exceeds `max_bytes`, indexing stops gracefully, `root` is not retained in
    /// the hot index (falling back to [`crate::ParallelWin32Backend`]), and `Ok(0)` is returned.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Io`] if `root` does not exist or is not a directory.
    pub fn index_root(&self, root: &Path) -> Result<usize, SearchError> {
        let metadata = std::fs::metadata(root).map_err(|source| SearchError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        if !metadata.is_dir() {
            return Err(SearchError::Io {
                path: root.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "index root is not a directory",
                ),
            });
        }

        if self.max_bytes == 0 {
            return Ok(0);
        }

        let Some(subtree) = build_subtree_index(root, &self.interner, self.max_bytes)? else {
            // Subtree exceeded `max_bytes`; remove any stale copy and let fallback handle it.
            self.remove_root(root);
            return Ok(0);
        };

        let count = subtree.active_count();
        self.insert_subtree(subtree);
        self.start_watcher_for(root);
        Ok(count)
    }

    /// Populates `count` synthetic records under `root` for benchmarking or testing without
    /// touching the filesystem.
    ///
    /// Returns the number of records inserted, or `0` if the synthetic subtree exceeds `max_bytes`.
    pub fn insert_synthetic_records(&self, root: &Path, count: usize) -> usize {
        let mut subtree = SubtreeIndex::new(root.to_path_buf());
        let rs_ext = self.interner.intern("rs");
        let txt_ext = self.interner.intern("txt");

        for idx in 0..count {
            let (name, ext_id) = if idx % 10 == 0 {
                (format!("src/module_{idx}/report_final_{idx}.rs"), rs_ext)
            } else {
                (format!("docs/notes/entry_{idx}.txt"), txt_ext)
            };
            let file_name = name.rsplit('/').next().unwrap_or(&name);
            let folded = fold_search_text(file_name);
            if subtree
                .push_record(&RecordInput {
                    rel_path: &name,
                    name: file_name,
                    folded_name: &folded,
                    ext_id,
                    flags: EntryFlags::EMPTY,
                    size: 1024,
                    modified_ns: 0,
                })
                .is_none()
            {
                return 0;
            }
            if subtree.approx_bytes > self.max_bytes {
                return 0;
            }
        }

        let inserted = subtree.active_count();
        self.insert_subtree(subtree);
        inserted
    }

    fn remove_root(&self, root: &Path) {
        {
            let mut guard = self.subtrees.write();
            guard.retain(|s| s.root != root);
        }
        let _ = self.watchers.lock().remove(root);
    }

    fn insert_subtree(&self, mut subtree: SubtreeIndex) {
        subtree.last_used = Instant::now();
        let needed = subtree.approx_bytes;
        let mut evicted_roots = Vec::new();

        {
            let mut guard = self.subtrees.write();
            guard.retain(|s| s.root != subtree.root);

            if needed > self.max_bytes {
                evicted_roots.push(subtree.root);
            } else {
                let mut total: usize = guard.iter().map(|s| s.approx_bytes).sum();
                while total.saturating_add(needed) > self.max_bytes {
                    let Some((oldest_idx, _)) =
                        guard.iter().enumerate().min_by_key(|(_, s)| s.last_used)
                    else {
                        break;
                    };
                    let removed = guard.swap_remove(oldest_idx);
                    total = total.saturating_sub(removed.approx_bytes);
                    evicted_roots.push(removed.root);
                }

                if total.saturating_add(needed) <= self.max_bytes {
                    guard.push(subtree);
                }
            }
        }

        if !evicted_roots.is_empty() {
            let mut watchers = self.watchers.lock();
            for evicted in evicted_roots {
                let _ = watchers.remove(&evicted);
            }
        }
    }

    fn start_watcher_for(&self, root: &Path) {
        let watch_tx = self.ensure_watch_dispatcher();
        let mut watchers = self.watchers.lock();
        if watchers.contains_key(root) {
            return;
        }
        if let Ok(watcher) =
            DirWatcher::start_recursive(root.to_path_buf(), WATCH_DEBOUNCE, watch_tx)
        {
            watchers.insert(root.to_path_buf(), watcher);
        }
    }

    fn ensure_watch_dispatcher(&self) -> Sender<WatchEvent> {
        let mut tx_guard = self.watch_tx.lock();
        if let Some(existing) = tx_guard.as_ref() {
            return existing.clone();
        }

        let (tx, rx) = unbounded::<WatchEvent>();
        *tx_guard = Some(tx.clone());

        let subtrees = Arc::clone(&self.subtrees);
        let watchers = Arc::clone(&self.watchers);
        let interner = Arc::clone(&self.interner);
        let max_bytes = self.max_bytes;

        if let Ok(handle) = thread::Builder::new()
            .name("explorer-hot-index-watcher".to_owned())
            .spawn(move || {
                while let Ok(event) = rx.recv() {
                    apply_watch_event(&subtrees, &watchers, &interner, max_bytes, event);
                }
            })
        {
            *self.watch_thread.lock() = Some(handle);
        }

        tx
    }
}

impl Drop for HotMemoryIndexBackend {
    fn drop(&mut self) {
        self.watchers.lock().clear();
        drop(self.watch_tx.lock().take());
        if let Some(handle) = self.watch_thread.lock().take() {
            let _ = handle.join();
        }
    }
}

impl SearchBackend for HotMemoryIndexBackend {
    fn name(&self) -> &'static str {
        "hot-memory-index"
    }

    fn supports_scope(&self, root: &Path) -> bool {
        let guard = self.subtrees.read();
        guard
            .iter()
            .any(|subtree| root == subtree.root || root.starts_with(&subtree.root))
    }

    fn search(
        &self,
        query: &ParsedQuery,
        root: &Path,
        cancel: &AtomicBool,
        sink: &Sender<SearchHit>,
    ) -> Result<SearchStats, SearchError> {
        let started = Instant::now();
        if cancel.load(Ordering::Relaxed) {
            return Ok(SearchStats {
                scanned: 0,
                matched: 0,
                elapsed_ms: 0,
                cancelled: true,
            });
        }

        // Touch LRU timestamp briefly before acquiring the read lock.
        {
            let mut write_guard = self.subtrees.write();
            if let Some(subtree) = find_matching_subtree_mut(&mut write_guard, root) {
                subtree.last_used = Instant::now();
            } else {
                return Err(SearchError::Io {
                    path: root.to_path_buf(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "root is not in hot memory index",
                    ),
                });
            }
        }

        let guard = self.subtrees.read();
        let Some(subtree) = find_matching_subtree(&guard, root) else {
            return Err(SearchError::Io {
                path: root.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "root was evicted from hot memory index",
                ),
            });
        };

        let (scanned, hit_count, cancelled) =
            search_subtree(subtree, root, &self.interner, query, cancel, sink);

        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(SearchStats {
            scanned,
            matched: hit_count,
            elapsed_ms,
            cancelled,
        })
    }
}

fn search_subtree(
    subtree: &SubtreeIndex,
    root: &Path,
    interner: &ExtInterner,
    query: &ParsedQuery,
    cancel: &AtomicBool,
    sink: &Sender<SearchHit>,
) -> (usize, usize, bool) {
    let rel_prefix = root
        .strip_prefix(&subtree.root)
        .ok()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().replace('\\', "/"));

    let filter_exts = resolve_query_ext_ids(interner, query);
    let pattern = (!query.folded_text.is_empty()).then(|| {
        Pattern::parse(
            &query.folded_text,
            CaseMatching::Ignore,
            Normalization::Smart,
        )
    });

    let mut matcher = Matcher::new(Config::DEFAULT);
    let mut utf32_buf = Vec::with_capacity(256);
    let mut scanned = 0usize;
    let mut hit_count = 0usize;
    let mut cancelled = false;

    for (idx, rec) in subtree.records.iter().enumerate() {
        if idx % CANCEL_CHECK_STRIDE == 0 && cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        if rec.deleted {
            continue;
        }

        let rel_path = subtree.record_rel_path(rec);
        if let Some(prefix) = rel_prefix.as_deref()
            && !rel_path_matches_prefix(rel_path, prefix)
        {
            continue;
        }

        scanned += 1;

        if !matches_compact_filters(rec, &filter_exts, query) {
            continue;
        }

        let score = match pattern.as_ref() {
            None => 0,
            Some(pat) => {
                let folded = subtree.record_folded_name(rec);
                utf32_buf.clear();
                let haystack = Utf32Str::new(folded, &mut utf32_buf);
                let Some(val) = pat.score(haystack, &mut matcher) else {
                    continue;
                };
                val
            }
        };

        let hit = SearchHit {
            path: subtree.root.join(rel_path),
            name: CompactString::new(subtree.record_name(rec)),
            size: rec.size,
            modified_ns: rec.modified_ns,
            flags: rec.flags,
            score,
        };

        if !send_hit_cancellable(sink, hit, cancel) {
            cancelled = cancel.load(Ordering::Relaxed);
            break;
        }
        hit_count += 1;
    }

    (scanned, hit_count, cancelled)
}

fn find_matching_subtree<'a>(
    subtrees: &'a [SubtreeIndex],
    root: &Path,
) -> Option<&'a SubtreeIndex> {
    subtrees
        .iter()
        .filter(|s| root == s.root || root.starts_with(&s.root))
        .max_by_key(|s| s.root.as_os_str().len())
}

fn find_matching_subtree_mut<'a>(
    subtrees: &'a mut [SubtreeIndex],
    root: &Path,
) -> Option<&'a mut SubtreeIndex> {
    subtrees
        .iter_mut()
        .filter(|s| root == s.root || root.starts_with(&s.root))
        .max_by_key(|s| s.root.as_os_str().len())
}

fn rel_path_matches_prefix(rel_path: &str, prefix: &str) -> bool {
    if let Some(rest) = rel_path.strip_prefix(prefix) {
        rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\')
    } else {
        false
    }
}

struct PreResolvedFilters {
    kind_exts: Option<Vec<ExtId>>,
    query_exts: Vec<ExtId>,
    impossible: bool,
}

fn resolve_query_ext_ids(interner: &ExtInterner, query: &ParsedQuery) -> PreResolvedFilters {
    let mut impossible = false;

    let kind_exts = query.kind.and_then(|kind| {
        if kind == FileKind::Folder {
            None
        } else {
            let ids: Vec<ExtId> = kind
                .extensions()
                .iter()
                .map(|ext| interner.intern(ext))
                .collect();
            Some(ids)
        }
    });

    let query_exts: Vec<ExtId> = query
        .extensions
        .iter()
        .map(|ext| interner.intern(ext))
        .collect();

    if !query.extensions.is_empty() && query_exts.is_empty() {
        impossible = true;
    }

    PreResolvedFilters {
        kind_exts,
        query_exts,
        impossible,
    }
}

fn matches_compact_filters(
    rec: &CompactRecord,
    filters: &PreResolvedFilters,
    query: &ParsedQuery,
) -> bool {
    if filters.impossible {
        return false;
    }

    if let Some(kind) = query.kind {
        if kind == FileKind::Folder {
            if !rec.flags.is_dir() {
                return false;
            }
        } else {
            if rec.flags.is_dir() || rec.ext_id.is_none() {
                return false;
            }
            if let Some(kind_ids) = filters.kind_exts.as_ref()
                && !kind_ids.contains(&rec.ext_id)
            {
                return false;
            }
        }
    }

    if !filters.query_exts.is_empty() {
        if rec.flags.is_dir() || rec.ext_id.is_none() {
            return false;
        }
        if !filters.query_exts.contains(&rec.ext_id) {
            return false;
        }
    }

    if let Some(min_size) = query.min_size
        && rec.size < min_size
    {
        return false;
    }

    if let Some(max_size) = query.max_size
        && rec.size > max_size
    {
        return false;
    }

    if let Some(modified_after_ns) = query.modified_after_ns
        && rec.modified_ns < modified_after_ns
    {
        return false;
    }

    true
}

fn send_hit_cancellable(sink: &Sender<SearchHit>, hit: SearchHit, cancel: &AtomicBool) -> bool {
    let mut pending = hit;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        match sink.send_timeout(pending, SINK_SEND_POLL_INTERVAL) {
            Ok(()) => return true,
            Err(SendTimeoutError::Timeout(returned)) => pending = returned,
            Err(SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

fn build_subtree_index(
    root: &Path,
    interner: &ExtInterner,
    max_bytes: usize,
) -> Result<Option<SubtreeIndex>, SearchError> {
    let mut subtree = SubtreeIndex::new(root.to_path_buf());
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    let opts = ReadOptions {
        first_chunk_size: 1024,
        chunk_size: 2048,
        include_hidden: true,
        include_system: true,
    };

    while let Some((dir, rel_dir)) = stack.pop() {
        let (chunk_tx, chunk_rx) = unbounded();
        let current_gen = AtomicU64::new(1);
        if let Err(err) = stream_directory(&dir, interner, opts, 1, &current_gen, &chunk_tx) {
            if dir == root {
                return Err(SearchError::Fs(err));
            }
            continue;
        }
        drop(chunk_tx);

        for chunk in chunk_rx {
            for entry in chunk.entries {
                if should_descend(entry.flags) {
                    let next_rel = join_rel_path(&rel_dir, entry.name.as_str());
                    stack.push((dir.join(entry.name.as_str()), next_rel));
                }

                let rel_path = join_rel_path(&rel_dir, entry.name.as_str());
                let folded_storage;
                let folded_name: &str = if entry.name.is_ascii() {
                    entry.name_fold.as_str()
                } else {
                    folded_storage = fold_search_text(&entry.name);
                    &folded_storage
                };

                if subtree
                    .push_record(&RecordInput {
                        rel_path: &rel_path,
                        name: entry.name.as_str(),
                        folded_name,
                        ext_id: entry.ext_id,
                        flags: entry.flags,
                        size: entry.size,
                        modified_ns: entry.modified_ns,
                    })
                    .is_none()
                {
                    return Ok(None);
                }

                if subtree.approx_bytes > max_bytes {
                    return Ok(None);
                }
            }
        }
    }

    let _ = subtree.recalculate_bytes();
    if subtree.approx_bytes > max_bytes {
        return Ok(None);
    }

    Ok(Some(subtree))
}

fn join_rel_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

fn apply_watch_event(
    subtrees: &Arc<RwLock<Vec<SubtreeIndex>>>,
    watchers: &Mutex<HashMap<PathBuf, DirWatcher>>,
    interner: &ExtInterner,
    max_bytes: usize,
    event: WatchEvent,
) {
    let evicted_roots = match event {
        WatchEvent::Changed { root, rel_paths } => {
            let mut guard = subtrees.write();
            let Some(subtree) = guard.iter_mut().find(|s| s.root == root) else {
                return;
            };

            for rel in rel_paths {
                let normalized_rel = rel.replace('\\', "/");
                let full_path = root.join(rel.as_str());
                match std::fs::symlink_metadata(&full_path) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            continue;
                        }
                        if let Some(entry) = file_entry_from_metadata(&full_path, &meta, interner) {
                            subtree.mark_deleted(&normalized_rel);
                            let folded = fold_search_text(&entry.name);
                            let _ = subtree.push_record(&RecordInput {
                                rel_path: &normalized_rel,
                                name: entry.name.as_str(),
                                folded_name: &folded,
                                ext_id: entry.ext_id,
                                flags: entry.flags,
                                size: entry.size,
                                modified_ns: entry.modified_ns,
                            });
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        subtree.mark_deleted(&normalized_rel);
                    }
                    Err(_) => {}
                }
            }

            subtree.compact_if_needed();
            let _ = subtree.recalculate_bytes();
            enforce_budget_evicting_lru_except(&mut guard, max_bytes, &root)
        }
        WatchEvent::RescanRequired { root } => {
            match build_subtree_index(&root, interner, max_bytes) {
                Ok(Some(fresh)) => {
                    let mut guard = subtrees.write();
                    guard.retain(|s| s.root != root);
                    guard.push(fresh);
                    enforce_budget_evicting_lru_except(&mut guard, max_bytes, &root)
                }
                Ok(None) => {
                    subtrees.write().retain(|s| s.root != root);
                    vec![root]
                }
                Err(_) => Vec::new(),
            }
        }
    };

    if !evicted_roots.is_empty() {
        let mut watchers_guard = watchers.lock();
        for evicted in evicted_roots {
            let _ = watchers_guard.remove(&evicted);
        }
    }
}

fn enforce_budget_evicting_lru_except(
    subtrees: &mut Vec<SubtreeIndex>,
    max_bytes: usize,
    keep_root: &Path,
) -> Vec<PathBuf> {
    let mut evicted = Vec::new();
    let mut total: usize = subtrees.iter().map(|s| s.approx_bytes).sum();
    while total > max_bytes {
        let Some((oldest_idx, _)) = subtrees
            .iter()
            .enumerate()
            .filter(|(_, s)| s.root != keep_root)
            .min_by_key(|(_, s)| s.last_used)
        else {
            // No other subtrees left to evict; the active root itself exceeds `max_bytes`.
            if subtrees.iter().any(|s| s.root == keep_root) {
                evicted.push(keep_root.to_path_buf());
                subtrees.retain(|s| s.root != keep_root);
            }
            break;
        };
        let removed = subtrees.swap_remove(oldest_idx);
        total = total.saturating_sub(removed.approx_bytes);
        evicted.push(removed.root);
    }
    evicted
}

fn file_entry_from_metadata(
    path: &Path,
    meta: &std::fs::Metadata,
    interner: &ExtInterner,
) -> Option<FileEntry> {
    let name_os = path.file_name()?;
    let name = CompactString::new(name_os.to_string_lossy().as_ref());
    let name_fold = fold_search_text(&name);

    let is_dir = meta.is_dir();
    #[cfg(windows)]
    let flags = {
        use std::os::windows::fs::MetadataExt;
        EntryFlags::from_win32_attrs(meta.file_attributes())
    };
    #[cfg(not(windows))]
    let flags = if is_dir {
        EntryFlags::DIR
    } else {
        EntryFlags::EMPTY
    };

    let ext_id = if is_dir {
        ExtId::NONE
    } else {
        path.extension()
            .and_then(|e| e.to_str())
            .map_or(ExtId::NONE, |e| interner.intern(e))
    };

    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0);

    Some(FileEntry {
        name,
        name_fold,
        ext_id,
        size: if is_dir { 0 } else { meta.len() },
        modified_ns,
        created_ns: modified_ns,
        flags,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversize_subtree_returns_zero_and_does_not_exceed_budget() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("tempdir");
        };
        for i in 0..50 {
            assert!(
                std::fs::write(dir.path().join(format!("oversize_{i:03}.txt")), b"x").is_ok(),
                "write"
            );
        }

        let interner = Arc::new(ExtInterner::new());
        let index = HotMemoryIndexBackend::new(interner, 512);
        let Ok(count) = index.index_root(dir.path()) else {
            panic!("index_root");
        };
        assert_eq!(count, 0);
        assert_eq!(index.estimated_bytes(), 0);
        assert!(!index.supports_scope(dir.path()));
    }

    #[test]
    fn evict_lru_subtree_returns_false_when_empty() {
        let interner = Arc::new(ExtInterner::new());
        let index = HotMemoryIndexBackend::new(interner, DEFAULT_HOT_INDEX_MAX_BYTES);
        assert!(!index.evict_lru_subtree());
    }

    #[test]
    fn watch_event_evicts_lru_other_subtree_before_dropping_active_root() {
        let Ok(dir_old) = tempfile::tempdir() else {
            panic!("tempdir old");
        };
        let Ok(dir_active) = tempfile::tempdir() else {
            panic!("tempdir active");
        };

        for i in 0..40 {
            assert!(
                std::fs::write(dir_old.path().join(format!("old_{i:02}.txt")), b"x").is_ok(),
                "write old"
            );
            assert!(
                std::fs::write(dir_active.path().join(format!("act_{i:02}.txt")), b"x").is_ok(),
                "write active"
            );
        }

        let interner = Arc::new(ExtInterner::new());
        let index = HotMemoryIndexBackend::new(interner.clone(), 16 * 1024);
        assert!(index.index_root(dir_old.path()).is_ok());
        std::thread::sleep(Duration::from_millis(5));
        assert!(index.index_root(dir_active.path()).is_ok());

        // Create extra files in `dir_active` and trigger `RescanRequired` so total > 16 KB.
        for i in 40..120 {
            assert!(
                std::fs::write(
                    dir_active
                        .path()
                        .join(format!("act_extra_long_filename_{i:03}.txt")),
                    b"x"
                )
                .is_ok(),
                "write extra"
            );
        }

        apply_watch_event(
            &index.subtrees,
            &index.watchers,
            &interner,
            16 * 1024,
            WatchEvent::RescanRequired {
                root: dir_active.path().to_path_buf(),
            },
        );

        assert!(index.estimated_bytes() <= 16 * 1024);
        assert!(!index.supports_scope(dir_old.path()));
        assert!(!index.watchers.lock().contains_key(dir_old.path()));
        assert!(index.supports_scope(dir_active.path()));
    }
}
