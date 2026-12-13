use crate::{
    git_diff::git,
    guard::truncate_utf8,
    process::{CaptureMode, run_with_capture},
    redact::{Redactor, text_kind_for_path},
    sandbox::SandboxPath,
};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

const MANIFEST_LIMIT: u64 = 128 * 1024;

pub(crate) async fn summarize(
    path: &Path,
    include_git: bool,
    sandbox: &SandboxPath,
    redactor: &Redactor,
    cancel: &CancellationToken,
) -> String {
    let cwd = if path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    let mut out = String::from("\n[PREFLIGHT]\n");
    if include_git && cwd.ancestors().any(|p| p.join(".git").exists()) {
        let (branch, head, status) = tokio::join!(
            git_text(cwd, &["rev-parse", "--abbrev-ref", "HEAD"], cancel),
            git_text(cwd, &["rev-parse", "--short", "HEAD"], cancel),
            git_text(
                cwd,
                &[
                    "-c",
                    "core.fsmonitor=false",
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--no-renames",
                    "--untracked-files=all",
                    "--",
                    "."
                ],
                cancel
            )
        );
        match (branch, head) {
            (Ok(b), Ok(h)) => out.push_str(&format!(
                "git: branch={} head={} detached={}\n",
                b.trim(),
                h.trim(),
                b.trim() == "HEAD"
            )),
            _ => out.push_str("[preflight warning] git HEAD: unavailable or unborn\n"),
        }
        match status {
            Ok(s) => {
                let (mut m, mut u) = (0usize, 0usize);
                for r in s.split('\0').filter(|r| !r.is_empty()) {
                    if r.starts_with("?? ") {
                        u += 1;
                    } else {
                        m += 1;
                    }
                }
                out.push_str(&format!("git status: modified={m} untracked={u}\n"));
            }
            Err(e) => out.push_str(&format!("[preflight warning] git status: {e}\n")),
        }
    }
    for (label, res) in [
        ("Rust", probe_cargo(cwd, sandbox, redactor)),
        ("Node", probe_node(cwd, sandbox, redactor)),
        ("Python", probe_python(cwd, sandbox, redactor)),
        ("Go", probe_go(cwd, sandbox, redactor)),
        ("CI", probe_workflows(cwd, sandbox, redactor)),
    ] {
        match res {
            Ok(Some(l)) => out.push_str(&l),
            Ok(None) => {}
            Err(e) => out.push_str(&format!("[preflight warning] {label}: {e}\n")),
        }
    }
    if out == "\n[PREFLIGHT]\n" {
        out.push_str("(no repository checks detected)\n");
    }
    truncate_utf8(&out, 8192, "\n[preflight output limited]")
}

async fn git_text(root: &Path, args: &[&str], cancel: &CancellationToken) -> io::Result<String> {
    let mut cmd = git(root);
    cmd.args(args);
    let r = run_with_capture(cmd, 2000, 128 * 1024, CaptureMode::Prefix, cancel.clone()).await?;
    if r.stdout_truncated || r.exit_code != Some(0) {
        Err(io::Error::other("unavailable or exceeded the check budget"))
    } else {
        Ok(r.stdout)
    }
}
fn safe(r: &Redactor, name: &str, val: &str) -> String {
    truncate_utf8(
        &r.redact(text_kind_for_path(Path::new(name)), val)
            .replace(['\n', '\r'], " "),
        200,
        "…",
    )
}
fn check_path(
    path: PathBuf,
    sandbox: &SandboxPath,
    redactor: &Redactor,
) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    let resolved = sandbox
        .resolve_existing_readable(path)
        .map_err(io::Error::other)?
        .path;
    if redactor.is_sensitive_file(&resolved) {
        return Err(io::Error::other(
            "manifest is blocked by the sensitive-filename policy",
        ));
    }
    Ok(Some(resolved))
}
fn read_manifest(
    root: &Path,
    name: &str,
    sandbox: &SandboxPath,
    redactor: &Redactor,
) -> io::Result<Option<String>> {
    let Some(path) = check_path(root.join(name), sandbox, redactor)? else {
        return Ok(None);
    };
    if !path.is_file() {
        return Err(io::Error::other("manifest must be a regular file"));
    }
    let mut text = String::new();
    File::open(&path)?
        .take(MANIFEST_LIMIT + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MANIFEST_LIMIT {
        return Err(io::Error::other("manifest exceeds 128 KiB preflight limit"));
    }
    Ok(Some(text))
}

fn probe_cargo(root: &Path, s: &SandboxPath, r: &Redactor) -> io::Result<Option<String>> {
    let Some(text) = read_manifest(root, "Cargo.toml", s, r)? else {
        return Ok(None);
    };
    let doc: toml::Table = text
        .parse()
        .map_err(|_| io::Error::other("invalid Cargo.toml"))?;
    let (pkg, ws) = (
        doc.get("package").and_then(toml::Value::as_table),
        doc.get("workspace").and_then(toml::Value::as_table),
    );
    let license = pkg
        .and_then(|p| p.get("license"))
        .and_then(toml::Value::as_str)
        .or_else(|| {
            ws.and_then(|w| w.get("package"))
                .and_then(|p| p.get("license"))
                .and_then(toml::Value::as_str)
        })
        .unwrap_or("unspecified");
    let members: Vec<_> = ws
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .collect();
    let lock = check_path(root.join("Cargo.lock"), s, r)?.is_some_and(|f| f.is_file());
    let names = members
        .iter()
        .take(12)
        .map(|m| safe(r, "Cargo.toml", m))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Some(format!(
        "Rust: Cargo.toml Cargo.lock={} SPDX license={} workspace members={} [{}]\n",
        if lock { "present" } else { "missing" },
        safe(r, "Cargo.toml", license),
        members.len(),
        names
    )))
}
fn probe_node(root: &Path, s: &SandboxPath, r: &Redactor) -> io::Result<Option<String>> {
    let Some(text) = read_manifest(root, "package.json", s, r)? else {
        return Ok(None);
    };
    let doc: Value =
        serde_json::from_str(&text).map_err(|_| io::Error::other("invalid package.json"))?;
    if !doc.is_object() {
        return Err(io::Error::other("package.json must contain an object"));
    }
    let locks: Vec<_> = [
        "package-lock.json",
        "npm-shrinkwrap.json",
        "pnpm-lock.yaml",
        "yarn.lock",
        "bun.lock",
        "bun.lockb",
    ]
    .into_iter()
    .filter(|l| {
        check_path(root.join(l), s, r)
            .ok()
            .flatten()
            .is_some_and(|f| f.is_file())
    })
    .collect();
    let mut out = format!(
        "Node/TS: package={} locks=[{}]\n",
        safe(r, "package.json", doc["name"].as_str().unwrap_or("unnamed")),
        locks.join(", ")
    );
    if locks.is_empty() {
        out.push_str("[preflight warning] Node lockfile: missing\n");
    } else if locks.len() > 1 {
        out.push_str("[preflight warning] Node lockfile: multiple lockfiles present\n");
    }
    Ok(Some(out))
}
fn probe_python(root: &Path, s: &SandboxPath, r: &Redactor) -> io::Result<Option<String>> {
    let Some(text) = read_manifest(root, "pyproject.toml", s, r)? else {
        return Ok(None);
    };
    let doc: toml::Table = text
        .parse()
        .map_err(|_| io::Error::other("invalid pyproject.toml"))?;
    let project = doc
        .get("project")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .unwrap_or("unspecified");
    Ok(Some(format!(
        "Python: pyproject.toml project={}\n",
        safe(r, "pyproject.toml", project)
    )))
}
fn probe_go(root: &Path, s: &SandboxPath, r: &Redactor) -> io::Result<Option<String>> {
    let Some(text) = read_manifest(root, "go.mod", s, r)? else {
        return Ok(None);
    };
    let dir = |k: &str| {
        text.lines().find_map(|l| {
            let mut f = l.split_whitespace();
            (f.next() == Some(k)).then(|| f.next()).flatten()
        })
    };
    let module =
        dir("module").ok_or_else(|| io::Error::other("go.mod is missing a module directive"))?;
    Ok(Some(format!(
        "Go: module={} go={}\n",
        safe(r, "go.mod", module),
        safe(r, "go.mod", dir("go").unwrap_or("unspecified"))
    )))
}
fn probe_workflows(root: &Path, s: &SandboxPath, r: &Redactor) -> io::Result<Option<String>> {
    let Some(dir) = check_path(root.join(".github/workflows"), s, r)? else {
        return Ok(None);
    };
    let mut files: Vec<_> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .filter(|n| {
            matches!(
                Path::new(n).extension().and_then(|x| x.to_str()),
                Some("yaml" | "yml")
            )
        })
        .collect();
    files.sort();
    let mut out = String::from("CI workflows:\n");
    for name in files.iter().take(32) {
        let rel = format!(".github/workflows/{}", name.to_string_lossy());
        if let Ok(Some(text)) = read_manifest(root, &rel, s, r) {
            out.push_str(&format!(
                "  {} on=[{}]\n",
                safe(r, &rel, &name.to_string_lossy()),
                workflow_events(&text).join(", ")
            ));
        }
    }
    Ok(Some(out))
}
fn workflow_events(text: &str) -> Vec<String> {
    let (mut out, mut in_on, mut child_indent) = (Vec::new(), false, None);
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim_end();
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - trimmed.len();
        let val = if !in_on {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            if k.trim().trim_matches(['\'', '"']) != "on" {
                continue;
            }
            if v.trim().is_empty() {
                in_on = true;
                continue;
            }
            v.trim()
        } else if indent == 0 && !trimmed.starts_with('-') {
            break;
        } else if *child_indent.get_or_insert(indent) != indent {
            continue;
        } else {
            trimmed.trim_start_matches('-').trim_start()
        };
        for entry in val.trim_matches(['[', ']', '{', '}']).split(',') {
            let ev = entry
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches(['\'', '"']);
            if !ev.is_empty()
                && ev.len() <= 40
                && ev.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                && !out.iter().any(|x| x == ev)
            {
                out.push(ev.to_owned());
            }
        }
        if !in_on {
            break;
        }
    }
    out
}
