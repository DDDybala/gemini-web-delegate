use crate::{
    fs_util::write_atomic,
    sandbox::{SandboxError, SandboxPath, strip_verbatim_prefix},
    tools::sha256_hex,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;
use thiserror::Error;

const TRASH_DIR: &str = ".mcp-trash";
const SNAPSHOT_RETENTION: usize = 20;
const MANIFEST_FILE: &str = "manifest.json";
const CONTENT_DIR: &str = "content";
const JOURNAL: &str = "restore.json";
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 4096;

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("invalid snapshot id: {0}")]
    InvalidSnapshotId(String),
    #[error("invalid relative path in snapshot manifest: {0}")]
    InvalidManifestPath(PathBuf),
    #[error("snapshot target is not a regular file: {0}")]
    NotAFile(PathBuf),
    #[error("snapshot directory contains an unsafe symbolic link: {0}")]
    UnsafeSymlink(PathBuf),
    #[error("no snapshots are available to restore")]
    NoSnapshots,
    #[error("snapshot integrity check failed: {0}")]
    Integrity(PathBuf),
    #[error("unfinished restore: retry snapshot {0} before other mutations")]
    PendingRestore(String),
    #[error("restore did not complete: {0}")]
    RestoreIncomplete(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SnapshotManifest {
    files: Vec<SnapshotEntry>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SnapshotEntry {
    original_relative_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_absolute_path: Option<String>,
    existed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestoreReport {
    pub snapshot_id: String,
    pub status: String,
    pub pending: bool,
    pub journal_path: PathBuf,
    pub files: Vec<RestoreFileResult>,
    pub error: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct RestoreSummary {
    pub snapshot_id: String,
    pub status: String,
    pub pending: bool,
    pub journal_path: PathBuf,
    pub file_count: usize,
    pub error: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestoreFileResult {
    pub path: PathBuf,
    pub state: String,
    #[serde(default)]
    pub current_state: String,
    pub error: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileState {
    sha256: String,
    readonly: bool,
    mode: Option<u32>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct RestoreEntry {
    source: SnapshotEntry,
    before: Option<FileState>,
    desired: Option<FileState>,
    attempted: bool,
    result: RestoreFileResult,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct RestoreJournal {
    version: u32,
    snapshot_id: String,
    status: String,
    entries: Vec<RestoreEntry>,
    error: Option<String>,
}
impl RestoreJournal {
    fn pending(&self) -> bool {
        !matches!(self.status.as_str(), "restored" | "compensated")
    }
    fn report(&self, journal_path: PathBuf) -> RestoreReport {
        RestoreReport {
            snapshot_id: self.snapshot_id.clone(),
            status: self.status.clone(),
            pending: self.pending(),
            journal_path,
            files: self.entries.iter().map(|e| e.result.clone()).collect(),
            error: self.error.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SnapshotManager {
    sandbox: SandboxPath,
}
impl SnapshotManager {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, SnapshotError> {
        Ok(Self {
            sandbox: SandboxPath::new(root)?,
        })
    }
    pub fn with_sandbox(sandbox: SandboxPath) -> Self {
        Self { sandbox }
    }
    pub fn most_recent_id(&self) -> Result<String, SnapshotError> {
        self.latest_snapshot_id(&self.trash_root(false)?)
    }

    pub fn create_snapshot(&self, files: &[PathBuf]) -> Result<String, SnapshotError> {
        let trash = self.trash_root(true)?;
        let _lock = self.operation_lock(&trash)?;
        self.ensure_no_pending_restore()?;
        if files.len() > MAX_FILES {
            return Err(io::Error::other("too many snapshot files").into());
        }
        let (snapshot_id, dir) = self.create_snapshot_dir(&trash)?;
        let res = (|| {
            let mut manifest = SnapshotManifest { files: Vec::new() };
            for (index, req) in files.iter().enumerate() {
                let resolved = self.sandbox.resolve_for_write(req)?;
                let (relative, abs) = if let Ok(rel) = resolved.strip_prefix(self.sandbox.root()) {
                    let rel = rel.to_path_buf();
                    validate_relative_path(&rel)?;
                    (rel, None)
                } else if self.sandbox.is_unrestricted() {
                    let name = resolved
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(TRASH_DIR))
                        .unwrap_or_else(|| "file".into());
                    let rel = PathBuf::from(format!("external/{index}_{name}"));
                    validate_relative_path(&rel)?;
                    (
                        rel,
                        Some(strip_verbatim_prefix(&resolved).display().to_string()),
                    )
                } else {
                    return Err(SandboxError::OutsideRoot(resolved).into());
                };
                let existed = match fs::metadata(&resolved) {
                    Ok(m) if m.is_file() => true,
                    Ok(_) => return Err(SnapshotError::NotAFile(resolved)),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                    Err(e) => return Err(e.into()),
                };
                let sha256 = if existed {
                    let backup = dir.join(CONTENT_DIR).join(&relative);
                    let before = file_state(&resolved)?;
                    copy_atomic(&resolved, &backup)?;
                    before.map(|s| s.sha256)
                } else {
                    None
                };
                manifest.files.push(SnapshotEntry {
                    original_relative_path: relative,
                    original_absolute_path: abs,
                    existed,
                    sha256,
                });
            }
            write_json(&dir.join(MANIFEST_FILE), &manifest)
        })();
        if let Err(err) = res {
            let _ = fs::remove_dir_all(&dir);
            return Err(err);
        }
        let mut dirs = list_snapshot_dirs(&trash)?;
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        if dirs.len() > SNAPSHOT_RETENTION {
            for (_, p) in &dirs[..dirs.len() - SNAPSHOT_RETENTION] {
                let _ = fs::remove_dir_all(p);
            }
        }
        Ok(snapshot_id)
    }

    pub fn restore_snapshot(&self, snapshot_id: Option<&str>) -> Result<(), SnapshotError> {
        let r = self.restore_snapshot_detailed(snapshot_id)?;
        if r.status == "restored" {
            Ok(())
        } else {
            Err(SnapshotError::RestoreIncomplete(serde_json::to_string(&r)?))
        }
    }
    pub fn restore_snapshot_detailed(
        &self,
        snapshot_id: Option<&str>,
    ) -> Result<RestoreReport, SnapshotError> {
        let trash = self.trash_root(false)?;
        if !trash.exists() {
            return Err(SnapshotError::NoSnapshots);
        }
        let _lock = self.operation_lock(&trash)?;
        let id = match snapshot_id {
            Some(id) if valid_snapshot_id(id) => id.to_owned(),
            Some(id) => return Err(SnapshotError::InvalidSnapshotId(id.to_owned())),
            None => self.latest_snapshot_id(&trash)?,
        };
        if let Some((_, p)) = self
            .pending_journals()?
            .into_iter()
            .find(|(_, p)| p.snapshot_id != id)
        {
            return Err(SnapshotError::PendingRestore(p.snapshot_id));
        }
        let (dir, jp) = (
            self.snapshot_dir(&trash, &id)?,
            self.snapshot_dir(&trash, &id)?.join(JOURNAL),
        );
        if jp.try_exists()? {
            let mut j: RestoreJournal = read_json(&jp)?;
            if j.pending() {
                return self.compensate(&dir, &mut j);
            }
        }
        let manifest: SnapshotManifest = read_json(&dir.join(MANIFEST_FILE))?;
        if manifest.files.len() > MAX_FILES {
            return Err(io::Error::other("too many snapshot files").into());
        }
        let (content, mut targets, mut entries) =
            (dir.join(CONTENT_DIR), HashSet::new(), Vec::new());
        for source in manifest.files {
            let target = self.resolve_entry(&source)?;
            if !targets.insert(target.clone()) {
                return Err(SnapshotError::InvalidManifestPath(target));
            }
            let desired = if source.existed {
                let backup = self.backup_path(&content, &source.original_relative_path)?;
                let st =
                    file_state(&backup)?.ok_or_else(|| SnapshotError::Integrity(backup.clone()))?;
                if source.sha256.as_ref().is_some_and(|h| *h != st.sha256) {
                    return Err(SnapshotError::Integrity(backup));
                }
                Some(st)
            } else {
                None
            };
            entries.push(RestoreEntry {
                before: file_state(&target)?,
                desired,
                source,
                attempted: false,
                result: RestoreFileResult {
                    path: target,
                    state: "unchanged".into(),
                    current_state: "before_restore".into(),
                    error: None,
                },
            });
        }
        let comp = dir.join("compensation");
        fs::create_dir_all(&comp)?;
        for (i, e) in entries.iter().enumerate() {
            if e.before.is_some() {
                copy_atomic(&e.result.path, &comp.join(i.to_string()))?;
            }
        }
        let mut journal = RestoreJournal {
            version: 1,
            snapshot_id: id,
            status: "restoring".into(),
            entries,
            error: None,
        };
        write_json(&jp, &journal)?;
        for e in &mut journal.entries {
            let step = (|| -> Result<(), SnapshotError> {
                let target = self.resolve_entry(&e.source)?;
                e.attempted = true;
                let backup = e
                    .desired
                    .as_ref()
                    .map(|_| self.backup_path(&content, &e.source.original_relative_path))
                    .transpose()?;
                apply_state(backup.as_deref(), &target)?;
                e.result.state = "restored".into();
                Ok(())
            })();
            if let Err(err) = step {
                journal.error = Some(err.to_string());
                return self.compensate(&dir, &mut journal);
            }
        }
        journal.status = "restored".into();
        write_json(&jp, &journal)?;
        Ok(journal.report(jp))
    }

    fn compensate(
        &self,
        dir: &Path,
        journal: &mut RestoreJournal,
    ) -> Result<RestoreReport, SnapshotError> {
        let comp = dir.join("compensation");
        for (i, e) in journal
            .entries
            .iter_mut()
            .enumerate()
            .rev()
            .filter(|(_, e)| e.attempted)
        {
            let target = self.resolve_entry(&e.source)?;
            let _ = apply_state(
                e.before
                    .as_ref()
                    .map(|_| comp.join(i.to_string()))
                    .as_deref(),
                &target,
            );
            e.result.state = "compensated".into();
        }
        journal.status = "compensated".into();
        let jp = dir.join(JOURNAL);
        write_json(&jp, journal)?;
        Ok(journal.report(jp))
    }
    pub fn pending_restore_summaries(&self) -> Result<Vec<RestoreSummary>, SnapshotError> {
        Ok(self
            .pending_journals()?
            .into_iter()
            .map(|(journal_path, j)| RestoreSummary {
                pending: j.pending(),
                snapshot_id: j.snapshot_id,
                status: j.status,
                journal_path,
                file_count: j.entries.len(),
                error: j.error,
            })
            .collect())
    }
    pub fn ensure_no_pending_restore(&self) -> Result<(), SnapshotError> {
        if let Some((_, j)) = self.pending_journals()?.first() {
            return Err(SnapshotError::PendingRestore(j.snapshot_id.clone()));
        }
        Ok(())
    }
    fn pending_journals(&self) -> Result<Vec<(PathBuf, RestoreJournal)>, SnapshotError> {
        let trash = self.trash_root(false)?;
        if !trash.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for (id, _) in list_snapshot_dirs(&trash)? {
            let p = self.snapshot_dir(&trash, &id)?.join(JOURNAL);
            if p.try_exists()? {
                let j: RestoreJournal = read_json(&p)?;
                if j.pending() {
                    out.push((p, j));
                }
            }
        }
        Ok(out)
    }
    fn operation_lock(&self, trash: &Path) -> Result<File, SnapshotError> {
        let p = trash.join("snapshot.lock");
        reject_symlink_leaf(&p)?;
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(p)?;
        f.try_lock()
            .map_err(|e| io::Error::other(format!("snapshot operation busy: {e}")))?;
        Ok(f)
    }
    fn trash_root(&self, create: bool) -> Result<PathBuf, SnapshotError> {
        let lex = self.sandbox.root().join(TRASH_DIR);
        reject_symlink_leaf(&lex)?;
        let root = self.sandbox.resolve_for_write(&lex)?;
        if create {
            fs::create_dir_all(&root)?;
        }
        if root.exists() && !root.is_dir() {
            return Err(SnapshotError::NotAFile(root));
        }
        Ok(root)
    }
    fn snapshot_dir(&self, trash: &Path, id: &str) -> Result<PathBuf, SnapshotError> {
        let p = trash.join(id);
        reject_symlink_leaf(&p)?;
        let c = fs::canonicalize(&p)?;
        if !c.is_dir() || c.parent() != Some(trash) {
            return Err(SnapshotError::InvalidSnapshotId(id.to_owned()));
        }
        Ok(c)
    }
    fn resolve_entry(&self, entry: &SnapshotEntry) -> Result<PathBuf, SnapshotError> {
        validate_relative_path(&entry.original_relative_path)?;
        let lex = match &entry.original_absolute_path {
            Some(abs) => {
                let p = PathBuf::from(abs);
                if !self.sandbox.is_unrestricted() || !p.is_absolute() {
                    return Err(SandboxError::OutsideRoot(p).into());
                }
                p
            }
            None => self.sandbox.root().join(&entry.original_relative_path),
        };
        reject_symlink_leaf(&lex)?;
        let target = self.sandbox.resolve_for_write(&lex)?;
        if target.starts_with(self.sandbox.root().join(TRASH_DIR)) {
            return Err(SnapshotError::InvalidManifestPath(target));
        }
        Ok(target)
    }
    fn backup_path(&self, dir: &Path, rel: &Path) -> Result<PathBuf, SnapshotError> {
        let p = dir.join(rel);
        reject_symlink_leaf(&p)?;
        let r = fs::canonicalize(&p)?;
        if !r.starts_with(dir) || !r.is_file() {
            return Err(SnapshotError::Integrity(p));
        }
        Ok(r)
    }
    fn create_snapshot_dir(&self, trash: &Path) -> Result<(String, PathBuf), SnapshotError> {
        loop {
            let id = jiff::ZonedDateTime::now()
                .strftime("%Y%m%d_%H%M%S_%3f")
                .to_string();
            let dir = trash.join(&id);
            match fs::create_dir(&dir) {
                Ok(()) => return Ok((id, dir)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    fn latest_snapshot_id(&self, trash: &Path) -> Result<String, SnapshotError> {
        if !trash.exists() {
            return Err(SnapshotError::NoSnapshots);
        }
        let mut ids: Vec<_> = list_snapshot_dirs(trash)?
            .into_iter()
            .filter(|(_, p)| p.join(MANIFEST_FILE).is_file())
            .map(|(id, _)| id)
            .collect();
        ids.sort();
        ids.pop().ok_or(SnapshotError::NoSnapshots)
    }
}

fn list_snapshot_dirs(trash: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    Ok(fs::read_dir(trash)?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let id = e.file_name().to_string_lossy().into_owned();
            (e.file_type().is_ok_and(|t| t.is_dir()) && valid_snapshot_id(&id))
                .then(|| (id, e.path()))
        })
        .collect())
}
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, SnapshotError> {
    reject_symlink_leaf(path)?;
    Ok(serde_json::from_slice(&crate::budgets::read_file(
        path,
        MAX_MANIFEST_BYTES,
    )?)?)
}
fn write_json<T: Serialize>(path: &Path, val: &T) -> Result<(), SnapshotError> {
    Ok(write_atomic(
        path,
        &crate::budgets::encode_json(val, MAX_MANIFEST_BYTES)?,
    )?)
}
fn file_state(path: &Path) -> Result<Option<FileState>, SnapshotError> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(m) => m,
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(SnapshotError::NotAFile(path.to_owned()));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(io::Error::other("snapshot file exceeds 64 MiB limit").into());
    }
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode())
    };
    #[cfg(not(unix))]
    let mode = None;
    Ok(Some(FileState {
        sha256: sha256_hex(&fs::read(path)?),
        readonly: meta.permissions().readonly(),
        mode,
    }))
}
fn copy_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    fs::create_dir_all(parent)?;
    let (bytes, perms) = (fs::read(src)?, fs::metadata(src)?.permissions());
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(&bytes)?;
    let _ = tmp.as_file().set_permissions(perms);
    tmp.as_file().sync_all()?;
    tmp.persist(dst).map_err(|e| e.error)?;
    Ok(())
}
fn apply_state(backup: Option<&Path>, target: &Path) -> Result<(), SnapshotError> {
    if let Some(src) = backup {
        copy_atomic(src, target)?;
    } else {
        match fs::symlink_metadata(target) {
            Ok(m) if m.is_file() && !m.file_type().is_symlink() => fs::remove_file(target)?,
            Ok(_) => return Err(SnapshotError::NotAFile(target.to_owned())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
fn reject_symlink_leaf(path: &Path) -> Result<(), SnapshotError> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        Err(SnapshotError::UnsafeSymlink(path.to_owned()))
    } else {
        Ok(())
    }
}
fn validate_relative_path(path: &Path) -> Result<(), SnapshotError> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        Err(SnapshotError::InvalidManifestPath(path.to_owned()))
    } else {
        Ok(())
    }
}
fn valid_snapshot_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 19
        && b[8] == b'_'
        && b[15] == b'_'
        && b.iter()
            .enumerate()
            .all(|(i, &c)| i == 8 || i == 15 || c.is_ascii_digit())
}
