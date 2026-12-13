use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::MutexGuard;

use ignore::WalkBuilder;
use tokio_util::sync::CancellationToken;

use super::{
    AgentTools, EXCLUDED, MAX_FILE_BYTES, MUTATION_RESPONSE_BYTES, TRUNCATED, ToolError,
    ToolResult, ToolText,
};
use crate::guard::truncate_utf8;
use crate::redact::TextKind;
use crate::sandbox::{ReadablePath, SandboxPath};
use crate::state::WorkspaceLedger;

impl AgentTools {
    fn bounded_with_limit(&self, result: ToolResult<ToolText>, limit: usize) -> ToolText {
        match result {
            Ok(out) => ToolText {
                text: truncate_utf8(&out.text, limit, TRUNCATED),
                redacted: out.redacted,
            },
            Err(err) => ToolText {
                text: truncate_utf8(
                    &self
                        .redactor
                        .redact(TextKind::Source, &format!("[ERROR] {err}")),
                    limit,
                    TRUNCATED,
                ),
                redacted: 0,
            },
        }
    }
    pub(super) fn bounded_text(&self, result: ToolResult<ToolText>) -> ToolText {
        self.bounded_with_limit(result, self.response_bytes)
    }
    pub(super) fn bounded_mutation_text(&self, result: ToolResult<ToolText>) -> ToolText {
        self.bounded_with_limit(result, MUTATION_RESPONSE_BYTES)
    }

    pub(super) fn json_response(&self, result: ToolResult<String>, limit: Option<usize>) -> String {
        let mut value = match result {
            Ok(text) if limit.is_none_or(|l| text.len() <= l) => return text,
            Ok(text) => {
                let parsed = serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default();
                let count = parsed["redacted_secrets"].as_u64().unwrap_or(0) as usize;
                let err = parsed["error"].as_str().unwrap_or("task response exceeds the configured budget; shorten the task or increase max_response_bytes");
                return json_with_count(
                    serde_json::json!({ "error": truncate_utf8(err, limit.unwrap_or(1024) / 4, "…") }),
                    count,
                );
            }
            Err(err) => serde_json::json!({ "error": err.to_string() }),
        };
        let count = self.redactor.redact_value(&mut value);
        json_with_count(value, count)
    }

    pub(super) fn lock_ledger(&self) -> ToolResult<MutexGuard<'_, WorkspaceLedger>> {
        Ok(self
            .ledger
            .lock()
            .map_err(|_| io::Error::other("workspace ledger lock poisoned"))?)
    }
    pub(super) fn relative(&self, path: &Path) -> String {
        self.sandbox.display_path(path)
    }
    pub(super) fn owning_root<'a>(
        &'a self,
        resolved: &ReadablePath,
        fallback: &'a Path,
    ) -> &'a Path {
        self.sandbox
            .read_root_for(&resolved.path)
            .map_or(fallback, |r| r.root.as_path())
    }

    fn check_resolved_reserved(&self, resolved: &Path) -> ToolResult<()> {
        if let Ok(rel) = resolved.strip_prefix(self.sandbox.root()) {
            reject_reserved_with_mode(rel, self.sandbox.is_unrestricted())
        } else {
            reject_components(resolved, &[".git", ".mcp-trash"])
        }
    }

    pub(super) fn resolve_read_path(&self, input: &str) -> ToolResult<ReadablePath> {
        let raw = Path::new(input);
        if !raw.is_absolute() {
            reject_reserved_with_mode(raw, self.sandbox.is_unrestricted())?;
        }
        let resolved = self.sandbox.resolve_existing_readable(input)?;
        if resolved.in_extra_read_root {
            if let Some((_, rel)) = resolved.display_path.split_once('/') {
                reject_reserved_with_mode(Path::new(rel), self.sandbox.is_unrestricted())?;
            }
        } else {
            self.check_resolved_reserved(&resolved.path)?;
        }
        if self.redactor.is_sensitive_read(raw, &resolved.path) {
            return Err(problem(format!(
                "refusing to read sensitive file: {}",
                resolved.display_path
            )));
        }
        Ok(resolved)
    }

    pub(super) fn resolve_path(&self, input: &str) -> ToolResult<PathBuf> {
        reject_reserved_with_mode(Path::new(input), self.sandbox.is_unrestricted())?;
        let resolved = self.sandbox.resolve_existing(input)?;
        self.check_resolved_reserved(&resolved)?;
        Ok(resolved)
    }

    pub(super) fn resolve_path_for_create(&self, input: &str) -> ToolResult<PathBuf> {
        reject_reserved_with_mode(Path::new(input), self.sandbox.is_unrestricted())?;
        let resolved = self.sandbox.resolve_for_write(input)?;
        self.check_resolved_reserved(&resolved)?;
        match fs::symlink_metadata(&resolved) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(resolved),
            Ok(_) => Err(problem(format!(
                "cannot create {}: path already exists",
                self.relative(&resolved)
            ))),
            Err(e) => Err(e.into()),
        }
    }
}

pub(super) fn bounded(result: ToolResult<String>) -> String {
    truncate_utf8(
        &result.unwrap_or_else(|e| format!("[ERROR] {e}")),
        MUTATION_RESPONSE_BYTES,
        TRUNCATED,
    )
}
pub(super) fn json_with_count(mut value: serde_json::Value, count: usize) -> String {
    if count > 0 {
        value["redacted_secrets"] = count.into();
    }
    value.to_string()
}
pub(super) fn check_cancel(cancel: &CancellationToken, msg: &str) -> ToolResult<()> {
    if cancel.is_cancelled() {
        Err(problem(msg))
    } else {
        Ok(())
    }
}
pub(super) fn problem(message: impl Into<String>) -> ToolError {
    io::Error::other(message.into()).into()
}

fn read_bounded_bytes(path: &Path) -> ToolResult<Vec<u8>> {
    if !path.is_file() {
        return Err(problem(format!("not a regular file: {}", path.display())));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(problem("file exceeds 8MiB safety limit; narrow the input"));
    }
    Ok(bytes)
}

pub(super) fn read_lossy(path: &Path) -> ToolResult<Option<String>> {
    let bytes = read_bounded_bytes(path)?;
    Ok((!bytes.contains(&0)).then(|| String::from_utf8_lossy(&bytes).into_owned()))
}

pub(super) fn read_text(path: &Path) -> ToolResult<String> {
    let bytes = read_bounded_bytes(path)?;
    if bytes.contains(&0) {
        return Err(problem("binary file is not supported by this text tool"));
    }
    Ok(String::from_utf8(bytes)?)
}

pub(super) fn tail_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let prefix = "...[tail]\n";
    if max_bytes <= prefix.len() {
        return truncate_utf8(input, max_bytes, "");
    }
    let mut start = input.len() - (max_bytes - prefix.len());
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    format!("{prefix}{}", &input[start..])
}

pub(crate) fn reject_reserved(path: &Path) -> ToolResult<()> {
    reject_reserved_with_mode(path, false)
}
pub(crate) fn reject_reserved_with_mode(path: &Path, _unrestricted: bool) -> ToolResult<()> {
    reject_components(path, EXCLUDED)
}

fn reject_components(path: &Path, blocked: &[&str]) -> ToolResult<()> {
    for component in path.components() {
        if let Component::Normal(part) = component {
            let name = part.to_string_lossy();
            if blocked.iter().any(|r| name.eq_ignore_ascii_case(r)) || name.contains(':') {
                return Err(problem(format!(
                    "reserved/generated workspace path: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn walk(path: &Path, sandbox: &SandboxPath) -> WalkBuilder {
    let sandbox = sandbox.clone();
    let mut b = WalkBuilder::new(path);
    b.git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        .hidden(false)
        .require_git(false)
        .follow_links(false)
        .sort_by_file_name(|a, c| a.cmp(c))
        .filter_entry(move |e| {
            !e.file_type().is_some_and(|k| k.is_symlink())
                && !sandbox.is_protected(e.path())
                && (e.depth() == 0
                    || !EXCLUDED
                        .iter()
                        .any(|n| e.file_name().to_string_lossy().eq_ignore_ascii_case(n)))
        });
    b
}

pub(super) fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars()
            .take(max.saturating_sub(1))
            .chain(std::iter::once('…'))
            .collect()
    }
}
