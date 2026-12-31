use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;

use sympatch::error::{Result, SympatchError};
use sympatch::history;
use sympatch::hook;
use sympatch::lang::SymbolKind;
use sympatch::mcp;
use sympatch::merge::{
    BatchPatchRequest, FilePatchRequest, OutlineFilter, filter_outline_symbols, outline_file,
    patch_batch, patch_file, read_lines_from_file, read_symbol_slice_from_file,
};
use sympatch::patch::{InsertPosition, PatchOp};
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
        dry_run: bool,
        #[arg(long)]
        allow_syntax_errors: bool,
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
    /// Find exact AST identifier references across a file or directory (skipping comments & strings).
    Refs {
        path: PathBuf,
        identifier: String,
        #[arg(long)]
        max_results: Option<usize>,
        #[arg(long)]
        no_gitignore: bool,
        #[arg(long)]
        json: bool,
    },
    /// Atomically rename an exact AST identifier across a file or directory with one unified undo.
    RenameProject {
        path: PathBuf,
        identifier: String,
        new_name: String,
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
}

#[derive(Debug, Subcommand)]
enum HookEvent {
    /// PreToolUse hook: auto-heals edit_file indentation/EOL drift and enforces Tree-sitter syntax verification.
    PreToolUse,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OpKind {
    ReplaceSymbol,
    ReplaceBody,
    InsertBefore,
    InsertAfter,
    InsertInside,
    DeleteSymbol,
    RenameSymbol,
    EnsureImport,
    CreateFile,
    ReplaceLines,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PosArg {
    Top,
    Bottom,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_errors = matches!(
        &cli.command,
        Command::Outline { json: true, .. }
            | Command::Read { json: true, .. }
            | Command::Patch { json: true, .. }
            | Command::Apply { json: true, .. }
            | Command::Stats { json: true, .. }
            | Command::Undo { json: true, .. }
            | Command::Refs { json: true, .. }
            | Command::RenameProject { json: true, .. }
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
            let mut results = Vec::with_capacity(symbols.len());
            for sym in &symbols {
                results.push(read_symbol_slice_from_file(
                    &path,
                    sym,
                    include_leading,
                    start_line,
                    end_line,
                )?);
            }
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
            dry_run,
            allow_syntax_errors,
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
            HookEvent::PreToolUse => {
                hook::run_pre_tool_use_stdio().map_err(|source| SympatchError::Io {
                    path: "<stdio>".into(),
                    source,
                })
            }
        },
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
        Command::Refs {
            path,
            identifier,
            max_results,
            no_gitignore,
            json: as_json,
        } => {
            let report =
                refs::find_references_with_options(&path, &identifier, max_results, !no_gitignore)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "sympatch refs '{}' in {} ({} hits across {}/{} parsed/scanned files{})",
                    report.identifier,
                    report.root,
                    report.total_hits,
                    report.files_parsed,
                    report.files_scanned,
                    if report.truncated { ", truncated" } else { "" }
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
            max_files,
            no_gitignore,
            dry_run,
            allow_syntax_errors,
            json: as_json,
        } => {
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
                content: content.unwrap_or_default(),
                auto_indent,
            }
        }
    })
}
