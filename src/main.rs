use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;

use sympatch::compiler;
use sympatch::diff;
use sympatch::error::{Result, SympatchError};
use sympatch::history;
use sympatch::hook;
use sympatch::impact;
use sympatch::lang::{Language, SymbolKind};
use sympatch::lsp;
use sympatch::mcp;
use sympatch::merge::{
    BatchPatchRequest, FilePatchRequest, OutlineFilter, filter_outline_symbols, outline_file,
    patch_batch, patch_file, read_lines_from_file, read_symbols_from_file,
};
use sympatch::patch::{InsertPosition, PatchOp};
use sympatch::refactor;
use sympatch::refs::{self, ProjectRenameRequest};
use sympatch::stats;

#[derive(Debug, Parser)]
#[command(
    name = "sympatch",
    version,
    about = "AST-symbol patch engine and conflict-free concurrent editor for coding agents (CLI + MCP)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print compact AST symbol outline with line ranges, signatures, and per-symbol hashes.
    Outline {
        path: PathBuf,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        max_depth: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Read one or more symbols (or a raw line range) with exact source, file_hash, and symbol_hash.
    Read {
        path: PathBuf,
        #[arg(num_args = 0..)]
        symbols: Vec<String>,
        /// Exclude leading doc comments, attributes, and decorators.
        #[arg(long)]
        no_leading: bool,
        #[arg(long)]
        start_line: Option<usize>,
        #[arg(long)]
        end_line: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Apply a single structural AST patch operation to a file.
    Patch {
        path: PathBuf,
        #[arg(long, value_enum)]
        op: OpKind,
        #[arg(long, default_value = "")]
        symbol: String,
        #[arg(long, conflicts_with = "content_file")]
        content: Option<String>,
        #[arg(long, conflicts_with = "content")]
        content_file: Option<PathBuf>,
        #[arg(long)]
        new_name: Option<String>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long, value_enum)]
        position: Option<PosArg>,
        #[arg(long)]
        preserve_leading: Option<bool>,
        #[arg(long)]
        start_line: Option<usize>,
        #[arg(long)]
        end_line: Option<usize>,
        #[arg(long)]
        auto_indent: Option<bool>,
        #[arg(long)]
        base_file_hash: Option<String>,
        #[arg(long)]
        expected_symbol_hash: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        allow_syntax_errors: bool,
        #[arg(long)]
        verify_compiler: bool,
        #[arg(long)]
        json: bool,
    },
    /// Apply a JSON patch spec (single file or multi-file batch) from a file path or '-' for stdin.
    Apply {
        spec: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        allow_syntax_errors: bool,
        #[arg(long)]
        verify_compiler: bool,
        #[arg(long)]
        json: bool,
    },
    /// Start the native MCP JSON-RPC 2.0 server over stdio.
    Mcp,
    /// Run as an Antigravity lifecycle hook (reads JSON from stdin, prints JSON decision to stdout).
    Hook {
        #[command(subcommand)]
        event: HookEvent,
    },
    /// Show measured sympatch telemetry counters (context bytes saved, syntax blocks, hook heals).
    Stats {
        #[arg(long)]
        reset: bool,
        #[arg(long)]
        json: bool,
    },
    /// Undo a recent sympatch patch or batch transaction with CAS verification (or list history).
    Undo {
        #[arg(long)]
        list: bool,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Redo a previously undone transaction with CAS verification (or list redo history).
    Redo {
        #[arg(long)]
        list: bool,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Inspect and safely recover incomplete/crashed WAL transactions.
    Recover {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Find exact AST identifier references across a file or directory (or opt into LSP semantic mode).
    Refs {
        path: PathBuf,
        #[arg(default_value = "")]
        identifier: String,
        #[arg(long)]
        semantic: bool,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        line: Option<usize>,
        #[arg(long)]
        column: Option<usize>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(long)]
        max_results: Option<usize>,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long)]
        no_gitignore: bool,
        #[arg(long)]
        json: bool,
    },
    /// Atomically rename an exact AST identifier across a file or directory (or opt into LSP semantic rename).
    RenameProject {
        path: PathBuf,
        identifier: String,
        new_name: String,
        #[arg(long)]
        semantic: bool,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        line: Option<usize>,
        #[arg(long)]
        column: Option<usize>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(long)]
        max_files: Option<usize>,
        #[arg(long)]
        no_gitignore: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        allow_syntax_errors: bool,
        #[arg(long)]
        json: bool,
    },
    /// Atomically move a symbol (with leading docs/attributes) from one file to another.
    MoveSymbol {
        from_path: PathBuf,
        to_path: PathBuf,
        symbol: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        allow_syntax_errors: bool,
        #[arg(long)]
        json: bool,
    },
    /// Detect likely unused imported bindings via structural Tree-sitter AST scanning.
    UnusedImports {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Run detected compiler check (cargo check / tsc / go vet) and return structured diagnostics.
    Check {
        path: PathBuf,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Compute structural AST symbol, import, and differential syntax diagnostic diff between two files.
    Diff {
        before: PathBuf,
        after: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Analyze structural reverse dependencies (definitions, callers, affected test files).
    Impact {
        root: PathBuf,
        identifier: String,
        #[arg(long)]
        max_hits: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Pack a budget-bounded dependency-aware context bundle for a target symbol.
    Context {
        root: PathBuf,
        file: PathBuf,
        symbol: String,
        #[arg(long)]
        max_bytes: Option<usize>,
        #[arg(long)]
        max_estimated_tokens: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Check which optional external Language Server binaries are available on PATH.
    LspCheck {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HookEvent {
    /// PreToolUse hook: auto-heals edit_file indentation/EOL drift and enforces Tree-sitter syntax verification.
    PreToolUse,
    /// Confirm a native edit only after the host has written it.
    PostToolUse,
    /// Direct supported native file calls to SymPatch.
    RequireSympatch,
    /// Provide the SymPatch workflow at the beginning of each Antigravity turn.
    PreInvocation,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OpKind {
    ReplaceSymbol,
    ReplaceBody,
    ReplaceSignature,
    InsertBefore,
    InsertAfter,
    InsertInside,
    DeleteSymbol,
    RenameSymbol,
    EnsureImport,
    RemoveImport,
    OrganizeImports,
    CreateFile,
    ReplaceLines,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PosArg {
    Top,
    Bottom,
}

fn main() -> ExitCode {
    history::enable_default_history();
    let cli = Cli::parse();
    let json_errors = matches!(
        &cli.command,
        Command::Outline { json: true, .. }
            | Command::Read { json: true, .. }
            | Command::Patch { json: true, .. }
            | Command::Apply { json: true, .. }
            | Command::Stats { json: true, .. }
            | Command::Undo { json: true, .. }
            | Command::Redo { json: true, .. }
            | Command::Recover { json: true, .. }
            | Command::Refs { json: true, .. }
            | Command::RenameProject { json: true, .. }
            | Command::MoveSymbol { json: true, .. }
            | Command::UnusedImports { json: true, .. }
            | Command::Check { json: true, .. }
            | Command::Diff { json: true, .. }
            | Command::Impact { json: true, .. }
            | Command::Context { json: true, .. }
            | Command::LspCheck { json: true, .. }
    );

    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if json_errors {
                eprintln!(
                    "{}",
                    serde_json::to_string_pretty(&err.to_payload()).unwrap()
                );
            } else {
                eprintln!("error: {err}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Outline {
            path,
            query,
            kind,
            max_depth,
            json: as_json,
        } => {
            let parsed_kind = match kind {
                Some(ref raw) => Some(parse_symbol_kind(raw)?),
                None => None,
            };
            let filter = OutlineFilter {
                query,
                kind: parsed_kind,
                max_depth,
            };
            let outline = outline_file(&path)?;
            let filtered = filter_outline_symbols(&outline, &filter);
            let emitted_bytes = if as_json {
                let compact_symbols: Vec<_> = filtered
                    .iter()
                    .map(|s| {
                        json!({
                            "qualified_name": s.qualified_name,
                            "kind": s.kind,
                            "start_line": s.start_line,
                            "end_line": s.end_line,
                            "signature": s.signature,
                            "symbol_hash": s.symbol_hash,
                            "occurrence": s.occurrence,
                        })
                    })
                    .collect();
                let rendered = serde_json::to_string_pretty(&json!({
                    "path": outline.path,
                    "language": outline.language,
                    "file_hash": outline.file_hash,
                    "total_lines": outline.total_lines,
                    "total_bytes": outline.total_bytes,
                    "total_symbols": outline.symbols.len(),
                    "syntax_errors": outline.syntax_errors,
                    "symbols": compact_symbols,
                }))
                .unwrap();
                println!("{rendered}");
                rendered.len() as u64
            } else {
                let mut buf = format!(
                    "{} ({}, {} lines, {}/{} symbols, file_hash={})\n",
                    outline.path,
                    outline.language.as_str(),
                    outline.total_lines,
                    filtered.len(),
                    outline.symbols.len(),
                    outline.file_hash
                );
                for s in &filtered {
                    buf.push_str(&format!(
                        "  {:10} {:36} L{}-L{}  [{}]  {}\n",
                        s.kind.as_str(),
                        s.qualified_name,
                        s.start_line,
                        s.end_line,
                        s.symbol_hash,
                        s.signature
                    ));
                }
                print!("{buf}");
                buf.len() as u64
            };
            let raw_bytes = outline.total_bytes as u64;
            stats::record(|st| {
                st.outline_calls += 1;
                st.outline_raw_bytes += raw_bytes;
                st.outline_emitted_bytes += emitted_bytes;
            });
            Ok(())
        }
        Command::Read {
            path,
            symbols,
            no_leading,
            start_line,
            end_line,
            json: as_json,
        } => {
            let raw_file_bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if symbols.is_empty() {
                let start = start_line.ok_or_else(|| SympatchError::InvalidOperation {
                    message: "provide at least one symbol or --start-line".into(),
                })?;
                let slice = read_lines_from_file(&path, start, end_line)?;
                let emitted_bytes = slice.source.len() as u64;
                stats::record(|st| {
                    st.read_calls += 1;
                    st.read_raw_file_bytes += raw_file_bytes;
                    st.read_emitted_bytes += emitted_bytes;
                });
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&slice).unwrap());
                } else {
                    println!(
                        "// {} ({}) L{}-L{}/{} file_hash={}",
                        slice.path,
                        slice.language.as_str(),
                        slice.start_line,
                        slice.end_line,
                        slice.total_lines,
                        slice.file_hash
                    );
                    println!("{}", slice.source);
                }
                return Ok(());
            }
            let include_leading = !no_leading;
            let results =
                read_symbols_from_file(&path, &symbols, include_leading, start_line, end_line)?;
            let emitted_bytes: u64 = results.iter().map(|r| r.source.len() as u64).sum();
            stats::record(|st| {
                st.read_calls += 1;
                st.read_raw_file_bytes += raw_file_bytes;
                st.read_emitted_bytes += emitted_bytes;
            });
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "path": results[0].path,
                        "language": results[0].language,
                        "file_hash": results[0].file_hash,
                        "symbols": results,
                    }))
                    .unwrap()
                );
            } else {
                for r in &results {
                    println!(
                        "// {} ({}) L{}-L{} file_hash={} symbol_hash={}",
                        r.qualified_name,
                        r.kind.as_str(),
                        r.start_line,
                        r.end_line,
                        r.file_hash,
                        r.symbol_hash
                    );
                    println!("{}", r.source);
                }
            }
            Ok(())
        }
        Command::Patch {
            path,
            op,
            symbol,
            content,
            content_file,
            new_name,
            scope,
            position,
            preserve_leading,
            start_line,
            end_line,
            auto_indent,
            base_file_hash,
            expected_symbol_hash,
            idempotency_key,
            dry_run,
            allow_syntax_errors,
            verify_compiler,
            json: as_json,
        } => {
            let resolved_content = match (content, content_file) {
                (Some(c), None) => Some(c),
                (None, Some(cf)) => {
                    let s = fs::read_to_string(&cf).map_err(|source| SympatchError::Io {
                        path: cf.display().to_string(),
                        source,
                    })?;
                    Some(s)
                }
                _ => None,
            };

            let patch_op = build_cli_op(
                op,
                symbol,
                resolved_content,
                new_name,
                scope,
                position,
                preserve_leading,
                start_line,
                end_line,
                auto_indent,
                expected_symbol_hash,
            )?;

            let res = patch_file(&FilePatchRequest {
                path,
                ops: vec![patch_op],
                base_file_hash,
                base_symbol_hashes: BTreeMap::new(),
                dry_run,
                allow_syntax_errors,
                verify_compiler,
                idempotency_key,
            });
            match &res {
                Ok(r) => stats::record(|st| {
                    st.patch_calls += 1;
                    if r.merged_concurrently {
                        st.patch_auto_merges += 1;
                    }
                }),
                Err(SympatchError::SymbolConflict(_)) => stats::record(|st| {
                    st.patch_calls += 1;
                    st.patch_conflicts_blocked += 1;
                }),
                Err(SympatchError::SyntaxErrorIntroduced { .. }) => stats::record(|st| {
                    st.patch_calls += 1;
                    st.patch_syntax_blocked += 1;
                }),
                Err(_) => stats::record(|st| {
                    st.patch_calls += 1;
                }),
            }
            let result = res?;

            if as_json {
                println!("{}", serde_json::to_string_pretty(&result).unwrap());
            } else {
                if !result.diff.is_empty() {
                    print!("{}", result.diff);
                }
                eprintln!(
                    "sympatch: {} (changed={}, dry_run={}, merged_concurrently={}, after_file_hash={})",
                    result.path,
                    result.changed,
                    result.dry_run,
                    result.merged_concurrently,
                    result.after_file_hash
                );
            }
            Ok(())
        }
        Command::Apply {
            spec,
            dry_run,
            allow_syntax_errors,
            verify_compiler,
            json: as_json,
        } => {
            let raw = if spec == "-" {
                let mut buf = String::new();
                io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|source| SympatchError::Io {
                        path: "<stdin>".into(),
                        source,
                    })?;
                buf
            } else {
                fs::read_to_string(&spec).map_err(|source| SympatchError::Io {
                    path: spec.clone(),
                    source,
                })?
            };

            let value: serde_json::Value =
                serde_json::from_str(&raw).map_err(|e| SympatchError::InvalidOperation {
                    message: format!("invalid JSON patch spec: {e}"),
                })?;

            if value.get("files").is_some() {
                let mut batch: BatchPatchRequest =
                    serde_json::from_value(value).map_err(|e| SympatchError::InvalidOperation {
                        message: format!("invalid batch patch spec: {e}"),
                    })?;
                batch.dry_run |= dry_run;
                batch.allow_syntax_errors |= allow_syntax_errors;
                batch.verify_compiler |= verify_compiler;
                let res = patch_batch(&batch);
                match &res {
                    Ok(r) => stats::record(|st| {
                        st.batch_calls += 1;
                        st.batch_files_modified += r.files_modified as u64;
                        st.patch_auto_merges += r.files_merged_concurrently as u64;
                    }),
                    Err(SympatchError::SymbolConflict(_)) => stats::record(|st| {
                        st.batch_calls += 1;
                        st.patch_conflicts_blocked += 1;
                    }),
                    Err(SympatchError::SyntaxErrorIntroduced { .. }) => stats::record(|st| {
                        st.batch_calls += 1;
                        st.patch_syntax_blocked += 1;
                    }),
                    Err(_) => stats::record(|st| {
                        st.batch_calls += 1;
                    }),
                }
                let res = res?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res).unwrap());
                } else {
                    for f in &res.results {
                        if !f.diff.is_empty() {
                            print!("{}", f.diff);
                        }
                    }
                    eprintln!(
                        "sympatch batch: modified={}, merged_concurrently={}, dry_run={}",
                        res.files_modified, res.files_merged_concurrently, res.dry_run
                    );
                }
            } else {
                let mut req: FilePatchRequest =
                    serde_json::from_value(value).map_err(|e| SympatchError::InvalidOperation {
                        message: format!("invalid file patch spec: {e}"),
                    })?;
                req.dry_run |= dry_run;
                req.allow_syntax_errors |= allow_syntax_errors;
                req.verify_compiler |= verify_compiler;
                let res = patch_file(&req);
                match &res {
                    Ok(r) => stats::record(|st| {
                        st.patch_calls += 1;
                        if r.merged_concurrently {
                            st.patch_auto_merges += 1;
                        }
                    }),
                    Err(SympatchError::SymbolConflict(_)) => stats::record(|st| {
                        st.patch_calls += 1;
                        st.patch_conflicts_blocked += 1;
                    }),
                    Err(SympatchError::SyntaxErrorIntroduced { .. }) => stats::record(|st| {
                        st.patch_calls += 1;
                        st.patch_syntax_blocked += 1;
                    }),
                    Err(_) => stats::record(|st| {
                        st.patch_calls += 1;
                    }),
                }
                let res = res?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res).unwrap());
                } else {
                    if !res.diff.is_empty() {
                        print!("{}", res.diff);
                    }
                    eprintln!(
                        "sympatch: {} (changed={}, dry_run={}, merged_concurrently={}, after_file_hash={})",
                        res.path,
                        res.changed,
                        res.dry_run,
                        res.merged_concurrently,
                        res.after_file_hash
                    );
                }
            }
            Ok(())
        }
        Command::Mcp => mcp::run_stdio().map_err(|source| SympatchError::Io {
            path: "<stdio>".into(),
            source,
        }),
        Command::Hook { event } => match event {
            HookEvent::PreToolUse => hook::run_pre_tool_use_stdio(),
            HookEvent::PostToolUse => hook::run_post_tool_use_stdio(),
            HookEvent::RequireSympatch => hook::run_routing_hook(false),
            HookEvent::PreInvocation => hook::run_routing_hook(true),
        }
        .map_err(|source| SympatchError::Io {
            path: "<stdio>".into(),
            source,
        }),
        Command::Stats {
            reset,
            json: as_json,
        } => {
            let report = if reset {
                stats::reset_default_stats()?
            } else {
                stats::load_default_report()?
            };
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                let s = &report.stats;
                println!("sympatch stats ({})", report.stats_path);
                println!(
                    "  outline: {} calls | saved {} B ({:.1}%)",
                    s.outline_calls, report.outline_bytes_saved, report.outline_reduction_pct
                );
                println!(
                    "  read:    {} calls | saved {} B ({:.1}%)",
                    s.read_calls, report.read_bytes_saved, report.read_reduction_pct
                );
                println!(
                    "  patch:   {} calls | {} auto-merges | {} conflicts blocked | {} syntax blocked",
                    s.patch_calls,
                    s.patch_auto_merges,
                    s.patch_conflicts_blocked,
                    s.patch_syntax_blocked
                );
                println!(
                    "  batch:   {} calls | {} files modified",
                    s.batch_calls, s.batch_files_modified
                );
                println!(
                    "  hook:    {} calls | {} healed (eol={}, indent={}, tokens={}) | {} syntax blocked | {} large/minified skipped",
                    s.hook_calls,
                    report.total_hook_heals,
                    s.hook_healed_eol,
                    s.hook_healed_indent,
                    s.hook_healed_tokens,
                    s.hook_syntax_blocked,
                    s.hook_skipped_large
                );
            }
            Ok(())
        }
        Command::Undo {
            list,
            id,
            force,
            dry_run,
            json: as_json,
        } => {
            if list {
                let entries = history::list_entries()?;
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({ "entries": entries })).unwrap()
                    );
                } else if entries.is_empty() {
                    println!("No undo history entries.");
                } else {
                    for e in entries {
                        println!("{} ({} file(s))", e.id, e.files.len());
                        for f in e.files {
                            println!("  {}  {} -> {}", f.path, f.before_hash, f.after_hash);
                        }
                    }
                }
            } else {
                let res = history::undo_transaction(id.as_deref(), force, dry_run)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res).unwrap());
                } else {
                    for f in &res.results {
                        if !f.diff.is_empty() {
                            print!("{}", f.diff);
                        }
                    }
                    eprintln!(
                        "sympatch undo: entry={} restored={} dry_run={}",
                        res.entry_id, res.files_restored, res.dry_run
                    );
                }
            }
            Ok(())
        }
        Command::Redo {
            list,
            id,
            force,
            dry_run,
            json: as_json,
        } => {
            if list {
                let entries = history::list_redo_entries()?;
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({ "entries": entries })).unwrap()
                    );
                } else if entries.is_empty() {
                    println!("No redo history entries.");
                } else {
                    for e in entries {
                        println!("{} ({} file(s))", e.id, e.files.len());
                    }
                }
            } else {
                let res = history::redo_transaction(id.as_deref(), force, dry_run)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res).unwrap());
                } else {
                    for f in &res.results {
                        if !f.diff.is_empty() {
                            print!("{}", f.diff);
                        }
                    }
                    eprintln!(
                        "sympatch redo: entry={} restored={} dry_run={}",
                        res.entry_id, res.files_restored, res.dry_run
                    );
                }
            }
            Ok(())
        }
        Command::Recover {
            dry_run,
            json: as_json,
        } => {
            let report = history::recover_incomplete_transactions(dry_run)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "sympatch recover (dry_run={}): checked={}, recovered={}, manual={}, corrupted={}",
                    report.dry_run,
                    report.wal_entries_checked,
                    report.recovered.len(),
                    report.manual_intervention_required.len(),
                    report.corrupted_entries.len()
                );
            }
            Ok(())
        }
        Command::Refs {
            path,
            identifier,
            semantic,
            file,
            line,
            column,
            timeout_ms,
            max_results,
            offset,
            no_gitignore,
            json: as_json,
        } => {
            if semantic {
                let target_file = file.unwrap_or_else(|| path.clone());
                let root = if path.is_dir() {
                    path.clone()
                } else {
                    target_file
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("."))
                };
                let (ln, col) = match (line, column) {
                    (Some(l), Some(c)) => (l, c),
                    _ => {
                        return Err(SympatchError::InvalidOperation {
                            message: "--semantic requires --line and --column (1-based)".into(),
                        });
                    }
                };
                let report = lsp::semantic_references(&root, &target_file, ln, col, timeout_ms)?
                    .page(offset, max_results);
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&report).unwrap());
                } else {
                    println!(
                        "sympatch refs (semantic via {}) {}:{} -> {} hit(s)",
                        report.server, report.path, report.line, report.total_hits
                    );
                    for h in &report.hits {
                        println!("  {}:{}:{}", h.path, h.line, h.column);
                    }
                }
                return Ok(());
            }
            if identifier.is_empty() {
                return Err(SympatchError::InvalidOperation {
                    message: "provide an identifier or use --semantic --line N --column M".into(),
                });
            }
            let report = refs::find_references_paginated(
                &path,
                &identifier,
                max_results,
                offset,
                !no_gitignore,
            )?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "sympatch refs '{}' in {} ({}/{} hits, offset={}, {}/{} parsed/scanned, skipped={}, mode={})",
                    report.identifier,
                    report.root,
                    report.returned_hits,
                    report.total_hits,
                    report.offset,
                    report.files_parsed,
                    report.files_scanned,
                    report.files_skipped,
                    report.resolution_mode
                );
                for h in &report.hits {
                    let sym = h.enclosing_symbol.as_deref().unwrap_or("<top-level>");
                    println!(
                        "  {}:{}:{}  [{}]  {}",
                        h.path, h.line, h.column, sym, h.snippet
                    );
                }
            }
            Ok(())
        }
        Command::RenameProject {
            path,
            identifier,
            new_name,
            semantic,
            file,
            line,
            column,
            timeout_ms,
            max_files,
            no_gitignore,
            dry_run,
            allow_syntax_errors,
            json: as_json,
        } => {
            if semantic {
                let target_file = file.unwrap_or_else(|| path.clone());
                let root = if path.is_dir() {
                    path.clone()
                } else {
                    target_file
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("."))
                };
                let (ln, col) = match (line, column) {
                    (Some(l), Some(c)) => (l, c),
                    _ => {
                        return Err(SympatchError::InvalidOperation {
                            message: "--semantic requires --line and --column (1-based)".into(),
                        });
                    }
                };
                let preview = lsp::semantic_rename_preview(
                    &root,
                    &target_file,
                    ln,
                    col,
                    &new_name,
                    timeout_ms,
                )?;
                preview.check_limit(max_files)?;
                let res =
                    lsp::apply_semantic_rename_preview(&preview, dry_run, allow_syntax_errors)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res).unwrap());
                } else {
                    for (_, diff_str) in &res.diffs {
                        if !diff_str.is_empty() {
                            print!("{diff_str}");
                        }
                    }
                    eprintln!(
                        "sympatch rename-project (semantic via {}): {} edits across {} files, dry_run={}",
                        res.server, res.total_edits, res.files_modified, res.dry_run
                    );
                }
                return Ok(());
            }
            let res = refs::rename_project(&ProjectRenameRequest {
                root: path,
                identifier,
                new_name,
                dry_run,
                allow_syntax_errors,
                max_files,
                respect_gitignore: !no_gitignore,
            })?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                for f in &res.results {
                    if !f.diff.is_empty() {
                        print!("{}", f.diff);
                    }
                }
                eprintln!(
                    "sympatch rename-project: {} -> {} ({} occurrences across {} files, dry_run={})",
                    res.identifier,
                    res.new_name,
                    res.total_occurrences_renamed,
                    res.results.len(),
                    res.dry_run
                );
            }
            Ok(())
        }
        Command::MoveSymbol {
            from_path,
            to_path,
            symbol,
            dry_run,
            allow_syntax_errors,
            json: as_json,
        } => {
            let res =
                refactor::move_symbol(&from_path, &to_path, &symbol, dry_run, allow_syntax_errors)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                print!("{}{}", res.from_diff, res.to_diff);
                eprintln!(
                    "sympatch move-symbol: {} ({} -> {}, dry_run={}, undo_id={})",
                    res.symbol,
                    res.from_path,
                    res.to_path,
                    res.dry_run,
                    res.undo_id.as_deref().unwrap_or("-")
                );
            }
            Ok(())
        }
        Command::UnusedImports {
            path,
            json: as_json,
        } => {
            let report = refactor::detect_unused_imports(&path)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "sympatch unused-imports {} ({}, {} unused):",
                    report.path,
                    report.resolution_mode,
                    report.unused.len()
                );
                for u in &report.unused {
                    println!("  L{}: {}  ({})", u.line, u.binding, u.statement);
                }
            }
            Ok(())
        }
        Command::Check {
            path,
            timeout_ms,
            json: as_json,
        } => {
            let report = compiler::run_compiler_check(&path, timeout_ms)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "sympatch check ({}, {} ms): success={}, errors={}, warnings={}",
                    report.tool,
                    report.duration_ms,
                    report.success,
                    report.error_count,
                    report.warning_count
                );
                for d in &report.diagnostics {
                    println!(
                        "  [{}] {}: {}:{} {}",
                        d.severity,
                        d.code.as_deref().unwrap_or("-"),
                        d.file,
                        d.line,
                        d.message
                    );
                }
            }
            if !report.success {
                return Err(SympatchError::ValidationUnavailable {
                    path: report.root,
                    reason: format!(
                        "{} exited unsuccessfully ({} errors)",
                        report.tool, report.error_count
                    ),
                });
            }
            Ok(())
        }
        Command::Diff {
            before,
            after,
            json: as_json,
        } => {
            let report = diff::diff_files(&before, &after)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "sympatch diff ({}, mode={}): {} symbol changes, +{} -{} imports",
                    report.path,
                    report.diff_mode,
                    report.symbols.len(),
                    report.imports.added.len(),
                    report.imports.removed.len()
                );
                for s in &report.symbols {
                    println!(
                        "  {:?} {} ({})",
                        s.change,
                        s.qualified_name,
                        s.kind.as_str()
                    );
                }
            }
            Ok(())
        }
        Command::Impact {
            root,
            identifier,
            max_hits,
            json: as_json,
        } => {
            let report = impact::analyze_impact(&root, &identifier, max_hits)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "sympatch impact '{}' (mode={}): {} defs, {} callers, {} test files",
                    report.identifier,
                    report.resolution_mode,
                    report.definitions.len(),
                    report.callers.len(),
                    report.affected_test_files.len()
                );
            }
            Ok(())
        }
        Command::Context {
            root,
            file,
            symbol,
            max_bytes,
            max_estimated_tokens,
            json: as_json,
        } => {
            let bundle =
                impact::pack_context(&root, &file, &symbol, max_bytes, max_estimated_tokens)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&bundle).unwrap());
            } else {
                println!(
                    "// context {}::{} ({} B, ~{} est tokens, {} callers, {} omitted)",
                    bundle.path,
                    bundle.target_symbol,
                    bundle.total_bytes,
                    bundle.estimated_tokens_heuristic,
                    bundle.related_callers.len(),
                    bundle.omitted_callers
                );
                println!("{}", bundle.target_source);
            }
            Ok(())
        }
        Command::LspCheck { json: as_json } => {
            let specs: Vec<_> = [
                Language::Rust,
                Language::TypeScript,
                Language::Python,
                Language::Go,
                Language::Cpp,
            ]
            .into_iter()
            .filter_map(lsp::discover_lsp_server)
            .collect();
            if as_json {
                println!("{}", serde_json::to_string_pretty(&specs).unwrap());
            } else {
                for s in specs {
                    println!(
                        "  {:12} {:28} available={} path={}",
                        s.language.as_str(),
                        s.command,
                        s.available,
                        s.resolved_path.as_deref().unwrap_or("-")
                    );
                }
            }
            Ok(())
        }
    }
}

fn parse_symbol_kind(raw: &str) -> Result<SymbolKind> {
    serde_json::from_value(serde_json::Value::String(raw.to_ascii_lowercase())).map_err(|_| {
        SympatchError::InvalidOperation {
            message: format!(
                "invalid symbol kind '{raw}'; expected one of: function, method, struct, enum, trait, impl, class, interface, type_alias, const, static, var, module, macro"
            ),
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn build_cli_op(
    op: OpKind,
    symbol: String,
    content: Option<String>,
    new_name: Option<String>,
    scope: Option<String>,
    position: Option<PosArg>,
    preserve_leading: Option<bool>,
    start_line: Option<usize>,
    end_line: Option<usize>,
    auto_indent: Option<bool>,
    expected_symbol_hash: Option<String>,
) -> Result<PatchOp> {
    let need_content = |c: Option<String>| {
        c.ok_or_else(|| SympatchError::InvalidOperation {
            message: "--content or --content-file is required for this operation".into(),
        })
    };

    Ok(match op {
        OpKind::ReplaceSymbol => PatchOp::ReplaceSymbol {
            symbol,
            content: need_content(content)?,
            preserve_leading,
            expected_symbol_hash,
        },
        OpKind::ReplaceBody => PatchOp::ReplaceBody {
            symbol,
            content: need_content(content)?,
            expected_symbol_hash,
        },
        OpKind::ReplaceSignature => PatchOp::ReplaceSignature {
            symbol,
            content: need_content(content)?,
            expected_symbol_hash,
        },
        OpKind::InsertBefore => PatchOp::InsertBefore {
            symbol,
            content: need_content(content)?,
            expected_symbol_hash,
        },
        OpKind::InsertAfter => PatchOp::InsertAfter {
            symbol,
            content: need_content(content)?,
            expected_symbol_hash,
        },
        OpKind::InsertInside => PatchOp::InsertInside {
            symbol,
            content: need_content(content)?,
            position: position.map(|p| match p {
                PosArg::Top => InsertPosition::Top,
                PosArg::Bottom => InsertPosition::Bottom,
            }),
            expected_symbol_hash,
        },
        OpKind::DeleteSymbol => PatchOp::DeleteSymbol {
            symbol,
            expected_symbol_hash,
        },
        OpKind::RenameSymbol => PatchOp::RenameSymbol {
            symbol,
            new_name: new_name.ok_or_else(|| SympatchError::InvalidOperation {
                message: "--new-name is required for rename-symbol".into(),
            })?,
            scope,
            expected_symbol_hash,
        },
        OpKind::EnsureImport => PatchOp::EnsureImport {
            import: need_content(content)?,
        },
        OpKind::RemoveImport => PatchOp::RemoveImport {
            import: need_content(content)?,
        },
        OpKind::OrganizeImports => PatchOp::OrganizeImports,
        OpKind::CreateFile => PatchOp::CreateFile {
            content: content.unwrap_or_default(),
        },
        OpKind::ReplaceLines => {
            let sl = start_line.ok_or_else(|| SympatchError::InvalidOperation {
                message: "--start-line is required for replace-lines".into(),
            })?;
            let el = end_line.unwrap_or(sl);
            PatchOp::ReplaceLines {
                start_line: sl,
                end_line: el,
                content: need_content(content)?,
                auto_indent,
            }
        }
    })
}
