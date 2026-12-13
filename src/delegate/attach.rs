use super::{DelegateError, DelegateErrorKind};
use crate::{
    redact::Redactor,
    sandbox::{ReadRootSpec, SandboxError, SandboxPath, strip_verbatim_prefix},
};
use std::{
    fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

pub const MAX_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct WorkspaceReadRoot {
    pub alias: String,
    pub root: String,
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct WorkspaceInfoResponse {
    pub root: String,
    #[serde(default)]
    pub unrestricted_fs: bool,
    #[serde(default)]
    pub read_roots: Vec<WorkspaceReadRoot>,
    #[serde(default)]
    pub protected_paths: Vec<String>,
    #[serde(default)]
    pub redaction: crate::redact::RedactionConfig,
    #[serde(default)]
    pub redaction_key_file: Option<PathBuf>,
}

impl WorkspaceInfoResponse {
    pub(super) fn redactor(&self) -> Result<Redactor, DelegateError> {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let load = || -> Result<_, Box<dyn std::error::Error>> {
            let mut r = Redactor::new(&self.redaction, Some(Path::new(&self.root)))?;
            if let Some(p) = &self.redaction_key_file {
                if !fs::symlink_metadata(p)?.file_type().is_file() {
                    return Err(std::io::Error::other("redaction key is not a regular file").into());
                }
                let mut key = String::new();
                fs::File::open(p)?.take(46).read_to_string(&mut key)?;
                let key = key.trim_end_matches(['\r', '\n']);
                if key.len() != 43 || URL_SAFE_NO_PAD.decode(key)?.len() != 32 {
                    return Err(std::io::Error::other("invalid gateway key format").into());
                }
                r = r.with_exact_secret(key);
            }
            Ok(r)
        };
        load().map_err(|_| local_err("unable to load the local gateway redaction policy"))
    }
}

#[derive(Clone, Debug)]
pub struct AttachmentPolicy {
    pub workspace_root: PathBuf,
    pub read_roots: Vec<ReadRootSpec>,
    pub protected_paths: Vec<PathBuf>,
    pub unrestricted_fs: bool,
    pub attach_any: bool,
}

fn local_err(msg: impl Into<String>) -> DelegateError {
    DelegateError::new(DelegateErrorKind::LocalError, msg)
}
fn map_sb(raw: &str, err: SandboxError) -> DelegateError {
    local_err(format!("attachment '{raw}' rejected: {err}"))
}
fn cwd_existing(raw: &str) -> Option<PathBuf> {
    (!Path::new(raw).is_absolute())
        .then(|| {
            std::env::current_dir()
                .ok()
                .map(|c| c.join(raw))
                .filter(|p| p.exists())
        })
        .flatten()
}

pub fn resolve_and_validate_attachments(
    raw: &[String],
    policy: &AttachmentPolicy,
) -> Result<Vec<PathBuf>, DelegateError> {
    resolve_attachments(raw, policy, &Redactor::default())
}
pub(super) fn resolve_attachments(
    raw: &[String],
    policy: &AttachmentPolicy,
    redactor: &Redactor,
) -> Result<Vec<PathBuf>, DelegateError> {
    resolve_and_validate_attachments_with_limit(raw, policy, redactor, MAX_ATTACHMENT_BYTES)
}

pub(crate) fn resolve_and_validate_attachments_with_limit(
    raw_paths: &[String],
    policy: &AttachmentPolicy,
    redactor: &Redactor,
    max_bytes: u64,
) -> Result<Vec<PathBuf>, DelegateError> {
    if raw_paths.is_empty() {
        return Ok(Vec::new());
    }
    let sandbox = SandboxPath::new(&policy.workspace_root)
        .map_err(|e| {
            local_err(format!(
                "invalid workspace root {}: {e}",
                policy.workspace_root.display()
            ))
        })?
        .with_protected_paths(policy.protected_paths.clone())
        .with_allow_broad_read_root(true)
        .with_read_roots(policy.read_roots.clone())
        .map_err(|e| local_err(format!("invalid read roots in attachment policy: {e}")))?
        .with_unrestricted(policy.unrestricted_fs || policy.attach_any);
    let mut out = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        if raw.trim().is_empty() {
            return Err(local_err(
                "attachment path cannot be empty or whitespace-only",
            ));
        }
        let canon = if raw.starts_with('@') || !policy.attach_any {
            let resolved = match sandbox.resolve_existing_readable(raw) {
                Ok(ok) => ok,
                Err(SandboxError::Io(ref io_e))
                    if !raw.starts_with('@') && io_e.kind() == ErrorKind::NotFound =>
                {
                    let Some(cwd_p) = cwd_existing(raw) else {
                        return Err(map_sb(
                            raw,
                            SandboxError::Io(std::io::Error::new(
                                ErrorKind::NotFound,
                                io_e.to_string(),
                            )),
                        ));
                    };
                    sandbox
                        .resolve_existing_readable(&cwd_p)
                        .map_err(|e| map_sb(raw, e))?
                }
                Err(e) => return Err(map_sb(raw, e)),
            };
            if !policy.attach_any && redactor.is_sensitive_read(Path::new(raw), &resolved.path) {
                return Err(local_err(format!(
                    "refusing to attach sensitive file '{raw}'; pass --attach-any to explicitly override"
                )));
            }
            resolved.path
        } else {
            sandbox
                .resolve_existing_in_root(cwd_existing(raw).unwrap_or_else(|| PathBuf::from(raw)))
                .map_err(|e| map_sb(raw, e))?
        };
        let meta = fs::metadata(&canon)
            .map_err(|e| local_err(format!("cannot stat attachment '{raw}': {e}")))?;
        if !meta.is_file() {
            return Err(local_err(format!(
                "attachment '{raw}' is not a regular file"
            )));
        }
        if meta.len() > max_bytes {
            return Err(local_err(format!(
                "attachment '{raw}' is {} bytes, exceeding the {} MiB ({max_bytes} bytes) limit",
                meta.len(),
                max_bytes / (1024 * 1024)
            )));
        }
        out.push(strip_verbatim_prefix(canon));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    #[test]
    fn allows_workspace_and_extra_read_roots_and_strips_verbatim_prefix() {
        let dir = tempdir().unwrap();
        let (root, shots) = (dir.path().join("ws"), dir.path().join("shots"));
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&shots).unwrap();
        let (ws_f, sh_f) = (root.join("sub/note.txt"), shots.join("screen.png"));
        fs::write(&ws_f, "hello").unwrap();
        fs::write(&sh_f, "png").unwrap();
        let policy = AttachmentPolicy {
            workspace_root: root,
            read_roots: vec![ReadRootSpec {
                alias: Some("shots".into()),
                path: shots,
            }],
            protected_paths: vec![],
            unrestricted_fs: false,
            attach_any: false,
        };
        let res = resolve_and_validate_attachments(
            &[
                "sub/note.txt".into(),
                ws_f.to_string_lossy().into_owned(),
                "@shots/screen.png".into(),
                sh_f.to_string_lossy().into_owned(),
            ],
            &policy,
        )
        .unwrap();
        assert_eq!(res.len(), 4);
        for p in &res {
            assert!(!p.to_string_lossy().starts_with(r"\\?\"));
        }
        assert_eq!(
            res[0],
            strip_verbatim_prefix(fs::canonicalize(&ws_f).unwrap())
        );
        assert_eq!(
            res[2],
            strip_verbatim_prefix(fs::canonicalize(&sh_f).unwrap())
        );
        assert_eq!(res[2], res[3]);
    }
    #[test]
    fn enforces_outside_root_sensitive_files_and_protected_paths() {
        let dir = tempdir().unwrap();
        let (root, outside, ctrl) = (
            dir.path().join("ws"),
            dir.path().join("outside"),
            dir.path().join("control"),
        );
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(ctrl.join(".runtime")).unwrap();
        let out_f = outside.join("report.pdf");
        fs::write(&out_f, "pdf").unwrap();
        let (al, sec, url, rtf) = (
            ctrl.join("allowlist.toml"),
            ctrl.join("secret.key"),
            ctrl.join("current-mcp-url.txt"),
            ctrl.join(".runtime/state.json"),
        );
        fs::write(&al, "").unwrap();
        fs::write(&sec, "secret").unwrap();
        fs::write(&url, "http://127.0.0.1:3006").unwrap();
        fs::write(&rtf, "{}").unwrap();
        let sens = [
            ".env",
            ".env.local",
            "id_rsa",
            "id_ed25519",
            "cert.pem",
            "priv.key",
            "bundle.p12",
        ];
        for n in sens {
            fs::write(root.join(n), "sensitive").unwrap();
        }
        let def = AttachmentPolicy {
            workspace_root: root,
            read_roots: vec![],
            protected_paths: vec![al.clone(), sec.clone(), url.clone(), ctrl.join(".runtime")],
            unrestricted_fs: false,
            attach_any: false,
        };
        assert_eq!(
            resolve_and_validate_attachments(&[out_f.to_string_lossy().into_owned()], &def)
                .unwrap_err()
                .kind,
            DelegateErrorKind::LocalError
        );
        let unres = AttachmentPolicy {
            unrestricted_fs: true,
            ..def.clone()
        };
        for n in sens {
            let e = resolve_and_validate_attachments(&[n.into()], &unres).unwrap_err();
            assert!(e.kind == DelegateErrorKind::LocalError && e.message.contains("--attach-any"));
        }
        let any = AttachmentPolicy {
            attach_any: true,
            ..def
        };
        assert!(
            resolve_and_validate_attachments(&[out_f.to_string_lossy().into_owned()], &any).is_ok()
        );
        for n in sens {
            assert!(resolve_and_validate_attachments(&[n.into()], &any).is_ok());
        }
        for p in [&al, &sec, &url, &rtf] {
            let e = resolve_and_validate_attachments(&[p.to_string_lossy().into_owned()], &any)
                .unwrap_err();
            assert!(e.kind == DelegateErrorKind::LocalError && e.message.contains("protected"));
        }
    }
    #[test]
    fn rejects_dirs_missing_traversal_empty_and_oversized_files() {
        assert_eq!(MAX_ATTACHMENT_BYTES, 20 * 1024 * 1024);
        let dir = tempdir().unwrap();
        let root = dir.path().join("ws");
        fs::create_dir_all(root.join("subdir")).unwrap();
        fs::write(root.join("small.txt"), "ok").unwrap();
        fs::write(root.join("big.bin"), vec![b'x'; 64]).unwrap();
        let p = AttachmentPolicy {
            workspace_root: root,
            read_roots: vec![],
            protected_paths: vec![],
            unrestricted_fs: false,
            attach_any: false,
        };
        for bad in ["", "   ", "subdir", "missing.txt", "../escape.txt"] {
            assert_eq!(
                resolve_and_validate_attachments(&[bad.into()], &p)
                    .unwrap_err()
                    .kind,
                DelegateErrorKind::LocalError
            );
        }
        let e = resolve_and_validate_attachments_with_limit(
            &["big.bin".into()],
            &p,
            &Redactor::default(),
            32,
        )
        .unwrap_err();
        assert!(e.kind == DelegateErrorKind::LocalError && e.message.contains("64 bytes"));
        assert!(
            resolve_and_validate_attachments_with_limit(
                &["small.txt".into()],
                &p,
                &Redactor::default(),
                32
            )
            .is_ok()
        );
    }
}
