use std::fmt::Write as _;
use std::io::{self, Cursor};
use std::path::Path;

use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::overrides::OverrideBuilder;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::{
    AgentTools, GitDiffArgs, MAX_FILE_BYTES, TRUNCATED, ToolResult, ToolText, args::*, helpers::*,
};
use crate::{
    guard::truncate_utf8,
    redact::{TextKind, text_kind_for_path},
    sandbox::ReadablePath,
};

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

pub(crate) struct Fragment {
    pub path: String,
    pub text: String,
    pub sha256: String,
    pub total: usize,
    pub start: usize,
    pub end: usize,
}

pub(crate) fn render_fragments(
    fragments: &[Fragment],
    max_bytes: usize,
    cancel: &CancellationToken,
) -> io::Result<String> {
    let (mut out, mut last, mut limited) = (String::new(), vec![None; fragments.len()], false);
    let mut checkpoints = vec![(0, last.clone())];
    'files: for (idx, f) in fragments.iter().enumerate() {
        let hdr = format!(
            "=== {} [Lines {}-{} / {}, sha256:{}] ===\n",
            f.path, f.start, f.end, f.total, f.sha256
        );
        if out.len().saturating_add(hdr.len()) > max_bytes {
            limited = true;
            break;
        }
        out.push_str(&hdr);
        checkpoints.push((out.len(), last.clone()));
        if f.start > f.end {
            let note = "(no lines in requested range)\n";
            if out.len().saturating_add(note.len()) > max_bytes {
                limited = true;
                break;
            }
            out.push_str(note);
            checkpoints.push((out.len(), last.clone()));
        }
        for (line, text) in f
            .text
            .lines()
            .chain(std::iter::repeat(""))
            .enumerate()
            .take(f.end)
            .skip(f.start - 1)
        {
            if cancel.is_cancelled() {
                return Err(io::Error::other("execution was cancelled"));
            }
            let row = format!("L{}: {text}\n", line + 1);
            if out.len().saturating_add(row.len()) > max_bytes {
                limited = true;
                break 'files;
            }
            out.push_str(&row);
            last[idx] = Some(line + 1);
            checkpoints.push((out.len(), last.clone()));
        }
    }
    if !limited {
        return Ok(out);
    }
    while let Some((len, last)) = checkpoints.pop() {
        let resume: Vec<_> = fragments.iter().zip(last).filter_map(|(f, last)| {
            let next = last.map_or(f.start, |l| l + 1);
            (next <= f.end).then(|| json!({ "path": f.path, "last_output_line": last, "remaining_start_line": next, "remaining_end_line": f.end, "total_lines": f.total }))
        }).collect();
        let footer = format!(
            "\n[BATCH_READ_TRUNCATION]\n{}\n",
            json!({ "truncated": true, "max_bytes": max_bytes, "reason": "complete-line byte budget; resume using remaining line ranges", "resume": resume })
        );
        if len.saturating_add(footer.len()) <= max_bytes {
            out.truncate(len);
            out.push_str(&footer);
            return Ok(out);
        }
    }
    Err(io::Error::other(
        "max_response_bytes is too small for batch_read continuation metadata; increase the limit or shorten the request",
    ))
}

impl AgentTools {
    pub async fn workspace_snapshot(&self, args: WorkspaceSnapshotArgs) -> String {
        self.bounded_text(
            self.workspace_snapshot_inner(args, &CancellationToken::new())
                .await,
        )
        .text
    }

    pub(super) async fn workspace_snapshot_inner(
        &self,
        args: WorkspaceSnapshotArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<ToolText> {
        let _op = self.mutation.lock().await;
        let resolved = self.resolve_read_path(args.subpath.as_deref().unwrap_or("."))?;
        let (path, depth, max_entries) = (
            resolved.path.as_path(),
            usize::from(args.depth.unwrap_or(3)),
            args.max_entries.unwrap_or(500),
        );
        let mut builder = walk(path, &self.sandbox);
        builder.max_depth(Some(depth));
        let mut tree = format!("[WORKSPACE TREE] {}\n", resolved.display_path);
        if let Some(b) = &self.isolation_branch {
            let _ = writeln!(tree, "[ISOLATED WORKSPACE] {b}");
        }
        let (mut count, mut folded) = (0, depth == 0 && path.is_dir());
        for entry in builder.build() {
            check_cancel(cancel, "execution was cancelled")?;
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    let _ = writeln!(tree, "[walk warning] {e}");
                    continue;
                }
            };
            if entry.depth() == 0 {
                if path.is_file() {
                    let _ = writeln!(tree, "{}", entry.file_name().to_string_lossy());
                }
                continue;
            }
            if count >= max_entries || tree.len() >= 19 * 1024 {
                folded = true;
                break;
            }
            let is_dir = entry.file_type().is_some_and(|k| k.is_dir());
            let _ = writeln!(
                tree,
                "{}{}{}{}",
                "  ".repeat(entry.depth().saturating_sub(1)),
                entry.file_name().to_string_lossy(),
                if is_dir { "/" } else { "" },
                if is_dir && entry.depth() == depth {
                    " … [depth folded]"
                } else {
                    ""
                }
            );
            count += 1;
        }
        if folded {
            tree.push_str("[entries folded; narrow subpath or increase depth/max_entries]\n");
        }
        let (tree, mut hits) = self.redactor.redact_counted(TextKind::Source, &tree);
        let tree = truncate_utf8(&tree, 20 * 1024, "\n[tree folded; narrow subpath]");
        let git_target = if self.sandbox.is_unrestricted() {
            if path.is_dir() {
                path
            } else {
                path.parent().unwrap_or(self.sandbox.root())
            }
        } else {
            self.sandbox.root()
        };
        let (git, gh) = if !resolved.in_extra_read_root
            && git_target.ancestors().any(|p| p.join(".git").exists())
        {
            self.run_snapshot_git(git_target, cancel).await
        } else {
            (String::new(), 0)
        };
        hits += gh;
        let (summary, aliases) = (
            self.lock_ledger()?.render_summary(),
            self.sandbox.read_root_aliases(),
        );
        let rr = if aliases.is_empty() {
            String::new()
        } else {
            format!("\n[EXTRA READ ROOTS (read-only)]\n{}\n", aliases.join("\n"))
        };
        let pre = if args.include_preflight.unwrap_or(false) {
            crate::preflight::summarize(
                path,
                !resolved.in_extra_read_root,
                &self.sandbox,
                &self.redactor,
                cancel,
            )
            .await
        } else {
            String::new()
        };
        let (text, r) = self.redactor.redact_counted(
            TextKind::Output,
            &format!("{pre}{tree}{git}{rr}\n{summary}"),
        );
        Ok(ToolText {
            text,
            redacted: r + hits,
        })
    }

    async fn run_snapshot_git(
        &self,
        git_target: &Path,
        cancel: &CancellationToken,
    ) -> (String, usize) {
        let (mut git, mut hits) = (String::new(), 0);
        for (label, raw) in [
            ("git status --short", ["status", "--short", "--", "."]),
            ("git diff --stat", ["diff", "--stat", "--", "."]),
        ] {
            let args: Vec<String> = raw.into_iter().map(str::to_owned).collect();
            let _ = write!(git, "\n[{label}]\n");
            let out = match self.executor.validate_readonly("git_readonly", &args) {
                Err(e) => format!("[git unavailable] {e}"),
                Ok(()) if git_target == self.sandbox.root() => match self
                    .executor
                    .execute("git_readonly", &args, Some(2000), cancel.clone())
                    .await
                {
                    Ok(r) if r.passed() => r.output,
                    Ok(r) => format!("[git unavailable] {}", r.render()),
                    Err(e) => format!("[git unavailable] {e}"),
                },
                Ok(()) => {
                    let mut cmd = crate::git_diff::git(git_target);
                    cmd.args(&args);
                    match crate::process::run_with_capture(
                        cmd,
                        2000,
                        4800,
                        crate::process::CaptureMode::Prefix,
                        cancel.clone(),
                    )
                    .await
                    {
                        Ok(r) if r.exit_code == Some(0) && !r.timed_out && !r.cancelled => {
                            format!("{}{}", r.stdout, r.stderr)
                        }
                        Ok(r) => format!("[git unavailable] exit={:?}: {}", r.exit_code, r.stderr),
                        Err(e) => format!("[git unavailable] {e}"),
                    }
                }
            };
            let (out, c) = self.redactor.redact_counted(TextKind::Output, &out);
            hits += c;
            git.push_str(&truncate_utf8(&out, 4800, "\n[git output truncated]"));
            git.push('\n');
        }
        (git, hits)
    }

    pub fn code_outline(&self, args: CodeOutlineArgs) -> String {
        self.bounded_text(self.code_outline_inner(args, &CancellationToken::new()))
            .text
    }
    fn resolve_walk_entry(&self, path: &Path, out: &mut String) -> Option<ReadablePath> {
        match self.sandbox.resolve_existing_readable(path) {
            Ok(p) => Some(p),
            Err(e) => {
                let _ = writeln!(out, "[walk warning] {}: {e}", self.relative(path));
                None
            }
        }
    }

    pub(super) fn code_outline_inner(
        &self,
        args: CodeOutlineArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<ToolText> {
        let resolved = self.resolve_read_path(args.subpath.as_deref().unwrap_or("."))?;
        let path = resolved.path.as_path();
        let owning_root = self.owning_root(
            &resolved,
            if path.is_file() {
                path.parent().unwrap_or(path)
            } else {
                path
            },
        );
        let (max_files, mut output, mut count, mut redacted) =
            (args.max_files.unwrap_or(40), String::new(), 0, 0usize);
        for entry in walk(path, &self.sandbox).build() {
            check_cancel(cancel, "execution was cancelled")?;
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    let _ = writeln!(output, "[walk warning] {e}");
                    continue;
                }
            };
            let ep = entry.path();
            if !entry.file_type().is_some_and(|k| k.is_file())
                || !crate::symbols::supported(ep)
                || ep.to_string_lossy().ends_with(".d.ts")
                || ep
                    .strip_prefix(owning_root)
                    .unwrap_or(ep)
                    .components()
                    .any(|p| p.as_os_str().to_string_lossy().eq_ignore_ascii_case("dist"))
            {
                continue;
            }
            if count >= max_files || output.len() >= self.response_bytes {
                output.push_str("[files folded; narrow subpath or increase max_files]\n");
                break;
            }
            let Some(safe) = self.resolve_walk_entry(ep, &mut output) else {
                continue;
            };
            if self.redactor.is_sensitive_file(&safe.path) {
                continue;
            }
            let source = match read_text(&safe.path) {
                Ok(t) => t,
                Err(e) => {
                    let _ = writeln!(output, "{}: [read warning] {e}", safe.display_path);
                    continue;
                }
            };
            let mut sigs = if crate::symbols::has_syntax_issue(&safe.path, &source) {
                vec!["[syntax-fallback] unbalanced delimiters".to_owned()]
            } else {
                Vec::new()
            };
            sigs.extend(
                crate::symbols::extract(&safe.path, &source)
                    .into_iter()
                    .map(|i| i.outline(true)),
            );
            let (line, hits) = self.redactor.redact_counted(
                TextKind::Source,
                &format!("{}: {}\n", safe.display_path, sigs.join(" | ")),
            );
            redacted += hits;
            output.push_str(&line);
            count += 1;
        }
        if count == 0 && output.is_empty() {
            output.push_str("(no supported source files)\n");
        }
        let (text, add) = self.redactor.redact_counted(TextKind::Source, &output);
        Ok(ToolText {
            text,
            redacted: redacted + add,
        })
    }

    pub fn code_search(&self, args: CodeSearchArgs) -> String {
        self.bounded_text(self.code_search_inner(args, &CancellationToken::new()))
            .text
    }

    pub(super) fn code_search_inner(
        &self,
        args: CodeSearchArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<ToolText> {
        let resolved = self.resolve_read_path(args.subpath.as_deref().unwrap_or("."))?;
        let (path, matcher, context, max_hits) = (
            resolved.path.as_path(),
            RegexMatcher::new(&args.pattern)?,
            usize::from(args.context.unwrap_or(2)),
            args.max_hits.unwrap_or(60),
        );
        let filter = if let Some(glob) = &args.glob {
            if glob.starts_with('!') || glob.is_empty() {
                return Err(problem("glob must be a nonempty positive glob"));
            }
            let oroot = if path.starts_with(self.sandbox.root()) {
                self.sandbox.root()
            } else if path.is_file() {
                path.parent().unwrap_or(path)
            } else {
                path
            };
            let mut b = OverrideBuilder::new(oroot);
            b.add(glob)?;
            Some(b.build()?)
        } else {
            None
        };
        let (mut output, mut hits, mut redacted, mut limited) =
            (String::new(), 0, 0usize, max_hits == 0);
        let mut searcher = SearcherBuilder::new();
        searcher
            .line_number(true)
            .before_context(context)
            .after_context(context)
            .binary_detection(BinaryDetection::quit(b'\0'))
            .heap_limit(Some(MAX_FILE_BYTES as usize));
        for entry in walk(path, &self.sandbox).build() {
            check_cancel(cancel, "execution was cancelled")?;
            if hits >= max_hits || output.len() >= self.response_bytes {
                limited = true;
                break;
            }
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    let _ = writeln!(output, "[walk warning] {e}");
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|k| k.is_file())
                || filter
                    .as_ref()
                    .is_some_and(|f| !f.matched(entry.path(), false).is_whitelist())
            {
                continue;
            }
            let Some(safe) = self.resolve_walk_entry(entry.path(), &mut output) else {
                continue;
            };
            if self.redactor.is_sensitive_file(&safe.path) {
                continue;
            }
            let source = match read_lossy(&safe.path) {
                Ok(Some(s)) => s,
                Ok(None) => continue,
                Err(e) => {
                    let _ = writeln!(output, "{}: [search warning] {e}", safe.display_path);
                    continue;
                }
            };
            let (source, secrets) = self
                .redactor
                .redact_counted(text_kind_for_path(&safe.path), &source);
            redacted += secrets;
            let mut sink = SearchSink {
                rows: Vec::new(),
                hits: 0,
                max_hits: max_hits - hits,
                context,
                last_hit: 0,
                binary: false,
                limited: false,
                bytes: 0,
                max_bytes: self.response_bytes,
            };
            if let Err(e) =
                searcher
                    .build()
                    .search_reader(&matcher, Cursor::new(source.as_bytes()), &mut sink)
            {
                let _ = writeln!(output, "{}: [search warning] {e}", safe.display_path);
                continue;
            }
            if sink.binary {
                continue;
            }
            for (line, text) in sink.rows {
                let _ = writeln!(output, "{}:{line}: {text}", safe.display_path);
                if output.len() >= self.response_bytes {
                    limited = true;
                    break;
                }
            }
            hits += sink.hits;
            limited |= sink.limited;
        }
        if limited {
            output.push_str("[hits/output limited; narrow pattern or subpath]\n");
        }
        if hits == 0 && output.is_empty() {
            output.push_str("(no matches)\n");
        }
        let (text, add) = self.redactor.redact_counted(TextKind::Source, &output);
        Ok(ToolText {
            text,
            redacted: redacted + add,
        })
    }

    pub fn batch_read(&self, args: BatchReadArgs) -> String {
        self.bounded_text(self.batch_read_inner(args, &CancellationToken::new()))
            .text
    }

    pub(super) fn batch_read_inner(
        &self,
        args: BatchReadArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<ToolText> {
        if args.items.len() > 8 {
            return Err(problem("batch_read accepts at most 8 fragments"));
        }
        let (mut fragments, mut redacted) = (Vec::new(), 0usize);
        for item in args.items {
            check_cancel(cancel, "execution was cancelled")?;
            let resolved = self.resolve_read_path(&item.path)?;
            let (path, ph) = self
                .redactor
                .redact_counted(TextKind::Source, &resolved.display_path);
            let text = read_text(&resolved.path)?;
            let (sha256, total, start) = (
                sha256_hex(text.as_bytes()),
                text.lines().count(),
                item.start_line.unwrap_or(1),
            );
            if start == 0 || item.end_line.is_some_and(|e| e < start) {
                return Err(problem(
                    "line ranges must be 1-based with end_line >= start_line",
                ));
            }
            let end = item.end_line.unwrap_or(total).min(total);
            let (text, s) = self
                .redactor
                .redact_counted(text_kind_for_path(&resolved.path), &text);
            redacted += ph + s;
            fragments.push(Fragment {
                path,
                text,
                start,
                end,
                sha256: sha256[..16].to_owned(),
                total,
            });
        }
        Ok(ToolText {
            text: render_fragments(&fragments, self.response_bytes, cancel)?,
            redacted,
        })
    }

    pub async fn git_diff(&self, args: GitDiffArgs, cancel: CancellationToken) -> String {
        self.git_diff_inner(args, cancel).await.text
    }
    pub(super) async fn git_diff_inner(
        &self,
        args: GitDiffArgs,
        cancel: CancellationToken,
    ) -> ToolText {
        let _op = self.mutation.lock().await;
        let max_bytes = args.max_bytes.unwrap_or(self.response_bytes);
        match crate::git_diff::diff(
            &self.sandbox,
            args,
            self.response_bytes,
            &self.redactor,
            cancel,
        )
        .await
        {
            Ok((text, redacted)) => ToolText { text, redacted },
            Err(err) => {
                let (t, r) = self
                    .redactor
                    .redact_counted(TextKind::Source, &format!("[ERROR] {err}"));
                ToolText {
                    text: truncate_utf8(&t, max_bytes.max(256), TRUNCATED),
                    redacted: r,
                }
            }
        }
    }
}

struct SearchSink {
    rows: Vec<(u64, String)>,
    hits: usize,
    max_hits: usize,
    context: usize,
    last_hit: u64,
    binary: bool,
    limited: bool,
    bytes: usize,
    max_bytes: usize,
}
impl SearchSink {
    fn push(&mut self, line: u64, bytes: &[u8]) -> bool {
        if self.rows.last().is_some_and(|(last, _)| *last == line) {
            return true;
        }
        if self.bytes >= self.max_bytes {
            self.limited = true;
            return false;
        }
        let text = clip_chars(
            String::from_utf8_lossy(bytes).trim_end_matches(['\n', '\r']),
            200,
        );
        self.bytes += text.len() + 32;
        self.rows.push((line, text));
        true
    }
}
impl Sink for SearchSink {
    type Error = io::Error;
    fn matched(&mut self, _: &Searcher, found: &SinkMatch<'_>) -> io::Result<bool> {
        let line = found.line_number().unwrap_or(1);
        if self.hits >= self.max_hits {
            self.limited = true;
            if line > self.last_hit.saturating_add(self.context as u64) {
                return Ok(false);
            }
        } else {
            self.hits += 1;
            self.last_hit = line;
        }
        Ok(self.push(line, found.bytes()))
    }
    fn context(&mut self, _: &Searcher, ctx: &SinkContext<'_>) -> io::Result<bool> {
        let line = ctx.line_number().unwrap_or(1);
        if self.hits >= self.max_hits && line > self.last_hit.saturating_add(self.context as u64) {
            self.limited = true;
            return Ok(false);
        }
        Ok(self.push(line, ctx.bytes()))
    }
    fn binary_data(&mut self, _: &Searcher, _: u64) -> io::Result<bool> {
        self.binary = true;
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn walk_entry_removed_after_listing_warns_and_leaves_other_entries_readable() {
        let temp = tempfile::tempdir().unwrap();
        let (root, allowlist) = (temp.path().join("root"), temp.path().join("allowlist.toml"));
        fs::create_dir(&root).unwrap();
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let tools = AgentTools::new(&root, &allowlist).unwrap();
        let removed = root.join("a_removed.rs");
        fs::write(&removed, "fn removed() {}\n").unwrap();
        fs::write(root.join("z_valid.rs"), "fn valid() {}\n").unwrap();
        let entries: Vec<_> = walk(tools.root(), tools.sandbox())
            .build()
            .skip(1)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(entries.len(), 2);
        fs::remove_file(&removed).unwrap();
        let mut out = String::new();
        let readable: Vec<_> = entries
            .iter()
            .filter_map(|e| tools.resolve_walk_entry(e.path(), &mut out))
            .collect();
        assert_eq!(
            (readable.len(), readable[0].display_path.as_str()),
            (1, "z_valid.rs")
        );
        assert!(out.starts_with("[walk warning] a_removed.rs: "), "{out}");
    }
    #[test]
    fn complete_lines_and_all_pending_files_survive_truncation() {
        let frags = vec![
            Fragment {
                path: "中文.txt".into(),
                text: "中文一行\n".repeat(100),
                total: 100,
                sha256: "0123456789abcdef".into(),
                start: 2,
                end: 99,
            },
            Fragment {
                path: "next.txt".into(),
                text: "next\nlast\n".into(),
                total: 2,
                sha256: "0123456789abcdef".into(),
                start: 1,
                end: 2,
            },
        ];
        let out = render_fragments(&frags, 1024, &CancellationToken::new()).unwrap();
        assert!(out.len() <= 1024);
        let (body, footer) = out.split_once("\n[BATCH_READ_TRUNCATION]\n").unwrap();
        let meta: serde_json::Value = serde_json::from_str(footer).unwrap();
        let last: usize = body
            .lines()
            .filter_map(|l| l.strip_prefix('L')?.split_once(':')?.0.parse().ok())
            .next_back()
            .unwrap();
        assert_eq!(
            (
                &meta["resume"][0]["last_output_line"],
                &meta["resume"][0]["remaining_start_line"],
                &meta["resume"][0]["remaining_end_line"]
            ),
            (&json!(last), &json!(last + 1), &json!(99))
        );
        assert_eq!(meta["resume"][1]["path"], "next.txt");
        assert!(meta["resume"][1]["last_output_line"].is_null());
    }
    #[test]
    fn oversized_first_line_is_not_partially_reported_as_read() {
        let frags = vec![Fragment {
            path: "long.txt".into(),
            text: "中".repeat(1000),
            total: 1,
            sha256: "0123456789abcdef".into(),
            start: 1,
            end: 1,
        }];
        let out = render_fragments(&frags, 512, &CancellationToken::new()).unwrap();
        assert!(
            out.contains("\"last_output_line\":null")
                && out.contains("\"remaining_start_line\":1")
                && !out.contains("L1:")
        );
    }
}
