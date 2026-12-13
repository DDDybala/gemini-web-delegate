use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

use crate::fs_util::comparable_path;

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("sandbox root must be a non-empty existing directory")]
    InvalidRoot,
    #[error("invalid read root: {0}")]
    InvalidReadRoot(String),
    #[error("path must not contain a parent traversal segment: {0}")]
    ParentTraversal(PathBuf),
    #[error("path is empty")]
    EmptyPath,
    #[error("path escapes the sandbox root: {0}")]
    OutsideRoot(PathBuf),
    #[error("could not find an existing parent for path: {0}")]
    MissingParent(PathBuf),
    #[error("path is a protected gateway control file: {0}")]
    ProtectedPath(PathBuf),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadRootSpec {
    pub alias: Option<String>,
    pub path: PathBuf,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadRoot {
    pub alias: String,
    pub root: PathBuf,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadablePath {
    pub path: PathBuf,
    pub display_path: String,
    pub in_extra_read_root: bool,
}

#[derive(Clone, Debug)]
pub struct SandboxPath {
    root: PathBuf,
    unrestricted: bool,
    protected_paths: Vec<PathBuf>,
    read_roots: Vec<ReadRoot>,
    allow_broad_read_root: bool,
}

impl SandboxPath {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, SandboxError> {
        let root = root.as_ref();
        if root.as_os_str().is_empty() {
            return Err(SandboxError::InvalidRoot);
        }
        let canon = fs::canonicalize(root)?;
        if !canon.is_dir() {
            return Err(SandboxError::InvalidRoot);
        }
        Ok(Self {
            root: canon,
            unrestricted: false,
            protected_paths: Vec::new(),
            read_roots: Vec::new(),
            allow_broad_read_root: false,
        })
    }
    pub fn with_unrestricted(mut self, enabled: bool) -> Self {
        self.unrestricted = enabled;
        self
    }
    pub fn with_allow_broad_read_root(mut self, enabled: bool) -> Self {
        self.allow_broad_read_root = enabled;
        self
    }
    pub fn with_protected_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.protected_paths = paths
            .into_iter()
            .map(|p| normalize_for_protection(&p))
            .collect();
        self
    }

    pub fn with_read_roots(
        mut self,
        specs: impl IntoIterator<Item = ReadRootSpec>,
    ) -> Result<Self, SandboxError> {
        let specs: Vec<_> = specs.into_iter().collect();
        if specs.is_empty() {
            self.read_roots.clear();
            return Ok(self);
        }
        let mut used = HashSet::new();
        for s in &specs {
            if let Some(a) = &s.alias {
                if a.is_empty()
                    || !a
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                {
                    return Err(SandboxError::InvalidReadRoot(format!(
                        "alias '{a}' must be non-empty and match [A-Za-z0-9_-]+"
                    )));
                }
                if !used.insert(a.to_ascii_lowercase()) {
                    return Err(SandboxError::InvalidReadRoot(format!(
                        "duplicate read root alias '{a}' (case-insensitive)"
                    )));
                }
            }
        }
        let (mut next_auto, mut resolved, homes) = (
            0usize,
            Vec::with_capacity(specs.len()),
            canonical_home_dirs(),
        );
        for spec in specs {
            let alias = match spec.alias {
                Some(a) => a,
                None => loop {
                    let c = format!("ro{next_auto}");
                    next_auto += 1;
                    if used.insert(c.clone()) {
                        break c;
                    }
                },
            };
            if spec.path.as_os_str().is_empty() {
                return Err(SandboxError::InvalidReadRoot(format!(
                    "read root '{alias}' path cannot be empty"
                )));
            }
            let canon = fs::canonicalize(&spec.path).map_err(|e| {
                SandboxError::InvalidReadRoot(format!(
                    "read root '{alias}' ({}) could not be resolved: {e}",
                    spec.path.display()
                ))
            })?;
            if !canon.is_dir() {
                return Err(SandboxError::InvalidReadRoot(format!(
                    "read root '{alias}' ({}) must be a directory",
                    strip_verbatim_prefix(&canon).display()
                )));
            }
            if !self.allow_broad_read_root {
                if canon.parent().is_none() || strip_verbatim_prefix(&canon).parent().is_none() {
                    return Err(SandboxError::InvalidReadRoot(format!(
                        "read root '{alias}' cannot be a filesystem/drive/UNC root without --allow-broad-read-root"
                    )));
                }
                if homes.iter().any(|h| path_covers(&canon, h)) {
                    return Err(SandboxError::InvalidReadRoot(format!(
                        "read root '{alias}' cannot be the user home directory or an ancestor of it without --allow-broad-read-root"
                    )));
                }
            }
            if let Some(prot) = self
                .protected_paths
                .iter()
                .find(|p| path_covers(&canon, p) || path_covers(p, &canon))
            {
                return Err(SandboxError::InvalidReadRoot(format!(
                    "read root '{alias}' cannot cover or reside inside protected gateway path {}",
                    strip_verbatim_prefix(prot).display()
                )));
            }
            resolved.push(ReadRoot { alias, root: canon });
        }
        self.read_roots = resolved;
        Ok(self)
    }

    pub fn is_unrestricted(&self) -> bool {
        self.unrestricted
    }
    pub fn read_roots(&self) -> &[ReadRoot] {
        &self.read_roots
    }
    pub fn protected_paths(&self) -> &[PathBuf] {
        &self.protected_paths
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn read_root_aliases(&self) -> Vec<String> {
        self.read_roots
            .iter()
            .map(|r| format!("@{}", r.alias))
            .collect()
    }
    pub fn is_protected(&self, resolved: &Path) -> bool {
        self.protected_paths
            .iter()
            .any(|p| path_covers(p, resolved))
    }

    pub fn read_root_for(&self, resolved: &Path) -> Option<&ReadRoot> {
        let stripped = strip_verbatim_prefix(resolved);
        self.read_roots
            .iter()
            .filter(|rr| {
                resolved.starts_with(&rr.root)
                    || stripped.starts_with(strip_verbatim_prefix(&rr.root))
            })
            .max_by_key(|rr| rr.root.components().count())
    }

    pub fn display_path(&self, resolved: &Path) -> String {
        if let Some(rel) = rel_display(&self.root, resolved) {
            if rel.is_empty() { ".".into() } else { rel }
        } else if let Some(rr) = self.read_root_for(resolved) {
            format_read_root_display(rr, resolved)
        } else {
            strip_verbatim_prefix(resolved).display().to_string()
        }
    }

    pub fn resolve_existing_in_root(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<PathBuf, SandboxError> {
        let canon = fs::canonicalize(self.candidate(path.as_ref(), !self.unrestricted)?)?;
        if !self.unrestricted {
            self.ensure_inside(&fs::canonicalize(&self.root)?, &canon)?;
            self.ensure_not_in_read_mount(&canon)?;
        }
        self.ensure_not_protected(&canon)?;
        Ok(canon)
    }
    pub fn resolve_existing(&self, path: impl AsRef<Path>) -> Result<PathBuf, SandboxError> {
        self.resolve_existing_in_root(path)
    }

    pub fn resolve_existing_readable(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<ReadablePath, SandboxError> {
        let (raw, cand) = (path.as_ref(), self.candidate(path.as_ref(), true)?);
        if let Some((alias, rel)) = parse_alias_path(raw) {
            let Some(rr) = (!alias.is_empty())
                .then(|| {
                    self.read_roots
                        .iter()
                        .find(|r| r.alias.eq_ignore_ascii_case(alias))
                })
                .flatten()
            else {
                return Err(SandboxError::OutsideRoot(raw.to_path_buf()));
            };
            let rel_path = Path::new(rel);
            if rel_path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::Prefix(_) | Component::RootDir
                )
            }) {
                return Err(SandboxError::ParentTraversal(raw.to_path_buf()));
            }
            let canon = fs::canonicalize(if rel.is_empty() {
                rr.root.clone()
            } else {
                rr.root.join(rel_path)
            })?;
            self.ensure_inside(&rr.root, &canon)?;
            self.ensure_not_protected(&canon)?;
            return Ok(ReadablePath {
                display_path: format_read_root_display(rr, &canon),
                path: canon,
                in_extra_read_root: true,
            });
        }
        let canon = fs::canonicalize(&cand)?;
        self.ensure_not_protected(&canon)?;
        if self.ensure_inside(&self.root, &canon).is_ok() {
            return Ok(ReadablePath {
                display_path: self.display_path(&canon),
                path: canon,
                in_extra_read_root: false,
            });
        }
        for rr in &self.read_roots {
            if self.ensure_inside(&rr.root, &canon).is_ok() {
                return Ok(ReadablePath {
                    display_path: format_read_root_display(rr, &canon),
                    path: canon,
                    in_extra_read_root: true,
                });
            }
        }
        if self.unrestricted {
            return Ok(ReadablePath {
                display_path: self.display_path(&canon),
                path: canon,
                in_extra_read_root: false,
            });
        }
        Err(SandboxError::OutsideRoot(raw.to_path_buf()))
    }

    pub fn resolve_for_write(&self, path: impl AsRef<Path>) -> Result<PathBuf, SandboxError> {
        let path = path.as_ref();
        if !self.unrestricted
            && let Some((a, _)) = parse_alias_path(path)
            && self
                .read_roots
                .iter()
                .any(|r| r.alias.eq_ignore_ascii_case(a))
        {
            return Err(SandboxError::OutsideRoot(path.to_path_buf()));
        }
        if self.unrestricted {
            let norm = lexical_normalize(&self.candidate(path, false)?)?;
            let resolved = if fs::symlink_metadata(&norm).is_ok() {
                fs::canonicalize(&norm)?
            } else {
                resolve_nearest_existing(&norm)?.1
            };
            self.ensure_not_protected(&resolved)?;
            return Ok(resolved);
        }
        let (cand, root) = (self.candidate(path, true)?, fs::canonicalize(&self.root)?);
        let resolved = if fs::symlink_metadata(&cand).is_ok() {
            let c = fs::canonicalize(&cand)?;
            self.ensure_inside(&root, &c)?;
            c
        } else {
            let (anc, full) = resolve_nearest_existing(&cand)?;
            self.ensure_inside(&root, &anc)?;
            full
        };
        self.ensure_not_in_read_mount(&resolved)?;
        self.ensure_not_protected(&resolved)?;
        Ok(resolved)
    }

    fn ensure_not_in_read_mount(&self, path: &Path) -> Result<(), SandboxError> {
        if self.read_roots.iter().any(|m| {
            m.root != self.root && path_covers(&self.root, &m.root) && path_covers(&m.root, path)
        }) {
            return Err(SandboxError::OutsideRoot(path.to_path_buf()));
        }
        Ok(())
    }
    fn candidate(&self, path: &Path, reject_parent: bool) -> Result<PathBuf, SandboxError> {
        if path.as_os_str().is_empty() {
            return Err(SandboxError::EmptyPath);
        }
        if reject_parent && path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(SandboxError::ParentTraversal(path.to_path_buf()));
        }
        Ok(if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        })
    }
    fn ensure_inside(&self, root: &Path, cand: &Path) -> Result<(), SandboxError> {
        if fs::canonicalize(cand)?.starts_with(fs::canonicalize(root)?) {
            Ok(())
        } else {
            Err(SandboxError::OutsideRoot(cand.to_path_buf()))
        }
    }
    fn ensure_not_protected(&self, resolved: &Path) -> Result<(), SandboxError> {
        if self.is_protected(resolved) {
            Err(SandboxError::ProtectedPath(strip_verbatim_prefix(resolved)))
        } else {
            Ok(())
        }
    }
}

fn parse_alias_path(path: &Path) -> Option<(&str, &str)> {
    let rest = path.to_str()?.strip_prefix('@')?;
    Some(match rest.find(['/', '\\']) {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    })
}

fn lexical_normalize(path: &Path) -> Result<PathBuf, SandboxError> {
    let (mut out, mut depth) = (PathBuf::new(), 0usize);
    for c in path.components() {
        match c {
            Component::Prefix(p) => {
                out.push(p.as_os_str());
                depth = 0;
            }
            Component::RootDir => {
                out.push(c.as_os_str());
                depth = 0;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if depth > 0 {
                    out.pop();
                    depth -= 1;
                } else if !out.has_root() {
                    return Err(SandboxError::ParentTraversal(path.to_path_buf()));
                }
            }
            Component::Normal(p) => {
                out.push(p);
                depth += 1;
            }
        }
    }
    Ok(out)
}

fn resolve_nearest_existing(cand: &Path) -> Result<(PathBuf, PathBuf), SandboxError> {
    let (mut anc, mut missing) = (cand, Vec::new());
    loop {
        match fs::symlink_metadata(anc) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(
                    anc.file_name()
                        .ok_or_else(|| SandboxError::MissingParent(cand.to_path_buf()))?
                        .to_os_string(),
                );
                anc = anc
                    .parent()
                    .ok_or_else(|| SandboxError::MissingParent(cand.to_path_buf()))?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let canon = fs::canonicalize(anc)?;
    let mut resolved = canon.clone();
    for seg in missing.into_iter().rev() {
        resolved.push(seg);
    }
    Ok((canon, resolved))
}

fn normalize_for_protection(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return strip_verbatim_prefix(c);
    }
    let norm = lexical_normalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim_prefix(
        resolve_nearest_existing(&norm)
            .map(|(_, r)| r)
            .unwrap_or(norm),
    )
}

pub fn is_sensitive_filename(path: &Path) -> bool {
    let Some(name) = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
    else {
        return false;
    };
    [".env", "id_rsa", "id_ed25519", "id_ecdsa", "id_dsa"]
        .iter()
        .any(|p| name.starts_with(p))
        || [".pem", ".p12", ".key"].iter().any(|s| name.ends_with(s))
        || matches!(name.as_str(), ".netrc" | ".git-credentials")
}

fn canonical_home_dirs() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    for var in ["HOME", "USERPROFILE"] {
        if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty())
            && let Ok(c) = fs::canonicalize(&v)
            && !homes.contains(&c)
        {
            homes.push(c);
        }
    }
    homes
}

fn path_covers(parent: &Path, child: &Path) -> bool {
    let (p, c) = (comparable_path(parent), comparable_path(child));
    c == p
        || (p == "/" && c.starts_with('/'))
        || (p.ends_with('/') && c.starts_with(&p))
        || (c.starts_with(&p) && c.as_bytes().get(p.len()) == Some(&b'/'))
}

fn rel_display(base: &Path, target: &Path) -> Option<String> {
    let (st, sb) = (strip_verbatim_prefix(target), strip_verbatim_prefix(base));
    target
        .strip_prefix(base)
        .or_else(|_| st.strip_prefix(&sb))
        .ok()
        .map(|r| r.to_string_lossy().replace('\\', "/"))
}

fn format_read_root_display(rr: &ReadRoot, cand: &Path) -> String {
    match rel_display(&rr.root, cand) {
        Some(r) if !r.is_empty() => format!("@{}/{r}", rr.alias),
        _ => format!("@{}", rr.alias),
    }
}

pub fn strip_verbatim_prefix(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    let d = path.to_string_lossy();
    if let Some(s) = d.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{s}"))
    } else if let Some(s) = d.strip_prefix(r"\\?\") {
        PathBuf::from(s)
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ReadRootSpec, SandboxError, SandboxPath, is_sensitive_filename, strip_verbatim_prefix,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::tempdir;

    #[test]
    fn resolves_relative_and_chinese_paths() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join("资料")).unwrap();
        fs::write(temp.path().join("资料/说明.txt"), "ok").unwrap();
        let sandbox = SandboxPath::new(temp.path()).unwrap();
        assert!(
            sandbox
                .resolve_existing("资料/说明.txt")
                .unwrap()
                .ends_with("资料/说明.txt")
        );
        assert!(
            sandbox
                .resolve_for_write("资料/新文件.txt")
                .unwrap()
                .ends_with("资料/新文件.txt")
        );
    }

    #[test]
    fn rejects_parent_traversal() {
        let temp = tempdir().unwrap();
        let sandbox = SandboxPath::new(temp.path()).unwrap();
        assert!(matches!(
            sandbox.resolve_for_write("../outside.txt"),
            Err(SandboxError::ParentTraversal(_))
        ));
        assert!(matches!(
            sandbox.resolve_existing("../outside.txt"),
            Err(SandboxError::ParentTraversal(_))
        ));
    }

    #[test]
    fn unrestricted_allows_cross_dir_and_blocks_protected_paths() {
        let temp = tempdir().unwrap();
        let (root, sibling) = (temp.path().join("root"), temp.path().join("sibling"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        let (secret, allowlist, sibling_file) = (
            temp.path().join("secret.key"),
            temp.path().join("allowlist.toml"),
            sibling.join("note.txt"),
        );
        fs::write(&secret, "top-secret-key").unwrap();
        fs::write(&allowlist, "allow_shell_exec = false\n").unwrap();
        fs::write(&sibling_file, "hello").unwrap();

        let sandbox = SandboxPath::new(&root)
            .unwrap()
            .with_unrestricted(true)
            .with_protected_paths(vec![allowlist.clone(), secret.clone()]);
        let via_rel = sandbox.resolve_existing("../sibling/note.txt").unwrap();
        assert_eq!(
            strip_verbatim_prefix(&via_rel),
            strip_verbatim_prefix(fs::canonicalize(&sibling_file).unwrap())
        );
        assert!(sandbox.display_path(&via_rel).contains("note.txt"));
        assert!(
            sandbox
                .resolve_for_write("../sibling/nested/created.txt")
                .unwrap()
                .ends_with("created.txt")
        );
        assert!(matches!(
            sandbox.resolve_existing("../secret.key"),
            Err(SandboxError::ProtectedPath(_))
        ));
        assert!(matches!(
            sandbox.resolve_for_write(&allowlist),
            Err(SandboxError::ProtectedPath(_))
        ));

        let restricted = SandboxPath::new(&root)
            .unwrap()
            .with_protected_paths(vec![root.join("secret.key")]);
        fs::write(root.join("secret.key"), "bad").unwrap();
        assert!(matches!(
            restricted.resolve_existing("secret.key"),
            Err(SandboxError::ProtectedPath(_))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_junction_escape() {
        let (root, outside) = (tempdir().unwrap(), tempdir().unwrap());
        fs::write(outside.path().join("secret.txt"), "outside").unwrap();
        let junction = root.path().join("junc");
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(outside.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let sandbox = SandboxPath::new(root.path()).unwrap();
        let (res_existing, res_write) = (
            sandbox.resolve_existing("junc/secret.txt"),
            sandbox.resolve_for_write("junc/new.txt"),
        );
        let _ = fs::remove_dir(&junction);
        assert!(matches!(res_existing, Err(SandboxError::OutsideRoot(_))));
        assert!(matches!(res_write, Err(SandboxError::OutsideRoot(_))));
    }

    #[test]
    fn extra_read_roots_three_state_and_validation() {
        let temp = tempdir().unwrap();
        let (root, shots, target_parent, control) = (
            temp.path().join("workspace"),
            temp.path().join("shots"),
            temp.path().join("target/dist/imgs"),
            temp.path().join("control"),
        );
        for d in [
            root.join("sub"),
            shots.join("sub"),
            target_parent.clone(),
            control.join(".runtime"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let (allowlist, secret, url_file) = (
            control.join("allowlist.toml"),
            control.join("secret.key"),
            control.join("current-mcp-url.txt"),
        );
        fs::write(&allowlist, "presets = {}\n").unwrap();
        fs::write(&secret, "key").unwrap();
        fs::write(&url_file, "http://127.0.0.1:3006").unwrap();
        fs::write(shots.join("sub/img.png"), "png").unwrap();
        fs::write(target_parent.join("pic.png"), "png").unwrap();

        let protected = vec![
            allowlist.clone(),
            secret,
            url_file,
            control.join(".runtime"),
        ];
        let spec = |alias: Option<&str>, path: PathBuf| ReadRootSpec {
            alias: alias.map(Into::into),
            path,
        };
        let sandbox = SandboxPath::new(&root)
            .unwrap()
            .with_protected_paths(protected.clone())
            .with_read_roots(vec![
                spec(Some("shots"), shots.clone()),
                spec(None, target_parent),
            ])
            .unwrap();
        assert_eq!(sandbox.read_root_aliases(), vec!["@shots", "@ro0"]);

        let readable = sandbox
            .resolve_existing_readable("@shots/sub/img.png")
            .unwrap();
        assert!(readable.in_extra_read_root && readable.display_path == "@shots/sub/img.png");
        let via_abs = sandbox
            .resolve_existing_readable(shots.join("sub/img.png"))
            .unwrap();
        assert!(via_abs.in_extra_read_root && via_abs.display_path == "@shots/sub/img.png");
        assert_eq!(
            sandbox
                .resolve_existing_readable("@ro0/pic.png")
                .unwrap()
                .display_path,
            "@ro0/pic.png"
        );

        assert!(matches!(
            sandbox.resolve_existing_in_root(shots.join("sub/img.png")),
            Err(SandboxError::OutsideRoot(_))
        ));
        assert!(matches!(
            sandbox.resolve_for_write("@shots/new.png"),
            Err(SandboxError::OutsideRoot(_))
        ));
        assert!(matches!(
            sandbox.resolve_for_write(shots.join("new.png")),
            Err(SandboxError::OutsideRoot(_))
        ));
        assert!(matches!(
            sandbox.resolve_existing_readable("@shots/../control/secret.key"),
            Err(SandboxError::ParentTraversal(_))
        ));

        for bad_path in [
            temp.path().join("missing"),
            allowlist,
            control.clone(),
            control.join(".runtime"),
        ] {
            assert!(matches!(
                SandboxPath::new(&root)
                    .unwrap()
                    .with_protected_paths(protected.clone())
                    .with_read_roots(vec![spec(None, bad_path)]),
                Err(SandboxError::InvalidReadRoot(_))
            ));
        }

        let fs_root = PathBuf::from(if cfg!(windows) { r"C:\" } else { "/" });
        assert!(matches!(
            SandboxPath::new(&root)
                .unwrap()
                .with_read_roots(vec![spec(None, fs_root.clone())]),
            Err(SandboxError::InvalidReadRoot(_))
        ));
        assert!(
            SandboxPath::new(&root)
                .unwrap()
                .with_allow_broad_read_root(true)
                .with_read_roots(vec![spec(None, fs_root)])
                .is_ok()
        );

        for name in [
            ".env",
            ".ENV.local",
            "id_rsa",
            "id_ed25519.pub",
            "cert.PEM",
            "secret.key",
            "bundle.p12",
        ] {
            assert!(is_sensitive_filename(Path::new(name)), "{name}");
        }
        assert!(!is_sensitive_filename(Path::new("screenshot.png")));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_existing_in_root_rejects_symlink_into_extra_read_root() {
        use std::os::unix::fs::symlink;
        let temp = tempdir().unwrap();
        let (root, shots) = (temp.path().join("root"), temp.path().join("shots"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&shots).unwrap();
        fs::write(shots.join("a.png"), "png").unwrap();
        symlink(shots.join("a.png"), root.join("link.png")).unwrap();
        let sandbox = SandboxPath::new(&root)
            .unwrap()
            .with_read_roots(vec![ReadRootSpec {
                alias: Some("shots".into()),
                path: shots,
            }])
            .unwrap();
        assert!(matches!(
            sandbox.resolve_existing_in_root("link.png"),
            Err(SandboxError::OutsideRoot(_))
        ));
        let readable = sandbox.resolve_existing_readable("link.png").unwrap();
        assert!(readable.in_extra_read_root && readable.display_path == "@shots/a.png");
    }
}
