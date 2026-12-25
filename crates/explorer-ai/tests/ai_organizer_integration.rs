//! Integration tests for `AiProvider`, `ChunkedPlanner`, and end-to-end AI organization.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use compact_str::CompactString;
use explorer_core::{AiLanguageMode, Locale};
use explorer_fs::ExtInterner;
use tempfile::TempDir;

use explorer_ai::{
    AiError, AiProvider, ApprovalSelection, ChunkedPlanner, ConflictResolution, JournalStore,
    OrganizationPreset, PlanRequest, PlannerOptions, RawAiOp, RawAiPlan, SafetyPolicy, ScanConfig,
    ScanDepth, ScanSnapshot, ScannedItem, scan_for_organization,
};

type TestResult = Result<(), Box<dyn Error>>;
type ResponderFn = Box<dyn Fn(usize, &PlanRequest) -> RawAiPlan + Send + Sync>;

fn test_tempdir() -> Result<TempDir, std::io::Error> {
    // Windows `TempDir::new()` defaults to `%LOCALAPPDATA%\Temp`, which is under `AppData`
    // and intentionally rejected by `is_forbidden_system_path`.
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base)?;
    let canonical_base = explorer_fs::canonicalize_win32(&base).unwrap_or(base);
    tempfile::tempdir_in(&canonical_base)
}

struct RecordingProvider {
    id: &'static str,
    local: bool,
    calls: Mutex<Vec<PlanRequest>>,
    responder: ResponderFn,
}

impl AiProvider for RecordingProvider {
    fn id(&self) -> &str {
        self.id
    }

    fn is_local(&self) -> bool {
        self.local
    }

    fn propose_plan<'a>(
        &'a self,
        req: &'a PlanRequest,
    ) -> Pin<Box<dyn Future<Output = Result<RawAiPlan, AiError>> + Send + 'a>> {
        Box::pin(async move {
            let mut calls = self
                .calls
                .lock()
                .map_err(|e| AiError::InvalidResponse(e.to_string()))?;
            let call_idx = calls.len();
            calls.push(req.clone());
            drop(calls);
            Ok((self.responder)(call_idx, req))
        })
    }
}

fn build_600_items() -> Vec<ScannedItem> {
    let mut items = Vec::with_capacity(600);
    for i in 0..200 {
        for (prefix, ext, size) in [
            ("doc", "pdf", 1024),
            ("img", "jpg", 2048),
            ("note", "txt", 512),
        ] {
            items.push(ScannedItem {
                rel_path: CompactString::from(format!("{prefix}_{i:03}.{ext}")),
                root_index: 0,
                is_dir: false,
                is_atomic_unit: false,
                atomic_kind: None,
                is_cloud_placeholder: false,
                is_ambiguous: false,
                size,
                modified_ns: 0,
                local_summary: None,
            });
        }
    }
    items
}

fn setup_e2e_workspace(root: &Path) -> Result<(), std::io::Error> {
    // 1. Atomic .git repository that must remain untouched.
    std::fs::create_dir_all(root.join("my_repo").join(".git"))?;
    std::fs::write(
        root.join("my_repo").join(".git").join("HEAD"),
        "ref: refs/heads/main\n",
    )?;
    std::fs::write(root.join("my_repo").join("main.rs"), "fn main() {}\n")?;

    // 2. Ambiguous files + secret token in notlar.txt.
    std::fs::write(
        root.join("scan_001.pdf"),
        b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\ntrailer\n<<>>\n%%EOF\n",
    )?;
    std::fs::write(
        root.join("notlar.txt"),
        "Toplanti notlari api_key=sk-secret1234567890abcdef",
    )?;

    // 3. Normal file + existing collision at destination.
    std::fs::write(root.join("fatura.pdf"), b"new invoice")?;
    std::fs::create_dir_all(root.join("Belgeler"))?;
    std::fs::write(
        root.join("Belgeler").join("fatura.pdf"),
        b"existing invoice",
    )?;
    Ok(())
}

mod chunked_planner {
    use super::*;

    #[test]
    fn splits_600_items_into_consistent_chunks_sharing_taxonomy() -> TestResult {
        let snapshot = ScanSnapshot {
            roots: vec![std::path::PathBuf::from("C:\\TestRoot")],
            items: build_600_items(),
            cloud_placeholder_count: 0,
            peeked_count: 0,
            skipped_forbidden: 0,
        };

        let provider = RecordingProvider {
            id: "mock-cloud",
            local: false,
            calls: Mutex::new(Vec::new()),
            responder: Box::new(|call_idx, req| {
                let mut ops = Vec::with_capacity(req.snapshot_items.len());
                for item in &req.snapshot_items {
                    let folder = if item.rel_path.ends_with(".pdf") {
                        "Documents"
                    } else if item.rel_path.ends_with(".jpg") {
                        "Images"
                    } else {
                        "Notes"
                    };
                    ops.push(RawAiOp::Move {
                        root_index: item.root_index,
                        src_rel_path: item.rel_path.to_string(),
                        dst_rel_path: format!("{folder}/{}", item.rel_path),
                        reason: format!("chunk {call_idx}"),
                    });
                }
                RawAiPlan {
                    summary: format!("chunk {call_idx} plan"),
                    categories: if call_idx == 0 {
                        vec![
                            "Documents".to_owned(),
                            "Images".to_owned(),
                            "Notes".to_owned(),
                        ]
                    } else {
                        Vec::new()
                    },
                    ops,
                }
            }),
        };

        let opts = PlannerOptions {
            ui_locale: Locale::En,
            language_mode: AiLanguageMode::UiLanguage,
            preset: OrganizationPreset::GeneralCleanup,
            custom_instruction: None,
            allow_rename_ambiguous: true,
            existing_categories: Vec::new(),
        };
        let cancel = AtomicBool::new(false);

        let plan = ChunkedPlanner::plan_snapshot(&provider, &snapshot, &opts, false, &cancel)?;
        assert_eq!(plan.ops().len(), 600);

        let calls = provider
            .calls
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;
        assert_eq!(calls.len(), 2, "600 items should split into 2 chunks");
        assert!(calls[0].snapshot_items.len() <= 350);
        assert!(calls[1].snapshot_items.len() <= 350);
        assert_eq!(
            calls[0].snapshot_items.len() + calls[1].snapshot_items.len(),
            600
        );
        assert_eq!(calls[0].existing_categories.len(), 0);
        assert!(
            calls[1]
                .existing_categories
                .iter()
                .any(|c| c == "Documents")
        );
        assert!(calls[1].existing_categories.iter().any(|c| c == "Images"));
        Ok(())
    }
}

fn build_e2e_provider() -> RecordingProvider {
    RecordingProvider {
        id: "mock-cloud-openai",
        local: false,
        calls: Mutex::new(Vec::new()),
        responder: Box::new(|_, _| RawAiPlan {
            summary: "Organize documents into Belgeler".to_owned(),
            categories: vec!["Belgeler".to_owned()],
            ops: vec![
                RawAiOp::CreateDir {
                    root_index: 0,
                    rel_path: "Belgeler".to_owned(),
                },
                RawAiOp::MoveAndRename {
                    root_index: 0,
                    src_rel_path: "scan_001.pdf".to_owned(),
                    dst_rel_path: "Belgeler/taranan_belge.pdf".to_owned(),
                    reason: "Ambiguous scan renamed".to_owned(),
                },
                RawAiOp::Move {
                    root_index: 0,
                    src_rel_path: "notlar.txt".to_owned(),
                    dst_rel_path: "Belgeler/notlar.txt".to_owned(),
                    reason: "Notes moved to Belgeler".to_owned(),
                },
                RawAiOp::Move {
                    root_index: 0,
                    src_rel_path: "fatura.pdf".to_owned(),
                    dst_rel_path: "Belgeler/fatura.pdf".to_owned(),
                    reason: "Invoice moved to Belgeler".to_owned(),
                },
            ],
        }),
    }
}

mod ai_organizer_integration {
    use super::*;

    #[test]
    fn full_end_to_end_scan_plan_validate_approve_execute_undo() -> TestResult {
        let root_dir = test_tempdir()?;
        let journal_dir = test_tempdir()?;
        let root = root_dir.path();
        setup_e2e_workspace(root)?;

        let cancel = AtomicBool::new(false);
        let scan_cfg = ScanConfig {
            source_roots: vec![root.to_path_buf()],
            max_depth: ScanDepth::TopLevelOnly,
            deep_summary: false,
            exclude_cloud_placeholders: true,
            max_peek_files: 50,
        };
        let interner = ExtInterner::new();
        let snapshot = scan_for_organization(&scan_cfg, &interner, &cancel)?;

        let provider = build_e2e_provider();

        let opts = PlannerOptions {
            ui_locale: Locale::Tr,
            language_mode: AiLanguageMode::UiLanguage,
            preset: OrganizationPreset::GeneralCleanup,
            custom_instruction: None,
            allow_rename_ambiguous: true,
            existing_categories: Vec::new(),
        };

        let draft = ChunkedPlanner::plan_snapshot(&provider, &snapshot, &opts, true, &cancel)?;

        {
            let calls = provider
                .calls
                .lock()
                .map_err(|e| format!("lock poisoned: {e}"))?;
            assert_eq!(calls.len(), 1);
            let notlar_item = calls[0]
                .snapshot_items
                .iter()
                .find(|it| it.rel_path == "notlar.txt")
                .ok_or("notlar.txt missing from prompt")?;
            let snippet = notlar_item
                .snippet
                .as_deref()
                .ok_or("notlar.txt snippet missing")?;
            assert!(!snippet.contains("sk-secret1234567890abcdef"));
            assert!(snippet.contains("[REDACTED]"));
        }

        let policy = SafetyPolicy {
            source_roots: vec![root.to_path_buf()],
            allowed_target_roots: vec![root.to_path_buf()],
            allow_rename_ambiguous: true,
            exclude_cloud_placeholders: true,
        };
        let validated = draft.validate(&snapshot, &policy)?;
        assert!(
            validated
                .resolutions()
                .iter()
                .any(|r| matches!(r, ConflictResolution::AutoRenamed { .. }))
        );

        let all_ids: HashSet<usize> = (0..validated.ops().len()).collect();
        let approved = validated.approve(&ApprovalSelection {
            enabled_op_ids: all_ids,
            renamed_target_dirs: HashMap::default(),
        })?;

        let journal = JournalStore::new(journal_dir.path().to_path_buf(), 20);
        let report = approved.execute(&journal, &cancel, None)?;
        assert_eq!(report.failed_ops.len(), 0);
        assert_eq!(report.committed_moves, 3);

        assert!(root.join("my_repo").join(".git").join("HEAD").exists());
        assert!(root.join("my_repo").join("main.rs").exists());
        assert!(!root.join("scan_001.pdf").exists());
        assert!(!root.join("notlar.txt").exists());
        assert!(!root.join("fatura.pdf").exists());
        assert!(root.join("Belgeler").join("taranan_belge.pdf").exists());
        assert!(root.join("Belgeler").join("notlar.txt").exists());
        assert_eq!(
            std::fs::read(root.join("Belgeler").join("fatura.pdf"))?,
            b"existing invoice"
        );

        let undo = journal.undo_transaction(report.tx_id)?;
        assert_eq!(undo.failed_restores.len(), 0);
        assert!(root.join("scan_001.pdf").exists());
        assert!(root.join("notlar.txt").exists());
        assert_eq!(std::fs::read(root.join("fatura.pdf"))?, b"new invoice");
        assert_eq!(
            std::fs::read(root.join("Belgeler").join("fatura.pdf"))?,
            b"existing invoice"
        );
        assert!(!root.join("Belgeler").join("taranan_belge.pdf").exists());
        assert!(!root.join("Belgeler").join("notlar.txt").exists());
        Ok(())
    }
}
