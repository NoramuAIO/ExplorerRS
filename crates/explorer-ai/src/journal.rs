//! Crash-safe append-only JSONL write-ahead log (WAL) and one-click undo store.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use explorer_fs::{FsError, move_cross_volume_safe, move_same_volume_atomic};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error::AiError;

/// Default number of completed/rolled-back transaction journals retained on disk.
pub const DEFAULT_MAX_RETAINED: usize = 20;

const ERROR_NOT_SAME_DEVICE: u32 = 17;

/// Lifecycle status of a WAL journal transaction.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum TransactionStatus {
    /// Transaction started (`Header` written) without a `Completed` or `RolledBack` marker.
    InProgress,
    /// Transaction finished execution (`Completed` marker written).
    Completed,
    /// Transaction was undone (`RolledBack` marker written).
    RolledBack,
}

/// Summary metadata for a single WAL journal file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionSummary {
    /// Unique transaction identifier.
    pub tx_id: Uuid,
    /// Creation timestamp in nanoseconds since the Unix epoch.
    pub created_at_ns: i64,
    /// Current transaction lifecycle status.
    pub status: TransactionStatus,
    /// Number of directories created during execution.
    pub created_dirs: usize,
    /// Number of committed move/rename operations.
    pub committed_moves: usize,
    /// Number of operations that failed during execution.
    pub failed_ops: usize,
    /// Whether execution was cancelled early.
    pub cancelled: bool,
}

/// Details of a single committed move that could not be restored during undo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedRestore {
    /// Original source path to restore to.
    pub src: PathBuf,
    /// Current destination path to restore from.
    pub dst: PathBuf,
    /// Human-readable error message.
    pub error: String,
}

/// Result returned by [`JournalStore::undo_transaction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoReport {
    /// Transaction identifier that was undone.
    pub tx_id: Uuid,
    /// Number of committed moves successfully reverted (`dst -> src`).
    pub restored_moves: usize,
    /// Number of newly created empty directories removed.
    pub removed_dirs: usize,
    /// Any committed moves that could not be reverted.
    pub failed_restores: Vec<FailedRestore>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
enum JournalEntry {
    Header {
        tx_id: String,
        created_at_ns: i64,
    },
    CreatedDir {
        path: PathBuf,
    },
    Intent {
        op_index: usize,
        src: PathBuf,
        dst: PathBuf,
    },
    Committed {
        op_index: usize,
        src: PathBuf,
        dst: PathBuf,
    },
    Failed {
        op_index: usize,
        src: PathBuf,
        dst: PathBuf,
        error: String,
    },
    Completed {
        created_dirs: usize,
        committed_moves: usize,
        failed_ops: usize,
        cancelled: bool,
    },
    RolledBack {
        restored_moves: usize,
        removed_dirs: usize,
    },
}

/// Persistent append-only WAL journal store for AI organization transactions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalStore {
    dir: PathBuf,
    max_retained: usize,
}

impl JournalStore {
    /// Creates a new [`JournalStore`] rooted at `dir` retaining up to `max_retained` finished
    /// transaction journals.
    #[must_use]
    pub const fn new(dir: PathBuf, max_retained: usize) -> Self {
        Self { dir, max_retained }
    }

    /// Creates a new [`JournalStore`] with the default retention limit of `20` transactions.
    #[must_use]
    pub const fn with_default_retention(dir: PathBuf) -> Self {
        Self::new(dir, DEFAULT_MAX_RETAINED)
    }

    /// Returns the directory where journal `.jsonl` files are stored.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the maximum number of finished journals retained by pruning.
    #[must_use]
    pub const fn max_retained(&self) -> usize {
        self.max_retained
    }

    pub(crate) fn begin_transaction(&self) -> Result<JournalWriter, AiError> {
        fs::create_dir_all(&self.dir)?;
        let tx_id = Uuid::new_v4();
        let path = self.journal_path(tx_id);
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;

        let mut writer = JournalWriter { tx_id, file };
        let created_at_ns =
            i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos()).unwrap_or(i64::MAX);
        writer.append(&JournalEntry::Header {
            tx_id: tx_id.to_string(),
            created_at_ns,
        })?;
        Ok(writer)
    }

    /// Replays committed moves in strict reverse order (`dst -> src`) and removes empty
    /// directories created by the transaction.
    ///
    /// # Errors
    ///
    /// Returns [`AiError::TransactionNotFound`] if no journal exists for `tx_id`, or
    /// [`AiError::Io`] / [`AiError::Json`] if reading or updating the journal fails.
    pub fn undo_transaction(&self, tx_id: Uuid) -> Result<UndoReport, AiError> {
        let path = self.journal_path(tx_id);
        if !path.exists() {
            return Err(AiError::TransactionNotFound(tx_id.to_string()));
        }

        let entries = read_journal_entries(&path)?;
        if entries
            .iter()
            .any(|e| matches!(e, JournalEntry::RolledBack { .. }))
        {
            return Err(AiError::Journal(format!(
                "transaction {tx_id} has already been rolled back"
            )));
        }

        let mut committed_moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut created_dirs: Vec<PathBuf> = Vec::new();
        let mut intents: Vec<(usize, PathBuf, PathBuf)> = Vec::new();
        let mut resolved_ops: HashSet<usize> = HashSet::new();

        for entry in entries {
            match entry {
                JournalEntry::Intent { op_index, src, dst } => {
                    intents.push((op_index, src, dst));
                }
                JournalEntry::Committed { op_index, src, dst } => {
                    resolved_ops.insert(op_index);
                    committed_moves.push((src, dst));
                }
                JournalEntry::Failed { op_index, .. } => {
                    resolved_ops.insert(op_index);
                }
                JournalEntry::CreatedDir { path: dir_path } => {
                    created_dirs.push(dir_path);
                }
                JournalEntry::Header { .. }
                | JournalEntry::Completed { .. }
                | JournalEntry::RolledBack { .. } => {}
            }
        }

        for (op_index, src, dst) in intents {
            if !resolved_ops.contains(&op_index) && !src.exists() && dst.exists() {
                committed_moves.push((src, dst));
            }
        }

        let mut restored_moves = 0usize;
        let mut failed_restores = Vec::new();

        for (src, dst) in committed_moves.into_iter().rev() {
            if let Some(parent) = src.parent()
                && !parent.exists()
                && let Err(err) = fs::create_dir_all(parent)
            {
                failed_restores.push(FailedRestore {
                    src,
                    dst,
                    error: err.to_string(),
                });
                continue;
            }

            match move_path_safe(&dst, &src) {
                Ok(()) => restored_moves += 1,
                Err(err) => failed_restores.push(FailedRestore {
                    src,
                    dst,
                    error: err.to_string(),
                }),
            }
        }

        let mut removed_dirs = 0usize;
        for dir_path in created_dirs.into_iter().rev() {
            if fs::remove_dir(&dir_path).is_ok() {
                removed_dirs += 1;
            }
        }

        if failed_restores.is_empty() {
            let mut file = OpenOptions::new().append(true).open(&path)?;
            append_entry(
                &mut file,
                &JournalEntry::RolledBack {
                    restored_moves,
                    removed_dirs,
                },
            )?;
        }

        self.prune_old_journals()?;

        Ok(UndoReport {
            tx_id,
            restored_moves,
            removed_dirs,
            failed_restores,
        })
    }

    /// Scans the journal directory for incomplete (`InProgress`) transactions left behind by a crash.
    ///
    /// # Errors
    ///
    /// Returns [`AiError::Io`] or [`AiError::Json`] if scanning or parsing a journal fails.
    pub fn find_incomplete_transactions(&self) -> Result<Vec<TransactionSummary>, AiError> {
        let mut incomplete: Vec<TransactionSummary> = self
            .list_all_summaries()?
            .into_iter()
            .filter(|summary| summary.status == TransactionStatus::InProgress)
            .collect();
        incomplete.sort_by_key(|a| std::cmp::Reverse(a.created_at_ns));
        Ok(incomplete)
    }

    /// Lists all retained transactions sorted from newest to oldest.
    ///
    /// # Errors
    ///
    /// Returns [`AiError::Io`] or [`AiError::Json`] if scanning or parsing a journal fails.
    pub fn list_recent(&self) -> Result<Vec<TransactionSummary>, AiError> {
        let mut all = self.list_all_summaries()?;
        all.sort_by_key(|a| std::cmp::Reverse(a.created_at_ns));
        Ok(all)
    }

    pub(crate) fn prune_old_journals(&self) -> Result<(), AiError> {
        let mut finished: Vec<(i64, PathBuf)> = Vec::new();
        for (summary, path) in self.read_summaries_with_paths()? {
            if summary.status != TransactionStatus::InProgress {
                finished.push((summary.created_at_ns, path));
            }
        }

        if finished.len() <= self.max_retained {
            return Ok(());
        }

        finished.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, stale_path) in finished.into_iter().skip(self.max_retained) {
            if let Err(err) = fs::remove_file(&stale_path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(AiError::Io(err));
            }
        }
        Ok(())
    }

    fn journal_path(&self, tx_id: Uuid) -> PathBuf {
        self.dir.join(format!("{tx_id}.jsonl"))
    }

    fn list_all_summaries(&self) -> Result<Vec<TransactionSummary>, AiError> {
        Ok(self
            .read_summaries_with_paths()?
            .into_iter()
            .map(|(summary, _)| summary)
            .collect())
    }

    fn read_summaries_with_paths(&self) -> Result<Vec<(TransactionSummary, PathBuf)>, AiError> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }

        let mut results = Vec::new();
        for entry_res in fs::read_dir(&self.dir)? {
            let entry = entry_res?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let entries = match read_journal_entries(&path) {
                Ok(entries) => entries,
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "skipping unreadable or corrupt WAL journal file"
                    );
                    continue;
                }
            };
            if let Some(summary) = summarize_entries(&entries) {
                results.push((summary, path));
            }
        }
        Ok(results)
    }
}

pub(crate) struct JournalWriter {
    tx_id: Uuid,
    file: File,
}

impl JournalWriter {
    pub(crate) const fn tx_id(&self) -> Uuid {
        self.tx_id
    }

    pub(crate) fn record_created_dir(&mut self, path: &Path) -> Result<(), AiError> {
        self.append(&JournalEntry::CreatedDir {
            path: path.to_path_buf(),
        })
    }

    pub(crate) fn record_intent(
        &mut self,
        op_index: usize,
        src: &Path,
        dst: &Path,
    ) -> Result<(), AiError> {
        self.append(&JournalEntry::Intent {
            op_index,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
        })
    }

    pub(crate) fn record_committed(
        &mut self,
        op_index: usize,
        src: &Path,
        dst: &Path,
    ) -> Result<(), AiError> {
        self.append(&JournalEntry::Committed {
            op_index,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
        })
    }

    pub(crate) fn record_failed(
        &mut self,
        op_index: usize,
        src: &Path,
        dst: &Path,
        error: &str,
    ) -> Result<(), AiError> {
        self.append(&JournalEntry::Failed {
            op_index,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            error: error.to_owned(),
        })
    }

    pub(crate) fn finish(
        mut self,
        created_dirs: usize,
        committed_moves: usize,
        failed_ops: usize,
        cancelled: bool,
    ) -> Result<(), AiError> {
        self.append(&JournalEntry::Completed {
            created_dirs,
            committed_moves,
            failed_ops,
            cancelled,
        })
    }

    fn append(&mut self, entry: &JournalEntry) -> Result<(), AiError> {
        append_entry(&mut self.file, entry)
    }
}

fn append_entry(file: &mut File, entry: &JournalEntry) -> Result<(), AiError> {
    let line = serde_json::to_string(entry)?;
    writeln!(file, "{line}")?;
    file.sync_data()?;
    Ok(())
}

fn read_journal_entries(path: &Path) -> Result<Vec<JournalEntry>, AiError> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut non_empty_lines = Vec::new();

    for line_res in reader.lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            non_empty_lines.push(trimmed.to_owned());
        }
    }

    let total = non_empty_lines.len();
    let mut entries = Vec::with_capacity(total);

    for (idx, line) in non_empty_lines.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        match serde_json::from_str::<JournalEntry>(&line) {
            Ok(entry) => entries.push(entry),
            Err(err) if is_last => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "ignoring truncated trailing WAL journal line"
                );
            }
            Err(err) => return Err(AiError::Json(err)),
        }
    }

    Ok(entries)
}

fn summarize_entries(entries: &[JournalEntry]) -> Option<TransactionSummary> {
    let mut tx_id: Option<Uuid> = None;
    let mut created_at_ns: i64 = 0;
    let mut status = TransactionStatus::InProgress;
    let mut created_dirs = 0usize;
    let mut committed_moves = 0usize;
    let mut failed_ops = 0usize;
    let mut cancelled = false;
    let mut intents: Vec<(usize, &Path, &Path)> = Vec::new();
    let mut resolved_ops: HashSet<usize> = HashSet::new();

    for entry in entries {
        match entry {
            JournalEntry::Header {
                tx_id: raw_id,
                created_at_ns: ts,
            } => {
                if let Ok(parsed) = Uuid::parse_str(raw_id) {
                    tx_id = Some(parsed);
                    created_at_ns = *ts;
                }
            }
            JournalEntry::CreatedDir { .. } => created_dirs += 1,
            JournalEntry::Intent { op_index, src, dst } => {
                intents.push((*op_index, src.as_path(), dst.as_path()));
            }
            JournalEntry::Committed { op_index, .. } => {
                resolved_ops.insert(*op_index);
                committed_moves += 1;
            }
            JournalEntry::Failed { op_index, .. } => {
                resolved_ops.insert(*op_index);
                failed_ops += 1;
            }
            JournalEntry::Completed {
                created_dirs: cd,
                committed_moves: cm,
                failed_ops: fo,
                cancelled: c,
            } => {
                status = TransactionStatus::Completed;
                created_dirs = *cd;
                committed_moves = *cm;
                failed_ops = *fo;
                cancelled = *c;
            }
            JournalEntry::RolledBack { .. } => {
                status = TransactionStatus::RolledBack;
            }
        }
    }

    if status == TransactionStatus::InProgress {
        for (op_index, src, dst) in intents {
            if !resolved_ops.contains(&op_index) && !src.exists() && dst.exists() {
                committed_moves += 1;
            }
        }
    }

    tx_id.map(|id| TransactionSummary {
        tx_id: id,
        created_at_ns,
        status,
        created_dirs,
        committed_moves,
        failed_ops,
        cancelled,
    })
}

pub(crate) fn move_path_safe(src: &Path, dst: &Path) -> Result<(), AiError> {
    match move_same_volume_atomic(src, dst) {
        Ok(()) => Ok(()),
        Err(FsError::Win32 {
            code: ERROR_NOT_SAME_DEVICE,
            ..
        }) if src.is_file() => {
            move_cross_volume_safe(src, dst)?;
            Ok(())
        }
        Err(err) => Err(AiError::Fs(err)),
    }
}

pub(crate) fn create_dir_all_tracked(
    dir: &Path,
    writer: &mut JournalWriter,
) -> Result<usize, AiError> {
    let mut missing = Vec::new();
    let mut current = Some(dir);

    while let Some(path) = current {
        if path.as_os_str().is_empty() || path.exists() {
            break;
        }
        missing.push(path.to_path_buf());
        current = path.parent();
    }

    let mut created_count = 0usize;
    for to_create in missing.into_iter().rev() {
        match fs::create_dir(&to_create) {
            Ok(()) => {
                writer.record_created_dir(&to_create)?;
                created_count += 1;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if !to_create.is_dir() {
                    return Err(AiError::Journal(format!(
                        "cannot create directory {}: path exists and is not a directory",
                        to_create.display()
                    )));
                }
            }
            Err(err) => return Err(AiError::Io(err)),
        }
    }

    Ok(created_count)
}
