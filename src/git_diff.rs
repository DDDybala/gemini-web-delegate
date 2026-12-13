use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::process::Command;
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use crate::process::{CaptureMode, run_with_capture};
use crate::redact::Redactor;
use crate::sandbox::{SandboxPath, strip_verbatim_prefix};
use crate::symbols;

const SUMMARY_MAX_FILES: usize = 20;
const SUMMARY_MAX_BYTES: usize = 256 * 1024;
const SUMMARY_SKIPPED: &str = "\n[SYMBOL SUMMARY skipped: budget exceeded]\n";

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitDiffArgs {
    #[serde(default)]
    pub subpath: Option<String>,
    pub paths: Option<Vec<String>>,
    pub staged: Option<bool>,
    pub base_ref: Option<String>,
    pub context_lines: Option<u32>,
    pub max_bytes: Option<usize>,
}

pub(crate) fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(strip_verbatim_prefix(root))
        .args(["--no-pager", "-c", "core.quotePath=false"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_EXTERNAL_DIFF",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ] {
        cmd.env_remove(name);
    }
    cmd
}

fn check_relative(raw: &str, msg: &str) -> io::Result<()> {
    let p = Path::new(raw);
    if raw.is_empty()
        || p.is_absolute()
        || p.components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(io::Error::other(msg));
    }
    Ok(())
}

pub async fn diff(
    sandbox: &SandboxPath,
    args: GitDiffArgs,
    default_bytes: usize,
    redactor: &Redactor,
    cancel: CancellationToken,
) -> io::Result<(String, usize)> {
    let deadline = Instant::now() + Duration::from_millis(crate::guard::HARD_TIMEOUT_MS);
    let max_bytes = args.max_bytes.unwrap_or(default_bytes);
    if !(1024..=16 * 1024 * 1024).contains(&max_bytes) {
        return Err(io::Error::other(
            "git_diff max_bytes must be between 1024 and 16777216",
        ));
    }
    let context = args.context_lines.unwrap_or(3);
    if context > 1000 {
        return Err(io::Error::other("context_lines must not exceed 1000"));
    }
    let unrestricted = sandbox.is_unrestricted();
    let mut cwd = if let Some(sub) = args.subpath.as_deref() {
        if !unrestricted {
            check_relative(
                sub,
                "git_diff subpath must be workspace-relative, without '..'",
            )?;
        }
        super::tools::reject_reserved_with_mode(Path::new(sub), unrestricted)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let r = sandbox
            .resolve_existing_in_root(sub)
            .map_err(io::Error::other)?;
        if r.is_file() {
            r.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| sandbox.root().to_path_buf())
        } else {
            r
        }
    } else {
        sandbox
            .resolve_existing_in_root(".")
            .map_err(io::Error::other)?
    };

    let raw_paths = args.paths.unwrap_or_default();
    if unrestricted && args.subpath.is_none() {
        for input in &raw_paths {
            let p = Path::new(input);
            if (p.is_absolute()
                || !sandbox
                    .resolve_for_write(p)
                    .is_ok_and(|r| r.starts_with(sandbox.root())))
                && let Ok(r) = sandbox.resolve_for_write(p)
            {
                let mut dir = if r.is_dir() {
                    r.as_path()
                } else {
                    r.parent().unwrap_or(sandbox.root())
                };
                while !dir.exists() {
                    match dir.parent() {
                        Some(p) => dir = p,
                        None => break,
                    }
                }
                if dir.is_dir() {
                    cwd = dir.to_path_buf();
                    break;
                }
            }
        }
    }

    let mut pathspecs = Vec::new();
    for input in raw_paths {
        let path = Path::new(&input);
        if !unrestricted {
            check_relative(
                &input,
                "git_diff paths must be workspace-relative, without '..'",
            )?;
        } else if input.is_empty() {
            return Err(io::Error::other("git_diff paths must not be empty"));
        }
        super::tools::reject_reserved_with_mode(path, unrestricted)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let resolved = sandbox.resolve_for_write(path).map_err(io::Error::other)?;
        if redactor.is_sensitive_read(path, &resolved) {
            return Err(io::Error::other("git_diff refused a sensitive file"));
        }
        let spec = if !unrestricted {
            super::tools::reject_reserved(
                resolved
                    .strip_prefix(sandbox.root())
                    .map_err(io::Error::other)?,
            )
            .map_err(|e| io::Error::other(e.to_string()))?;
            let rel = path
                .components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .collect::<PathBuf>()
                .to_string_lossy()
                .replace('\\', "/");
            if rel.is_empty() { ".".to_owned() } else { rel }
        } else if let Ok(rel) = resolved.strip_prefix(&cwd) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if s.is_empty() { ".".to_owned() } else { s }
        } else {
            strip_verbatim_prefix(&resolved)
                .to_string_lossy()
                .replace('\\', "/")
        };
        pathspecs.push(format!(":(literal){spec}"));
    }
    if pathspecs.is_empty() {
        pathspecs.push(":(literal).".into());
    }
    for name in [".git", ".mcp-trash", "target", "node_modules"] {
        pathspecs.extend([
            format!(":(exclude,glob)**/{name}/**"),
            format!(":(exclude,glob){name}/**"),
        ]);
    }

    let root = cwd;
    let base = if let Some(b) = args.base_ref {
        if b.is_empty() || b.starts_with('-') || b.len() > 1024 || b.chars().any(char::is_control) {
            return Err(io::Error::other(
                "base_ref must be a nonempty commit/ref, not an option",
            ));
        }
        let mut cmd = git(&root);
        cmd.args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{b}^{{commit}}"),
        ]);
        let res = run_with_capture(cmd, 5000, 4096, CaptureMode::Prefix, cancel.clone()).await?;
        if res.exit_code != Some(0) || res.timed_out || res.cancelled {
            return Err(io::Error::other(format!(
                "cannot resolve base_ref: {}",
                res.stderr
            )));
        }
        let oid = res.stdout.trim();
        if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|x| x.is_ascii_hexdigit()) {
            return Err(io::Error::other("git returned an invalid commit id"));
        }
        Some(oid.to_owned())
    } else {
        None
    };

    let mut cmd = git(&root);
    cmd.args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
        "--relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ])
    .arg(format!("--unified={context}"));
    if args.staged.unwrap_or(false) {
        cmd.arg("--cached");
    }
    if let Some(b) = &base {
        cmd.arg(b);
    }
    cmd.arg("--").args(&pathspecs);
    let result = run_with_capture(
        cmd,
        15_000,
        max_bytes.saturating_add(65536),
        CaptureMode::Prefix,
        cancel.clone(),
    )
    .await?;
    if result.exit_code != Some(0) || result.timed_out || result.cancelled {
        return Err(io::Error::other(format!(
            "git diff failed (exit={:?}, timed_out={}, cancelled={}): {}",
            result.exit_code, result.timed_out, result.cancelled, result.stderr
        )));
    }
    let header = format!(
        "[GIT DIFF] staged={} context_lines={context}\n[UNTRACKED] New untracked files are not included in git diff; use workspace_snapshot for status and batch_read for their contents.\n",
        args.staged.unwrap_or(false)
    );
    let raw = if result.stdout_truncated {
        result.stdout.rsplit_once('\n').map_or("", |(h, _)| h)
    } else {
        &result.stdout
    };
    let (mut body, redacted) = redactor.redact_diff(&hide_sensitive_diffs(raw, &root, redactor));
    let summary_raw = if body.is_empty() {
        String::new()
    } else {
        summarize_symbols(
            sandbox,
            &root,
            args.staged.unwrap_or_default(),
            base.as_deref(),
            &pathspecs,
            cancel,
            (Instant::now() + Duration::from_secs(3)).min(deadline),
        )
        .await
    };
    let (summary, hits) = redactor.redact_counted(crate::redact::TextKind::Source, &summary_raw);
    let (redacted, summary) = (
        redacted + hits,
        bound_summary(&summary, (max_bytes / 4).min(12 * 1024)),
    );
    if !result.stdout_truncated && header.len() + body.len() + summary.len() <= max_bytes {
        if body.is_empty() {
            body.push_str("(no tracked changes)\n");
        }
        return Ok((format!("{header}{body}{summary}"), redacted));
    }
    let mut end = body
        .len()
        .min(max_bytes.saturating_sub(header.len() + summary.len()));
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    end = body[..end].rfind('\n').map_or(0, |at| at + 1);
    loop {
        let prefix = &body[..end];
        let (path, hunk) = truncation_location(prefix);
        let footer = format!(
            "\n[GIT_DIFF_TRUNCATION]\n{}\n",
            json!({
                "truncated": true, "path": path, "last_output_diff_line": prefix.lines().count(), "last_hunk": hunk,
                "remaining_diff_bytes": result.stdout_total_bytes.saturating_sub(raw.split_inclusive('\n').take(prefix.lines().count()).map(str::len).sum::<usize>() as u64),
                "hint": "repeat git_diff with this file path and a larger max_bytes",
            })
        );
        if header.len() + end + summary.len() + footer.len() <= max_bytes {
            return Ok((format!("{header}{prefix}{summary}{footer}"), redacted));
        }
        if end == 0 {
            return Err(io::Error::other(
                "max_bytes is too small for diff continuation metadata",
            ));
        }
        end = body[..end - 1].rfind('\n').map_or(0, |at| at + 1);
    }
}

fn hide_sensitive_diffs(raw: &str, root: &Path, redactor: &Redactor) -> String {
    if !redactor.blocks_sensitive_files() {
        return raw.to_owned();
    }
    let (mut out, mut off) = (String::with_capacity(raw.len()), 0);
    for end in raw
        .match_indices("\ndiff --git ")
        .map(|(a, _)| a + 1)
        .chain(std::iter::once(raw.len()))
    {
        let chunk = &raw[off..end];
        off = end;
        if redactor.is_sensitive_file(&root.join(truncation_location(chunk).0)) {
            out.push_str("[sensitive file diff omitted]");
            out.extend(std::iter::repeat_n(
                '\n',
                chunk.bytes().filter(|&b| b == b'\n').count(),
            ));
        } else {
            out.push_str(chunk);
        }
    }
    out
}

fn truncation_location(prefix: &str) -> (&str, Option<&str>) {
    let (mut path, mut hunk) = ("(before first file header; increase max_bytes)", None);
    for line in prefix.lines() {
        if let Some(h) = line.strip_prefix("diff --git ") {
            path = h;
            hunk = None;
        } else if let Some(f) = line
            .strip_prefix("--- a/")
            .or_else(|| line.strip_prefix("--- \"a/"))
            .or_else(|| line.strip_prefix("+++ b/"))
            .or_else(|| line.strip_prefix("+++ \"b/"))
        {
            path = f.trim_end_matches('"');
        } else if line.starts_with("@@ ") {
            hunk = Some(line);
        }
    }
    (path, hunk)
}

pub(crate) async fn summarize_task(
    sandbox: &SandboxPath,
    base: Option<&str>,
    cancel: CancellationToken,
) -> String {
    if !sandbox.root().ancestors().any(|p| p.join(".git").exists()) {
        return String::new();
    }
    let base =
        base.filter(|s| (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let paths = [
        ":(literal).".into(),
        ":(exclude,glob)**/.mcp-trash/**".into(),
        ":(exclude,glob)**/target/**".into(),
        ":(exclude,glob)**/node_modules/**".into(),
    ];
    summarize_symbols(
        sandbox,
        sandbox.root(),
        false,
        base,
        &paths,
        cancel,
        Instant::now() + Duration::from_secs(3),
    )
    .await
}

async fn summarize_symbols(
    sandbox: &SandboxPath,
    root: &Path,
    staged: bool,
    base: Option<&str>,
    pathspecs: &[String],
    cancel: CancellationToken,
    deadline: Instant,
) -> String {
    let collect = async {
        let mut raw = git(root);
        raw.args([
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--relative",
            "--abbrev=64",
        ]);
        if staged {
            raw.arg("--cached");
        }
        if let Some(b) = base {
            raw.arg(b);
        }
        raw.arg("--").args(pathspecs);
        let raw = read_git_bounded(raw, 128 * 1024, deadline, cancel.clone()).await?;
        let recs: Vec<_> = raw.strip_suffix('\0').unwrap_or(&raw).split('\0').collect();
        if raw.is_empty() || !recs.len().is_multiple_of(2) {
            return Ok(String::new());
        }
        let files: Vec<_> = recs
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|e| symbols::supported(Path::new(e[1])))
            .collect();
        if files.len() > SUMMARY_MAX_FILES {
            return Err(());
        }
        let mut sources = Vec::new();
        for file in files {
            let (f, path) = (
                file[0].split_ascii_whitespace().collect::<Vec<_>>(),
                Path::new(file[1]),
            );
            if f.len() != 5
                || !path.components().all(|c| matches!(c, Component::Normal(_)))
                || path.starts_with(".git")
                || path.starts_with(".mcp-trash")
                || crate::sandbox::is_sensitive_filename(path)
                || sandbox.is_protected(&root.join(path))
            {
                continue;
            }
            let old = read_blob(
                root,
                f[0].trim_start_matches(':'),
                f[2],
                deadline,
                cancel.clone(),
            )
            .await?;
            let current = if !staged
                && f[4] != "D"
                && !f[3].is_empty()
                && f[3].bytes().all(|b| b == b'0')
                && matches!(f[1], "100644" | "100755")
            {
                match sandbox.resolve_existing_in_root(root.join(path)) {
                    Ok(p) if p.is_file() => tokio::task::spawn_blocking(move || read_worktree(&p))
                        .await
                        .map_err(|_| ())??,
                    _ => String::new(),
                }
            } else {
                read_blob(root, f[1], f[3], deadline, cancel.clone()).await?
            };
            sources.push((path.to_path_buf(), old, current));
        }
        tokio::task::spawn_blocking(move || {
            let mut summary = String::new();
            for (path, old, new) in sources {
                if Instant::now() >= deadline {
                    return Err(());
                }
                for line in
                    symbols::changes(symbols::extract(&path, &old), symbols::extract(&path, &new))
                {
                    if summary.len() + line.len() > 128 * 1024 {
                        return Err(());
                    }
                    summary.push_str(&format!("{} {line}\n", path.display()));
                }
            }
            Ok(if summary.is_empty() {
                summary
            } else {
                format!("\n[SYMBOL SUMMARY]\n{summary}")
            })
        })
        .await
        .map_err(|_| ())?
    };
    let tc = cancel.clone();
    match tokio::time::timeout_at(deadline, collect).await {
        Ok(Ok(s)) => s,
        _ if tc.is_cancelled() => String::new(),
        _ => SUMMARY_SKIPPED.to_owned(),
    }
}

async fn read_blob(
    root: &Path,
    mode: &str,
    oid: &str,
    deadline: Instant,
    cancel: CancellationToken,
) -> Result<String, ()> {
    if !matches!(mode, "100644" | "100755") || oid.is_empty() || oid.bytes().all(|b| b == b'0') {
        return Ok(String::new());
    }
    if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(());
    }
    let mut cmd = git(root);
    cmd.args(["cat-file", "blob", oid]);
    read_git_bounded(cmd, SUMMARY_MAX_BYTES, deadline, cancel).await
}

async fn read_git_bounded(
    cmd: Command,
    limit: usize,
    deadline: Instant,
    cancel: CancellationToken,
) -> Result<String, ()> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() || cancel.is_cancelled() {
        return Err(());
    }
    let r = run_with_capture(
        cmd,
        rem.as_millis().max(1) as u64,
        limit,
        CaptureMode::Prefix,
        cancel,
    )
    .await
    .map_err(|_| ())?;
    if r.stdout_truncated || r.exit_code != Some(0) {
        Err(())
    } else {
        Ok(r.stdout)
    }
}

fn read_worktree(path: &Path) -> Result<String, ()> {
    let file = File::open(path).map_err(|_| ())?;
    if file.metadata().map_err(|_| ())?.len() > SUMMARY_MAX_BYTES as u64 {
        return Err(());
    }
    let mut bytes = Vec::new();
    file.take(SUMMARY_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() > SUMMARY_MAX_BYTES {
        Err(())
    } else {
        Ok(String::from_utf8(bytes).unwrap_or_default())
    }
}

fn bound_summary(summary: &str, budget: usize) -> String {
    if summary.len() <= budget {
        return summary.to_owned();
    }
    let (notice, mut text) = ("[SYMBOL SUMMARY output limited]\n", String::new());
    for line in summary.split_inclusive('\n') {
        if text.len() + line.len() + notice.len() > budget {
            break;
        }
        text.push_str(line);
    }
    text.push_str(notice);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_file_truncation_never_reports_the_previous_files_location() {
        let prefix = "diff --git a/old b/old\n--- a/old\n+++ b/old\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/deleted b/deleted\n--- a/deleted\n+++ /dev/null\n@@ -1,100 +0,0 @@\n-line\n";
        assert_eq!(
            truncation_location(prefix),
            ("deleted", Some("@@ -1,100 +0,0 @@"))
        );
        assert_eq!(
            truncation_location("diff --git a/old b/old\n@@ -1 +1 @@\ndiff --git a/next b/next\n"),
            ("a/next b/next", None)
        );
    }

    #[test]
    fn quoted_and_space_containing_paths_remain_identifiable() {
        assert_eq!(
            truncation_location("--- a/中文 name.ts\n+++ b/中文 name.ts\n"),
            ("中文 name.ts", None)
        );
        assert_eq!(
            truncation_location("--- \"a/tab\\tname.ts\"\n+++ \"b/tab\\tname.ts\"\n"),
            ("tab\\tname.ts", None)
        );
    }
}
