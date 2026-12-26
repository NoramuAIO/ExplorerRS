//! Integration tests for Type-State plan validation, deterministic collision resolution,
//! WAL execution, one-click undo, locked-file resilience, and crash recovery.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use compact_str::CompactString;
use crossbeam_channel::unbounded;
use explorer_ai::{
    AiError, ApprovalSelection, AtomicUnitKind, ConflictResolution, Draft, JournalStore,
    OrganizationPlan, PlanOp, PlanValidationError, SafetyPolicy, ScanSnapshot, ScannedItem,
    TransactionStatus,
};
use tempfile::TempDir;
use uuid::Uuid;

fn test_tempdir() -> Result<TempDir, std::io::Error> {
    // Windows `TempDir::new()` defaults to `%LOCALAPPDATA%\Temp`, which is under `AppData`
    // and intentionally rejected by `is_forbidden_system_path`.
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    fs::create_dir_all(&base)?;
    let canonical_base = explorer_fs::canonicalize_win32(&base).unwrap_or(base);
    tempfile::tempdir_in(&canonical_base)
}

fn make_item(root_index: usize, rel_path: &str, is_dir: bool, is_ambiguous: bool) -> ScannedItem {
    ScannedItem {
        rel_path: CompactString::from(rel_path),
        root_index,
        is_dir,
        is_atomic_unit: false,
        atomic_kind: None,
        is_cloud_placeholder: false,
        is_ambiguous,
        size: if is_dir { 0 } else { 128 },
        modified_ns: 0,
        local_summary: None,
    }
}

fn default_policy(root: &Path) -> SafetyPolicy {
    SafetyPolicy {
        source_roots: vec![root.to_path_buf()],
        allowed_target_roots: vec![root.to_path_buf()],
        allow_rename_ambiguous: true,
        exclude_cloud_placeholders: true,
    }
}

mod plan_validator {
    use super::*;

    #[test]
    fn rejects_path_traversal_outside_allowed_target_roots()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let root = tmp.path().join("workspace");
        fs::create_dir_all(&root)?;
        let src = root.join("invoice.pdf");
        fs::write(&src, b"pdf")?;

        let snapshot = ScanSnapshot {
            roots: vec![root.clone()],
            items: vec![make_item(0, "invoice.pdf", false, false)],
            ..Default::default()
        };
        let policy = default_policy(&root);

        let relative_escape = OrganizationPlan::<Draft>::new(vec![PlanOp::Move {
            src: src.clone(),
            dst: PathBuf::from("..\\escape.pdf"),
            reason: "escape".to_owned(),
        }]);
        let Err(err) = relative_escape.validate(&snapshot, &policy) else {
            panic!("expected TargetOutsideAllowedRoots for relative traversal");
        };
        assert!(
            matches!(err, PlanValidationError::TargetOutsideAllowedRoots(_)),
            "unexpected error: {err:?}"
        );

        let parent_escape = OrganizationPlan::<Draft>::new(vec![PlanOp::Move {
            src,
            dst: root.join("sub").join("..").join("..").join("escape.pdf"),
            reason: "escape".to_owned(),
        }]);
        let Err(err2) = parent_escape.validate(&snapshot, &policy) else {
            panic!("expected TargetOutsideAllowedRoots for parent traversal");
        };
        assert!(
            matches!(err2, PlanValidationError::TargetOutsideAllowedRoots(_)),
            "unexpected error: {err2:?}"
        );

        Ok(())
    }

    #[test]
    fn rejects_src_inside_atomic_unit_and_circular_folder_moves()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let root = tmp.path();
        let repo = root.join("my-repo");
        fs::create_dir_all(repo.join(".git"))?;
        let inner_file = repo.join("README.md");
        fs::write(&inner_file, b"# hi")?;

        let folder_a = root.join("A");
        fs::create_dir_all(folder_a.join("sub"))?;

        let snapshot = ScanSnapshot {
            roots: vec![root.to_path_buf()],
            items: vec![
                ScannedItem {
                    rel_path: CompactString::from("my-repo"),
                    root_index: 0,
                    is_dir: true,
                    is_atomic_unit: true,
                    atomic_kind: Some(AtomicUnitKind::GitRepo),
                    is_cloud_placeholder: false,
                    is_ambiguous: false,
                    size: 0,
                    modified_ns: 0,
                    local_summary: None,
                },
                make_item(0, "A", true, false),
            ],
            ..Default::default()
        };
        let policy = default_policy(root);

        let atomic_plan = OrganizationPlan::<Draft>::new(vec![PlanOp::Move {
            src: inner_file,
            dst: root.join("Docs").join("README.md"),
            reason: "split repo".to_owned(),
        }]);
        let Err(atomic_err) = atomic_plan.validate(&snapshot, &policy) else {
            panic!("expected AtomicUnitViolation");
        };
        assert!(
            matches!(atomic_err, PlanValidationError::AtomicUnitViolation(_)),
            "unexpected error: {atomic_err:?}"
        );

        let circular_plan = OrganizationPlan::<Draft>::new(vec![PlanOp::Move {
            src: folder_a.clone(),
            dst: folder_a.join("sub").join("A"),
            reason: "circular".to_owned(),
        }]);
        let Err(circular_err) = circular_plan.validate(&snapshot, &policy) else {
            panic!("expected CircularMove");
        };
        assert!(
            matches!(circular_err, PlanValidationError::CircularMove { .. }),
            "unexpected error: {circular_err:?}"
        );

        Ok(())
    }

    #[test]
    fn downgrades_move_and_rename_to_move_when_rename_disabled_or_not_ambiguous()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let root = tmp.path();
        let clear_src = root.join("quarterly_report.pdf");
        let ambig_src = root.join("IMG_0012.jpg");
        fs::write(&clear_src, b"pdf")?;
        fs::write(&ambig_src, b"jpg")?;

        let snapshot = ScanSnapshot {
            roots: vec![root.to_path_buf()],
            items: vec![
                make_item(0, "quarterly_report.pdf", false, false),
                make_item(0, "IMG_0012.jpg", false, true),
            ],
            ..Default::default()
        };

        // 1. Not ambiguous -> downgraded even when allow_rename_ambiguous = true
        let policy_enabled = default_policy(root);
        let plan = OrganizationPlan::<Draft>::new(vec![
            PlanOp::MoveAndRename {
                src: clear_src,
                dst: root.join("Reports").join("renamed_report.pdf"),
                reason: "organize".to_owned(),
            },
            PlanOp::MoveAndRename {
                src: ambig_src.clone(),
                dst: root.join("Photos").join("vacation_beach.jpg"),
                reason: "organize".to_owned(),
            },
        ]);
        let validated = plan.validate(&snapshot, &policy_enabled)?;
        assert_eq!(validated.ops().len(), 2);
        match &validated.ops()[0] {
            PlanOp::Move { dst, .. } => {
                assert_eq!(
                    dst.file_name().and_then(|n| n.to_str()),
                    Some("quarterly_report.pdf")
                );
            }
            other => panic!("expected downgraded Move, got {other:?}"),
        }
        assert!(matches!(validated.ops()[1], PlanOp::MoveAndRename { .. }));

        // 2. allow_rename_ambiguous = false -> ambiguous file also downgraded to Move
        let mut policy_disabled = default_policy(root);
        policy_disabled.allow_rename_ambiguous = false;
        let plan2 = OrganizationPlan::<Draft>::new(vec![PlanOp::MoveAndRename {
            src: ambig_src,
            dst: root.join("Photos").join("vacation_beach.jpg"),
            reason: "organize".to_owned(),
        }]);
        let validated2 = plan2.validate(&snapshot, &policy_disabled)?;
        match &validated2.ops()[0] {
            PlanOp::Move { dst, .. } => {
                assert_eq!(
                    dst.file_name().and_then(|n| n.to_str()),
                    Some("IMG_0012.jpg")
                );
            }
            other => panic!("expected downgraded Move, got {other:?}"),
        }

        Ok(())
    }

    #[test]
    fn resolves_duplicate_and_existing_dst_via_deterministic_auto_rename()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let root = tmp.path();
        let src_a = root.join("scan_01.pdf");
        let src_b = root.join("scan_02.pdf");
        let target_dir = root.join("Finance");
        fs::create_dir_all(&target_dir)?;
        fs::write(&src_a, b"a")?;
        fs::write(&src_b, b"b")?;

        let snapshot = ScanSnapshot {
            roots: vec![root.to_path_buf()],
            items: vec![
                make_item(0, "scan_01.pdf", false, true),
                make_item(0, "scan_02.pdf", false, true),
            ],
            ..Default::default()
        };
        let policy = default_policy(root);

        let proposed_dst = target_dir.join("fatura.pdf");
        let plan = OrganizationPlan::<Draft>::new(vec![
            PlanOp::MoveAndRename {
                src: src_a,
                dst: proposed_dst.clone(),
                reason: "invoice 1".to_owned(),
            },
            PlanOp::MoveAndRename {
                src: src_b,
                dst: proposed_dst.clone(),
                reason: "invoice 2".to_owned(),
            },
        ]);

        let validated = plan.validate(&snapshot, &policy)?;
        assert_eq!(validated.resolutions()[0], ConflictResolution::None);
        assert_eq!(
            validated.resolutions()[1],
            ConflictResolution::AutoRenamed {
                original_dst: proposed_dst,
                resolved_dst: target_dir.join("fatura (2).pdf"),
            }
        );

        match (&validated.ops()[0], &validated.ops()[1]) {
            (PlanOp::MoveAndRename { dst: dst1, .. }, PlanOp::MoveAndRename { dst: dst2, .. }) => {
                assert_eq!(
                    dst1.file_name().and_then(|n| n.to_str()),
                    Some("fatura.pdf")
                );
                assert_eq!(
                    dst2.file_name().and_then(|n| n.to_str()),
                    Some("fatura (2).pdf")
                );
            }
            other => panic!("unexpected ops: {other:?}"),
        }

        // Also test collision with an already-existing file on disk.
        let existing_target = target_dir.join("fatura.pdf");
        fs::write(&existing_target, b"existing")?;
        let src_c = root.join("scan_03.pdf");
        fs::write(&src_c, b"c")?;
        let snapshot2 = ScanSnapshot {
            roots: vec![root.to_path_buf()],
            items: vec![make_item(0, "scan_03.pdf", false, true)],
            ..Default::default()
        };
        let plan2 = OrganizationPlan::<Draft>::new(vec![PlanOp::MoveAndRename {
            src: src_c,
            dst: existing_target,
            reason: "invoice 3".to_owned(),
        }]);
        let validated2 = plan2.validate(&snapshot2, &policy)?;
        match &validated2.ops()[0] {
            PlanOp::MoveAndRename { dst, .. } => {
                assert_eq!(
                    dst.file_name().and_then(|n| n.to_str()),
                    Some("fatura (2).pdf")
                );
            }
            other => panic!("unexpected op: {other:?}"),
        }

        Ok(())
    }

    #[test]
    fn downgrades_move_and_rename_on_directory_to_move() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let root = tmp.path();
        let dir_src = root.join("IMG_0012");
        fs::create_dir_all(&dir_src)?;

        let snapshot = ScanSnapshot {
            roots: vec![root.to_path_buf()],
            items: vec![make_item(0, "IMG_0012", true, true)],
            ..Default::default()
        };
        let policy = default_policy(root);

        let plan = OrganizationPlan::<Draft>::new(vec![PlanOp::MoveAndRename {
            src: dir_src,
            dst: root.join("Archive").join("VacationPhotos"),
            reason: "rename dir".to_owned(),
        }]);
        let validated = plan.validate(&snapshot, &policy)?;
        match &validated.ops()[0] {
            PlanOp::Move { dst, .. } => {
                assert_eq!(dst.file_name().and_then(|n| n.to_str()), Some("IMG_0012"));
            }
            other => panic!("expected downgraded Move for directory, got {other:?}"),
        }

        Ok(())
    }

    #[test]
    fn renamed_target_dirs_enforces_safety_policy_and_resolves_collisions()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let root = tmp.path().join("workspace");
        let repo = root.join("my-repo");
        fs::create_dir_all(repo.join(".git"))?;
        let file_a = root.join("a.txt");
        let file_b = root.join("b.txt");
        fs::write(&file_a, b"a")?;
        fs::write(&file_b, b"b")?;

        let snapshot = ScanSnapshot {
            roots: vec![root.clone()],
            items: vec![
                ScannedItem {
                    rel_path: CompactString::from("my-repo"),
                    root_index: 0,
                    is_dir: true,
                    is_atomic_unit: true,
                    atomic_kind: Some(AtomicUnitKind::GitRepo),
                    is_cloud_placeholder: false,
                    is_ambiguous: false,
                    size: 0,
                    modified_ns: 0,
                    local_summary: None,
                },
                make_item(0, "a.txt", false, false),
                make_item(0, "b.txt", false, false),
            ],
            ..Default::default()
        };
        let policy = default_policy(&root);

        let old_dir = root.join("TargetA");
        let plan = OrganizationPlan::<Draft>::new(vec![PlanOp::Move {
            src: file_a.clone(),
            dst: old_dir.join("a.txt"),
            reason: "move".to_owned(),
        }]);

        // 1. Escape allowed_target_roots via `..` traversal
        let validated_escape = plan.clone().validate(&snapshot, &policy)?;
        let Err(escape_err) = validated_escape.approve(&ApprovalSelection {
            enabled_op_ids: HashSet::from([0]),
            renamed_target_dirs: HashMap::from([(
                old_dir.clone(),
                root.join("..").join("outside"),
            )]),
        }) else {
            panic!("expected TargetOutsideAllowedRoots");
        };
        assert!(matches!(
            escape_err,
            AiError::Validation(PlanValidationError::TargetOutsideAllowedRoots(_))
        ));

        // 2. Remap into an atomic unit
        let validated_atomic = plan.validate(&snapshot, &policy)?;
        let Err(atomic_err) = validated_atomic.approve(&ApprovalSelection {
            enabled_op_ids: HashSet::from([0]),
            renamed_target_dirs: HashMap::from([(old_dir.clone(), repo.join("sub"))]),
        }) else {
            panic!("expected AtomicUnitViolation");
        };
        assert!(matches!(
            atomic_err,
            AiError::Validation(PlanValidationError::AtomicUnitViolation(_))
        ));

        // 3. Remap causes collision with existing file or another planned op -> auto-renamed
        let target_b = root.join("TargetB");
        fs::create_dir_all(&target_b)?;
        let collision_plan = OrganizationPlan::<Draft>::new(vec![
            PlanOp::Move {
                src: file_a,
                dst: old_dir.join("shared.txt"),
                reason: "move a".to_owned(),
            },
            PlanOp::Move {
                src: file_b,
                dst: target_b.join("shared.txt"),
                reason: "move b".to_owned(),
            },
        ]);
        let validated_collision = collision_plan.validate(&snapshot, &policy)?;
        let approved_collision = validated_collision.approve(&ApprovalSelection {
            enabled_op_ids: HashSet::from([0, 1]),
            renamed_target_dirs: HashMap::from([(old_dir, target_b)]),
        })?;
        match (&approved_collision.ops()[0], &approved_collision.ops()[1]) {
            (PlanOp::Move { dst: dst0, .. }, PlanOp::Move { dst: dst1, .. }) => {
                assert_eq!(
                    dst0.file_name().and_then(|n| n.to_str()),
                    Some("shared.txt")
                );
                assert_eq!(
                    dst1.file_name().and_then(|n| n.to_str()),
                    Some("shared (2).txt")
                );
            }
            other => panic!("unexpected ops: {other:?}"),
        }
        assert!(matches!(
            approved_collision.resolutions()[1],
            ConflictResolution::AutoRenamed { .. }
        ));

        Ok(())
    }
}

mod journal {
    use super::*;

    #[test]
    fn executes_plan_and_one_click_undo_restores_exact_original_tree_and_removes_created_dirs_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let root = tmp.path().join("data");
        let journal_dir = tmp.path().join("journals");
        let pre_existing_empty = root.join("KeepEmpty");
        fs::create_dir_all(&pre_existing_empty)?;

        let file1 = root.join("doc1.txt");
        let file2 = root.join("scan_001.txt");
        fs::write(&file1, b"hello 1")?;
        fs::write(&file2, b"hello 2")?;

        let snapshot = ScanSnapshot {
            roots: vec![root.clone()],
            items: vec![
                make_item(0, "doc1.txt", false, false),
                make_item(0, "scan_001.txt", false, true),
            ],
            ..Default::default()
        };
        let policy = default_policy(&root);

        let new_dir = root.join("Organized").join("Text");
        let dst1 = new_dir.join("doc1.txt");
        let dst2 = new_dir.join("notes_001.txt");
        let plan = OrganizationPlan::<Draft>::new(vec![
            PlanOp::CreateDir { path: new_dir },
            PlanOp::Move {
                src: file1.clone(),
                dst: dst1.clone(),
                reason: "group".to_owned(),
            },
            PlanOp::MoveAndRename {
                src: file2.clone(),
                dst: dst2.clone(),
                reason: "rename".to_owned(),
            },
        ]);

        let validated = plan.validate(&snapshot, &policy)?;
        let selection = ApprovalSelection {
            enabled_op_ids: HashSet::from([0, 1, 2]),
            renamed_target_dirs: HashMap::new(),
        };
        let approved = validated.approve(&selection)?;

        let store = JournalStore::new(journal_dir, 20);
        let cancel = AtomicBool::new(false);
        let (tx, rx) = unbounded();
        let report = approved.execute(&store, &cancel, Some(&tx))?;

        assert_eq!(report.committed_moves, 2);
        assert_eq!(report.failed_ops.len(), 0);
        assert!(!report.cancelled);
        assert!(!file1.exists());
        assert!(!file2.exists());
        assert!(dst1.exists());
        assert!(dst2.exists());
        assert!(pre_existing_empty.exists());
        assert_eq!(rx.try_iter().count(), 3);

        let undo = store.undo_transaction(report.tx_id)?;
        assert_eq!(undo.restored_moves, 2);
        assert_eq!(undo.failed_restores.len(), 0);
        assert!(file1.exists());
        assert!(file2.exists());
        assert!(!dst1.exists());
        assert!(!dst2.exists());
        assert!(!root.join("Organized").exists());
        assert!(pre_existing_empty.exists());

        Ok(())
    }

    #[test]
    fn handles_locked_file_gracefully_and_reverts_only_committed_entries_on_undo()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let root = tmp.path().join("data");
        let journal_dir = tmp.path().join("journals");
        fs::create_dir_all(&root)?;

        let locked_file = root.join("locked.dat");
        let unlocked_file = root.join("free.dat");
        fs::write(&locked_file, b"locked")?;
        fs::write(&unlocked_file, b"free")?;

        let snapshot = ScanSnapshot {
            roots: vec![root.clone()],
            items: vec![
                make_item(0, "locked.dat", false, false),
                make_item(0, "free.dat", false, false),
            ],
            ..Default::default()
        };
        let policy = default_policy(&root);

        let target_dir = root.join("Archive");
        let locked_dst = target_dir.join("locked.dat");
        let unlocked_dst = target_dir.join("free.dat");
        let plan = OrganizationPlan::<Draft>::new(vec![
            PlanOp::CreateDir {
                path: target_dir.clone(),
            },
            PlanOp::Move {
                src: locked_file.clone(),
                dst: locked_dst.clone(),
                reason: "archive".to_owned(),
            },
            PlanOp::Move {
                src: unlocked_file.clone(),
                dst: unlocked_dst.clone(),
                reason: "archive".to_owned(),
            },
        ]);

        let validated = plan.validate(&snapshot, &policy)?;
        let approved = validated.approve(&ApprovalSelection {
            enabled_op_ids: HashSet::from([0, 1, 2]),
            renamed_target_dirs: HashMap::new(),
        })?;

        // Open an exclusive handle (share_mode = 0) on Windows to trigger a sharing violation.
        let lock_guard = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked_file)?;

        let store = JournalStore::new(journal_dir, 20);
        let cancel = AtomicBool::new(false);
        let report = approved.execute(&store, &cancel, None)?;

        assert_eq!(report.committed_moves, 1);
        assert_eq!(report.failed_ops.len(), 1);
        assert_eq!(report.failed_ops[0].src, locked_file);
        assert!(locked_file.exists());
        assert!(!locked_dst.exists());
        assert!(!unlocked_file.exists());
        assert!(unlocked_dst.exists());

        drop(lock_guard);

        let undo = store.undo_transaction(report.tx_id)?;
        assert_eq!(undo.restored_moves, 1);
        assert_eq!(undo.failed_restores.len(), 0);
        assert!(unlocked_file.exists());
        assert!(!unlocked_dst.exists());
        assert!(!target_dir.exists());

        Ok(())
    }

    #[test]
    fn detects_incomplete_in_progress_journal_for_crash_recovery_and_prunes_beyond_20()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let root = tmp.path().join("data");
        let journal_dir = tmp.path().join("journals");
        fs::create_dir_all(&root)?;

        let store = JournalStore::new(journal_dir.clone(), 20);

        // Execute 22 tiny completed transactions to verify pruning beyond 20.
        let policy = default_policy(&root);
        let cancel = AtomicBool::new(false);
        for idx in 0..22 {
            let name = format!("f_{idx}.txt");
            let src = root.join(&name);
            fs::write(&src, b"x")?;
            let snapshot = ScanSnapshot {
                roots: vec![root.clone()],
                items: vec![make_item(0, &name, false, false)],
                ..Default::default()
            };
            let dst = root.join("Done").join(&name);
            let plan = OrganizationPlan::<Draft>::new(vec![PlanOp::Move {
                src,
                dst,
                reason: "batch".to_owned(),
            }]);
            let validated = plan.validate(&snapshot, &policy)?;
            let approved = validated.approve(&ApprovalSelection {
                enabled_op_ids: HashSet::from([0]),
                renamed_target_dirs: HashMap::new(),
            })?;
            let _ = approved.execute(&store, &cancel, None)?;
        }

        let recent = store.list_recent()?;
        assert_eq!(recent.len(), 20);

        // Simulate an interrupted InProgress journal left behind by a crash.
        let crash_id = Uuid::new_v4();
        let crash_path = journal_dir.join(format!("{crash_id}.jsonl"));
        let crash_contents = format!(
            "{{\"type\":\"Header\",\"tx_id\":\"{crash_id}\",\"created_at_ns\":1700000000000000000}}\n\
             {{\"type\":\"Intent\",\"op_index\":0,\"src\":\"C:\\\\a.txt\",\"dst\":\"C:\\\\b.txt\"}}\n"
        );
        fs::write(&crash_path, crash_contents)?;

        let incomplete = store.find_incomplete_transactions()?;
        assert_eq!(incomplete.len(), 1);
        assert_eq!(incomplete[0].tx_id, crash_id);
        assert_eq!(incomplete[0].status, TransactionStatus::InProgress);

        Ok(())
    }

    #[test]
    fn tolerates_truncated_trailing_line_and_rejects_corrupt_middle_line()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let journal_dir = tmp.path().join("journals");
        fs::create_dir_all(&journal_dir)?;

        let store = JournalStore::new(journal_dir.clone(), 20);
        let crash_id = Uuid::new_v4();
        let crash_path = journal_dir.join(format!("{crash_id}.jsonl"));
        let truncated_contents = format!(
            "{{\"type\":\"Header\",\"tx_id\":\"{crash_id}\",\"created_at_ns\":1700000000000000000}}\n\
             {{\"type\":\"Intent\",\"op_index\":0,\"src\":\"C:\\\\a.txt\",\"dst\":\"C:\\\\b.txt\"}}\n\
             {{\"type\":\"Committed\",\"op_index\":0,\"src\":\"C:\\\\a.tx\n"
        );
        fs::write(&crash_path, truncated_contents)?;

        let incomplete = store.find_incomplete_transactions()?;
        assert_eq!(incomplete.len(), 1);
        assert_eq!(incomplete[0].tx_id, crash_id);
        assert_eq!(incomplete[0].status, TransactionStatus::InProgress);

        let recent = store.list_recent()?;
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].tx_id, crash_id);

        // A corrupt non-final line must be skipped by directory scans (list_recent /
        // find_incomplete_transactions), while direct undo_transaction still returns AiError::Json.
        let corrupt_id = Uuid::new_v4();
        let corrupt_path = journal_dir.join(format!("{corrupt_id}.jsonl"));
        let corrupt_contents = format!(
            "{{\"type\":\"Header\",\"tx_id\":\"{corrupt_id}\",\"created_at_ns\":1700000000000000001}}\n\
             {{\"type\":\"Intent\",\"corrupt\n\
             {{\"type\":\"Completed\",\"created_dirs\":0,\"committed_moves\":0,\"failed_ops\":0,\"cancelled\":false}}\n"
        );
        fs::write(&corrupt_path, corrupt_contents)?;

        let recent_after = store.list_recent()?;
        assert_eq!(recent_after.len(), 1);
        assert_eq!(recent_after[0].tx_id, crash_id);

        let Err(err) = store.undo_transaction(corrupt_id) else {
            panic!("undo_transaction on corrupt non-final line must fail");
        };
        assert!(matches!(err, AiError::Json(_)), "unexpected error: {err:?}");

        Ok(())
    }

    #[test]
    fn re_undo_is_rejected_and_dangling_intent_is_reconciled()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = test_tempdir()?;
        let journal_dir = tmp.path().join("journals");
        let root = tmp.path().join("workspace");
        fs::create_dir_all(&journal_dir)?;
        fs::create_dir_all(root.join("Dest"))?;

        let src_file = root.join("orphan.txt");
        let dst_file = root.join("Dest").join("orphan.txt");
        // Simulate crash after move_path_safe(src -> dst) succeeded, before Committed was flushed.
        fs::write(&dst_file, "important data")?;

        let tx_id = Uuid::new_v4();
        let j_path = journal_dir.join(format!("{tx_id}.jsonl"));
        let src_escaped = src_file.to_string_lossy().replace('\\', "\\\\");
        let dst_escaped = dst_file.to_string_lossy().replace('\\', "\\\\");
        let contents = format!(
            "{{\"type\":\"Header\",\"tx_id\":\"{tx_id}\",\"created_at_ns\":1700000000000000002}}\n\
             {{\"type\":\"Intent\",\"op_index\":0,\"src\":\"{src_escaped}\",\"dst\":\"{dst_escaped}\"}}\n"
        );
        fs::write(&j_path, contents)?;

        let store = JournalStore::new(journal_dir, 20);
        let incomplete = store.find_incomplete_transactions()?;
        assert_eq!(incomplete.len(), 1);
        assert_eq!(incomplete[0].committed_moves, 1);

        let report = store.undo_transaction(tx_id)?;
        assert_eq!(report.restored_moves, 1);
        assert_eq!(report.failed_restores.len(), 0);
        assert!(src_file.exists());
        assert!(!dst_file.exists());

        let Err(err) = store.undo_transaction(tx_id) else {
            panic!("second undo of already rolled-back transaction must fail");
        };
        assert!(
            matches!(err, AiError::Journal(_)),
            "unexpected error: {err:?}"
        );

        Ok(())
    }

    #[test]
    fn rejects_move_whose_source_is_not_in_scan_snapshot() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmp = test_tempdir()?;
        let root = tmp.path().join("docs");
        fs::create_dir_all(&root)?;
        fs::write(root.join("present.txt"), "ok")?;
        fs::write(root.join("unscanned.txt"), "ghost")?;

        let snap = ScanSnapshot {
            roots: vec![root.clone()],
            items: vec![ScannedItem {
                rel_path: CompactString::from("present.txt"),
                root_index: 0,
                is_dir: false,
                is_atomic_unit: false,
                atomic_kind: None,
                is_cloud_placeholder: false,
                is_ambiguous: false,
                size: 2,
                modified_ns: 0,
                local_summary: None,
            }],
            ..ScanSnapshot::default()
        };
        let policy = SafetyPolicy {
            source_roots: vec![root.clone()],
            allowed_target_roots: vec![root.clone()],
            allow_rename_ambiguous: false,
            exclude_cloud_placeholders: true,
        };
        let plan = OrganizationPlan::new(vec![PlanOp::Move {
            src: root.join("unscanned.txt"),
            dst: root.join("Sorted").join("unscanned.txt"),
            reason: "should fail".to_owned(),
        }]);
        let err = plan
            .validate(&snap, &policy)
            .expect_err("src not in snapshot must be rejected");
        assert!(matches!(err, PlanValidationError::SourceNotInSnapshot(_)));
        Ok(())
    }
}
