use qiwo_sync::changes::{self, ApplyKind, Purpose};
use std::{fs, path::PathBuf};

#[test]
fn sync_future_can_run_on_the_desktop_background_executor() {
    use qiwo_sync::{
        sync_engine::SyncEngine,
        types::{Frontend, SyncMode, SyncRequest},
    };
    fn assert_send<T: Send>(_: T) {}
    let engine = SyncEngine::new();
    assert_send(engine.execute(SyncRequest {
        frontend: Frontend::Weasel,
        rime_user_dir: PathBuf::from("/unused"),
        remote_url: None,
        username: None,
        password: None,
        device_id: "unused".into(),
        mode: SyncMode::Sync,
        frost_dir: None,
        dry_run: true,
    }));
}
struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "qiwo-applied-{}",
            qiwo_sync::lifecycle::random_id().unwrap()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn put(&self, path: &str, bytes: &[u8]) {
        let staged = self.0.join("staged");
        fs::write(&staged, bytes).unwrap();
        changes::apply(&self.0, path, Some(&staged), "current").unwrap();
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn classification_does_not_confuse_base_dictionaries_with_learning_snapshots() {
    let cases = [
        ("sync/other/pinyin.userdb.txt", Purpose::LearningSnapshot),
        ("sync/current/pinyin.userdb.txt", Purpose::Unknown),
        ("sync/other/base.dict.yaml", Purpose::SnapshotArchive),
        ("base.dict.yaml", Purpose::Dictionary),
        ("custom_phrase.txt", Purpose::Dictionary),
        ("rime.schema.yaml", Purpose::Schema),
        ("default.custom.yaml", Purpose::Configuration),
        ("sync/other/arbitrary.txt", Purpose::Unknown),
        ("sync/other/some.yaml", Purpose::Unknown),
        (".qiwo-sync/backup.dict.yaml", Purpose::Internal),
        (".qiwo-sync-manifest.json", Purpose::Internal),
        ("sync/other/user.yaml", Purpose::Internal),
    ];
    for (path, expected) in cases {
        assert_eq!(changes::classify(path, "current"), expected, "{path}");
    }
}
#[test]
fn only_changed_applied_content_produces_pending_work() {
    let root = Root::new();
    root.put("sync/other/words.userdb.txt", b"words");
    root.put("default.custom.yaml", b"configuration");
    root.put("sync/other/unknown.txt", b"unknown");
    root.put("sync/other/user.yaml", b"internal");
    root.put("default.custom.yaml", b"configuration");
    let state = changes::state(&root.0).unwrap();
    assert_eq!(state.pending_merge.len(), 1);
    assert_eq!(state.pending_deploy.len(), 1);
    assert_eq!(state.unknown.len(), 1);
    assert_eq!(state.pending_deploy[0].operation, "added");
    root.put("default.custom.yaml", b"new configuration");
    changes::apply(&root.0, "default.custom.yaml", None, "current").unwrap();
    let state = changes::state(&root.0).unwrap();
    let kinds: Vec<_> = state
        .pending_deploy
        .iter()
        .map(|c| c.operation.as_str())
        .collect();
    assert!(kinds.contains(&"modified") && kinds.contains(&"deleted"));
}
#[test]
fn successful_deployment_cannot_acknowledge_changes_arriving_during_deployment() {
    let root = Root::new();
    root.put("default.custom.yaml", b"first");
    let task = changes::begin(&root.0, ApplyKind::Deploy).unwrap();
    root.put("default.custom.yaml", b"second");
    changes::complete(&root.0, &task.id, "succeeded").unwrap();
    let state = changes::state(&root.0).unwrap();
    assert_eq!(state.pending_deploy.len(), 1);
    assert_eq!(state.pending_deploy[0].operation, "modified");
    assert!(changes::complete(&root.0, &task.id, "succeeded").is_err());
}
#[test]
fn failure_and_cancellation_preserve_pending_work_after_restart() {
    let root = Root::new();
    root.put("sync/other/words.userdb.txt", b"words");
    for outcome in ["failed", "cancelled"] {
        let task = changes::begin(&root.0, ApplyKind::Merge).unwrap();
        changes::complete(&root.0, &task.id, outcome).unwrap();
        assert_eq!(changes::state(&root.0).unwrap().pending_merge.len(), 1);
    }
    let task = changes::begin(&root.0, ApplyKind::Merge).unwrap();
    changes::complete(&root.0, &task.id, "succeeded").unwrap();
    assert!(changes::state(&root.0).unwrap().pending_merge.is_empty());
}
#[test]
fn file_failure_is_separate_from_already_applied_configuration_changes() {
    let root = Root::new();
    let run = qiwo_sync::lifecycle::random_id().unwrap();
    changes::file_result(&root.0, &run, "running").unwrap();
    root.put("default.custom.yaml", b"applied");
    changes::file_result(&root.0, &run, "failed").unwrap();
    let state = changes::state(&root.0).unwrap();
    assert_eq!(state.file_sync.unwrap().outcome, "failed");
    assert_eq!(state.pending_deploy.len(), 1);
}

#[test]
fn cancellation_is_scoped_and_survives_later_phase_updates() {
    let root = Root::new();
    let task = changes::native_task(&root.0, None, Some("waiting-merge"), false).unwrap();
    assert!(changes::native_task(&root.0, Some(&"f".repeat(64)), None, true).is_err());
    changes::native_task(&root.0, Some(&task.id), None, true).unwrap();
    let updated = changes::native_task(&root.0, Some(&task.id), Some("merging"), false).unwrap();
    assert!(updated.cancel_requested);
    assert!(
        root.0
            .join(".qiwo-sync/native-cancel")
            .join(&task.id)
            .is_file()
    );
    changes::native_task(&root.0, Some(&task.id), Some("cancelled"), false).unwrap();
    assert!(
        !root
            .0
            .join(".qiwo-sync/native-cancel")
            .join(&task.id)
            .exists()
    );
    assert!(changes::native_task(&root.0, Some(&task.id), Some("network"), false).is_err());
    assert!(changes::native_task(&root.0, Some(&task.id), None, true).is_err());
}

#[test]
fn notifications_only_claim_new_deployment_changes_and_do_not_acknowledge_them() {
    let root = Root::new();
    root.put("default.custom.yaml", b"first");
    assert_eq!(changes::claim_deploy_notification(&root.0).unwrap(), 1);
    assert_eq!(changes::claim_deploy_notification(&root.0).unwrap(), 0);
    assert_eq!(changes::state(&root.0).unwrap().pending_deploy.len(), 1);
    root.put("default.custom.yaml", b"second");
    assert_eq!(changes::claim_deploy_notification(&root.0).unwrap(), 1);
    assert_eq!(changes::state(&root.0).unwrap().pending_deploy.len(), 2);
}

#[test]
fn deployment_hint_survives_failure_and_preserves_new_generations() {
    let root = Root::new();
    root.put("default.custom.yaml", b"first");
    let hint = || {
        serde_json::from_slice::<serde_json::Value>(
            &fs::read(root.0.join(".qiwo-sync/deploy-hint.json")).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(hint()["hasPendingDeploy"], true);
    let failed = changes::begin(&root.0, ApplyKind::Deploy).unwrap();
    changes::complete(&root.0, &failed.id, "failed").unwrap();
    assert_eq!(hint()["hasPendingDeploy"], true);
    let task = changes::begin(&root.0, ApplyKind::Deploy).unwrap();
    root.put("default.custom.yaml", b"second");
    changes::complete(&root.0, &task.id, "succeeded").unwrap();
    assert_eq!(hint()["hasPendingDeploy"], true);
    let task = changes::begin(&root.0, ApplyKind::Deploy).unwrap();
    changes::complete(&root.0, &task.id, "succeeded").unwrap();
    assert_eq!(hint()["hasPendingDeploy"], false);
}

#[test]
fn orphaned_owner_is_reported_as_interrupted_after_restart() {
    let root = Root::new();
    let task = changes::native_task(&root.0, None, Some("merging"), false).unwrap();
    assert!(changes::native_active(&task));
    let mut data = serde_json::to_value(task).unwrap();
    data["ownerStamp"] = serde_json::json!("a different process creation identity");
    fs::write(
        root.0.join(".qiwo-sync/native-task.json"),
        serde_json::to_vec(&data).unwrap(),
    )
    .unwrap();
    assert_eq!(
        changes::state(&root.0).unwrap().native_task.unwrap().phase,
        "interrupted"
    );
    assert!(!changes::native_active(
        &changes::native_state(&root.0).unwrap().unwrap()
    ));
    root.put("sync/old/words.userdb.txt", b"still pending");
    assert_eq!(changes::state(&root.0).unwrap().pending_merge.len(), 1);
}

#[test]
fn completed_metadata_history_stays_bounded_without_clearing_pending_files() {
    let root = Root::new();
    root.put("default.custom.yaml", b"pending");
    for _ in 0..24 {
        let task = changes::begin(&root.0, ApplyKind::Deploy).unwrap();
        changes::complete(&root.0, &task.id, "failed").unwrap();
    }
    let state = changes::state(&root.0).unwrap();
    assert_eq!(state.apply_tasks.len(), 16);
    assert_eq!(state.pending_deploy.len(), 1);
}

#[test]
fn unacknowledged_native_work_survives_restart_and_intents_require_applied_bytes() {
    let root = Root::new();
    root.put("default.custom.yaml", b"applied");
    let task = changes::begin(&root.0, ApplyKind::Deploy).unwrap();
    let state = changes::state(&root.0).unwrap();
    assert_eq!(state.apply_tasks[0].id, task.id);
    assert_eq!(state.pending_deploy.len(), 1);
    let mut event = state.pending_deploy[0].clone();
    event.committed = false;
    let path = root
        .0
        .join(".qiwo-sync/applied-changes")
        .join(format!("{}.json", event.id));
    fs::write(&path, serde_json::to_vec(&event).unwrap()).unwrap();
    assert_eq!(changes::state(&root.0).unwrap().pending_deploy.len(), 1);
    fs::write(root.0.join("default.custom.yaml"), b"not applied").unwrap();
    assert!(changes::state(&root.0).unwrap().pending_deploy.is_empty());
}

#[test]
fn native_owner_reservation_cannot_be_replaced_by_another_task() {
    let root = Root::new();
    let task = changes::native_task(&root.0, None, Some("waiting-export"), false).unwrap();
    assert!(changes::native_task(&root.0, None, Some("waiting-deploy"), false).is_err());
    assert_eq!(
        changes::state(&root.0).unwrap().native_task.unwrap().id,
        task.id
    );
    changes::native_task(&root.0, Some(&task.id), Some("failed"), false).unwrap();
    assert!(changes::native_task(&root.0, None, Some("waiting-merge"), false).is_ok());
}
