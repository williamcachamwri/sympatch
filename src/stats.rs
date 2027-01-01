use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Result, SympatchError};

const MAX_LATENCY_SAMPLES: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyBucketSummary {
    pub count: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

fn latency_store() -> &'static Mutex<BTreeMap<String, VecDeque<u64>>> {
    static STORE: OnceLock<Mutex<BTreeMap<String, VecDeque<u64>>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Record an in-process operation duration in microseconds into a bounded ring histogram.
pub fn record_latency_us(op: &str, duration_us: u64) {
    let mut store = latency_store().lock().unwrap_or_else(|e| e.into_inner());
    let ring = store.entry(op.to_string()).or_default();
    if ring.len() >= MAX_LATENCY_SAMPLES {
        ring.pop_front();
    }
    ring.push_back(duration_us);
}

/// Snapshot P50/P95/P99/Max latency summaries per operation category.
pub fn latency_summary() -> BTreeMap<String, LatencyBucketSummary> {
    let store = latency_store().lock().unwrap_or_else(|e| e.into_inner());
    let mut out = BTreeMap::new();
    for (op, ring) in store.iter() {
        if ring.is_empty() {
            continue;
        }
        let mut sorted: Vec<u64> = ring.iter().copied().collect();
        sorted.sort_unstable();
        let n = sorted.len();
        let pct = |p: f64| -> f64 {
            let idx = ((p / 100.0) * n as f64).ceil() as usize;
            let clamped = idx.saturating_sub(1).min(n - 1);
            ((sorted[clamped] as f64 / 1000.0) * 1000.0).round() / 1000.0
        };
        out.insert(
            op.clone(),
            LatencyBucketSummary {
                count: n,
                p50_ms: pct(50.0),
                p95_ms: pct(95.0),
                p99_ms: pct(99.0),
                max_ms: ((sorted[n - 1] as f64 / 1000.0) * 1000.0).round() / 1000.0,
            },
        );
    }
    out
}

/// Emit a single-line structured JSON log event strictly to `stderr` (never `stdout`)
/// when `SYMPATCH_LOG` is set (`info` or `debug`). Never logs raw source code.
pub fn emit_structured_log(event: &serde_json::Value) {
    let Ok(lvl) = std::env::var("SYMPATCH_LOG") else {
        return;
    };
    let t = lvl.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("off") || t == "0" {
        return;
    }
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut obj = match event.as_object() {
        Some(m) => m.clone(),
        None => serde_json::Map::new(),
    };
    obj.insert("ts_ms".into(), serde_json::Value::from(ts_ms));
    let mut stderr = std::io::stderr().lock();
    let _ = serde_json::to_writer(&mut stderr, &serde_json::Value::Object(obj));
    let _ = stderr.write_all(b"\n");
    let _ = stderr.flush();
}

static STATS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn stats_process_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SympatchStats {
    pub outline_calls: u64,
    pub outline_raw_bytes: u64,
    pub outline_emitted_bytes: u64,

    pub read_calls: u64,
    pub read_raw_file_bytes: u64,
    pub read_emitted_bytes: u64,

    pub patch_calls: u64,
    pub patch_auto_merges: u64,
    pub patch_conflicts_blocked: u64,
    pub patch_syntax_blocked: u64,

    pub batch_calls: u64,
    pub batch_files_modified: u64,

    pub hook_calls: u64,
    pub hook_syntax_blocked: u64,
    pub hook_healed_eol: u64,
    pub hook_healed_indent: u64,
    pub hook_healed_tokens: u64,
    #[serde(default)]
    pub hook_skipped_large: u64,
    #[serde(default)]
    pub hook_tool_names: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsReport {
    pub stats_path: String,
    pub stats: SympatchStats,
    pub outline_bytes_saved: u64,
    pub outline_reduction_pct: f64,
    pub read_bytes_saved: u64,
    pub read_reduction_pct: f64,
    pub total_hook_heals: u64,
    pub total_syntax_errors_blocked: u64,
}

impl SympatchStats {
    pub fn to_report(&self, path: &Path) -> StatsReport {
        let outline_bytes_saved = self
            .outline_raw_bytes
            .saturating_sub(self.outline_emitted_bytes);
        let outline_reduction_pct = pct_saved(self.outline_raw_bytes, self.outline_emitted_bytes);
        let read_bytes_saved = self
            .read_raw_file_bytes
            .saturating_sub(self.read_emitted_bytes);
        let read_reduction_pct = pct_saved(self.read_raw_file_bytes, self.read_emitted_bytes);
        let total_hook_heals =
            self.hook_healed_eol + self.hook_healed_indent + self.hook_healed_tokens;
        let total_syntax_errors_blocked = self.patch_syntax_blocked + self.hook_syntax_blocked;

        StatsReport {
            stats_path: path.display().to_string(),
            stats: self.clone(),
            outline_bytes_saved,
            outline_reduction_pct,
            read_bytes_saved,
            read_reduction_pct,
            total_hook_heals,
            total_syntax_errors_blocked,
        }
    }
}

fn pct_saved(raw_bytes: u64, emitted_bytes: u64) -> f64 {
    if raw_bytes == 0 || emitted_bytes >= raw_bytes {
        return 0.0;
    }
    let ratio = (raw_bytes - emitted_bytes) as f64 / raw_bytes as f64 * 100.0;
    (ratio * 10.0).round() / 10.0
}

/// Resolve the persistent stats file path:
/// 1. `SYMPATCH_STATS_PATH` (explicit override, also used by tests)
/// 2. `PLUGIN_DATA/stats.json` (set automatically by Antigravity for plugin hooks & MCP servers)
/// 3. `~/.sympatch/stats.json` (standalone CLI fallback)
pub fn default_stats_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("SYMPATCH_STATS_PATH") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Ok(plugin_data) = std::env::var("PLUGIN_DATA") {
        let trimmed = plugin_data.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("stats.json"));
        }
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".sympatch").join("stats.json"))
}

/// Read current stats from `path` (or default stats if the file does not exist yet).
pub fn load_stats(path: &Path) -> Result<SympatchStats> {
    if !path.exists() {
        return Ok(SympatchStats::default());
    }
    let text = fs::read_to_string(path).map_err(|source| SympatchError::Io {
        path: path.display().to_string(),
        source,
    })?;
    serde_json::from_str(&text).map_err(|e| SympatchError::InvalidOperation {
        message: format!("corrupt stats file {}: {e}", path.display()),
    })
}

/// Reset stats at `path` to all zeros and return the cleared report.
pub fn reset_stats(path: &Path) -> Result<StatsReport> {
    let empty = SympatchStats::default();
    update_stats_at(path, |s| *s = empty.clone())?;
    latency_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    crate::cache::reset_metrics();
    Ok(empty.to_report(path))
}

/// Load current stats report from the resolved stats path.
pub fn load_default_report() -> Result<StatsReport> {
    let path = default_stats_path().ok_or_else(|| SympatchError::InvalidOperation {
        message: "unable to determine stats file path".into(),
    })?;
    let stats = load_stats(&path)?;
    Ok(stats.to_report(&path))
}

/// Reset stats at the resolved default path.
pub fn reset_default_stats() -> Result<StatsReport> {
    let path = default_stats_path().ok_or_else(|| SympatchError::InvalidOperation {
        message: "unable to determine stats file path".into(),
    })?;
    reset_stats(&path)
}

/// Best-effort atomic stats update at the resolved default path.
/// Never fails the caller if telemetry storage is disabled or read-only.
pub fn record(mutate: impl FnOnce(&mut SympatchStats)) {
    if std::env::var("SYMPATCH_DISABLE_STATS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return;
    }
    if let Some(path) = default_stats_path() {
        let _ = update_stats_at(&path, mutate);
    }
}

/// Atomically read-modify-write `SympatchStats` at `path` under an in-process + OS advisory lock.
pub fn update_stats_at(
    path: &Path,
    mutate: impl FnOnce(&mut SympatchStats),
) -> Result<SympatchStats> {
    let _in_proc = stats_process_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| SympatchError::Io {
        path: parent.display().to_string(),
        source,
    })?;

    let lock_path = parent.join(".sympatch-stats.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| SympatchError::Io {
            path: lock_path.display().to_string(),
            source,
        })?;
    lock_file.lock().map_err(|source| SympatchError::Io {
        path: lock_path.display().to_string(),
        source,
    })?;

    let mut current = if path.exists() {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<SympatchStats>(&s).ok())
            .unwrap_or_default()
    } else {
        SympatchStats::default()
    };

    mutate(&mut current);

    let json = serde_json::to_string_pretty(&current).unwrap_or_else(|_| "{}".into());
    let pid = std::process::id();
    let seq = STATS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".sympatch-stats.{pid}.{seq}.tmp"));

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
        let _ = lock_file.unlock();
        return Err(SympatchError::Io {
            path: tmp_path.display().to_string(),
            source,
        });
    }

    let mut last_err = None;
    for attempt in 0..8 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => {
                let _ = lock_file.unlock();
                return Ok(current);
            }
            Err(e) if attempt < 7 => {
                last_err = Some(e);
                thread::sleep(Duration::from_millis(5 * (attempt as u64 + 1)));
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    let _ = lock_file.unlock();
    Err(SympatchError::Io {
        path: path.display().to_string(),
        source: last_err.unwrap_or_else(|| std::io::Error::other("stats rename failed")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use tempfile::TempDir;

    #[test]
    fn concurrent_stats_updates_never_lose_increments() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("stats.json");
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();

        for _ in 0..8 {
            let p = path.clone();
            let b = barrier.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                for _ in 0..5 {
                    update_stats_at(&p, |s| {
                        s.hook_calls += 1;
                        s.hook_healed_tokens += 1;
                    })
                    .unwrap();
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let loaded = load_stats(&path).unwrap();
        assert_eq!(loaded.hook_calls, 40);
        assert_eq!(loaded.hook_healed_tokens, 40);

        let report = loaded.to_report(&path);
        assert_eq!(report.total_hook_heals, 40);
    }

    #[test]
    fn report_computes_byte_savings_accurately() {
        let s = SympatchStats {
            outline_calls: 2,
            outline_raw_bytes: 1000,
            outline_emitted_bytes: 200,
            read_calls: 1,
            read_raw_file_bytes: 500,
            read_emitted_bytes: 125,
            patch_syntax_blocked: 1,
            hook_syntax_blocked: 2,
            ..Default::default()
        };
        let r = s.to_report(Path::new("stats.json"));
        assert_eq!(r.outline_bytes_saved, 800);
        assert!((r.outline_reduction_pct - 80.0).abs() < 0.01);
        assert_eq!(r.read_bytes_saved, 375);
        assert!((r.read_reduction_pct - 75.0).abs() < 0.01);
        assert_eq!(r.total_syntax_errors_blocked, 3);
    }
}
