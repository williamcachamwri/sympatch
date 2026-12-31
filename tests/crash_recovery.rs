use std::fs;

use tempfile::TempDir;

use sympatch::error::SympatchError;
use sympatch::hash;
use sympatch::history::{
    UndoFileSnapshot, begin_wal_transaction_in, list_entries_in, record_transaction_in,
    recover_incomplete_in, redo_transaction_in, undo_transaction_in,
};

#[test]
fn crash_before_any_write_cleans_unapplied_wal_safely() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let f1 = dir.path().join("a.rs");
    let orig = "pub fn a() -> i32 { 1 }\n";
    let next = "pub fn a() -> i32 { 2 }\n";
    fs::write(&f1, orig).unwrap();

    // Simulate process killed right after WAL Prepared was synced, before touching `a.rs`.
    let _tx = begin_wal_transaction_in(
        &hist,
        vec![UndoFileSnapshot {
            path: f1.clone(),
            before_hash: hash::file_hash(orig),
            after_hash: hash::file_hash(next),
            before_content: orig.into(),
            after_content: Some(next.into()),
            existed_before: true,
        }],
        None,
    )
    .unwrap();

    let report = recover_incomplete_in(&hist, false).unwrap();
    assert_eq!(report.wal_entries_checked, 1);
    assert_eq!(report.recovered.len(), 1);
    assert_eq!(report.recovered[0].action, "cleaned_unapplied_wal");
    assert_eq!(fs::read_to_string(&f1).unwrap(), orig);
    assert!(report.manual_intervention_required.is_empty());
}

#[test]
fn crash_mid_batch_rolls_back_modified_and_deletes_created_files() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let f1 = dir.path().join("a.rs");
    let f2_new = dir.path().join("created.rs");
    let f3 = dir.path().join("c.rs");

    let o1 = "pub fn a() -> i32 { 1 }\n";
    let n1 = "pub fn a() -> i32 { 10 }\n";
    let n2 = "pub fn created() -> bool { true }\n";
    let o3 = "pub fn c() -> i32 { 3 }\n";
    let n3 = "pub fn c() -> i32 { 30 }\n";

    // Simulate crash AFTER f1 was modified and f2_new was created, BEFORE f3 was written!
    fs::write(&f1, n1).unwrap();
    fs::write(&f2_new, n2).unwrap();
    fs::write(&f3, o3).unwrap();

    let _tx = begin_wal_transaction_in(
        &hist,
        vec![
            UndoFileSnapshot {
                path: f1.clone(),
                before_hash: hash::file_hash(o1),
                after_hash: hash::file_hash(n1),
                before_content: o1.into(),
                after_content: Some(n1.into()),
                existed_before: true,
            },
            UndoFileSnapshot {
                path: f2_new.clone(),
                before_hash: hash::file_hash(""),
                after_hash: hash::file_hash(n2),
                before_content: String::new(),
                after_content: Some(n2.into()),
                existed_before: false,
            },
            UndoFileSnapshot {
                path: f3.clone(),
                before_hash: hash::file_hash(o3),
                after_hash: hash::file_hash(n3),
                before_content: o3.into(),
                after_content: Some(n3.into()),
                existed_before: true,
            },
        ],
        None,
    )
    .unwrap();

    // Dry-run recovery leaves disk intact
    let dry = recover_incomplete_in(&hist, true).unwrap();
    assert_eq!(dry.recovered[0].action, "rolled_back_partial_commit");
    assert_eq!(fs::read_to_string(&f1).unwrap(), n1);
    assert!(f2_new.exists());

    // Real recovery rolls back f1, deletes f2_new, preserves f3!
    let real = recover_incomplete_in(&hist, false).unwrap();
    assert_eq!(real.recovered[0].action, "rolled_back_partial_commit");
    assert_eq!(fs::read_to_string(&f1).unwrap(), o1);
    assert!(!f2_new.exists());
    assert_eq!(fs::read_to_string(&f3).unwrap(), o3);
}

#[test]
fn crash_after_all_writes_promotes_wal_to_committed_undo_entry() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let f1 = dir.path().join("done.rs");
    let orig = "pub fn x() -> i32 { 1 }\n";
    let next = "pub fn x() -> i32 { 99 }\n";
    // Crash occurred AFTER f1 was written, BEFORE WAL was promoted to undo journal.
    fs::write(&f1, next).unwrap();

    let tx = begin_wal_transaction_in(
        &hist,
        vec![UndoFileSnapshot {
            path: f1.clone(),
            before_hash: hash::file_hash(orig),
            after_hash: hash::file_hash(next),
            before_content: orig.into(),
            after_content: Some(next.into()),
            existed_before: true,
        }],
        None,
    )
    .unwrap();

    let report = recover_incomplete_in(&hist, false).unwrap();
    assert_eq!(report.recovered[0].action, "promoted_committed");
    assert_eq!(list_entries_in(&hist).unwrap().len(), 1);

    // And the promoted transaction is cleanly undoable!
    let u = undo_transaction_in(&hist, Some(&tx), false, false).unwrap();
    assert_eq!(u.files_restored, 1);
    assert_eq!(fs::read_to_string(&f1).unwrap(), orig);
}

#[test]
fn recovery_never_overwrites_externally_modified_files_and_quarantines_corrupt_wal() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let f1 = dir.path().join("ext.rs");
    let orig = "pub fn a() -> i32 { 1 }\n";
    let next = "pub fn a() -> i32 { 2 }\n";
    let external = "pub fn a() -> i32 { 777 }\n";
    fs::write(&f1, external).unwrap();

    let _tx = begin_wal_transaction_in(
        &hist,
        vec![UndoFileSnapshot {
            path: f1.clone(),
            before_hash: hash::file_hash(orig),
            after_hash: hash::file_hash(next),
            before_content: orig.into(),
            after_content: Some(next.into()),
            existed_before: true,
        }],
        None,
    )
    .unwrap();

    // Also plant a truncated/corrupted WAL file!
    fs::write(hist.join("wal").join("999999-corrupt.json"), "{truncated").unwrap();

    let report = recover_incomplete_in(&hist, false).unwrap();
    assert_eq!(report.manual_intervention_required.len(), 1);
    assert_eq!(
        report.manual_intervention_required[0].action,
        "external_modification_detected"
    );
    assert_eq!(fs::read_to_string(&f1).unwrap(), external);
    assert_eq!(report.corrupted_entries.len(), 1);
    assert!(
        hist.join("wal")
            .join("corrupt")
            .join("999999-corrupt.json")
            .exists()
    );
}

#[test]
fn tampered_undo_checksum_rejected_and_redo_enforces_cas() {
    let dir = TempDir::new().unwrap();
    let hist = dir.path().join("hist");
    let f1 = dir.path().join("tamper.rs");
    let orig = "pub fn k() -> i32 { 1 }\n";
    let next = "pub fn k() -> i32 { 2 }\n";
    fs::write(&f1, next).unwrap();

    let id = record_transaction_in(
        &hist,
        vec![UndoFileSnapshot {
            path: f1.clone(),
            before_hash: hash::file_hash(orig),
            after_hash: hash::file_hash(next),
            before_content: orig.into(),
            after_content: Some(next.into()),
            existed_before: true,
        }],
    )
    .unwrap();

    // Tamper with `before_content` in the JSON on disk without updating `integrity_checksum`.
    let entry_path = hist.join(format!("{id}.json"));
    let tampered = fs::read_to_string(&entry_path)
        .unwrap()
        .replace("i32 { 1 }", "i32 { 666 }");
    fs::write(&entry_path, tampered).unwrap();

    let err = undo_transaction_in(&hist, Some(&id), false, false).unwrap_err();
    assert!(matches!(err, SympatchError::TransactionIncomplete { .. }));

    // Fresh clean undo -> external edit -> redo MUST reject with StaleFile unless force=true!
    let hist2 = dir.path().join("hist2");
    fs::write(&f1, next).unwrap();
    let id2 = record_transaction_in(
        &hist2,
        vec![UndoFileSnapshot {
            path: f1.clone(),
            before_hash: hash::file_hash(orig),
            after_hash: hash::file_hash(next),
            before_content: orig.into(),
            after_content: Some(next.into()),
            existed_before: true,
        }],
    )
    .unwrap();
    undo_transaction_in(&hist2, Some(&id2), false, false).unwrap();
    assert_eq!(fs::read_to_string(&f1).unwrap(), orig);

    // External modification after undo blocks redo!
    fs::write(&f1, "pub fn k() -> i32 { 555 }\n").unwrap();
    let redo_err = redo_transaction_in(&hist2, Some(&id2), false, false).unwrap_err();
    assert!(matches!(redo_err, SympatchError::StaleFile { .. }));
}
