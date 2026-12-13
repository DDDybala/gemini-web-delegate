use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, SystemTime};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::delegate::DelegateReport;
use crate::fs_util::{comparable_path, hex_lower};
pub use crate::fs_util::{process_alive, process_identity, write_atomic};

const LEASE: &str = "isolation_lease.json";
const COOLDOWNS: &str = "model_cooldowns.json";
pub const DEFAULT_RETRY_AFTER_SEC: u64 = 600;
pub const DEFAULT_GC_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
pub const DEFAULT_GC_MAX_BYTES: u64 = 200 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ManagedTaskRequest {
    pub isolate: bool,
    pub base_ref: Option<String>,
    pub export_patch_only: bool,
    pub share_cargo_target: bool,
    pub auto_merge: bool,
    pub timeout_sec: u64,
    pub worker_pid: Option<u32>,
}
impl Default for ManagedTaskRequest {
    fn default() -> Self {
        Self {
            isolate: false,
            base_ref: None,
            export_patch_only: false,
            share_cargo_target: false,
            auto_merge: false,
            timeout_sec: 600,
            worker_pid: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Isolation {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub base: String,
    pub export_patch_only: bool,
    pub cargo_target_dir: Option<PathBuf>,
    #[serde(default)]
    pub auto_merge: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Lease {
    pub task_id: String,
    pub original_root: PathBuf,
    pub active_root: PathBuf,
    pub worker_pid: Option<u32>,
    #[serde(with = "datetime")]
    pub expires_at: Timestamp,
    #[serde(flatten)]
    pub isolation: Option<Isolation>,
}
impl Lease {
    pub fn expired(&self) -> bool {
        self.expires_at <= Timestamp::now()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct IsolationResult {
    pub isolation_branch: String,
    pub commit_sha: Option<String>,
    pub diff_stat: String,
    pub merge_command: Option<String>,
    pub patch_path: Option<PathBuf>,
    pub recovery_path: Option<PathBuf>,
    pub recovery_sha256: Option<String>,
    pub delivery_tree: Option<String>,
    pub delivery_patch_path: Option<PathBuf>,
    pub artifact_status: Option<String>,
    pub patch_applicable: bool,
    pub retained_worktree: Option<PathBuf>,
    pub preservation_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RecoveryDiagnostic {
    pub task_id: Option<String>,
    pub status: String,
    pub reason: String,
    pub attempts: u32,
    pub next_retry_unix: u64,
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn iso_utc(v: Timestamp) -> String {
    v.display_with_offset(jiff::tz::Offset::UTC).to_string()
}

pub struct RuntimeState {
    dir: PathBuf,
    reports: PathBuf,
    hooks: PathBuf,
    cooldowns: RwLock<BTreeMap<String, Timestamp>>,
}

impl RuntimeState {
    pub fn open(parent: &Path, port: u16) -> io::Result<Self> {
        let dir =
            make_directory(&make_directory(&parent.join(".runtime"))?.join(port.to_string()))?;
        let (reports, hooks) = (
            make_directory(&dir.join("reports"))?,
            make_directory(&dir.join("empty-hooks"))?,
        );
        if hooks.read_dir()?.next().is_some() {
            return Err(io::Error::other(
                "runtime empty-hooks directory must be empty",
            ));
        }
        let persisted = load_cooldowns(&dir.join(COOLDOWNS)).unwrap_or_default();
        Ok(Self {
            dir,
            reports,
            hooks,
            cooldowns: RwLock::new(persisted),
        })
    }

    pub fn gc_reports(
        &self,
        max_age: Duration,
        max_bytes: u64,
        keep_task_id: Option<&str>,
    ) -> io::Result<usize> {
        let (mut entries, mut total) = (Vec::new(), 0u64);
        for dir in [&self.reports, &self.reports.join("recovery")] {
            let Ok(rd) = fs::read_dir(dir) else { continue };
            for item in rd.flatten() {
                let (path, name) = (item.path(), item.file_name().to_string_lossy().into_owned());
                if name == "recovery" || keep_task_id.is_some_and(|id| name.starts_with(id)) {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                let size = dir_or_file_size(&path, &meta);
                total = total.saturating_add(size);
                entries.push((
                    meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    size,
                    path,
                    meta.is_dir(),
                ));
            }
        }
        entries.sort_by_key(|(m, _, _, _)| *m);
        let cutoff = SystemTime::now()
            .checked_sub(max_age)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut removed = 0;
        for (modified, size, path, is_dir) in entries {
            if modified >= cutoff && total <= max_bytes {
                break;
            }
            if if is_dir {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            }
            .is_ok()
            {
                total = total.saturating_sub(size);
                removed += 1;
            }
        }
        Ok(removed)
    }

    pub fn recovery_diagnostic(&self) -> io::Result<Option<RecoveryDiagnostic>> {
        read_json(&self.dir.join("recovery.json"), 64 * 1024)
    }
    pub fn record_recovery(
        &self,
        task_id: Option<&str>,
        status: &str,
        reason: &str,
    ) -> io::Result<()> {
        let attempts = self
            .recovery_diagnostic()?
            .filter(|d| d.task_id.as_deref() == task_id)
            .map_or(1, |d| d.attempts.saturating_add(1));
        let retry = 2u64.saturating_pow(attempts.min(8)).min(300);
        write_json(
            &self.dir.join("recovery.json"),
            &RecoveryDiagnostic {
                task_id: task_id.map(str::to_owned),
                status: status.to_owned(),
                reason: crate::guard::truncate_utf8(reason, 4096, "..."),
                attempts,
                next_retry_unix: unix_now().saturating_add(retry),
            },
        )
    }

    pub fn clear_recovery(&self) -> io::Result<()> {
        for name in ["worker_health.json", "recovery.json"] {
            if let Err(e) = fs::remove_file(self.dir.join(name))
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn tasks_path(&self) -> PathBuf {
        self.dir.join("tasks.json")
    }
    pub fn hooks(&self) -> &Path {
        &self.hooks
    }
    pub fn reports(&self) -> &Path {
        &self.reports
    }

    pub fn lease(&self) -> io::Result<Option<Lease>> {
        let lease: Option<Lease> = read_json(&self.dir.join(LEASE), 64 * 1024)?;
        if let Some(l) = &lease {
            validate_task_id(&l.task_id)?;
            if !l.original_root.is_absolute() || !l.active_root.is_absolute() {
                return Err(io::Error::other("invalid isolation lease roots"));
            }
            if let Some(iso) = &l.isolation
                && (iso.branch != format!("gemlatch/{}", l.task_id)
                    || !iso.worktree_path.is_absolute()
                    || !iso.repo_root.is_absolute()
                    || iso.worktree_path.file_name().and_then(|p| p.to_str()) != Some(&l.task_id)
                    || iso.worktree_path.starts_with(&iso.repo_root)
                    || !l.active_root.starts_with(&iso.worktree_path))
            {
                return Err(io::Error::other("invalid isolation lease worktree"));
            }
        }
        Ok(lease)
    }

    pub fn set_lease(&self, lease: &Lease) -> io::Result<()> {
        write_json(&self.dir.join(LEASE), lease)
    }
    pub fn clear_lease(&self) -> io::Result<()> {
        self.clear_recovery()?;
        match fs::remove_file(self.dir.join(LEASE)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
    pub fn full_report_path(&self, id: &str) -> io::Result<PathBuf> {
        validate_task_id(id)?;
        Ok(self.reports.join(format!("{id}.json")))
    }
    pub fn completed_report(&self, id: &str) -> io::Result<Option<DelegateReport>> {
        validate_task_id(id)?;
        read_json(
            &self.reports.join(format!("{id}.compact.json")),
            1024 * 1024,
        )
    }
    pub fn set_completed_report(&self, report: &DelegateReport) -> io::Result<()> {
        validate_task_id(&report.task_id)?;
        write_json(
            &self
                .reports
                .join(format!("{}.compact.json", report.task_id)),
            report,
        )
    }

    pub fn cooldowns(&self) -> io::Result<BTreeMap<String, u64>> {
        let now = Timestamp::now();
        Ok(self
            .cooldowns
            .read()
            .expect("cooldown lock")
            .iter()
            .filter_map(|(m, u)| {
                let ms = u.duration_since(now).as_millis();
                (ms > 0).then(|| (m.clone(), (ms as u64).div_ceil(1000)))
            })
            .collect())
    }

    pub fn record_cooldown(&self, model: &str, retry_after_sec: u64) -> io::Result<()> {
        let model = normalize_model(model);
        if model.is_empty() || model.len() > 128 || model.chars().any(char::is_control) {
            return Err(io::Error::other("invalid model name"));
        }
        let (now, until) = (
            Timestamp::now(),
            Timestamp::now() + SignedDuration::from_secs(retry_after_sec.clamp(1, 86400) as i64),
        );
        let persisted: BTreeMap<String, String> = {
            let mut g = self.cooldowns.write().expect("cooldown lock");
            g.retain(|_, ts| *ts > now);
            g.entry(model)
                .and_modify(|v| *v = (*v).max(until))
                .or_insert(until);
            g.iter().map(|(m, ts)| (m.clone(), iso_utc(*ts))).collect()
        };
        write_json(&self.dir.join(COOLDOWNS), &persisted)
    }
}

fn dir_or_file_size(path: &Path, meta: &fs::Metadata) -> u64 {
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            fs::symlink_metadata(e.path())
                .ok()
                .map(|m| dir_or_file_size(&e.path(), &m))
        })
        .sum()
}

fn load_cooldowns(path: &Path) -> io::Result<BTreeMap<String, Timestamp>> {
    let now = Timestamp::now();
    let persisted: BTreeMap<String, String> = read_json(path, 256 * 1024)?.unwrap_or_default();
    Ok(persisted
        .into_iter()
        .filter_map(|(m, ts)| {
            ts.parse::<Timestamp>()
                .ok()
                .filter(|t| *t > now)
                .map(|t| (m, t))
        })
        .collect())
}

mod datetime {
    use jiff::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};
    pub(super) fn serialize<S: Serializer>(v: &Timestamp, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::iso_utc(*v))
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Timestamp, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

pub fn normalize_model(model: &str) -> String {
    model
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn validate_task_id(id: &str) -> io::Result<()> {
    if !(3..=80).contains(&id.len())
        || !(id.starts_with("t_") || id.starts_with("task_"))
        || !id
            .split_once('_')
            .is_some_and(|(_, s)| s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'_'))
    {
        return Err(io::Error::other("invalid task ID"));
    }
    Ok(())
}

pub fn new_managed_id() -> String {
    let mut b = [0u8; 16];
    rand::fill(&mut b);
    format!("t_{}", hex_lower(&b))
}

pub fn make_directory(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x0400 != 0 {
                    return Err(io::Error::other(
                        "runtime path must not be a link or reparse point",
                    ));
                }
            }
        }
        Ok(_) => {
            return Err(io::Error::other(
                "runtime path must be an ordinary directory",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(path)?,
        Err(e) => return Err(e),
    }
    let canonical = fs::canonicalize(path)?;
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && comparable_path(&canonical) != comparable_path(&fs::canonicalize(parent)?.join(name))
    {
        return Err(io::Error::other(
            "runtime directory resolves through a link",
        ));
    }
    Ok(canonical)
}

pub fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

fn read_json<T: DeserializeOwned>(path: &Path, limit: usize) -> io::Result<Option<T>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => read_json_contents(path, limit),
        Ok(_) => Err(io::Error::other("runtime record must be a regular file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_json_contents<T: DeserializeOwned>(path: &Path, limit: usize) -> io::Result<Option<T>> {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::other("runtime record exceeds its size limit"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::from)
}

pub struct WorkspaceLock {
    _file: fs::File,
}
impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        if let Err(e) = self._file.unlock() {
            eprintln!("workspace lock release failed: {e}");
        }
    }
}
impl WorkspaceLock {
    pub fn acquire(root: &Path) -> io::Result<Self> {
        use sha2::{Digest, Sha256};
        let digest = hex_lower(&Sha256::digest(
            comparable_path(&fs::canonicalize(root)?).as_bytes(),
        ));
        let dir = std::env::temp_dir().join("gemlatch-workspace-locks");
        make_directory(&dir)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(format!("{digest}.lock")))?;
        file.try_lock().map_err(|e| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("workspace already owned by another gateway: {e}"),
            )
        })?;
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn runtime_record_removed_after_metadata_is_absent() {
        let temp = tempdir().unwrap();
        let record = temp.path().join("lease.json");
        fs::write(&record, b"{}").unwrap();
        assert!(fs::symlink_metadata(&record).unwrap().file_type().is_file());
        fs::remove_file(&record).unwrap();
        assert_eq!(
            read_json_contents::<serde_json::Value>(&record, 64).unwrap(),
            None
        );
    }

    #[test]
    fn runtime_record_read_still_rejects_invalid_records() {
        let temp = tempdir().unwrap();
        assert!(read_json::<serde_json::Value>(temp.path(), 64).is_err());
        let record = temp.path().join("lease.json");
        fs::write(&record, b"invalid json").unwrap();
        assert!(read_json::<serde_json::Value>(&record, 64).is_err());
        fs::write(&record, b"{}").unwrap();
        assert!(read_json::<serde_json::Value>(&record, 1).is_err());
        assert_eq!(
            read_json::<serde_json::Value>(&record, 64).unwrap(),
            Some(serde_json::json!({}))
        );
    }

    #[test]
    fn workspace_lock_rejects_second_owner_and_releases() {
        let temp = tempdir().unwrap();
        let first = WorkspaceLock::acquire(temp.path()).unwrap();
        assert!(WorkspaceLock::acquire(temp.path()).is_err());
        drop(first);
        assert!(WorkspaceLock::acquire(temp.path()).is_ok());
    }

    #[test]
    fn gc_reports_evicts_oldest_above_budget_and_keeps_active() {
        let temp = tempdir().unwrap();
        let runtime = RuntimeState::open(temp.path(), 3099).unwrap();
        fs::write(runtime.reports().join("t_old.json"), vec![b'a'; 1024]).unwrap();
        fs::write(runtime.reports().join("t_active.json"), vec![b'b'; 1024]).unwrap();
        let removed = runtime
            .gc_reports(DEFAULT_GC_MAX_AGE, 512, Some("t_active"))
            .unwrap();
        assert_eq!(removed, 1);
        assert!(!runtime.reports().join("t_old.json").exists());
        assert!(runtime.reports().join("t_active.json").exists());
    }

    #[test]
    fn cooldowns_cache_in_memory_and_persist_across_reopen() {
        let temp = tempdir().unwrap();
        let runtime = RuntimeState::open(temp.path(), 3098).unwrap();
        runtime.record_cooldown("Pro", 120).unwrap();
        assert!(
            runtime
                .cooldowns()
                .unwrap()
                .get("pro")
                .copied()
                .unwrap_or(0)
                > 0
        );
        let reopened = RuntimeState::open(temp.path(), 3098).unwrap();
        assert!(
            reopened
                .cooldowns()
                .unwrap()
                .get("pro")
                .copied()
                .unwrap_or(0)
                > 0
        );
    }
}
