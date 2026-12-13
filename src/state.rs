use crate::{
    fs_util::{now_iso, write_atomic},
    guard::truncate_utf8,
    redact::{Redactor, TextKind},
    sandbox::{SandboxError, SandboxPath},
};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use thiserror::Error;

const STATE_PATH: &str = ".mcp-trash/state.json";
const RECENT_LIMIT: usize = 10;

#[derive(Debug, Error)]
pub enum LedgerError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("ledger storage must not be a symbolic link: {0}")]
    UnsafeStorage(PathBuf),
    #[error("ledger edit path must be workspace-relative: {0}")]
    InvalidPath(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EditRecord {
    pub path: String,
    pub timestamp: String,
    pub snapshot_id: String,
    pub diff: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Fail,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckRecord {
    pub status: CheckStatus,
    pub timestamp: String,
    pub summary: String,
    #[serde(default)]
    pub stale: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerificationRecord {
    pub preset: String,
    pub result: CheckRecord,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RollbackRecord {
    pub snapshot_id: String,
    pub timestamp: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandRecord {
    pub command: String,
    pub subpath: String,
    pub shell: String,
    pub timestamp: String,
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub error: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LedgerData {
    pub recent_edits: Vec<EditRecord>,
    pub last_check: Option<CheckRecord>,
    pub last_verification: Option<VerificationRecord>,
    pub last_rollback: Option<RollbackRecord>,
    pub recent_commands: Vec<CommandRecord>,
}

#[derive(Debug)]
pub struct WorkspaceLedger {
    sandbox: SandboxPath,
    data: LedgerData,
    redactor: Arc<Redactor>,
}

impl WorkspaceLedger {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, LedgerError> {
        let mut ledger = Self {
            sandbox: SandboxPath::new(root)?,
            data: LedgerData::default(),
            redactor: Arc::new(Redactor::default()),
        };
        match fs::read(ledger.storage_path()?) {
            Ok(bytes) => {
                ledger.data = serde_json::from_slice(&bytes)?;
                trim_recent(&mut ledger.data.recent_edits);
                trim_recent(&mut ledger.data.recent_commands);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(ledger)
    }
    pub fn with_unrestricted(mut self, enabled: bool) -> Self {
        self.sandbox = self.sandbox.with_unrestricted(enabled);
        self
    }
    pub fn with_protected_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.sandbox = self.sandbox.with_protected_paths(paths);
        self
    }
    pub fn data(&self) -> &LedgerData {
        &self.data
    }
    pub fn with_redactor(mut self, redactor: Arc<Redactor>) -> Self {
        self.set_redactor(redactor);
        self
    }
    pub fn set_redactor(&mut self, redactor: Arc<Redactor>) {
        self.redactor = redactor;
        if let Ok(mut v) = serde_json::to_value(&self.data) {
            self.redactor.redact_value(&mut v);
            if let Ok(d) = serde_json::from_value(v) {
                self.data = d;
            }
        }
    }
    pub fn record_edit(
        &mut self,
        path: &str,
        snapshot_id: &str,
        diff: &str,
    ) -> Result<(), LedgerError> {
        self.record_edits(&[(path.to_owned(), diff.to_owned())], snapshot_id)
    }
    pub fn record_edits(
        &mut self,
        edits: &[(String, String)],
        snapshot_id: &str,
    ) -> Result<(), LedgerError> {
        let mut next = self.data.clone();
        for (path, diff) in edits {
            let rel = Path::new(path);
            let bad = |p: Component| {
                p.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(".mcp-trash")
                    || if self.sandbox.is_unrestricted() {
                        matches!(p, Component::ParentDir)
                    } else {
                        !matches!(p, Component::Normal(_))
                    }
            };
            if rel.as_os_str().is_empty()
                || (!self.sandbox.is_unrestricted() && rel.is_absolute())
                || rel.components().any(bad)
            {
                return Err(LedgerError::InvalidPath(path.clone()));
            }
            next.recent_edits.push(EditRecord {
                path: path.clone(),
                timestamp: now_iso(),
                snapshot_id: snapshot_id.to_owned(),
                diff: truncate_utf8(
                    &self.redactor.redact_diff(diff).0,
                    32768,
                    "\n[diff truncated]",
                ),
            });
        }
        trim_recent(&mut next.recent_edits);
        mark_stale(&mut next);
        self.commit(next)
    }
    pub fn record_check(&mut self, passed: bool, output: &str) -> Result<(), LedgerError> {
        let mut n = self.data.clone();
        n.last_check = Some(self.make_check(passed, output));
        self.commit(n)
    }
    pub fn record_verification(
        &mut self,
        preset: &str,
        passed: bool,
        output: &str,
    ) -> Result<(), LedgerError> {
        if preset == "cargo_check" {
            return self.record_check(passed, output);
        }
        let mut n = self.data.clone();
        n.last_verification = Some(VerificationRecord {
            preset: preset.to_owned(),
            result: self.make_check(passed, output),
        });
        self.commit(n)
    }
    pub fn record_rollback(&mut self, snapshot_id: &str) -> Result<(), LedgerError> {
        let mut n = self.data.clone();
        n.last_rollback = Some(RollbackRecord {
            snapshot_id: snapshot_id.to_owned(),
            timestamp: now_iso(),
        });
        mark_stale(&mut n);
        self.commit(n)
    }
    pub fn record_command(&mut self, mut cmd: CommandRecord) -> Result<(), LedgerError> {
        let mut n = self.data.clone();
        cmd.timestamp = now_iso();
        n.recent_commands.push(cmd);
        trim_recent(&mut n.recent_commands);
        mark_stale(&mut n);
        self.commit(n)
    }
    pub fn render_summary(&self) -> String {
        let mut text = String::from("[WORKSPACE LEDGER]\n");
        let label = |s: &CheckStatus| {
            if *s == CheckStatus::Pass {
                "pass"
            } else {
                "fail"
            }
        };
        match &self.data.last_check {
            Some(c) => {
                text.push_str(&format!(
                    "last_check: {} @ {}{}\n",
                    label(&c.status),
                    c.timestamp,
                    if c.stale {
                        " [stale: workspace changed]"
                    } else {
                        ""
                    }
                ));
                if !c.summary.is_empty() {
                    text.push_str(&truncate_utf8(
                        &c.summary.replace(['\n', '\r'], " "),
                        180,
                        "…",
                    ));
                    text.push('\n');
                }
            }
            None => text.push_str("last_check: none\n"),
        }
        if let Some(v) = &self.data.last_verification {
            text.push_str(&format!(
                "last_verify: {} {} @ {}{}\n",
                truncate_utf8(&v.preset, 60, "…"),
                label(&v.result.status),
                v.result.timestamp,
                if v.result.stale { " [stale]" } else { "" }
            ));
        }
        if let Some(r) = &self.data.last_rollback {
            text.push_str(&format!(
                "last_rollback: {} @ {}\n",
                r.snapshot_id, r.timestamp
            ));
        }
        if let Some(c) = self.data.recent_commands.last() {
            text.push_str(&format!(
                "last_shell: {} | {} ms | exit={:?} | timed_out={}\n",
                truncate_utf8(&c.command.replace(['\n', '\r'], " "), 100, "…"),
                c.duration_ms,
                c.exit_code,
                c.timed_out
            ));
        }
        text.push_str("recent_edits (newest first):\n");
        if self.data.recent_edits.is_empty() {
            text.push_str("(none)\n");
        }
        for e in self.data.recent_edits.iter().rev() {
            text.push_str(&format!(
                "{} | {} | {}\n",
                truncate_utf8(&e.path.replace(['\n', '\r'], " "), 100, "…"),
                e.timestamp,
                e.snapshot_id
            ));
        }
        truncate_utf8(&text, 1024, "\n[ledger summary truncated]")
    }
    fn make_check(&self, passed: bool, output: &str) -> CheckRecord {
        CheckRecord {
            status: if passed {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            },
            timestamp: now_iso(),
            summary: if passed {
                String::new()
            } else {
                self.redactor
                    .redact(TextKind::Output, output)
                    .chars()
                    .take(500)
                    .collect()
            },
            stale: false,
        }
    }
    fn storage_path(&self) -> Result<PathBuf, LedgerError> {
        for p in [
            self.sandbox.root().join(".mcp-trash"),
            self.sandbox.root().join(STATE_PATH),
        ] {
            if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(LedgerError::UnsafeStorage(p));
            }
        }
        Ok(self.sandbox.resolve_for_write(STATE_PATH)?)
    }
    fn commit(&mut self, next: LedgerData) -> Result<(), LedgerError> {
        let path = self.storage_path()?;
        fs::create_dir_all(path.parent().expect("state path parent"))?;
        let path = self.storage_path()?;
        let mut value = serde_json::to_value(&next)?;
        self.redactor.redact_value(&mut value);
        let bytes = serde_json::to_vec_pretty(&value)?;
        if self.storage_path()? != path {
            return Err(LedgerError::UnsafeStorage(path));
        }
        write_atomic(&path, &bytes)?;
        self.data = next;
        Ok(())
    }
}

fn trim_recent<T>(items: &mut Vec<T>) {
    items.drain(..items.len().saturating_sub(RECENT_LIMIT));
}
fn mark_stale(data: &mut LedgerData) {
    if let Some(c) = &mut data.last_check {
        c.stale = true;
    }
    if let Some(v) = &mut data.last_verification {
        v.result.stale = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    #[test]
    fn persists_rotates_and_renders_bounded_utf8_summary() {
        let temp = tempdir().unwrap();
        let mut ledger = WorkspaceLedger::load(temp.path()).unwrap();
        assert!(!temp.path().join(STATE_PATH).exists());
        for i in 0..12 {
            ledger
                .record_edit(&format!("资料/{i}.rs"), "20261130_120000_001", "-old\n+new")
                .unwrap();
        }
        ledger.record_check(false, &"中文报错".repeat(200)).unwrap();
        let ledger = WorkspaceLedger::load(temp.path()).unwrap();
        assert_eq!(
            (
                ledger.data().recent_edits.len(),
                ledger.data().recent_edits[0].path.as_str(),
                ledger.data().recent_edits[9].diff.as_str()
            ),
            (10, "资料/2.rs", "-old\n+new")
        );
        assert_eq!(
            ledger
                .data()
                .last_check
                .as_ref()
                .unwrap()
                .summary
                .chars()
                .count(),
            500
        );
        let summary = ledger.render_summary();
        assert!(
            summary.len() <= 1024
                && summary.contains("last_check: fail")
                && summary.contains("资料/11.rs")
        );
    }
    #[test]
    fn rollback_and_edits_invalidate_old_check_without_erasing_history() {
        let temp = tempdir().unwrap();
        let mut ledger = WorkspaceLedger::load(temp.path()).unwrap();
        ledger.record_check(true, "ok").unwrap();
        ledger.record_edit("main.rs", "id", "diff").unwrap();
        assert!(ledger.data().last_check.as_ref().unwrap().stale);
        ledger.record_check(true, "ok").unwrap();
        ledger.record_rollback("id").unwrap();
        let ledger = WorkspaceLedger::load(temp.path()).unwrap();
        assert!(
            ledger.render_summary().contains("last_rollback: id")
                && ledger.data().last_check.as_ref().unwrap().stale
                && ledger.data().recent_edits.len() == 1
        );
    }
    #[test]
    fn corrupt_state_is_not_silently_overwritten() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".mcp-trash")).unwrap();
        fs::write(temp.path().join(STATE_PATH), "not-json").unwrap();
        assert!(WorkspaceLedger::load(temp.path()).is_err());
        assert_eq!(
            fs::read_to_string(temp.path().join(STATE_PATH)).unwrap(),
            "not-json"
        );
    }
    #[test]
    fn failed_persist_does_not_advance_memory() {
        let temp = tempdir().unwrap();
        let mut ledger = WorkspaceLedger::load(temp.path()).unwrap();
        fs::create_dir_all(temp.path().join(STATE_PATH)).unwrap();
        assert!(
            ledger.record_edit("main.rs", "id", "diff").is_err()
                && ledger.data().recent_edits.is_empty()
        );
    }
}
