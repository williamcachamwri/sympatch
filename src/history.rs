use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Result, SympatchError};
use crate::hash;
use crate::merge::{atomic_write_file, with_path_locks};
use crate::patch::make_unified_diff;

pub const MAX_HISTORY_ENTRIES: usize = 20;

static ENTRY_SEQ: AtomicU64 = AtomicU64::new(0);

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoFileSnapshot {
    pub path: PathBuf,
    pub before_hash: String,
    pub after_hash: String,
    pub before_content: String,
    #[serde(default = "default_true")]
    pub existed_before: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoEntry {
    pub id: String,
    pub created_unix_ms: u64,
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

fn history_disabled() -> bool {
    if std::env::var("SYMPATCH_DISABLE_HISTORY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return true;
    }
    cfg!(test) && std::env::var_os("SYMPATCH_HISTORY_DIR").is_none()
}

/// Best-effort record of a committed patch or batch transaction for `sympatch undo`.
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
    fs::create_dir_all(dir).map_err(|source| SympatchError::Io {
        path: dir.display().to_string(),
        source,
    })?;

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = ENTRY_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!("{now_ms:016}-{pid}-{seq:04}");

    let entry = UndoEntry {
        id: id.clone(),
        created_unix_ms: now_ms,
        files,
    };

    let entry_path = dir.join(format!("{id}.json"));
    let tmp_path = dir.join(format!(".{id}.tmp"));
    let json = serde_json::to_string(&entry).unwrap_or_else(|_| "{}".into());

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(json.as_bytes())?;
        f.flush()?;
        Ok(())
    })();
    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(SympatchError::Io {
            path: tmp_path.display().to_string(),
            source,
        });
    }
    if let Err(source) = fs::rename(&tmp_path, &entry_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SympatchError::Io {
            path: entry_path.display().to_string(),
            source,
        });
    }

    prune_old_entries(dir, MAX_HISTORY_ENTRIES);
    Ok(id)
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
    // Newest first.
    paths.sort();
    paths.reverse();

    let mut out = Vec::new();
    for p in paths {
        if let Ok(raw) = fs::read_to_string(&p)
            && let Ok(entry) = serde_json::from_str::<UndoEntry>(&raw)
        {
            out.push(UndoEntrySummary {
                id: entry.id,
                created_unix_ms: entry.created_unix_ms,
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
/// unless `force == true`. Rolls back all restored files if a mid-undo I/O error occurs.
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
    let entry: UndoEntry =
        serde_json::from_str(&raw).map_err(|e| SympatchError::InvalidOperation {
            message: format!("corrupt undo entry {}: {e}", entry_path.display()),
        })?;

    let lock_paths: Vec<PathBuf> = entry.files.iter().map(|f| f.path.clone()).collect();

    with_path_locks(&lock_paths, || {
        // Phase 1: Read current disk snapshots & enforce CAS before writing anything.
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

        // Phase 2: Restore (or delete newly created files) atomically with rollback on I/O error.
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
                    for &prev in restored_indices.iter().rev() {
                        if let Some(ref prev_disk) = current_snapshots[prev] {
                            let _ = atomic_write_file(&entry.files[prev].path, prev_disk);
                        }
                    }
                    return Err(err);
                }
                restored_indices.push(idx);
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

fn resolve_entry_path(dir: &Path, id: Option<&str>) -> Result<PathBuf> {
    if !dir.exists() {
        return Err(SympatchError::InvalidOperation {
            message: "no sympatch undo history available".into(),
        });
    }
    if let Some(target_id) = id {
        // Guard against path traversal in id.
        if target_id.contains(['/', '\\']) || target_id.contains("..") {
            return Err(SympatchError::InvalidOperation {
                message: format!("invalid undo entry id: '{target_id}'"),
            });
        }
        let p = dir.join(format!("{target_id}.json"));
        if p.exists() {
            return Ok(p);
        }
        return Err(SympatchError::InvalidOperation {
            message: format!("undo entry not found: '{target_id}'"),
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
        message: "no sympatch undo history available".into(),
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
                existed_before: true,
            }],
        )
        .unwrap();

        // Simulate external edit after patch -> CAS rejects undo!
        fs::write(&file, "pub fn a() -> i32 {\n    3\n}\n").unwrap();
        let err = undo_transaction_in(&hist_dir, Some(&id), false, false).unwrap_err();
        assert!(matches!(err, SympatchError::StaleFile { .. }));
        assert!(fs::read_to_string(&file).unwrap().contains("3"));

        // Force undo succeeds and consumes entry
        let res = undo_transaction_in(&hist_dir, Some(&id), true, false).unwrap();
        assert_eq!(res.files_restored, 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), orig);
        assert!(list_entries_in(&hist_dir).unwrap().is_empty());
    }
}
