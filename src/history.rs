use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{Result, SympatchError};
use crate::hash;
use crate::merge::{atomic_write_file, with_path_locks};
use crate::patch::make_unified_diff;

pub const MAX_HISTORY_ENTRIES: usize = 20;
pub const MAX_IDEMPOTENCY_ENTRIES: usize = 64;

static ENTRY_SEQ: AtomicU64 = AtomicU64::new(0);

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxState {
    Prepared,
    #[default]
    Committed,
    RolledBack,
    Incomplete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoFileSnapshot {
    pub path: PathBuf,
    pub before_hash: String,
    pub after_hash: String,
    pub before_content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_content: Option<String>,
    #[serde(default = "default_true")]
    pub existed_before: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoEntry {
    pub id: String,
    pub created_unix_ms: u64,
    #[serde(default)]
    pub state: TxState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_checksum: Option<String>,
    pub files: Vec<UndoFileSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoFileSummary {
    pub path: String,
    pub before_hash: String,
    pub after_hash: String,
    #[serde(default = "default_true")]
    pub existed_before: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoEntrySummary {
    pub id: String,
    pub created_unix_ms: u64,
    pub state: TxState,
    pub files: Vec<UndoFileSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoFileResult {
    pub path: String,
    pub restored_hash: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    pub diff: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoResult {
    pub entry_id: String,
    pub dry_run: bool,
    pub files_restored: usize,
    pub results: Vec<UndoFileResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryAction {
    pub tx_id: String,
    pub action: String,
    pub files_affected: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub dry_run: bool,
    pub wal_entries_checked: usize,
    pub recovered: Vec<RecoveryAction>,
    pub manual_intervention_required: Vec<RecoveryAction>,
    pub corrupted_entries: Vec<String>,
}

/// Compute BLAKE3 integrity checksum over all snapshots in an entry.
pub fn compute_entry_checksum(files: &[UndoFileSnapshot]) -> String {
    let payload = serde_json::to_vec(files).unwrap_or_default();
    blake3::hash(&payload).to_hex().to_string()
}

/// Verify an entry's embedded integrity checksum if present (legacy entries without checksum pass).
pub fn verify_entry_integrity(entry: &UndoEntry) -> bool {
    match &entry.integrity_checksum {
        Some(expected) => &compute_entry_checksum(&entry.files) == expected,
        None => true,
    }
}

/// Resolve the persistent history directory:
/// 1. `SYMPATCH_HISTORY_DIR` (explicit override / test isolation)
/// 2. `PLUGIN_DATA/history` (set automatically by Antigravity)
/// 3. `~/.sympatch/history` (standalone CLI fallback)
pub fn default_history_dir() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("SYMPATCH_HISTORY_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Ok(plugin_data) = std::env::var("PLUGIN_DATA") {
        let trimmed = plugin_data.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("history"));
        }
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".sympatch").join("history"))
}

pub fn history_disabled() -> bool {
    if std::env::var("SYMPATCH_DISABLE_HISTORY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return true;
    }
    cfg!(test) && std::env::var_os("SYMPATCH_HISTORY_DIR").is_none()
}

fn next_tx_id() -> (String, u64) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = ENTRY_SEQ.fetch_add(1, Ordering::Relaxed);
    (format!("{now_ms:016}-{pid}-{seq:04}"), now_ms)
}

fn write_json_durable(dir: &Path, final_path: &Path, json: &str) -> Result<()> {
    fs::create_dir_all(dir).map_err(|source| SympatchError::Io {
        path: dir.display().to_string(),
        source,
    })?;
    let stem = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("entry");
    let pid = std::process::id();
    let seq = ENTRY_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".{stem}.{pid}.{seq}.tmp"));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(json.as_bytes())?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(SympatchError::Io {
            path: tmp_path.display().to_string(),
            source,
        });
    }
    if let Err(source) = fs::rename(&tmp_path, final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SympatchError::Io {
            path: final_path.display().to_string(),
            source,
        });
    }
    Ok(())
}

/// Write a durable `Prepared` WAL entry BEFORE touching any target files on disk.
/// Returns `Some(tx_id)` when history is enabled, or `None` when disabled.
pub fn begin_wal_transaction(
    files: Vec<UndoFileSnapshot>,
    idempotency_key: Option<String>,
) -> Option<String> {
    if files.is_empty() || history_disabled() {
        return None;
    }
    let dir = default_history_dir()?;
    begin_wal_transaction_in(&dir, files, idempotency_key).ok()
}

pub fn begin_wal_transaction_in(
    dir: &Path,
    files: Vec<UndoFileSnapshot>,
    idempotency_key: Option<String>,
) -> Result<String> {
    if files.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: "cannot begin empty WAL transaction".into(),
        });
    }
    let wal_dir = dir.join("wal");
    let (id, created_unix_ms) = next_tx_id();
    let checksum = compute_entry_checksum(&files);
    let entry = UndoEntry {
        id: id.clone(),
        created_unix_ms,
        state: TxState::Prepared,
        idempotency_key,
        integrity_checksum: Some(checksum),
        files,
    };
    let json = serde_json::to_string(&entry).map_err(|e| SympatchError::InvalidOperation {
        message: format!("failed to serialize WAL entry: {e}"),
    })?;
    write_json_durable(&wal_dir, &wal_dir.join(format!("{id}.json")), &json)?;
    Ok(id)
}

/// Promote a `Prepared` WAL entry to a committed Undo journal entry and clear the WAL marker.
pub fn commit_wal_transaction(tx_id: &str) -> Option<String> {
    if history_disabled() {
        return None;
    }
    let dir = default_history_dir()?;
    commit_wal_transaction_in(&dir, tx_id).ok()
}

pub fn commit_wal_transaction_in(dir: &Path, tx_id: &str) -> Result<String> {
    let wal_path = dir.join("wal").join(format!("{tx_id}.json"));
    let raw = fs::read_to_string(&wal_path).map_err(|source| SympatchError::Io {
        path: wal_path.display().to_string(),
        source,
    })?;
    let mut entry: UndoEntry =
        serde_json::from_str(&raw).map_err(|e| SympatchError::TransactionIncomplete {
            tx_id: tx_id.to_string(),
            state: "corrupt_wal".into(),
            details: format!("failed to decode WAL entry: {e}"),
        })?;
    entry.state = TxState::Committed;
    entry.integrity_checksum = Some(compute_entry_checksum(&entry.files));
    let json = serde_json::to_string(&entry).map_err(|e| SympatchError::InvalidOperation {
        message: format!("failed to serialize committed undo entry: {e}"),
    })?;
    write_json_durable(dir, &dir.join(format!("{tx_id}.json")), &json)?;
    let _ = fs::remove_file(&wal_path);
    // Any new committed edit clears stale redo history so redo stays linear.
    clear_redo_in(dir);
    prune_old_entries(dir, MAX_HISTORY_ENTRIES);
    Ok(tx_id.to_string())
}

/// Mark a WAL transaction cleanly rolled back (removing its WAL file) or `Incomplete` if rollback failed.
pub fn abort_wal_transaction(tx_id: &str, rollback_succeeded: bool) {
    if history_disabled() {
        return;
    }
    if let Some(dir) = default_history_dir() {
        let _ = abort_wal_transaction_in(&dir, tx_id, rollback_succeeded);
    }
}

pub fn abort_wal_transaction_in(dir: &Path, tx_id: &str, rollback_succeeded: bool) -> Result<()> {
    let wal_dir = dir.join("wal");
    let wal_path = wal_dir.join(format!("{tx_id}.json"));
    if rollback_succeeded {
        let _ = fs::remove_file(&wal_path);
        return Ok(());
    }
    if let Ok(raw) = fs::read_to_string(&wal_path)
        && let Ok(mut entry) = serde_json::from_str::<UndoEntry>(&raw)
    {
        entry.state = TxState::Incomplete;
        entry.integrity_checksum = Some(compute_entry_checksum(&entry.files));
        if let Ok(json) = serde_json::to_string(&entry) {
            let _ = write_json_durable(&wal_dir, &wal_path, &json);
        }
    }
    Ok(())
}

/// Best-effort direct record of a committed transaction (used by PreToolUse hook & direct tests).
pub fn record_transaction(files: Vec<UndoFileSnapshot>) -> Option<String> {
    if files.is_empty() || history_disabled() {
        return None;
    }
    let dir = default_history_dir()?;
    record_transaction_in(&dir, files).ok()
}

pub fn record_transaction_in(dir: &Path, files: Vec<UndoFileSnapshot>) -> Result<String> {
    if files.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: "cannot record empty undo transaction".into(),
        });
    }
    let (id, created_unix_ms) = next_tx_id();
    let checksum = compute_entry_checksum(&files);
    let entry = UndoEntry {
        id: id.clone(),
        created_unix_ms,
        state: TxState::Committed,
        idempotency_key: None,
        integrity_checksum: Some(checksum),
        files,
    };
    let json = serde_json::to_string(&entry).unwrap_or_else(|_| "{}".into());
    write_json_durable(dir, &dir.join(format!("{id}.json")), &json)?;
    clear_redo_in(dir);
    prune_old_entries(dir, MAX_HISTORY_ENTRIES);
    Ok(id)
}

fn clear_redo_in(dir: &Path) {
    let redo_dir = dir.join("redo");
    if let Ok(rd) = fs::read_dir(&redo_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "json") {
                let _ = fs::remove_file(p);
            }
        }
    }
}

/// Look up a previously stored idempotent receipt by caller-supplied key.
pub fn lookup_idempotency<T: DeserializeOwned>(key: &str) -> Option<T> {
    if key.trim().is_empty() || history_disabled() {
        return None;
    }
    let dir = default_history_dir()?;
    lookup_idempotency_in(&dir, key)
}

pub fn lookup_idempotency_in<T: DeserializeOwned>(dir: &Path, key: &str) -> Option<T> {
    let k = hash::path_lock_key(key.trim());
    let path = dir.join("idempotency").join(format!("{k}.json"));
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<T>(&raw).ok()
}

/// Store a durable receipt for an idempotency key so retries never duplicate side effects.
pub fn store_idempotency<T: Serialize>(key: &str, receipt: &T) {
    if key.trim().is_empty() || history_disabled() {
        return;
    }
    if let Some(dir) = default_history_dir() {
        let _ = store_idempotency_in(&dir, key, receipt);
    }
}

pub fn store_idempotency_in<T: Serialize>(dir: &Path, key: &str, receipt: &T) -> Result<()> {
    let idem_dir = dir.join("idempotency");
    let k = hash::path_lock_key(key.trim());
    let json = serde_json::to_string(receipt).map_err(|e| SympatchError::InvalidOperation {
        message: format!("failed to serialize idempotency receipt: {e}"),
    })?;
    write_json_durable(&idem_dir, &idem_dir.join(format!("{k}.json")), &json)?;
    prune_old_entries(&idem_dir, MAX_IDEMPOTENCY_ENTRIES);
    Ok(())
}

fn prune_old_entries(dir: &Path, max_keep: usize) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|de| de.path()))
        .filter(|p| {
            p.extension().is_some_and(|e| e == "json")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    if paths.len() <= max_keep {
        return;
    }
    paths.sort();
    let to_remove = paths.len() - max_keep;
    for p in paths.into_iter().take(to_remove) {
        let _ = fs::remove_file(p);
    }
}

pub fn list_entries() -> Result<Vec<UndoEntrySummary>> {
    let dir = default_history_dir().ok_or_else(|| SympatchError::InvalidOperation {
        message: "unable to determine history directory".into(),
    })?;
    list_entries_in(&dir)
}

pub fn list_entries_in(dir: &Path) -> Result<Vec<UndoEntrySummary>> {
    list_summaries_in_subdir(dir)
}

pub fn list_redo_entries() -> Result<Vec<UndoEntrySummary>> {
    let dir = default_history_dir().ok_or_else(|| SympatchError::InvalidOperation {
        message: "unable to determine history directory".into(),
    })?;
    list_redo_entries_in(&dir)
}

pub fn list_redo_entries_in(dir: &Path) -> Result<Vec<UndoEntrySummary>> {
    list_summaries_in_subdir(&dir.join("redo"))
}

fn list_summaries_in_subdir(dir: &Path) -> Result<Vec<UndoEntrySummary>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|source| SympatchError::Io {
            path: dir.display().to_string(),
            source,
        })?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .filter(|p| {
            p.extension().is_some_and(|e| e == "json")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    paths.sort();
    paths.reverse();

    let mut out = Vec::new();
    for p in paths {
        if let Ok(raw) = fs::read_to_string(&p)
            && let Ok(entry) = serde_json::from_str::<UndoEntry>(&raw)
            && verify_entry_integrity(&entry)
        {
            out.push(UndoEntrySummary {
                id: entry.id,
                created_unix_ms: entry.created_unix_ms,
                state: entry.state,
                files: entry
                    .files
                    .into_iter()
                    .map(|f| UndoFileSummary {
                        path: f.path.display().to_string(),
                        before_hash: f.before_hash,
                        after_hash: f.after_hash,
                        existed_before: f.existed_before,
                    })
                    .collect(),
            });
        }
    }
    Ok(out)
}

pub fn undo_transaction(id: Option<&str>, force: bool, dry_run: bool) -> Result<UndoResult> {
    let dir = default_history_dir().ok_or_else(|| SympatchError::InvalidOperation {
        message: "unable to determine history directory".into(),
    })?;
    undo_transaction_in(&dir, id, force, dry_run)
}

/// Atomically undo a recorded transaction with CAS verification (`disk_hash == after_hash`)
/// unless `force == true`. Verifies journal integrity checksum, rolls back cleanly on I/O error
/// (reporting `RollbackFailed` if rollback itself fails), and saves a `redo` snapshot.
pub fn undo_transaction_in(
    dir: &Path,
    id: Option<&str>,
    force: bool,
    dry_run: bool,
) -> Result<UndoResult> {
    let entry_path = resolve_entry_path(dir, id)?;
    let raw = fs::read_to_string(&entry_path).map_err(|source| SympatchError::Io {
        path: entry_path.display().to_string(),
        source,
    })?;
    let mut entry: UndoEntry =
        serde_json::from_str(&raw).map_err(|e| SympatchError::InvalidOperation {
            message: format!("corrupt undo entry {}: {e}", entry_path.display()),
        })?;
    if !verify_entry_integrity(&entry) {
        return Err(SympatchError::TransactionIncomplete {
            tx_id: entry.id.clone(),
            state: "corrupt_checksum".into(),
            details: format!(
                "integrity checksum mismatch for undo entry {}",
                entry_path.display()
            ),
        });
    }

    let lock_paths: Vec<PathBuf> = entry.files.iter().map(|f| f.path.clone()).collect();

    with_path_locks(&lock_paths, || {
        let mut current_snapshots: Vec<Option<String>> = Vec::with_capacity(entry.files.len());
        let mut results: Vec<UndoFileResult> = Vec::with_capacity(entry.files.len());

        for snap in &entry.files {
            let disk_opt = match fs::read_to_string(&snap.path) {
                Ok(s) => Some(s),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && force => None,
                Err(source) => {
                    return Err(SympatchError::Io {
                        path: snap.path.display().to_string(),
                        source,
                    });
                }
            };
            if let Some(ref disk) = disk_opt {
                let disk_hash = hash::file_hash(disk);
                if !force && disk_hash != snap.after_hash {
                    return Err(SympatchError::StaleFile {
                        path: snap.path.display().to_string(),
                        expected_file_hash: snap.after_hash.clone(),
                        actual_file_hash: disk_hash,
                        hint: "file was modified after this transaction; pass force=true to undo anyway"
                            .into(),
                    });
                }
            }
            let diff = make_unified_diff(
                disk_opt.as_deref().unwrap_or(""),
                if snap.existed_before {
                    &snap.before_content
                } else {
                    ""
                },
                &snap.path.display().to_string(),
            );
            results.push(UndoFileResult {
                path: snap.path.display().to_string(),
                restored_hash: snap.before_hash.clone(),
                deleted: !snap.existed_before,
                diff,
            });
            current_snapshots.push(disk_opt);
        }

        if !dry_run {
            let mut restored_indices: Vec<usize> = Vec::new();
            for (idx, snap) in entry.files.iter().enumerate() {
                let step_res: Result<()> = if snap.existed_before {
                    atomic_write_file(&snap.path, &snap.before_content)
                } else if snap.path.exists() {
                    fs::remove_file(&snap.path).map_err(|source| SympatchError::Io {
                        path: snap.path.display().to_string(),
                        source,
                    })
                } else {
                    Ok(())
                };

                if let Err(err) = step_res {
                    let mut rolled_back = Vec::new();
                    let mut failed_paths = Vec::new();
                    for &prev in restored_indices.iter().rev() {
                        if let Some(ref prev_disk) = current_snapshots[prev] {
                            match atomic_write_file(&entry.files[prev].path, prev_disk) {
                                Ok(()) => {
                                    rolled_back.push(entry.files[prev].path.display().to_string())
                                }
                                Err(_) => {
                                    failed_paths.push(entry.files[prev].path.display().to_string())
                                }
                            }
                        }
                    }
                    if !failed_paths.is_empty() {
                        return Err(SympatchError::RollbackFailed {
                            tx_id: entry.id.clone(),
                            rolled_back,
                            failed_paths,
                            reason: format!("undo step failed ({err}) and rollback was incomplete"),
                        });
                    }
                    return Err(err);
                }
                restored_indices.push(idx);
            }

            // Capture current post-patch content into redo entry before removing from undo journal.
            for (snap, cur) in entry.files.iter_mut().zip(current_snapshots) {
                if snap.after_content.is_none() {
                    snap.after_content = cur;
                }
            }
            entry.state = TxState::RolledBack;
            entry.integrity_checksum = Some(compute_entry_checksum(&entry.files));
            let redo_dir = dir.join("redo");
            if let Ok(redo_json) = serde_json::to_string(&entry) {
                let _ = write_json_durable(
                    &redo_dir,
                    &redo_dir.join(format!("{}.json", entry.id)),
                    &redo_json,
                );
                prune_old_entries(&redo_dir, MAX_HISTORY_ENTRIES);
            }
            let _ = fs::remove_file(&entry_path);
        }

        Ok(UndoResult {
            entry_id: entry.id,
            dry_run,
            files_restored: if dry_run { 0 } else { entry.files.len() },
            results,
        })
    })
}

pub fn redo_transaction(id: Option<&str>, force: bool, dry_run: bool) -> Result<UndoResult> {
    let dir = default_history_dir().ok_or_else(|| SympatchError::InvalidOperation {
        message: "unable to determine history directory".into(),
    })?;
    redo_transaction_in(&dir, id, force, dry_run)
}

/// Atomically re-apply a previously undone transaction with CAS verification (`disk_hash == before_hash`).
pub fn redo_transaction_in(
    dir: &Path,
    id: Option<&str>,
    force: bool,
    dry_run: bool,
) -> Result<UndoResult> {
    let redo_dir = dir.join("redo");
    let entry_path = resolve_entry_path(&redo_dir, id)?;
    let raw = fs::read_to_string(&entry_path).map_err(|source| SympatchError::Io {
        path: entry_path.display().to_string(),
        source,
    })?;
    let mut entry: UndoEntry =
        serde_json::from_str(&raw).map_err(|e| SympatchError::InvalidOperation {
            message: format!("corrupt redo entry {}: {e}", entry_path.display()),
        })?;
    if !verify_entry_integrity(&entry) {
        return Err(SympatchError::TransactionIncomplete {
            tx_id: entry.id.clone(),
            state: "corrupt_checksum".into(),
            details: format!(
                "integrity checksum mismatch for redo entry {}",
                entry_path.display()
            ),
        });
    }

    let lock_paths: Vec<PathBuf> = entry.files.iter().map(|f| f.path.clone()).collect();
    with_path_locks(&lock_paths, || {
        let mut current_snapshots: Vec<Option<String>> = Vec::with_capacity(entry.files.len());
        let mut results: Vec<UndoFileResult> = Vec::with_capacity(entry.files.len());

        for snap in &entry.files {
            let Some(ref target_after) = snap.after_content else {
                return Err(SympatchError::InvalidOperation {
                    message: format!(
                        "redo entry '{}' lacks after_content for {}",
                        entry.id,
                        snap.path.display()
                    ),
                });
            };
            let disk_opt = if snap.path.exists() {
                Some(
                    fs::read_to_string(&snap.path).map_err(|source| SympatchError::Io {
                        path: snap.path.display().to_string(),
                        source,
                    })?,
                )
            } else {
                None
            };

            if !force {
                if snap.existed_before {
                    let Some(ref disk) = disk_opt else {
                        return Err(SympatchError::StaleFile {
                            path: snap.path.display().to_string(),
                            expected_file_hash: snap.before_hash.clone(),
                            actual_file_hash: "<missing>".into(),
                            hint: "file was deleted since undo; pass force=true to redo anyway"
                                .into(),
                        });
                    };
                    let disk_hash = hash::file_hash(disk);
                    if disk_hash != snap.before_hash {
                        return Err(SympatchError::StaleFile {
                            path: snap.path.display().to_string(),
                            expected_file_hash: snap.before_hash.clone(),
                            actual_file_hash: disk_hash,
                            hint: "file was modified since undo; pass force=true to redo anyway"
                                .into(),
                        });
                    }
                } else if let Some(ref disk) = disk_opt {
                    return Err(SympatchError::StaleFile {
                        path: snap.path.display().to_string(),
                        expected_file_hash: "<absent>".into(),
                        actual_file_hash: hash::file_hash(disk),
                        hint:
                            "file was recreated externally since undo; pass force=true to overwrite"
                                .into(),
                    });
                }
            }

            let diff = make_unified_diff(
                disk_opt.as_deref().unwrap_or(""),
                target_after,
                &snap.path.display().to_string(),
            );
            results.push(UndoFileResult {
                path: snap.path.display().to_string(),
                restored_hash: snap.after_hash.clone(),
                deleted: false,
                diff,
            });
            current_snapshots.push(disk_opt);
        }

        if !dry_run {
            let mut applied: Vec<usize> = Vec::new();
            for (idx, snap) in entry.files.iter().enumerate() {
                let target_after = snap.after_content.as_deref().unwrap();
                if let Err(err) = atomic_write_file(&snap.path, target_after) {
                    let mut rolled_back = Vec::new();
                    let mut failed_paths = Vec::new();
                    for &prev in applied.iter().rev() {
                        let rb_res = if let Some(ref prev_disk) = current_snapshots[prev] {
                            atomic_write_file(&entry.files[prev].path, prev_disk)
                        } else {
                            fs::remove_file(&entry.files[prev].path).map_err(|source| {
                                SympatchError::Io {
                                    path: entry.files[prev].path.display().to_string(),
                                    source,
                                }
                            })
                        };
                        match rb_res {
                            Ok(()) => {
                                rolled_back.push(entry.files[prev].path.display().to_string())
                            }
                            Err(_) => {
                                failed_paths.push(entry.files[prev].path.display().to_string())
                            }
                        }
                    }
                    if !failed_paths.is_empty() {
                        return Err(SympatchError::RollbackFailed {
                            tx_id: entry.id.clone(),
                            rolled_back,
                            failed_paths,
                            reason: format!("redo failed ({err}) and rollback was incomplete"),
                        });
                    }
                    return Err(err);
                }
                applied.push(idx);
            }

            entry.state = TxState::Committed;
            entry.integrity_checksum = Some(compute_entry_checksum(&entry.files));
            if let Ok(undo_json) = serde_json::to_string(&entry) {
                let _ =
                    write_json_durable(dir, &dir.join(format!("{}.json", entry.id)), &undo_json);
                prune_old_entries(dir, MAX_HISTORY_ENTRIES);
            }
            let _ = fs::remove_file(&entry_path);
        }

        Ok(UndoResult {
            entry_id: entry.id,
            dry_run,
            files_restored: if dry_run { 0 } else { entry.files.len() },
            results,
        })
    })
}

/// Inspect `<history_dir>/wal/` for incomplete/crashed transactions and reconcile safely.
pub fn recover_incomplete_transactions(dry_run: bool) -> Result<RecoveryReport> {
    let dir = default_history_dir().ok_or_else(|| SympatchError::InvalidOperation {
        message: "unable to determine history directory".into(),
    })?;
    recover_incomplete_in(&dir, dry_run)
}

pub fn recover_incomplete_in(dir: &Path, dry_run: bool) -> Result<RecoveryReport> {
    let wal_dir = dir.join("wal");
    let mut report = RecoveryReport {
        dry_run,
        ..Default::default()
    };
    if !wal_dir.exists() {
        return Ok(report);
    }

    let mut wal_paths: Vec<PathBuf> = fs::read_dir(&wal_dir)
        .map_err(|source| SympatchError::Io {
            path: wal_dir.display().to_string(),
            source,
        })?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .filter(|p| {
            p.extension().is_some_and(|e| e == "json")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    wal_paths.sort();

    for wal_path in wal_paths {
        report.wal_entries_checked += 1;
        let Ok(raw) = fs::read_to_string(&wal_path) else {
            report
                .corrupted_entries
                .push(wal_path.display().to_string());
            continue;
        };
        let Ok(entry) = serde_json::from_str::<UndoEntry>(&raw) else {
            report
                .corrupted_entries
                .push(wal_path.display().to_string());
            if !dry_run {
                quarantine_corrupt(&wal_dir, &wal_path);
            }
            continue;
        };
        if !verify_entry_integrity(&entry) {
            report
                .corrupted_entries
                .push(wal_path.display().to_string());
            if !dry_run {
                quarantine_corrupt(&wal_dir, &wal_path);
            }
            continue;
        }

        let lock_paths: Vec<PathBuf> = entry.files.iter().map(|f| f.path.clone()).collect();
        let file_labels: Vec<String> = entry
            .files
            .iter()
            .map(|f| f.path.display().to_string())
            .collect();

        let _ = with_path_locks(&lock_paths, || {
            let mut all_before = true;
            let mut all_after = true;
            let mut external_drift = Vec::new();

            for snap in &entry.files {
                let disk_opt = fs::read_to_string(&snap.path).ok();
                let is_before = match (&disk_opt, snap.existed_before) {
                    (None, false) => true,
                    (Some(s), true) => hash::file_hash(s) == snap.before_hash,
                    _ => false,
                };
                let is_after = match &disk_opt {
                    Some(s) => hash::file_hash(s) == snap.after_hash,
                    None => false,
                };
                if !is_before {
                    all_before = false;
                }
                if !is_after {
                    all_after = false;
                }
                if !is_before && !is_after {
                    external_drift.push(snap.path.display().to_string());
                }
            }

            if !external_drift.is_empty() {
                report.manual_intervention_required.push(RecoveryAction {
                    tx_id: entry.id.clone(),
                    action: "external_modification_detected".into(),
                    files_affected: external_drift,
                    details: Some(
                        "disk content matches neither before_hash nor after_hash; refused automatic overwrite"
                            .into(),
                    ),
                });
                return Ok(());
            }

            if all_after {
                if !dry_run {
                    let _ = commit_wal_transaction_in(dir, &entry.id);
                }
                report.recovered.push(RecoveryAction {
                    tx_id: entry.id.clone(),
                    action: "promoted_committed".into(),
                    files_affected: file_labels.clone(),
                    details: Some(
                        "all files matched after_hash; promoted WAL to committed undo journal"
                            .into(),
                    ),
                });
            } else if all_before {
                if !dry_run {
                    let _ = fs::remove_file(&wal_path);
                }
                report.recovered.push(RecoveryAction {
                    tx_id: entry.id.clone(),
                    action: "cleaned_unapplied_wal".into(),
                    files_affected: file_labels.clone(),
                    details: Some(
                        "all files remained at before_hash; removed unapplied WAL entry".into(),
                    ),
                });
            } else {
                // Partial commit detected (some files at after_hash, others at before_hash):
                // roll back all files at after_hash back to before_hash!
                let mut rb_failed = Vec::new();
                if !dry_run {
                    for snap in &entry.files {
                        let disk_opt = fs::read_to_string(&snap.path).ok();
                        let is_after = disk_opt
                            .as_ref()
                            .is_some_and(|s| hash::file_hash(s) == snap.after_hash);
                        if is_after {
                            let step = if snap.existed_before {
                                atomic_write_file(&snap.path, &snap.before_content)
                            } else {
                                fs::remove_file(&snap.path).map_err(|source| SympatchError::Io {
                                    path: snap.path.display().to_string(),
                                    source,
                                })
                            };
                            if step.is_err() {
                                rb_failed.push(snap.path.display().to_string());
                            }
                        }
                    }
                    if rb_failed.is_empty() {
                        let _ = fs::remove_file(&wal_path);
                    }
                }
                if rb_failed.is_empty() {
                    report.recovered.push(RecoveryAction {
                        tx_id: entry.id.clone(),
                        action: "rolled_back_partial_commit".into(),
                        files_affected: file_labels.clone(),
                        details: Some(
                            "detected partial crash mid-batch and rolled back modified files to before_hash"
                                .into(),
                        ),
                    });
                } else {
                    report.manual_intervention_required.push(RecoveryAction {
                        tx_id: entry.id.clone(),
                        action: "rollback_failed".into(),
                        files_affected: rb_failed,
                        details: Some("I/O failure while rolling back partial crash".into()),
                    });
                }
            }
            Ok(())
        });
    }

    Ok(report)
}

fn quarantine_corrupt(wal_dir: &Path, wal_path: &Path) {
    let q_dir = wal_dir.join("corrupt");
    if fs::create_dir_all(&q_dir).is_ok()
        && let Some(name) = wal_path.file_name()
    {
        let _ = fs::rename(wal_path, q_dir.join(name));
    }
}

fn resolve_entry_path(dir: &Path, id: Option<&str>) -> Result<PathBuf> {
    if !dir.exists() {
        return Err(SympatchError::InvalidOperation {
            message: "no sympatch history available".into(),
        });
    }
    if let Some(target_id) = id {
        if target_id.contains(['/', '\\']) || target_id.contains("..") {
            return Err(SympatchError::InvalidOperation {
                message: format!("invalid history entry id: '{target_id}'"),
            });
        }
        let p = dir.join(format!("{target_id}.json"));
        if p.exists() {
            return Ok(p);
        }
        return Err(SympatchError::InvalidOperation {
            message: format!("history entry not found: '{target_id}'"),
        });
    }

    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|source| SympatchError::Io {
            path: dir.display().to_string(),
            source,
        })?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .filter(|p| {
            p.extension().is_some_and(|e| e == "json")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    paths.sort();
    paths.pop().ok_or_else(|| SympatchError::InvalidOperation {
        message: "no sympatch history available".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn undo_restores_atomically_and_rejects_stale_files_without_force() {
        let dir = TempDir::new().unwrap();
        let hist_dir = dir.path().join("hist");
        let file = dir.path().join("a.rs");
        let orig = "pub fn a() -> i32 {\n    1\n}\n";
        let edited = "pub fn a() -> i32 {\n    2\n}\n";
        fs::write(&file, edited).unwrap();

        let id = record_transaction_in(
            &hist_dir,
            vec![UndoFileSnapshot {
                path: file.clone(),
                before_hash: hash::file_hash(orig),
                after_hash: hash::file_hash(edited),
                before_content: orig.into(),
                after_content: Some(edited.into()),
                existed_before: true,
            }],
        )
        .unwrap();

        // Simulate external edit after patch -> CAS rejects undo!
        fs::write(&file, "pub fn a() -> i32 {\n    3\n}\n").unwrap();
        let err = undo_transaction_in(&hist_dir, Some(&id), false, false).unwrap_err();
        assert!(matches!(err, SympatchError::StaleFile { .. }));
        assert!(fs::read_to_string(&file).unwrap().contains("3"));

        // Force undo succeeds, consumes entry, and populates redo stack.
        let res = undo_transaction_in(&hist_dir, Some(&id), true, false).unwrap();
        assert_eq!(res.files_restored, 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), orig);
        assert!(list_entries_in(&hist_dir).unwrap().is_empty());
        assert_eq!(list_redo_entries_in(&hist_dir).unwrap().len(), 1);

        // Redo re-applies cleanly and returns entry to undo journal!
        let redone = redo_transaction_in(&hist_dir, Some(&id), false, false).unwrap();
        assert_eq!(redone.files_restored, 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), edited);
        assert_eq!(list_entries_in(&hist_dir).unwrap().len(), 1);
        assert!(list_redo_entries_in(&hist_dir).unwrap().is_empty());
    }
}
