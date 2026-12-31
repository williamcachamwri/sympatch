use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::compiler;
use crate::error::{Result, SymbolConflictDetails, SympatchError};
use crate::hash;
use crate::history::{self, UndoFileSnapshot};
use crate::lang::{
    Language, Outline, Symbol, SymbolKind, is_jsonc_path, is_yaml_template, resolve_symbol,
};
use crate::patch::{
    LineSliceResult, PatchOp, PatchOptions, PatchOutcome, SymbolReadResult, apply_ops_in_memory,
    read_lines, read_symbol, read_symbol_slice,
};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn process_lock_table() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<()>>>> {
    static TABLE: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn absolutize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Acquire deterministic in-process + OS-level exclusive advisory locks for `paths`,
/// sorted by canonical path so concurrent multi-file batches cannot deadlock.
pub(crate) fn with_path_locks<T>(paths: &[PathBuf], f: impl FnOnce() -> Result<T>) -> Result<T> {
    let mut canonical: Vec<PathBuf> = paths.iter().map(|p| absolutize_path(p)).collect();
    canonical.sort();
    canonical.dedup();

    let lock_dir = std::env::temp_dir().join("sympatch-locks");
    fs::create_dir_all(&lock_dir).map_err(|source| SympatchError::Io {
        path: lock_dir.display().to_string(),
        source,
    })?;

    // 1) Collect Arc<Mutex<()>> in sorted canonical order.
    let mutexes: Vec<Arc<Mutex<()>>> = {
        let mut table = process_lock_table()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        canonical
            .iter()
            .map(|c| {
                table
                    .entry(c.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(())))
                    .clone()
            })
            .collect()
    };

    // 2) Lock all in-process mutexes in deterministic order.
    let _in_proc_guards: Vec<_> = mutexes
        .iter()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()))
        .collect();

    // 3) Lock all OS-level advisory lock files in the same deterministic order.
    let mut _os_locks: Vec<File> = Vec::with_capacity(canonical.len());
    for canon in &canonical {
        let key = hash::path_lock_key(&canon.to_string_lossy());
        let lock_path = lock_dir.join(format!("{key}.lock"));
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
        _os_locks.push(lock_file);
    }

    let result = f();

    for lock_file in &_os_locks {
        let _ = lock_file.unlock();
    }
    result
}

/// Atomically write `content` to `target` by writing to a sibling temp file,
/// preserving existing file permissions, syncing to disk, closing the handle, and renaming.
pub(crate) fn atomic_write_file(target: &Path, content: &str) -> Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() && !parent.exists() {
        fs::create_dir_all(parent).map_err(|source| SympatchError::Io {
            path: parent.display().to_string(),
            source,
        })?;
    }
    let existing_perms = fs::metadata(target).ok().map(|m| m.permissions());
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".sympatch.{pid}.{seq}.tmp"));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(content.as_bytes())?;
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

    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&tmp_path, perms);
    }

    // Retry briefly on Windows in case a transient scanner/indexer holds a read handle.
    let mut last_err = None;
    for attempt in 0..8 {
        match fs::rename(&tmp_path, target) {
            Ok(()) => return Ok(()),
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
    Err(SympatchError::Io {
        path: target.display().to_string(),
        source: last_err.unwrap_or_else(|| std::io::Error::other("atomic rename failed")),
    })
}

fn read_text_file(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(|source| SympatchError::Io {
        path: path.display().to_string(),
        source,
    })
}

fn detect_language(path: &Path) -> Result<Language> {
    Language::from_path(path).ok_or_else(|| SympatchError::UnsupportedLanguage {
        path: path.display().to_string(),
    })
}

#[derive(Debug, Clone, Default)]
pub struct OutlineFilter {
    pub query: Option<String>,
    pub kind: Option<SymbolKind>,
    pub max_depth: Option<usize>,
}

/// Compute symbol nesting depth (`0` = top-level, `1` = direct member, etc.) from its qualified path.
pub fn symbol_depth(sym: &Symbol, lang: Language) -> usize {
    let sep = lang.separator();
    if sym.qualified_name.is_empty() {
        return 0;
    }
    sym.qualified_name.matches(sep).count()
}

/// Filter outline symbols by optional case-insensitive substring `query`, `kind`, and `max_depth`.
pub fn filter_outline_symbols<'a>(outline: &'a Outline, filter: &OutlineFilter) -> Vec<&'a Symbol> {
    let q_lower = filter
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());

    outline
        .symbols
        .iter()
        .filter(|s| {
            if let Some(k) = filter.kind
                && s.kind != k
            {
                return false;
            }
            if let Some(max_d) = filter.max_depth
                && symbol_depth(s, outline.language) > max_d
            {
                return false;
            }
            if let Some(ref q) = q_lower
                && !s.qualified_name.to_ascii_lowercase().contains(q)
                && !s.signature.to_ascii_lowercase().contains(q)
            {
                return false;
            }
            true
        })
        .collect()
}

/// Produce a compact structural symbol outline for a file on disk using the bounded
/// content-addressed cache (keyed by BLAKE3 file bytes so external edits never return stale ASTs).
pub fn outline_file(path: &Path) -> Result<Outline> {
    let lang = detect_language(path)?;
    let source = read_text_file(path)?;
    let arc = cache::index_source_cached(&source, lang, &path.display().to_string())?;
    Ok((*arc).clone())
}

/// Read one target symbol from a file on disk with its hashes and line range.
pub fn read_symbol_from_file(
    path: &Path,
    symbol_query: &str,
    include_leading: bool,
) -> Result<SymbolReadResult> {
    let lang = detect_language(path)?;
    let source = read_text_file(path)?;
    read_symbol(
        &source,
        lang,
        &path.display().to_string(),
        symbol_query,
        include_leading,
    )
}

/// Read a symbol (or an optional 1-indexed inclusive line sub-range within it) from disk.
pub fn read_symbol_slice_from_file(
    path: &Path,
    symbol_query: &str,
    include_leading: bool,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Result<SymbolReadResult> {
    let lang = detect_language(path)?;
    let source = read_text_file(path)?;
    read_symbol_slice(
        &source,
        lang,
        &path.display().to_string(),
        symbol_query,
        include_leading,
        start_line,
        end_line,
    )
}

/// Read an explicit 1-indexed inclusive line range from a file on disk with `file_hash`.
pub fn read_lines_from_file(
    path: &Path,
    start_line: usize,
    end_line: Option<usize>,
) -> Result<LineSliceResult> {
    let lang = detect_language(path)?;
    let source = read_text_file(path)?;
    read_lines(
        &source,
        lang,
        &path.display().to_string(),
        start_line,
        end_line,
    )
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FilePatchRequest {
    pub path: PathBuf,
    pub ops: Vec<PatchOp>,
    #[serde(default)]
    pub base_file_hash: Option<String>,
    #[serde(default)]
    pub base_symbol_hashes: BTreeMap<String, String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub allow_syntax_errors: bool,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// When true, runs compiler diagnostics before & after commit and automatically rolls back
    /// on any newly introduced compiler/type error (catches cross-symbol semantic conflicts).
    #[serde(default)]
    pub verify_compiler: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilePatchResult {
    pub path: String,
    pub language: Language,
    pub before_file_hash: String,
    pub after_file_hash: String,
    pub ops_applied: usize,
    pub changed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub created: bool,
    pub dry_run: bool,
    pub merged_concurrently: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replayed_idempotent: bool,
    pub syntax_valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo_id: Option<String>,
    pub diff: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchPatchRequest {
    pub files: Vec<FilePatchRequest>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub allow_syntax_errors: bool,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub verify_compiler: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchPatchResult {
    pub dry_run: bool,
    pub files_modified: usize,
    pub files_merged_concurrently: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replayed_idempotent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo_id: Option<String>,
    pub results: Vec<FilePatchResult>,
}

struct PlannedFileWrite {
    path: PathBuf,
    original_source: String,
    existed_before: bool,
    outcome: PatchOutcome,
    merged_concurrently: bool,
    dry_run: bool,
}

/// Apply a structural patch to a single file with OS locking, symbol-level CAS auto-merge,
/// differential Tree-sitter syntax verification, WAL journaling, and atomic file replacement.
pub fn patch_file(req: &FilePatchRequest) -> Result<FilePatchResult> {
    if !req.dry_run
        && let Some(ref key) = req.idempotency_key
        && let Some(mut cached) = history::lookup_idempotency::<FilePatchResult>(key)
    {
        cached.replayed_idempotent = true;
        return Ok(cached);
    }

    let paths = vec![req.path.clone()];
    with_path_locks(&paths, || {
        let planned = plan_file_patch(req, req.dry_run, req.allow_syntax_errors)?;
        let mut undo_id = None;
        let needs_write = planned.outcome.changed || !planned.existed_before;
        if !planned.dry_run && needs_write {
            let baseline_compiler = if req.verify_compiler {
                Some(compiler::run_compiler_check(&planned.path, None)?)
            } else {
                None
            };
            let wal_tx = history::begin_wal_transaction(
                vec![UndoFileSnapshot {
                    path: absolutize_path(&planned.path),
                    before_hash: planned.outcome.before_file_hash.clone(),
                    after_hash: planned.outcome.after_file_hash.clone(),
                    before_content: planned.original_source.clone(),
                    after_content: Some(planned.outcome.patched_source.clone()),
                    existed_before: planned.existed_before,
                }],
                req.idempotency_key.clone(),
            );
            if let Err(err) = atomic_write_file(&planned.path, &planned.outcome.patched_source) {
                if let Some(ref tx_id) = wal_tx {
                    history::abort_wal_transaction(tx_id, true);
                }
                return Err(err);
            }
            if let Some(base_rep) = baseline_compiler {
                let after_rep = compiler::run_compiler_check(&planned.path, None)?;
                let cdiff = compiler::diff_compiler_diagnostics(
                    &after_rep.tool,
                    &base_rep.diagnostics,
                    &after_rep.diagnostics,
                );
                if !cdiff.introduced_errors.is_empty() {
                    let rb = if planned.existed_before {
                        atomic_write_file(&planned.path, &planned.original_source)
                    } else {
                        fs::remove_file(&planned.path).map_err(|source| SympatchError::Io {
                            path: planned.path.display().to_string(),
                            source,
                        })
                    };
                    let tx_label = wal_tx.clone().unwrap_or_else(|| "<no-wal>".into());
                    if let Some(ref tx_id) = wal_tx {
                        history::abort_wal_transaction(tx_id, rb.is_ok());
                    }
                    if rb.is_err() {
                        return Err(SympatchError::RollbackFailed {
                            tx_id: tx_label,
                            rolled_back: Vec::new(),
                            failed_paths: vec![planned.path.display().to_string()],
                            reason: "compiler check failed and rollback write failed".into(),
                        });
                    }
                    return Err(SympatchError::SemanticRegression {
                        tool: cdiff.tool,
                        diagnostics: cdiff
                            .introduced_errors
                            .into_iter()
                            .map(|d| serde_json::to_value(d).unwrap())
                            .collect(),
                    });
                }
            }
            undo_id = wal_tx.and_then(|tx_id| history::commit_wal_transaction(&tx_id));
        }
        let result = to_file_result(planned, undo_id);
        if !req.dry_run
            && let Some(ref key) = req.idempotency_key
        {
            history::store_idempotency(key, &result);
        }
        Ok(result)
    })
}

/// Atomically apply structural patches across multiple files.
///
/// Locks all files in deterministic canonical path order (deadlock-free), validates every
/// merge check and Tree-sitter syntax tree in memory before touching disk, writes a durable
/// `Prepared` WAL entry before modifying target files, and rolls back all written (or newly
/// created) files with explicit `RollbackFailed` reporting if any I/O failure occurs mid-commit.
pub fn patch_batch(req: &BatchPatchRequest) -> Result<BatchPatchResult> {
    if req.files.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: "batch patch must contain at least one file".into(),
        });
    }

    if !req.dry_run
        && let Some(ref key) = req.idempotency_key
        && let Some(mut cached) = history::lookup_idempotency::<BatchPatchResult>(key)
    {
        cached.replayed_idempotent = true;
        return Ok(cached);
    }

    // Reject duplicate target files within the same batch so semantics are unambiguous.
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut lock_targets: Vec<PathBuf> = Vec::with_capacity(req.files.len());
    for f in &req.files {
        let canon = absolutize_path(&f.path);
        if !seen_canon.insert(canon) {
            return Err(SympatchError::InvalidOperation {
                message: format!(
                    "duplicate file '{}' in batch; combine operations for the same file into one entry",
                    f.path.display()
                ),
            });
        }
        lock_targets.push(f.path.clone());
    }

    with_path_locks(&lock_targets, || {
        // Phase 1: Plan & verify EVERY file completely in memory.
        let mut plans: Vec<PlannedFileWrite> = Vec::with_capacity(req.files.len());
        for file_req in &req.files {
            let effective_dry_run = req.dry_run || file_req.dry_run;
            let effective_allow_syntax = req.allow_syntax_errors || file_req.allow_syntax_errors;
            plans.push(plan_file_patch(
                file_req,
                effective_dry_run,
                effective_allow_syntax,
            )?);
        }

        let check_compiler = req.verify_compiler || req.files.iter().any(|f| f.verify_compiler);
        let baseline_compiler = if check_compiler && !req.dry_run {
            Some(compiler::run_compiler_check(&req.files[0].path, None)?)
        } else {
            None
        };

        // Write durable `Prepared` WAL BEFORE modifying any target file.
        let wal_snapshots: Vec<UndoFileSnapshot> = plans
            .iter()
            .filter(|p| !p.dry_run && (p.outcome.changed || !p.existed_before))
            .map(|p| UndoFileSnapshot {
                path: absolutize_path(&p.path),
                before_hash: p.outcome.before_file_hash.clone(),
                after_hash: p.outcome.after_file_hash.clone(),
                before_content: p.original_source.clone(),
                after_content: Some(p.outcome.patched_source.clone()),
                existed_before: p.existed_before,
            })
            .collect();
        let wal_tx = history::begin_wal_transaction(wal_snapshots, req.idempotency_key.clone());

        // Phase 2: Commit with explicit rollback error reporting (never silently swallow rollback failures).
        let mut written_indices: Vec<usize> = Vec::new();
        for (idx, plan) in plans.iter().enumerate() {
            let needs_write = plan.outcome.changed || !plan.existed_before;
            if !plan.dry_run && needs_write {
                if let Err(err) = atomic_write_file(&plan.path, &plan.outcome.patched_source) {
                    let mut rolled_back = Vec::new();
                    let mut failed_paths = Vec::new();
                    for &prev_idx in written_indices.iter().rev() {
                        let prev = &plans[prev_idx];
                        let rb_res = if prev.existed_before {
                            atomic_write_file(&prev.path, &prev.original_source)
                        } else {
                            fs::remove_file(&prev.path).map_err(|source| SympatchError::Io {
                                path: prev.path.display().to_string(),
                                source,
                            })
                        };
                        match rb_res {
                            Ok(()) => rolled_back.push(prev.path.display().to_string()),
                            Err(_) => failed_paths.push(prev.path.display().to_string()),
                        }
                    }
                    let rollback_ok = failed_paths.is_empty();
                    let tx_label = wal_tx.clone().unwrap_or_else(|| "<no-wal>".into());
                    if let Some(ref tx_id) = wal_tx {
                        history::abort_wal_transaction(tx_id, rollback_ok);
                    }
                    if !rollback_ok {
                        return Err(SympatchError::RollbackFailed {
                            tx_id: tx_label,
                            rolled_back,
                            failed_paths,
                            reason: format!("batch commit failed ({err}) and rollback was partial"),
                        });
                    }
                    return Err(err);
                }
                written_indices.push(idx);
            }
        }

        if let Some(base_rep) = baseline_compiler
            && !written_indices.is_empty()
        {
            let after_rep = compiler::run_compiler_check(&req.files[0].path, None)?;
            let cdiff = compiler::diff_compiler_diagnostics(
                &after_rep.tool,
                &base_rep.diagnostics,
                &after_rep.diagnostics,
            );
            if !cdiff.introduced_errors.is_empty() {
                let mut rolled_back = Vec::new();
                let mut failed_paths = Vec::new();
                for &prev_idx in written_indices.iter().rev() {
                    let prev = &plans[prev_idx];
                    let rb_res = if prev.existed_before {
                        atomic_write_file(&prev.path, &prev.original_source)
                    } else {
                        fs::remove_file(&prev.path).map_err(|source| SympatchError::Io {
                            path: prev.path.display().to_string(),
                            source,
                        })
                    };
                    match rb_res {
                        Ok(()) => rolled_back.push(prev.path.display().to_string()),
                        Err(_) => failed_paths.push(prev.path.display().to_string()),
                    }
                }
                let rollback_ok = failed_paths.is_empty();
                let tx_label = wal_tx.clone().unwrap_or_else(|| "<no-wal>".into());
                if let Some(ref tx_id) = wal_tx {
                    history::abort_wal_transaction(tx_id, rollback_ok);
                }
                if !rollback_ok {
                    return Err(SympatchError::RollbackFailed {
                        tx_id: tx_label,
                        rolled_back,
                        failed_paths,
                        reason: "batch compiler check failed and rollback was partial".into(),
                    });
                }
                return Err(SympatchError::SemanticRegression {
                    tool: cdiff.tool,
                    diagnostics: cdiff
                        .introduced_errors
                        .into_iter()
                        .map(|d| serde_json::to_value(d).unwrap())
                        .collect(),
                });
            }
        }

        let undo_id = wal_tx.and_then(|tx_id| history::commit_wal_transaction(&tx_id));

        let mut files_modified = 0usize;
        let mut files_merged_concurrently = 0usize;
        let mut results = Vec::with_capacity(plans.len());
        for plan in plans {
            if (plan.outcome.changed || !plan.existed_before) && !plan.dry_run {
                files_modified += 1;
            }
            if plan.merged_concurrently {
                files_merged_concurrently += 1;
            }
            results.push(to_file_result(plan, None));
        }

        let batch_res = BatchPatchResult {
            dry_run: req.dry_run,
            files_modified,
            files_merged_concurrently,
            replayed_idempotent: false,
            undo_id,
            results,
        };
        if !req.dry_run
            && let Some(ref key) = req.idempotency_key
        {
            history::store_idempotency(key, &batch_res);
        }
        Ok(batch_res)
    })
}

fn to_file_result(plan: PlannedFileWrite, undo_id: Option<String>) -> FilePatchResult {
    FilePatchResult {
        path: plan.outcome.path,
        language: plan.outcome.language,
        before_file_hash: plan.outcome.before_file_hash,
        after_file_hash: plan.outcome.after_file_hash,
        ops_applied: plan.outcome.ops_applied,
        changed: plan.outcome.changed || !plan.existed_before,
        created: !plan.existed_before,
        dry_run: plan.dry_run,
        merged_concurrently: plan.merged_concurrently,
        replayed_idempotent: false,
        syntax_valid: plan.outcome.syntax_valid,
        undo_id,
        diff: plan.outcome.diff,
    }
}

fn plan_file_patch(
    req: &FilePatchRequest,
    dry_run: bool,
    allow_syntax_errors: bool,
) -> Result<PlannedFileWrite> {
    if req.ops.is_empty() {
        return Err(SympatchError::InvalidOperation {
            message: format!("no operations provided for {}", req.path.display()),
        });
    }

    let lang = detect_language(&req.path)?;
    let path_label = req.path.display().to_string();

    let starts_with_create = matches!(req.ops.first(), Some(PatchOp::CreateFile { .. }));
    if req
        .ops
        .iter()
        .skip(1)
        .any(|op| matches!(op, PatchOp::CreateFile { .. }))
    {
        return Err(SympatchError::InvalidOperation {
            message: format!("create_file must be the first operation for '{path_label}'"),
        });
    }

    if starts_with_create {
        if req.path.exists() {
            return Err(SympatchError::InvalidOperation {
                message: format!(
                    "create_file refused because '{}' already exists on disk",
                    req.path.display()
                ),
            });
        }
        let skip_syntax_guard = (lang == Language::Json && is_jsonc_path(&path_label))
            || matches!(req.ops.first(), Some(PatchOp::CreateFile { content }) if lang == Language::Yaml && is_yaml_template(content));
        let outcome = apply_ops_in_memory(
            "",
            lang,
            &path_label,
            &req.ops,
            &PatchOptions {
                allow_syntax_errors: allow_syntax_errors || skip_syntax_guard,
            },
        )?;
        return Ok(PlannedFileWrite {
            path: req.path.clone(),
            original_source: String::new(),
            existed_before: false,
            outcome,
            merged_concurrently: false,
            dry_run,
        });
    }

    let disk_source = read_text_file(&req.path)?;
    let disk_file_hash = hash::file_hash(&disk_source);

    let file_drifted = req
        .base_file_hash
        .as_deref()
        .is_some_and(|base| base != disk_file_hash);

    // Index current disk state via content-addressed cache to validate CAS hashes.
    let disk_outline = cache::index_source_cached(&disk_source, lang, &path_label)?;

    // Check CAS preconditions for every op BEFORE applying sequential ops.
    let mut validated_symbols: HashSet<String> = HashSet::new();
    for op in &req.ops {
        // Commutative idempotent ops (such as `ensure_import`) auto-merge safely across concurrent drift.
        if op.is_commutative() {
            continue;
        }

        // Line-based edits cannot safely auto-merge when another agent changed the file,
        // because line numbers may have shifted.
        if matches!(op, PatchOp::ReplaceLines { .. }) {
            if file_drifted {
                return Err(SympatchError::StaleFile {
                    path: path_label,
                    expected_file_hash: req.base_file_hash.clone().unwrap_or_default(),
                    actual_file_hash: disk_file_hash,
                    hint: "replace_lines cannot auto-merge across concurrent edits because line numbers may have shifted; re-read and retry".into(),
                });
            }
            continue;
        }

        // File-wide rename cannot safely auto-merge when another agent changed the file,
        // because new references to the old identifier may have been added elsewhere.
        if file_drifted && matches!(op, PatchOp::RenameSymbol { scope: None, .. }) {
            return Err(SympatchError::StaleFile {
                path: path_label,
                expected_file_hash: req.base_file_hash.clone().unwrap_or_default(),
                actual_file_hash: disk_file_hash,
                hint: "file-wide rename cannot auto-merge across concurrent edits; re-read file or pass a symbol scope".into(),
            });
        }

        let target = op.cas_symbol();
        let expected_hash = op
            .expected_symbol_hash()
            .or_else(|| req.base_symbol_hashes.get(target).map(String::as_str));

        if file_drifted && expected_hash.is_none() {
            return Err(SympatchError::StaleFile {
                path: path_label,
                expected_file_hash: req.base_file_hash.clone().unwrap_or_default(),
                actual_file_hash: disk_file_hash,
                hint: format!(
                    "provide expected_symbol_hash for '{target}' (from outline/read) to enable conflict-free symbol auto-merge"
                ),
            });
        }

        if let Some(exp) = expected_hash
            && validated_symbols.insert(target.to_string())
        {
            let sym = resolve_symbol(&disk_outline.symbols, target).map_err(|_| {
                SympatchError::SymbolConflict(Box::new(SymbolConflictDetails {
                    path: path_label.clone(),
                    symbol: target.to_string(),
                    expected_hash: exp.to_string(),
                    actual_hash: "<deleted>".to_string(),
                    current_start_line: 0,
                    current_end_line: 0,
                    current_source: String::new(),
                }))
            })?;

            if sym.symbol_hash != exp {
                return Err(SympatchError::SymbolConflict(Box::new(
                    SymbolConflictDetails {
                        path: path_label.clone(),
                        symbol: sym.qualified_name.clone(),
                        expected_hash: exp.to_string(),
                        actual_hash: sym.symbol_hash.clone(),
                        current_start_line: sym.start_line,
                        current_end_line: sym.end_line,
                        current_source: disk_source[sym.full_span.start..sym.full_span.end]
                            .to_string(),
                    },
                )));
            }
        }
    }

    // Strip expected_symbol_hash on ops now that initial-snapshot CAS has been verified,
    // so multi-op sequences touching the same symbol (e.g. ReplaceBody then InsertAfter)
    // do not trip on their own intermediate mutation.
    let stripped_ops: Vec<PatchOp> = req.ops.iter().map(clear_op_hash).collect();

    let outcome = apply_ops_in_memory(
        &disk_source,
        lang,
        &path_label,
        &stripped_ops,
        &PatchOptions {
            allow_syntax_errors,
        },
    )?;

    Ok(PlannedFileWrite {
        path: req.path.clone(),
        original_source: disk_source,
        existed_before: true,
        outcome,
        merged_concurrently: file_drifted,
        dry_run,
    })
}

fn clear_op_hash(op: &PatchOp) -> PatchOp {
    match op.clone() {
        PatchOp::ReplaceSymbol {
            symbol,
            content,
            preserve_leading,
            ..
        } => PatchOp::ReplaceSymbol {
            symbol,
            content,
            preserve_leading,
            expected_symbol_hash: None,
        },
        PatchOp::ReplaceBody {
            symbol, content, ..
        } => PatchOp::ReplaceBody {
            symbol,
            content,
            expected_symbol_hash: None,
        },
        PatchOp::ReplaceSignature {
            symbol, content, ..
        } => PatchOp::ReplaceSignature {
            symbol,
            content,
            expected_symbol_hash: None,
        },
        PatchOp::InsertBefore {
            symbol, content, ..
        } => PatchOp::InsertBefore {
            symbol,
            content,
            expected_symbol_hash: None,
        },
        PatchOp::InsertAfter {
            symbol, content, ..
        } => PatchOp::InsertAfter {
            symbol,
            content,
            expected_symbol_hash: None,
        },
        PatchOp::InsertInside {
            symbol,
            content,
            position,
            ..
        } => PatchOp::InsertInside {
            symbol,
            content,
            position,
            expected_symbol_hash: None,
        },
        PatchOp::DeleteSymbol { symbol, .. } => PatchOp::DeleteSymbol {
            symbol,
            expected_symbol_hash: None,
        },
        PatchOp::RenameSymbol {
            symbol,
            new_name,
            scope,
            ..
        } => PatchOp::RenameSymbol {
            symbol,
            new_name,
            scope,
            expected_symbol_hash: None,
        },
        PatchOp::EnsureImport { import } => PatchOp::EnsureImport { import },
        PatchOp::RemoveImport { import } => PatchOp::RemoveImport { import },
        PatchOp::OrganizeImports => PatchOp::OrganizeImports,
        PatchOp::CreateFile { content } => PatchOp::CreateFile { content },
        PatchOp::ReplaceLines {
            start_line,
            end_line,
            content,
            auto_indent,
        } => PatchOp::ReplaceLines {
            start_line,
            end_line,
            content,
            auto_indent,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use tempfile::TempDir;

    #[test]
    fn concurrent_disjoint_symbol_edits_auto_merge_cleanly() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("handlers.rs");
        let mut initial = String::new();
        for i in 0..8 {
            initial.push_str(&format!(
                "pub fn handler_{i}(x: i32) -> i32 {{\n    x + {i}\n}}\n\n"
            ));
        }
        fs::write(&file_path, &initial).unwrap();

        // All 8 agents read the SAME initial snapshot before any edit starts.
        let initial_outline = outline_file(&file_path).unwrap();
        let base_file_hash = initial_outline.file_hash.clone();
        let hashes: Vec<(String, String)> = initial_outline
            .symbols
            .iter()
            .map(|s| (s.qualified_name.clone(), s.symbol_hash.clone()))
            .collect();

        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for (idx, (sym_name, sym_hash)) in hashes.into_iter().enumerate() {
            let p = file_path.clone();
            let b = barrier.clone();
            let base_fh = base_file_hash.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                patch_file(&FilePatchRequest {
                    path: p,
                    ops: vec![PatchOp::ReplaceBody {
                        symbol: sym_name,
                        content: format!("let scaled = x * 10;\nscaled + {}", idx + 100),
                        expected_symbol_hash: Some(sym_hash),
                    }],
                    base_file_hash: Some(base_fh),
                    base_symbol_hashes: BTreeMap::new(),
                    dry_run: false,
                    allow_syntax_errors: false,
                    idempotency_key: None,
                    verify_compiler: false,
                })
            }));
        }

        let mut merged_count = 0usize;
        for h in handles {
            let res = h.join().unwrap().unwrap();
            assert!(res.changed);
            assert!(res.syntax_valid);
            if res.merged_concurrently {
                merged_count += 1;
            }
        }
        // Exactly 7 of the 8 threads saw a drifted file hash and auto-merged cleanly!
        assert_eq!(merged_count, 7);

        let final_outline = outline_file(&file_path).unwrap();
        assert!(final_outline.syntax_errors.is_empty());
        assert_eq!(final_outline.symbols.len(), 8);

        let final_src = fs::read_to_string(&file_path).unwrap();
        for i in 0..8 {
            assert!(
                final_src.contains(&format!("scaled + {}", i + 100)),
                "missing edit from worker {i}"
            );
        }
    }

    #[test]
    fn concurrent_same_symbol_conflict_rejects_second_writer() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("shared.rs");
        fs::write(
            &file_path,
            "pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n",
        )
        .unwrap();

        let snap = read_symbol_from_file(&file_path, "compute", true).unwrap();

        // Agent A commits first.
        let res_a = patch_file(&FilePatchRequest {
            path: file_path.clone(),
            ops: vec![PatchOp::ReplaceBody {
                symbol: "compute".into(),
                content: "x * 2".into(),
                expected_symbol_hash: Some(snap.symbol_hash.clone()),
            }],
            base_file_hash: Some(snap.file_hash.clone()),
            base_symbol_hashes: BTreeMap::new(),
            dry_run: false,
            allow_syntax_errors: false,
            idempotency_key: None,
            verify_compiler: false,
        })
        .unwrap();
        assert!(!res_a.merged_concurrently);

        // Agent B submits stale edit to the SAME symbol -> deterministic SymbolConflict!
        let err_b = patch_file(&FilePatchRequest {
            path: file_path.clone(),
            ops: vec![PatchOp::ReplaceBody {
                symbol: "compute".into(),
                content: "x * 3".into(),
                expected_symbol_hash: Some(snap.symbol_hash),
            }],
            base_file_hash: Some(snap.file_hash),
            base_symbol_hashes: BTreeMap::new(),
            dry_run: false,
            allow_syntax_errors: false,
            idempotency_key: None,
            verify_compiler: false,
        })
        .unwrap_err();

        match err_b {
            SympatchError::SymbolConflict(details) => {
                assert_eq!(details.symbol, "compute");
                assert!(details.current_source.contains("x * 2"));
            }
            other => panic!("expected SymbolConflict, got {other:?}"),
        }

        // Agent A's edit remains intact.
        let final_src = fs::read_to_string(&file_path).unwrap();
        assert!(final_src.contains("x * 2"));
        assert!(!final_src.contains("x * 3"));
    }

    #[test]
    fn batch_transaction_is_atomic_on_syntax_failure() {
        let dir = TempDir::new().unwrap();
        let file_a = dir.path().join("a.rs");
        let file_b = dir.path().join("b.rs");
        let orig_a = "pub fn a() -> i32 {\n    1\n}\n";
        let orig_b = "pub fn b() -> i32 {\n    2\n}\n";
        fs::write(&file_a, orig_a).unwrap();
        fs::write(&file_b, orig_b).unwrap();

        let err = patch_batch(&BatchPatchRequest {
            files: vec![
                FilePatchRequest {
                    path: file_a.clone(),
                    ops: vec![PatchOp::ReplaceBody {
                        symbol: "a".into(),
                        content: "100".into(),
                        expected_symbol_hash: None,
                    }],
                    base_file_hash: None,
                    base_symbol_hashes: BTreeMap::new(),
                    dry_run: false,
                    allow_syntax_errors: false,
                    idempotency_key: None,
                    verify_compiler: false,
                },
                FilePatchRequest {
                    path: file_b.clone(),
                    ops: vec![PatchOp::ReplaceBody {
                        symbol: "b".into(),
                        content: "let broken = (;".into(),
                        expected_symbol_hash: None,
                    }],
                    base_file_hash: None,
                    base_symbol_hashes: BTreeMap::new(),
                    dry_run: false,
                    allow_syntax_errors: false,
                    idempotency_key: None,
                    verify_compiler: false,
                },
            ],
            dry_run: false,
            allow_syntax_errors: false,
            idempotency_key: None,
            verify_compiler: false,
        })
        .unwrap_err();

        assert!(matches!(err, SympatchError::SyntaxErrorIntroduced { .. }));
        // File A MUST NOT have been modified on disk!
        assert_eq!(fs::read_to_string(&file_a).unwrap(), orig_a);
        assert_eq!(fs::read_to_string(&file_b).unwrap(), orig_b);
    }
}
