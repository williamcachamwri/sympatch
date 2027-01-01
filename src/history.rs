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
    Verifying,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redo_order: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<Box<UndoEntry>>,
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

// A library linked by cargo integration tests is built without cfg(test).
// Only the application opts into the user's default journal.
static DEFAULT_HISTORY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn enable_default_history() {
    DEFAULT_HISTORY.store(true, Ordering::Relaxed);
}

pub fn history_disabled() -> bool {
    if std::env::var("SYMPATCH_DISABLE_HISTORY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return true;
    }
    !DEFAULT_HISTORY.load(Ordering::Relaxed)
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

fn required_dir() -> Result<PathBuf> {
    default_history_dir().ok_or_else(|| SympatchError::InvalidOperation {
        message: "cannot determine history directory".into(),
    })
}

fn io(p: &Path, source: std::io::Error) -> SympatchError {
    SympatchError::Io {
        path: p.display().to_string(),
        source,
    }
}

fn encode(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|e| SympatchError::InvalidOperation {
        message: e.to_string(),
    })
}

pub(crate) fn prepare(
    files: &[UndoFileSnapshot],
    key: Option<String>,
    verify: bool,
) -> Result<Option<String>> {
    if history_disabled() {
        return Ok(None);
    }
    let dir = required_dir()?;
    let state = if verify {
        TxState::Verifying
    } else {
        TxState::Prepared
    };
    prepare_in(&dir, files.to_vec(), key, state, None).map(Some)
}

pub fn begin_wal_transaction(
    files: Vec<UndoFileSnapshot>,
    key: Option<String>,
) -> Result<Option<String>> {
    prepare(&files, key, false)
}

pub fn begin_wal_transaction_in(
    dir: &Path,
    files: Vec<UndoFileSnapshot>,
    idempotency_key: Option<String>,
) -> Result<String> {
    prepare_in(dir, files, idempotency_key, TxState::Prepared, None)
}

fn prepare_in(
    dir: &Path,
    files: Vec<UndoFileSnapshot>,
    idempotency_key: Option<String>,
    state: TxState,
    transfer: Option<Box<UndoEntry>>,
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
        redo_order: None,
        transfer,
        id: id.clone(),
        created_unix_ms,
        state,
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
pub fn commit_wal_transaction(tx_id: &str) -> Result<String> {
    commit_wal_transaction_in(&required_dir()?, tx_id).map_err(|e| {
        SympatchError::TransactionIncomplete {
            tx_id: tx_id.into(),
            state: "written".into(),
            details: format!(
                "files written, journal commit failed: {e}. Run recover before retrying"
            ),
        }
    })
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
    if entry.id != tx_id || !verify_entry_integrity(&entry) {
        return Err(SympatchError::TransactionIncomplete {
            tx_id: tx_id.into(),
            state: "corrupt_wal".into(),
            details: "invalid WAL identity or checksum".into(),
        });
    }
    if let Some(transfer) = entry.transfer {
        finish_transfer(dir, &transfer)?;
        fs::remove_file(&wal_path).map_err(|e| io(&wal_path, e))?;
        return Ok(tx_id.to_owned());
    }
    entry.state = TxState::Committed;
    entry.integrity_checksum = Some(compute_entry_checksum(&entry.files));
    let json = serde_json::to_string(&entry).map_err(|e| SympatchError::InvalidOperation {
        message: format!("failed to serialize committed undo entry: {e}"),
    })?;
    // Mark verification complete before publishing. A crash now leaves either a
    // promotable WAL or a visible commit, never both.
    write_json_durable(&dir.join("wal"), &wal_path, &json)?;
    let committed = dir.join(format!("{tx_id}.json"));
    fs::rename(&wal_path, &committed).map_err(|e| io(&committed, e))?;
    // Any new committed edit clears stale redo history so redo stays linear.
    clear_redo_in(dir);
    prune_old_entries(dir, dir);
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
        fs::remove_file(&wal_path).map_err(|e| io(&wal_path, e))?;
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

/// Best-effort direct record of a committed transaction (used by PostToolUse and direct tests).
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
        redo_order: None,
        transfer: None,
        id: id.clone(),
        created_unix_ms,
        state: TxState::Committed,
        idempotency_key: None,
        integrity_checksum: Some(checksum),
        files,
    };
    let json = encode(&entry)?;
    write_json_durable(dir, &dir.join(format!("{id}.json")), &json)?;
    clear_redo_in(dir);
    prune_old_entries(dir, dir);
    Ok(id)
}

fn journal_file(p: &Path) -> bool {
    let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let mut parts = stem.split('-');
    if p.extension().is_none_or(|s| s != "json")
        || !(0..3).all(|_| {
            parts
                .next()
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        })
        || parts.next().is_some()
    {
        return false;
    }
    fs::read(p)
        .ok()
        .and_then(|s| serde_json::from_slice::<UndoEntry>(&s).ok())
        .is_some_and(|e| e.id == stem && verify_entry_integrity(&e))
}

// Expire any legacy 0.7.3 diff files with their original journal entry.
fn discard_entry(path: &Path, root: &Path) {
    if fs::remove_file(path).is_ok()
        && let Some(id) = path.file_stem()
    {
        let report = root.join("native-diffs").join(id);
        let _ = fs::remove_file(report.with_extension("diff"));
        let _ = fs::remove_file(report.with_extension("ready"));
    }
}

fn clear_redo_in(dir: &Path) {
    let redo_dir = dir.join("redo");
    if let Ok(rd) = fs::read_dir(&redo_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if journal_file(&p) {
                discard_entry(&p, dir);
            }
        }
    }
}

pub(crate) fn receipt_path(key: &str) -> Result<PathBuf> {
    Ok(required_dir()?
        .join("idempotency")
        .join(format!("{}.json", hash::path_lock_key(key.trim()))))
}

pub(crate) fn replay<T: DeserializeOwned>(key: &Option<(String, String)>) -> Result<Option<T>> {
    let Some((id, fingerprint)) = key else {
        return Ok(None);
    };
    let path = receipt_path(id)?;
    match fs::read(&path) {
        Ok(bytes) => {
            let v: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|e| SympatchError::InvalidOperation {
                    message: format!("corrupt receipt: {e}"),
                })?;
            if v["fingerprint"].as_str() != Some(fingerprint) {
                return Err(SympatchError::InvalidOperation {
                    message: "idempotency_key reused with different request".into(),
                });
            }
            serde_json::from_value(v["result"].clone())
                .map(Some)
                .map_err(|e| SympatchError::InvalidOperation {
                    message: e.to_string(),
                })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A crash can leave a committed transaction without its receipt.
            let dir = required_dir()?;
            for root in [dir.join("wal"), dir.join("redo"), dir] {
                if !root.try_exists().map_err(|e| io(&root, e))? {
                    continue;
                }
                for file in fs::read_dir(&root).map_err(|e| io(&root, e))? {
                    let p = file.map_err(|e| io(&root, e))?.path();
                    if p.extension().is_some_and(|v| v == "json")
                        && let Ok(bytes) = fs::read(&p)
                        && let Ok(entry) = serde_json::from_slice::<UndoEntry>(&bytes)
                        && entry.idempotency_key.as_deref().map(str::trim) == Some(id)
                    {
                        return Err(SympatchError::TransactionIncomplete {
                            tx_id: entry.id,
                            state: "missing_receipt".into(),
                            details: "check history before retrying".into(),
                        });
                    }
                }
            }
            Ok(None)
        }
        Err(e) => Err(io(&path, e)),
    }
}

pub(crate) fn receipt(key: &Option<(String, String)>, result: &impl Serialize) -> Result<()> {
    if let Some((key, fingerprint)) = key {
        store_idempotency_in(
            &required_dir()?,
            key,
            &serde_json::json!({"fingerprint":fingerprint,"result":result}),
        )?;
    }
    Ok(())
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
    let mut paths: Vec<_> = fs::read_dir(&idem_dir)
        .map_err(|e| io(&idem_dir, e))?
        .flatten()
        .map(|f| f.path())
        .filter(|p| {
            p.extension().is_some_and(|e| e == "json")
                && p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| {
                    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) && s != k
                })
        })
        .collect();
    paths.sort_by_cached_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok());
    for p in paths
        .iter()
        .take(paths.len().saturating_sub(MAX_IDEMPOTENCY_ENTRIES - 1))
    {
        let _ = fs::remove_file(p);
    }
    Ok(())
}

fn prune_old_entries(dir: &Path, root: &Path) {
    let max_keep = MAX_HISTORY_ENTRIES;
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut paths: Vec<_> = rd
        .flatten()
        .map(|f| f.path())
        .filter(|p| p.extension().is_some_and(|s| s == "json"))
        .collect();
    if paths.len() <= max_keep {
        return;
    }
    paths.retain(|p| journal_file(p));
    paths.sort();
    for p in paths.iter().take(paths.len().saturating_sub(max_keep)) {
        discard_entry(p, root);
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
    if dir.file_name().is_some_and(|s| s == "redo") {
        paths.sort_by_cached_key(|p| {
            fs::read(p)
                .ok()
                .and_then(|b| serde_json::from_slice::<UndoEntry>(&b).ok())
                .map(|e| e.redo_order.unwrap_or(u64::MAX / 16 - e.created_unix_ms))
        });
    } else {
        paths.sort();
    }
    paths.reverse();

    let mut out = Vec::new();
    for p in paths {
        if let Ok(raw) = fs::read_to_string(&p)
            && let Ok(entry) = serde_json::from_str::<UndoEntry>(&raw)
            && verify_entry_integrity(&entry)
            && p.file_stem().is_some_and(|v| v == entry.id.as_str())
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
    exchange(dir, id, force, dry_run, false)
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
    exchange(dir, id, force, dry_run, true)
}

fn finish_transfer(dir: &Path, entry: &UndoEntry) -> Result<()> {
    if !verify_entry_integrity(entry)
        || entry.id.contains(['/', '\\', ':'])
        || entry.id.contains("..")
    {
        return Err(SympatchError::InvalidOperation {
            message: "invalid journal transfer".into(),
        });
    }
    let redo = dir.join("redo");
    let (src, dest) = if entry.state == TxState::RolledBack {
        (dir, redo.as_path())
    } else {
        (redo.as_path(), dir)
    };
    let name = format!("{}.json", entry.id);
    write_json_durable(dest, &dest.join(&name), &encode(entry)?)?;
    let origin = src.join(name);
    if let Err(e) = fs::remove_file(&origin)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(io(&origin, e));
    }
    prune_old_entries(dest, dir);
    Ok(())
}

fn contents(p: &Path) -> Result<Option<String>> {
    crate::merge::check_target(p)?;
    match fs::read_to_string(p) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io(p, e)),
    }
}
fn restore(p: &Path, target: Option<&str>, create: bool) -> Result<()> {
    match target {
        Some(text) => crate::merge::write_file(p, text, create),
        None => {
            if create {
                Ok(())
            } else {
                fs::remove_file(p).map_err(|e| io(p, e))
            }
        }
    }
}
fn exchange(
    dir: &Path,
    id: Option<&str>,
    force: bool,
    dry_run: bool,
    redo: bool,
) -> Result<UndoResult> {
    let redo_dir = dir.join("redo");
    let src = if redo { redo_dir.as_path() } else { dir };
    let selected = if id.is_none() {
        list_summaries_in_subdir(src)?
            .into_iter()
            .next()
            .map(|e| e.id)
    } else {
        None
    };
    let entry_path = resolve_entry_path(src, id.or(selected.as_deref()))?;
    let raw = fs::read(&entry_path).map_err(|e| io(&entry_path, e))?;
    let mut entry: UndoEntry =
        serde_json::from_slice(&raw).map_err(|e| SympatchError::InvalidOperation {
            message: e.to_string(),
        })?;
    if !verify_entry_integrity(&entry)
        || entry_path
            .file_stem()
            .is_none_or(|v| v != entry.id.as_str())
    {
        return Err(SympatchError::TransactionIncomplete {
            tx_id: entry.id,
            state: "corrupt_checksum".into(),
            details: "journal identity or integrity mismatch".into(),
        });
    }
    let locks: Vec<_> = entry.files.iter().map(|f| f.path.clone()).collect();
    with_path_locks(&locks, || {
        if fs::read(&entry_path).map_err(|e| io(&entry_path, e))? != raw {
            return Err(SympatchError::InvalidOperation {
                message: "journal changed while waiting".into(),
            });
        }
        let mut changes = Vec::new();
        let mut results = Vec::new();
        for snap in &mut entry.files {
            let disk = contents(&snap.path)?;
            let actual = disk.as_deref().map(hash::file_hash);
            let expected = if redo {
                snap.existed_before.then_some(&snap.before_hash)
            } else {
                Some(&snap.after_hash)
            };
            if !force && actual.as_ref() != expected {
                return Err(SympatchError::StaleFile {
                    path: snap.path.display().to_string(),
                    expected_file_hash: expected.cloned().unwrap_or_else(|| "<absent>".into()),
                    actual_file_hash: actual.unwrap_or_else(|| "<missing>".into()),
                    hint: "read current contents before forcing undo/redo".into(),
                });
            }
            if !redo && snap.after_content.is_none() {
                snap.after_content = disk.clone()
            }
            let target =
                if redo {
                    Some(snap.after_content.clone().ok_or_else(|| {
                        SympatchError::InvalidOperation {
                            message: "missing redo contents".into(),
                        }
                    })?)
                } else {
                    snap.existed_before.then(|| snap.before_content.clone())
                };
            let path = snap.path.display().to_string();
            let diff = make_unified_diff(
                disk.as_deref().unwrap_or(""),
                target.as_deref().unwrap_or(""),
                &path,
            );
            let restored_hash = hash::file_hash(target.as_deref().unwrap_or(""));
            results.push(UndoFileResult {
                path,
                restored_hash: restored_hash.clone(),
                deleted: target.is_none(),
                diff,
            });
            if disk != target {
                changes.push(UndoFileSnapshot {
                    path: snap.path.clone(),
                    before_hash: actual.unwrap_or_else(|| hash::file_hash("")),
                    after_hash: restored_hash,
                    existed_before: disk.is_some(),
                    before_content: disk.unwrap_or_default(),
                    after_content: target,
                });
            }
        }
        if !dry_run {
            crate::mcp::before_write()?;
            entry.state = if redo {
                TxState::Committed
            } else {
                TxState::RolledBack
            };
            entry.redo_order = (!redo).then(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64
            });
            entry.integrity_checksum = Some(compute_entry_checksum(&entry.files));
            if changes.is_empty() {
                finish_transfer(dir, &entry)?
            } else {
                let tx = prepare_in(
                    dir,
                    changes.clone(),
                    None,
                    TxState::Prepared,
                    Some(Box::new(entry.clone())),
                )?;
                for (i, snap) in changes.iter().enumerate() {
                    if let Err(err) = restore(
                        &snap.path,
                        snap.after_content.as_deref(),
                        !snap.existed_before,
                    ) {
                        let mut failed_paths = Vec::new();
                        let mut rolled_back = Vec::new();
                        for prev in changes[..i].iter().rev() {
                            let label = prev.path.display().to_string();
                            if restore(
                                &prev.path,
                                prev.existed_before.then_some(prev.before_content.as_str()),
                                prev.after_content.is_none(),
                            )
                            .is_err()
                            {
                                failed_paths.push(label)
                            } else {
                                rolled_back.push(label)
                            }
                        }
                        abort_wal_transaction_in(dir, &tx, failed_paths.is_empty())?;
                        if !failed_paths.is_empty() {
                            return Err(SympatchError::RollbackFailed {
                                tx_id: tx,
                                rolled_back,
                                failed_paths,
                                reason: err.to_string(),
                            });
                        }
                        return Err(err);
                    }
                }
                commit_wal_transaction_in(dir, &tx)?;
            }
        }
        Ok(UndoResult {
            entry_id: entry.id,
            dry_run,
            files_restored: if dry_run { 0 } else { results.len() },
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
        if !verify_entry_integrity(&entry)
            || wal_path.file_stem().is_none_or(|v| v != entry.id.as_str())
        {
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

        with_path_locks(&lock_paths, || {
            if !wal_path.try_exists().map_err(|e| io(&wal_path, e))? {
                return Ok(());
            }
            if !dry_run {
                crate::mcp::before_write()?;
            }
            let mut all_before = true;
            let mut all_after = true;
            let mut external_drift = Vec::new();

            for snap in &entry.files {
                let disk_opt = contents(&snap.path)?;
                let is_before = match (&disk_opt, snap.existed_before) {
                    (None, false) => true,
                    (Some(s), true) => hash::file_hash(s) == snap.before_hash,
                    _ => false,
                };
                let is_after = match &disk_opt {
                    Some(s) => hash::file_hash(s) == snap.after_hash,
                    None => entry.transfer.is_some() && snap.after_content.is_none(),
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

            if all_after && !matches!(entry.state, TxState::Verifying | TxState::Incomplete) {
                if !dry_run {
                    commit_wal_transaction_in(dir, &entry.id)?;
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
                    fs::remove_file(&wal_path).map_err(|e| io(&wal_path, e))?;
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
                        let disk_opt = contents(&snap.path)?;
                        let is_after = disk_opt
                            .as_ref()
                            .is_some_and(|s| hash::file_hash(s) == snap.after_hash);
                        if is_after
                            || (entry.transfer.is_some()
                                && snap.after_content.is_none()
                                && disk_opt.is_none())
                        {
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
                        fs::remove_file(&wal_path).map_err(|e| io(&wal_path, e))?;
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
        })?;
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
    paths.retain(|p| journal_file(p));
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
