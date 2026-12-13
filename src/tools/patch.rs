use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use similar::TextDiff;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use super::args::{PatchEdit, RollbackLastArgs, SafePatchArgs};
use super::helpers::{bounded, check_cancel, problem, read_text, reject_reserved_with_mode};
use super::{
    AgentTools, MAX_FILE_BYTES, MUTATION_RESPONSE_BYTES, ToolError, ToolResult, ToolText,
    sha256_hex,
};
use crate::guard::truncate_utf8;
use crate::redact::{TextKind, introduces_placeholder};
use crate::sandbox::SandboxPath;
use crate::write_fence::{WriteFence, normalize_relative};

impl AgentTools {
    pub async fn safe_patch(&self, args: SafePatchArgs, cancel: CancellationToken) -> String {
        self.bounded_mutation_text(self.safe_patch_inner(args, cancel).await)
            .text
    }

    pub(super) async fn safe_patch_inner(
        &self,
        args: SafePatchArgs,
        cancel: CancellationToken,
    ) -> ToolResult<ToolText> {
        let _op = self.mutation.lock().await;
        self.check_mutation()?;
        check_cancel(&cancel, "patch cancelled; no files changed")?;
        if let Some(preset) = &args.verify {
            self.executor.validate_verify(preset)?;
        }
        let task_fence = self
            .task_bus
            .as_ref()
            .map(|b| b.active_write_fence())
            .transpose()?;
        let mut fences = vec![&self.fence];
        if let Some(fence) = &task_fence {
            fences.push(fence);
        }
        let (snapshot_id, diff) = self.commit_patch(args.edits, &fences, &cancel)?;
        let (diff, mut redacted) = self.redactor.redact_diff(&diff);
        let mut suffix = String::new();
        if let Some(preset) = &args.verify {
            let _ = write!(suffix, "\n[VERIFY RESULT] {preset}\n");
            let (passed, rendered, exec_err) =
                match self.executor.execute(preset, &[], None, cancel).await {
                    Ok(r) => {
                        redacted += r.redacted;
                        (r.passed(), r.render(), false)
                    }
                    Err(e) => (false, format!("[execution error] {e}"), true),
                };
            if let Err(e) = self
                .lock_ledger()?
                .record_verification(preset, passed, &rendered)
            {
                let _ = writeln!(
                    suffix,
                    "[LEDGER ERROR] {}{e}",
                    if exec_err {
                        ""
                    } else {
                        "verification ran but state was not saved: "
                    }
                );
            }
            suffix.push_str(&rendered);
            if !passed {
                suffix.push_str("\n[files kept; use rollback_last to restore the snapshot]\n");
            }
        }
        let header = snapshot_id.map_or_else(
            || "[NO CHANGES]\n".to_owned(),
            |id| format!("[SNAPSHOT] {id}\n"),
        );
        let (suffix, hits) = self.redactor.redact_counted(TextKind::Output, &suffix);
        let suffix = truncate_utf8(&suffix, 20 * 1024, "\n[verification output truncated]");
        let budget = MUTATION_RESPONSE_BYTES.saturating_sub(header.len() + suffix.len());
        Ok(ToolText {
            text: format!(
                "{header}{}{suffix}",
                truncate_utf8(&diff, budget, "\n[diff truncated; narrow edits]")
            ),
            redacted: redacted + hits,
        })
    }

    fn commit_patch(
        &self,
        edits: Vec<PatchEdit>,
        fences: &[&WriteFence],
        cancel: &CancellationToken,
    ) -> ToolResult<(Option<String>, String)> {
        if edits.is_empty() {
            return Err(problem("safe_patch requires at least one edit"));
        }
        let (mut files, mut indices) = (Vec::<PreparedFile>::new(), BTreeMap::new());
        for edit in edits {
            check_cancel(cancel, "patch cancelled; no files changed")?;
            if introduces_placeholder(&edit.old_str, &edit.new_str) {
                return Err(problem(
                    "safe_patch cannot write back redaction placeholders; no files changed",
                ));
            }
            if let Some(exp) = &edit.expected_sha256 {
                if edit.create {
                    return Err(problem(
                        "expected_sha256 cannot be combined with create=true",
                    ));
                }
                if !(8..=64).contains(&exp.len()) || !exp.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(problem(
                        "expected_sha256 must be an 8–64 digit hexadecimal prefix",
                    ));
                }
            }
            if edit.create {
                if !edit.old_str.is_empty() {
                    return Err(problem("create=true requires empty old_str"));
                }
                if edit.expect.is_some() {
                    return Err(problem("expect cannot be combined with create=true"));
                }
                if edit.new_str.len() as u64 > MAX_FILE_BYTES {
                    return Err(problem(
                        "patched file exceeds 8MiB safety limit; no files changed",
                    ));
                }
                let path = self.resolve_path_for_create(&edit.path)?;
                self.check_write_fence(&path, fences)?;
                let relative = self.relative(&path);
                if indices.contains_key(&path) {
                    return Err(problem(format!(
                        "{relative}: file already staged for creation"
                    )));
                }
                indices.insert(path.clone(), files.len());
                files.push(PreparedFile {
                    path,
                    relative,
                    original: String::new(),
                    updated: edit.new_str,
                    permissions: None,
                    existed: false,
                });
                continue;
            }
            if edit.old_str.is_empty() {
                return Err(problem("old_str must not be empty"));
            }
            reject_reserved_with_mode(Path::new(&edit.path), self.sandbox.is_unrestricted())?;
            let cand = self.sandbox.resolve_for_write(&edit.path)?;
            let path = if indices.contains_key(&cand) {
                cand
            } else {
                self.resolve_path(&edit.path)?
            };
            self.check_write_fence(&path, fences)?;
            let idx = match indices.get(&path).copied() {
                Some(i) => i,
                None => {
                    let (original, permissions, i) = (
                        read_text(&path)?,
                        fs::metadata(&path)?.permissions(),
                        files.len(),
                    );
                    files.push(PreparedFile {
                        relative: self.relative(&path),
                        updated: original.clone(),
                        original,
                        permissions: Some(permissions),
                        existed: true,
                        path: path.clone(),
                    });
                    indices.insert(path, i);
                    i
                }
            };
            let file = &mut files[idx];
            if let Some(exp) = &edit.expected_sha256 {
                let actual = sha256_hex(file.original.as_bytes());
                if !actual.starts_with(&exp.to_ascii_lowercase()) {
                    return Err(problem(format!(
                        "[CONFLICT] {}: file changed since read (expected {exp}, actual {actual}); re-read before patching",
                        file.relative
                    )));
                }
            }
            let matches: Vec<_> = file
                .updated
                .match_indices(&edit.old_str)
                .map(|(o, _)| o)
                .collect();
            let expected = edit.expect.unwrap_or(1);
            if matches.len() != expected {
                let lines: Vec<_> = matches
                    .iter()
                    .take(20)
                    .map(|&o| {
                        (file.updated[..o].bytes().filter(|&b| b == b'\n').count() + 1).to_string()
                    })
                    .collect();
                return Err(problem(format!(
                    "{}: expected {expected} matches, actual {}; lines: [{}]{}; no files changed",
                    file.relative,
                    matches.len(),
                    lines.join(", "),
                    if matches.len() > 20 {
                        " (first 20)"
                    } else {
                        ""
                    }
                )));
            }
            file.updated = file.updated.replace(&edit.old_str, &edit.new_str);
            if file.updated.len() as u64 > MAX_FILE_BYTES {
                return Err(problem(
                    "patched file exceeds 8MiB safety limit; no files changed",
                ));
            }
        }
        files.retain(|f| !f.existed || f.original != f.updated);
        if files.is_empty() {
            return Ok((None, String::new()));
        }
        for f in &files {
            verify_file_unchanged(&self.sandbox, f, false)?;
        }
        check_cancel(cancel, "patch cancelled; no files changed")?;
        let mut ledger = self.lock_ledger()?;
        let snapshot_id = if self.isolation_branch.is_some() {
            "git-isolated".to_owned()
        } else {
            let paths: Vec<_> = files.iter().map(|f| f.path.clone()).collect();
            self.snapshots.create_snapshot(&paths)?
        };
        let mut staged = Vec::with_capacity(files.len());
        for f in &files {
            if !f.existed {
                fs::create_dir_all(f.path.parent().ok_or_else(|| {
                    problem(format!("missing parent directory for {}", f.relative))
                })?)?;
                if self.sandbox.resolve_for_write(&f.path)? != f.path {
                    return Err(problem(format!(
                        "{} parent changed to unsafe path during staging",
                        f.relative
                    )));
                }
            }
            staged.push(stage_text(&f.path, &f.updated, f.permissions.as_ref())?);
        }
        for f in &files {
            verify_file_unchanged(&self.sandbox, f, false)?;
        }
        if cancel.is_cancelled() {
            return Err(problem(format!(
                "patch cancelled; no files changed; snapshot: {snapshot_id}"
            )));
        }
        let records: Vec<_> = files
            .iter()
            .map(|f| {
                let (old, hdr) = if f.existed {
                    (f.original.as_str(), format!("a/{}", f.relative))
                } else {
                    ("", "/dev/null".to_owned())
                };
                (
                    f.relative.clone(),
                    TextDiff::from_lines(old, &f.updated)
                        .unified_diff()
                        .context_radius(3)
                        .header(&hdr, &format!("b/{}", f.relative))
                        .to_string(),
                )
            })
            .collect();
        for (idx, (f, temp)) in files.iter().zip(staged).enumerate() {
            let res = (|| -> ToolResult<()> {
                verify_file_unchanged(&self.sandbox, f, true)?;
                if f.existed {
                    temp.persist(&f.path).map_err(|e| e.error)?;
                } else {
                    temp.persist_noclobber(&f.path).map_err(|e| e.error)?;
                }
                Ok(())
            })();
            if let Err(err) = res {
                return Err(compensate(&files[..idx], &snapshot_id, err));
            }
        }
        if let Err(err) = ledger.record_edits(&records, &snapshot_id) {
            return Err(compensate(&files, &snapshot_id, Box::new(err)));
        }
        Ok((
            Some(snapshot_id),
            records
                .into_iter()
                .map(|(_, d)| d)
                .collect::<Vec<_>>()
                .join("\n"),
        ))
    }

    fn check_write_fence(&self, path: &Path, fences: &[&WriteFence]) -> ToolResult<()> {
        if fences.iter().all(|f| f.is_empty()) {
            return Ok(());
        }
        let rel = path
            .strip_prefix(self.sandbox.root())
            .map_err(|_| problem("safe_patch write fence requires a workspace-relative target"))?;
        WriteFence::check_layers(&normalize_relative(rel), fences)
            .map_err(|e| problem(format!("{}: {e}; no files changed", self.relative(path))))
    }

    pub async fn rollback_last(&self, args: RollbackLastArgs) -> String {
        bounded(
            self.rollback_last_inner(args)
                .await
                .map(|t| self.redactor.redact(TextKind::Source, &t)),
        )
    }

    pub(super) async fn rollback_last_inner(&self, args: RollbackLastArgs) -> ToolResult<String> {
        let _op = self.mutation.lock().await;
        self.check_mutation_for_restore()?;
        let id = match args.snapshot_id {
            Some(id) => id,
            None => self.snapshots.most_recent_id()?,
        };
        self.lock_ledger()?.record_edits(&[], &id)?;
        let report = self.snapshots.restore_snapshot_detailed(Some(&id))?;
        if report.status != "restored" {
            let (mut receipt, total) = (serde_json::to_value(&report)?, report.files.len());
            while serde_json::to_vec(&receipt)?.len() > 24 * 1024 {
                let files = receipt["files"].as_array_mut().expect("restore files");
                if files.is_empty() {
                    break;
                }
                files.truncate(files.len() / 2);
            }
            receipt["total_files"] = serde_json::json!(total);
            receipt["files_truncated"] = serde_json::json!(
                receipt["files"].as_array().expect("restore files").len() < total
            );
            return Ok(format!(
                "[RESTORE {}] {id}\n{}",
                report.status.to_uppercase(),
                serde_json::to_string(&receipt)?
            ));
        }
        if let Err(e) = self.lock_ledger()?.record_rollback(&id) {
            return Ok(format!(
                "[RESTORED] {id}\n[LEDGER ERROR] files restored, state not saved: {e}"
            ));
        }
        Ok(format!(
            "[RESTORED] {id}\nprevious check is stale; run cargo_check to revalidate"
        ))
    }
}

struct PreparedFile {
    path: PathBuf,
    relative: String,
    original: String,
    updated: String,
    permissions: Option<Permissions>,
    existed: bool,
}

fn verify_file_unchanged(
    sandbox: &SandboxPath,
    file: &PreparedFile,
    during_commit: bool,
) -> ToolResult<()> {
    let sfx = if during_commit {
        " during commit"
    } else {
        "; no files changed"
    };
    if file.existed {
        if sandbox.resolve_existing_in_root(&file.path)? != file.path
            || fs::read(&file.path)? != file.original.as_bytes()
        {
            return Err(problem(format!(
                "{} changed externally{sfx}",
                file.relative
            )));
        }
    } else {
        if sandbox.resolve_for_write(&file.path)? != file.path {
            return Err(problem(format!(
                "{} changed externally{sfx}",
                file.relative
            )));
        }
        match fs::symlink_metadata(&file.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(problem(format!(
                    "{} created externally{sfx}",
                    file.relative
                )));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn stage_text(
    path: &Path,
    text: &str,
    permissions: Option<&Permissions>,
) -> io::Result<NamedTempFile> {
    let mut temp = NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| io::Error::other("missing file parent"))?,
    )?;
    temp.write_all(text.as_bytes())?;
    if let Some(p) = permissions {
        temp.as_file().set_permissions(p.clone())?;
    }
    temp.as_file().sync_all()?;
    Ok(temp)
}

fn compensate(files: &[PreparedFile], snapshot_id: &str, cause: ToolError) -> ToolError {
    let mut failures = Vec::new();
    for f in files.iter().rev() {
        let res = if f.existed {
            stage_text(&f.path, &f.original, f.permissions.as_ref())
                .and_then(|t| t.persist(&f.path).map(|_| ()).map_err(|e| e.error))
        } else {
            match fs::remove_file(&f.path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        };
        if let Err(e) = res {
            failures.push(format!("{}: {e}", f.relative));
        }
    }
    if failures.is_empty() {
        problem(format!(
            "commit failed: {cause}; all applied writes restored; snapshot: {snapshot_id}"
        ))
    } else {
        problem(format!(
            "commit failed: {cause}; RECOVERY REQUIRED: {}; snapshot: {snapshot_id}",
            failures.join("; ")
        ))
    }
}
