//! Bounded, cancellable parallel Win32 directory scanner.

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{SendTimeoutError, Sender, unbounded};
use explorer_fs::{EntryFlags, ExtInterner, ReadOptions, stream_directory};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use rayon::{Scope, ThreadPool, ThreadPoolBuilder};

use crate::{ParsedQuery, SearchBackend, SearchError, SearchHit, SearchStats, fold_search_text};

const MAX_WORKER_THREADS: usize = 8;
const SINK_SEND_POLL_INTERVAL: Duration = Duration::from_millis(10);

thread_local! {
    static WORKER_MATCHER: RefCell<MatcherState> = RefCell::new(MatcherState::new());
}

struct MatcherState {
    matcher: Matcher,
    utf32_buf: Vec<char>,
}

impl MatcherState {
    fn new() -> Self {
        Self {
            matcher: Matcher::new(Config::DEFAULT),
            utf32_buf: Vec::with_capacity(256),
        }
    }

    fn score(&mut self, pattern: &Pattern, folded_name: &str) -> Option<u32> {
        self.utf32_buf.clear();
        let haystack = Utf32Str::new(folded_name, &mut self.utf32_buf);
        pattern.score(haystack, &mut self.matcher)
    }
}

/// Returns `true` if a directory entry with `flags` should be descended into during recursive
/// search.
///
/// Explicitly skips reparse points (`EntryFlags::REPARSE`) and symbolic links
/// (`EntryFlags::SYMLINK`) to prevent directory-junction or symlink cycles.
#[must_use]
pub const fn should_descend(flags: EntryFlags) -> bool {
    flags.is_dir() && !flags.contains(EntryFlags::REPARSE) && !flags.contains(EntryFlags::SYMLINK)
}

/// Cancellable parallel Win32 filesystem search backend backed by a bounded `rayon` pool.
#[derive(Debug)]
pub struct ParallelWin32Backend {
    interner: Arc<ExtInterner>,
    pool: ThreadPool,
    worker_threads: usize,
}

impl ParallelWin32Backend {
    /// Creates a new [`ParallelWin32Backend`] with a dedicated `rayon` thread pool capped at
    /// `min(available_cores, 8)` and bounded by `max_threads.clamp(1, 8)`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::ThreadPool`] if the underlying `rayon` thread pool cannot be built.
    pub fn new(interner: Arc<ExtInterner>, max_threads: usize) -> Result<Self, SearchError> {
        let available = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
        let worker_threads = max_threads
            .clamp(1, MAX_WORKER_THREADS)
            .min(available)
            .max(1);
        let pool = ThreadPoolBuilder::new()
            .num_threads(worker_threads)
            .thread_name(|idx| format!("explorer-search-{idx}"))
            .build()?;

        Ok(Self {
            interner,
            pool,
            worker_threads,
        })
    }

    /// Returns the number of worker threads configured in this backend's pool.
    #[must_use]
    pub const fn worker_threads(&self) -> usize {
        self.worker_threads
    }
}

struct SearchContext<'a> {
    interner: &'a ExtInterner,
    query: &'a ParsedQuery,
    pattern: Option<Pattern>,
    cancel: &'a AtomicBool,
    sink: &'a Sender<SearchHit>,
    scanned: AtomicUsize,
    matched: AtomicUsize,
    sink_closed: AtomicBool,
}

impl SearchContext<'_> {
    fn is_stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.sink_closed.load(Ordering::Relaxed)
    }

    fn send_hit(&self, hit: SearchHit) -> bool {
        let mut pending = hit;
        loop {
            if self.is_stopped() {
                return false;
            }
            match self.sink.send_timeout(pending, SINK_SEND_POLL_INTERVAL) {
                Ok(()) => return true,
                Err(SendTimeoutError::Timeout(returned)) => pending = returned,
                Err(SendTimeoutError::Disconnected(_)) => {
                    self.sink_closed.store(true, Ordering::Relaxed);
                    return false;
                }
            }
        }
    }
}

fn scan_directory<'scope>(scope: &Scope<'scope>, dir: &Path, ctx: &'scope SearchContext<'scope>) {
    if ctx.is_stopped() {
        return;
    }

    let (chunk_tx, chunk_rx) = unbounded();
    let current_gen = AtomicU64::new(1);
    let opts = ReadOptions {
        first_chunk_size: 1024,
        chunk_size: 2048,
        include_hidden: true,
        include_system: true,
    };

    if stream_directory(dir, ctx.interner, opts, 1, &current_gen, &chunk_tx).is_err() {
        return;
    }
    drop(chunk_tx);

    for chunk in chunk_rx {
        if ctx.is_stopped() {
            return;
        }
        for entry in chunk.entries {
            if ctx.is_stopped() {
                return;
            }
            ctx.scanned.fetch_add(1, Ordering::Relaxed);

            if should_descend(entry.flags) {
                let child_dir = dir.join(entry.name.as_str());
                scope.spawn(move |inner_scope| {
                    scan_directory(inner_scope, &child_dir, ctx);
                });
            }

            if !crate::matches_filters(&entry, ctx.interner, ctx.query) {
                continue;
            }

            let match_score = match ctx.pattern.as_ref() {
                None => 0,
                Some(pattern) => {
                    let folded_storage;
                    let folded_name: &str = if entry.name.is_ascii() {
                        &entry.name_fold
                    } else {
                        folded_storage = fold_search_text(&entry.name);
                        &folded_storage
                    };
                    let Some(val) =
                        WORKER_MATCHER.with(|cell| cell.borrow_mut().score(pattern, folded_name))
                    else {
                        continue;
                    };
                    val
                }
            };

            let hit = SearchHit {
                path: dir.join(entry.name.as_str()),
                name: entry.name,
                size: entry.size,
                modified_ns: entry.modified_ns,
                flags: entry.flags,
                score: match_score,
            };

            if !ctx.send_hit(hit) {
                return;
            }
            ctx.matched.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl SearchBackend for ParallelWin32Backend {
    fn name(&self) -> &'static str {
        "parallel-win32"
    }

    fn supports_scope(&self, root: &Path) -> bool {
        root.is_dir()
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

        let metadata = std::fs::metadata(root).map_err(|source| SearchError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        if !metadata.is_dir() {
            return Err(SearchError::Io {
                path: root.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "search root is not a directory",
                ),
            });
        }

        let pattern = (!query.folded_text.is_empty()).then(|| {
            Pattern::parse(
                &query.folded_text,
                CaseMatching::Ignore,
                Normalization::Smart,
            )
        });

        let ctx = SearchContext {
            interner: &self.interner,
            query,
            pattern,
            cancel,
            sink,
            scanned: AtomicUsize::new(0),
            matched: AtomicUsize::new(0),
            sink_closed: AtomicBool::new(false),
        };

        self.pool.scope(|scope| {
            scan_directory(scope, root, &ctx);
        });

        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(SearchStats {
            scanned: ctx.scanned.load(Ordering::Relaxed),
            matched: ctx.matched.load(Ordering::Relaxed),
            elapsed_ms,
            cancelled: ctx.is_stopped(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_descend_skips_reparse_and_symlink_directories() {
        assert!(should_descend(EntryFlags::DIR));
        assert!(!should_descend(EntryFlags::DIR | EntryFlags::REPARSE));
        assert!(!should_descend(EntryFlags::DIR | EntryFlags::SYMLINK));
        assert!(!should_descend(
            EntryFlags::DIR | EntryFlags::REPARSE | EntryFlags::SYMLINK
        ));
        assert!(!should_descend(EntryFlags::EMPTY));
    }

    #[test]
    fn worker_thread_count_is_clamped_between_one_and_eight() {
        let interner = Arc::new(ExtInterner::new());
        let min_backend = ParallelWin32Backend::new(Arc::clone(&interner), 0)
            .unwrap_or_else(|err| panic!("backend init failed: {err}"));
        assert_eq!(min_backend.worker_threads(), 1);

        let max_backend = ParallelWin32Backend::new(interner, 64)
            .unwrap_or_else(|err| panic!("backend init failed: {err}"));
        assert!((1..=8).contains(&max_backend.worker_threads()));
    }
}
