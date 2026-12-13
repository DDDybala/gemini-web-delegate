use crate::{
    fs_util::{comparable_path, write_secret_atomic},
    git_diff::git,
    process::{CaptureMode, run_with_capture},
    redact::{Redactor, TextKind},
    runtime_state::{
        Isolation, IsolationResult, Lease, ManagedTaskRequest, RuntimeState, make_directory,
        write_atomic,
    },
    sandbox::strip_verbatim_prefix,
    tools::sha256_hex,
};
use jiff::{SignedDuration, Timestamp};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const MAX_PATCH_BYTES: usize = 8 * 1024 * 1024;
const FULL_SCOPE: &[&str] = &[
    "--",
    ".",
    ":(exclude,glob)**/.mcp-trash/**",
    ":(exclude,glob)**/.runtime/**",
];

pub async fn prepare(root: &Path, id: &str, req: &ManagedTaskRequest) -> io::Result<Lease> {
    crate::runtime_state::validate_task_id(id)?;
    let original_root = fs::canonicalize(root)?;
    let mut lease = Lease {
        task_id: id.to_owned(),
        original_root: original_root.clone(),
        active_root: original_root.clone(),
        worker_pid: req.worker_pid,
        expires_at: Timestamp::now()
            + SignedDuration::from_secs(req.timeout_sec.clamp(1, 86_400) as i64 + 15),
        isolation: None,
    };
    if !req.isolate {
        return Ok(lease);
    }
    let repo_root = fs::canonicalize(
        checked(
            git(&original_root).args(["rev-parse", "--show-toplevel"]),
            "resolve Git repository",
            8 * 1024,
        )
        .await?
        .trim_end(),
    )?;
    let scope = original_root
        .strip_prefix(&repo_root)
        .map_err(io::Error::other)?;
    let reference = req.base_ref.as_deref().unwrap_or("HEAD");
    if reference.is_empty()
        || reference.starts_with('-')
        || reference.len() > 1024
        || reference.chars().any(char::is_control)
    {
        return Err(io::Error::other("invalid isolation base ref"));
    }
    let base = object_id(
        git(&repo_root).args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ]),
        "resolve isolation base",
    )
    .await?;
    let cache = crate::sandbox::SandboxPath::new(&repo_root)
        .map_err(io::Error::other)?
        .with_unrestricted(true)
        .resolve_for_write(cache_dir()?)
        .map_err(io::Error::other)?;
    if cache.starts_with(&repo_root) {
        return Err(io::Error::other(
            "worktree cache must be outside the original repository",
        ));
    }
    let repo_hash = sha256_hex(repo_root.as_os_str().as_encoded_bytes());
    let worktree_path = make_directory(&make_directory(&cache)?.join(&repo_hash[..16]))?.join(id);
    if fs::symlink_metadata(&worktree_path).is_ok() {
        return Err(io::Error::other("isolation worktree path already exists"));
    }
    let cargo_target_dir = req.share_cargo_target.then(|| {
        repo_root.join(
            env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("target")),
        )
    });
    lease.active_root = worktree_path.join(scope);
    lease.isolation = Some(Isolation {
        repo_root,
        worktree_path,
        branch: format!("gemlatch/{id}"),
        base,
        export_patch_only: req.export_patch_only,
        cargo_target_dir,
        auto_merge: req.auto_merge,
    });
    Ok(lease)
}

pub fn cache_dir() -> io::Result<PathBuf> {
    if let Some(p) = env::var_os("GEMLATCH_WORKTREE_CACHE") {
        let p = PathBuf::from(p);
        return if p.is_absolute() {
            Ok(p)
        } else {
            Err(io::Error::other(
                "GEMLATCH_WORKTREE_CACHE must be an absolute path",
            ))
        };
    }
    let base = if cfg!(windows) {
        env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        env::home_dir().map(|h| h.join("Library/Caches"))
    } else {
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::home_dir().map(|h| h.join(".cache")))
    };
    Ok(base
        .filter(|b| b.is_absolute())
        .ok_or_else(|| io::Error::other("could not resolve the local worktree cache"))?
        .join("gemlatch")
        .join("worktrees"))
}

pub async fn gc_orphan_worktrees(active_wt: Option<&Path>, repo_hint: Option<&Path>) -> usize {
    let Ok(root) = cache_dir() else {
        return 0;
    };
    gc_orphan_worktrees_in(&root, active_wt, repo_hint).await
}

async fn gc_orphan_worktrees_in(
    root: &Path,
    active_wt: Option<&Path>,
    repo_hint: Option<&Path>,
) -> usize {
    if !root.is_dir() {
        return 0;
    }
    let Some(repo) = repo_hint.filter(|p| p.is_dir()) else {
        return 0;
    };
    let Ok(toplevel) = checked(
        git(repo).args(["rev-parse", "--show-toplevel"]),
        "resolve Git repository for orphan worktree GC",
        8 * 1024,
    )
    .await
    else {
        return 0;
    };
    let Ok(repo_root) = fs::canonicalize(toplevel.trim_end()) else {
        return 0;
    };
    let repo_hash = sha256_hex(repo_root.as_os_str().as_encoded_bytes());
    let bucket = root.join(&repo_hash[..16]);
    if !bucket.is_dir() {
        return 0;
    }
    let (active_key, mut removed) = (active_wt.map(comparable_path), 0usize);
    if let Ok(entries) = fs::read_dir(&bucket) {
        for wt in entries.flatten().map(|e| e.path()) {
            if active_key.as_deref() != Some(comparable_path(&wt).as_str())
                && fs::remove_dir_all(&wt).is_ok()
            {
                removed += 1;
            }
        }
    }
    if fs::read_dir(&bucket)
        .ok()
        .is_some_and(|mut it| it.next().is_none())
    {
        let _ = fs::remove_dir(&bucket);
    }
    if removed > 0 {
        let _ = checked(
            git(&repo_root).args(["worktree", "prune"]),
            "prune orphan worktrees",
            16 * 1024,
        )
        .await;
    }
    removed
}

fn isolation_git(root: &Path, runtime: &RuntimeState) -> Command {
    let (mut cmd, mut hooks) = (git(root), OsString::from("core.hooksPath="));
    hooks.push(strip_verbatim_prefix(runtime.hooks()));
    cmd.args([
        "-c",
        "commit.gpgsign=false",
        "-c",
        "user.name=GemLatch",
        "-c",
        "user.email=gemlatch@local",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.quotePath=true",
        "-c",
    ])
    .arg(hooks);
    cmd
}
async fn git_checked<S: AsRef<OsStr>>(
    root: &Path,
    rt: &RuntimeState,
    args: &[S],
    label: &str,
    limit: usize,
) -> io::Result<String> {
    checked(isolation_git(root, rt).args(args), label, limit).await
}
async fn git_oid(root: &Path, rt: &RuntimeState, args: &[&str], label: &str) -> io::Result<String> {
    object_id(isolation_git(root, rt).args(args), label).await
}

pub async fn create(lease: &Lease, rt: &RuntimeState) -> io::Result<()> {
    let Some(iso) = &lease.isolation else {
        return Ok(());
    };
    checked(
        isolation_git(&iso.repo_root, rt)
            .args(["worktree", "add", "--no-track", "-b", &iso.branch])
            .arg(strip_verbatim_prefix(&iso.worktree_path))
            .arg(&iso.base),
        "create isolation worktree",
        16 * 1024,
    )
    .await?;
    if !lease.active_root.is_dir()
        || !fs::canonicalize(&lease.active_root)?.starts_with(&iso.worktree_path)
    {
        return Err(io::Error::other(
            "workspace subdirectory is absent from the isolation base",
        ));
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Preservation {
    task_id: String,
    base: String,
    tree: String,
    patch_sha256: String,
    #[serde(default)]
    cleanup_allowed: bool,
}

fn private_directory(lease: &Lease, rt: &RuntimeState) -> io::Result<PathBuf> {
    let dir =
        make_directory(&make_directory(&rt.reports().join("recovery"))?.join(&lease.task_id))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

pub async fn collect(
    lease: &Lease,
    rt: &RuntimeState,
    success: bool,
    redactor: &Redactor,
) -> io::Result<Option<IsolationResult>> {
    let Some(iso) = &lease.isolation else {
        return Ok(None);
    };
    let mut result = IsolationResult {
        isolation_branch: iso.branch.clone(),
        ..Default::default()
    };
    if !iso.worktree_path.exists() {
        return Err(io::Error::other(
            "isolation worktree is missing; recovery cannot be verified",
        ));
    }
    if let Err(err) = collect_preserved(lease, rt, success, redactor, &mut result).await {
        (
            result.artifact_status,
            result.retained_worktree,
            result.preservation_error,
        ) = (
            Some("worktree_retained".into()),
            Some(iso.worktree_path.clone()),
            Some(redactor.redact(TextKind::Output, &err.to_string())),
        );
    }
    Ok(Some(result))
}

async fn collect_preserved(
    lease: &Lease,
    rt: &RuntimeState,
    success: bool,
    redactor: &Redactor,
    result: &mut IsolationResult,
) -> io::Result<()> {
    let iso = lease.isolation.as_ref().expect("isolation checked");
    if fs::canonicalize(&iso.worktree_path)? != iso.worktree_path {
        return Err(io::Error::other("isolated workspace changed location"));
    }
    let private = private_directory(lease, rt)?;
    let mut pres = Preservation {
        task_id: lease.task_id.clone(),
        base: iso.base.clone(),
        tree: String::new(),
        patch_sha256: String::new(),
        cleanup_allowed: false,
    };
    write_secret_atomic(
        &private.join("manifest.json"),
        &serde_json::to_vec_pretty(&pres)?,
    )?;
    let base_tree = git_oid(
        &iso.worktree_path,
        rt,
        &["rev-parse", &format!("{}^{{tree}}", iso.base)],
        "read isolation base tree",
    )
    .await?;
    let full_tree = capture_tree(iso, rt, "HEAD", FULL_SCOPE, true).await?;
    let recovery = private.join("recovery.patch");
    let recovery_patch = tree_diff(iso, rt, &full_tree, FULL_SCOPE, true).await?;
    write_secret_atomic(&recovery, recovery_patch.as_bytes())?;
    let digest = sha256_hex(recovery_patch.as_bytes());
    (pres.tree, pres.patch_sha256) = (full_tree.clone(), digest.clone());
    write_secret_atomic(
        &private.join("manifest.json"),
        &serde_json::to_vec_pretty(&pres)?,
    )?;
    (
        result.recovery_path,
        result.recovery_sha256,
        result.artifact_status,
    ) = (
        Some(recovery),
        Some(digest),
        Some(
            if base_tree == full_tree {
                "empty"
            } else {
                "verified"
            }
            .into(),
        ),
    );
    if git_checked(
        &iso.worktree_path,
        rt,
        &["symbolic-ref", "--short", "HEAD"],
        "verify isolation branch",
        4096,
    )
    .await?
    .trim()
        != iso.branch
    {
        return Err(io::Error::other(
            "isolated worktree HEAD changed branches; worktree retained",
        ));
    }
    git_checked(
        &iso.worktree_path,
        rt,
        &["merge-base", "--is-ancestor", &iso.base, "HEAD"],
        "verify isolation base ancestry",
        4096,
    )
    .await?;
    let scope = lease
        .active_root
        .strip_prefix(&iso.worktree_path)
        .map_err(|_| io::Error::other("task scope escaped isolation worktree"))?;
    let delivery_tree = if scope.as_os_str().is_empty() {
        capture_tree(iso, rt, "HEAD", FULL_SCOPE, false).await?
    } else {
        let mut lit = OsString::from(":(literal)");
        for (i, c) in scope.components().enumerate() {
            if i != 0 {
                lit.push("/");
            }
            lit.push(c.as_os_str());
        }
        let scopes = [
            OsString::from("--"),
            lit,
            OsString::from(":(exclude,glob)**/.mcp-trash/**"),
            OsString::from(":(exclude,glob)**/.runtime/**"),
        ];
        capture_tree(iso, rt, &iso.base, &scopes, false).await?
    };
    let delivery_path = private.join("delivery.patch");
    write_secret_atomic(
        &delivery_path,
        tree_diff(iso, rt, &delivery_tree, FULL_SCOPE, true)
            .await?
            .as_bytes(),
    )?;
    (result.delivery_tree, result.delivery_patch_path) =
        (Some(delivery_tree.clone()), Some(delivery_path));
    let stat = git_checked(
        &iso.worktree_path,
        rt,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--stat",
            &iso.base,
            &delivery_tree,
        ],
        "summarize complete delivery",
        64 * 1024,
    )
    .await?;
    result.diff_stat = redactor.redact(TextKind::Source, &stat);
    let diag = tree_diff(iso, rt, &delivery_tree, FULL_SCOPE, false).await?;
    let binary = diag.contains("Binary files ");
    let (diag, hits) = redactor.redact_diff(&diag);
    let applicable = hits == 0 && !binary;
    let path = rt.reports().join(format!(
        "{}.{}",
        lease.task_id,
        if success { "patch" } else { "failed.patch" }
    ));
    let diag = if applicable {
        diag
    } else {
        format!(
            "# Inspection only: redacted or binary content; use the private verified recovery artifact.\n{diag}"
        )
    };
    write_atomic(&path, diag.as_bytes())?;
    (result.patch_path, result.patch_applicable) = (Some(path), applicable);
    if success && !iso.export_patch_only && delivery_tree != base_tree {
        let commit = git_oid(
            &iso.worktree_path,
            rt,
            &[
                "commit-tree",
                &delivery_tree,
                "-p",
                &iso.base,
                "-m",
                &format!("GemLatch task {}", lease.task_id),
            ],
            "create complete scoped delivery commit",
        )
        .await?;
        git_checked(
            &iso.worktree_path,
            rt,
            &[
                "update-ref",
                &format!("refs/gemlatch/deliveries/{}", lease.task_id),
                &commit,
            ],
            "retain delivery commit",
            4096,
        )
        .await?;
        (result.merge_command, result.commit_sha) =
            (Some(format!("git cherry-pick {commit}")), Some(commit));
    }
    pres.cleanup_allowed = true;
    write_secret_atomic(
        &private.join("manifest.json"),
        &serde_json::to_vec_pretty(&pres)?,
    )
}

async fn object_id(cmd: &mut Command, label: &str) -> io::Result<String> {
    let id = checked(cmd, label, 4096).await?.trim().to_owned();
    if !matches!(id.len(), 40 | 64) || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(io::Error::other("Git returned an invalid object ID"));
    }
    Ok(id)
}
async fn capture_tree<S: AsRef<OsStr>>(
    iso: &Isolation,
    rt: &RuntimeState,
    base_ref: &str,
    scope: &[S],
    include_ignored: bool,
) -> io::Result<String> {
    let tmp = tempfile::tempdir()?;
    let index = tmp.path().join("index");
    checked(
        isolation_git(&iso.worktree_path, rt)
            .env("GIT_INDEX_FILE", &index)
            .args(["read-tree", base_ref]),
        "initialize preservation index",
        4096,
    )
    .await?;
    let mut add = isolation_git(&iso.worktree_path, rt);
    add.env("GIT_INDEX_FILE", &index).args(["add", "-A"]);
    if include_ignored {
        add.arg("--force");
    }
    checked(add.args(scope), "capture complete isolated changes", 4096).await?;
    object_id(
        isolation_git(&iso.worktree_path, rt)
            .env("GIT_INDEX_FILE", &index)
            .arg("write-tree"),
        "capture isolated tree",
    )
    .await
}
async fn tree_diff<S: AsRef<OsStr>>(
    iso: &Isolation,
    rt: &RuntimeState,
    tree: &str,
    scope: &[S],
    binary: bool,
) -> io::Result<String> {
    let mut cmd = isolation_git(&iso.worktree_path, rt);
    cmd.args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--full-index",
    ]);
    if binary {
        cmd.arg("--binary");
    }
    checked(
        cmd.args([&iso.base, tree]).args(scope),
        "export complete isolated changes",
        MAX_PATCH_BYTES,
    )
    .await
}
async fn verify_cleanup(lease: &Lease, rt: &RuntimeState) -> io::Result<()> {
    let iso = lease.isolation.as_ref().expect("isolation checked");
    let tree = capture_tree(iso, rt, "HEAD", FULL_SCOPE, true).await?;
    if tree
        == git_oid(
            &iso.worktree_path,
            rt,
            &["rev-parse", &format!("{}^{{tree}}", iso.base)],
            "read cleanup base",
        )
        .await?
    {
        return Ok(());
    }
    let dir = private_directory(lease, rt)?;
    let (mp, pp) = (dir.join("manifest.json"), dir.join("recovery.patch"));
    for p in [&mp, &pp] {
        if !fs::symlink_metadata(p)?.file_type().is_file() {
            return Err(io::Error::other(
                "recovery artifact is not an ordinary file; worktree retained",
            ));
        }
    }
    let (mut mb, mut pb) = (Vec::new(), Vec::new());
    fs::File::open(mp)?
        .take(16 * 1024 + 1)
        .read_to_end(&mut mb)?;
    if mb.len() > 16 * 1024 {
        return Err(io::Error::other("recovery manifest exceeds budget"));
    }
    let m: Preservation = serde_json::from_slice(&mb)?;
    fs::File::open(&pp)?
        .take(MAX_PATCH_BYTES as u64 + 1)
        .read_to_end(&mut pb)?;
    if !m.cleanup_allowed
        || pb.len() > MAX_PATCH_BYTES
        || m.task_id != lease.task_id
        || m.base != iso.base
        || m.tree != tree
        || m.patch_sha256 != sha256_hex(&pb)
    {
        return Err(io::Error::other(
            "recovery artifact no longer matches worktree; worktree retained",
        ));
    }
    Ok(())
}

pub async fn try_auto_merge(lease: &Lease, rt: &RuntimeState, result: &mut IsolationResult) {
    let (Some(iso), Some(commit)) = (&lease.isolation, result.commit_sha.clone()) else {
        return;
    };
    if !iso.auto_merge {
        return;
    }
    let status_out = match checked(
        isolation_git(&iso.repo_root, rt).args([
            "status",
            "--porcelain",
            "--",
            ".",
            ":!.gemlatch",
            ":!.mcp-trash",
        ]),
        "check original workspace cleanliness for auto-merge",
        16 * 1024,
    )
    .await
    {
        Ok(out) => out,
        Err(e) => {
            (result.merged, result.merge_error) =
                (Some(false), Some(format!("auto-merge skipped: {e}")));
            return;
        }
    };
    if !status_out.trim().is_empty() {
        (result.merged, result.merge_error) = (
            Some(false),
            Some("original workspace has uncommitted changes; merge_command retained".into()),
        );
        return;
    }
    match checked(
        isolation_git(&iso.repo_root, rt).args(["cherry-pick", &commit]),
        "auto-merge delivery commit",
        16 * 1024,
    )
    .await
    {
        Ok(_) => {
            (result.merged, result.merge_command, result.merge_error) = (Some(true), None, None)
        }
        Err(_) => {
            let _ = checked(
                isolation_git(&iso.repo_root, rt).args(["cherry-pick", "--abort"]),
                "abort conflicting auto-merge",
                8 * 1024,
            )
            .await;
            (result.merged, result.merge_error) = (
                Some(false),
                Some("auto-merge hit conflicts and was aborted; merge_command retained".into()),
            );
        }
    }
}

pub async fn remove(lease: &Lease, rt: &RuntimeState) -> io::Result<()> {
    let Some(iso) = &lease.isolation else {
        return Ok(());
    };
    if iso.worktree_path.exists() {
        if fs::canonicalize(&iso.worktree_path)? != iso.worktree_path {
            return Err(io::Error::other("refusing to remove a relocated worktree"));
        }
        verify_cleanup(lease, rt).await?;
        let mut last = None;
        for delay in [0, 100, 300, 800] {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            match checked(
                isolation_git(&iso.repo_root, rt)
                    .args(["worktree", "remove", "--force", "--"])
                    .arg(strip_verbatim_prefix(&iso.worktree_path)),
                "remove isolation worktree",
                16 * 1024,
            )
            .await
            {
                Ok(_) => {
                    last = None;
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        if let Some(err) = last {
            return Err(err);
        }
    }
    git_checked(
        &iso.repo_root,
        rt,
        &["worktree", "prune"],
        "prune isolation worktree registration",
        16 * 1024,
    )
    .await?;
    if let Some(parent) = iso.worktree_path.parent()
        && let Ok(cache) = cache_dir()
        && parent
            .parent()
            .is_some_and(|p| comparable_path(p) == comparable_path(&cache))
    {
        let _ = fs::remove_dir(parent);
    }
    Ok(())
}

async fn checked(cmd: &mut Command, label: &str, limit: usize) -> io::Result<String> {
    let res = run_with_capture(
        std::mem::replace(cmd, Command::new("git")),
        30_000,
        limit,
        CaptureMode::Prefix,
        CancellationToken::new(),
    )
    .await?;
    if res.exit_code != Some(0) || res.timed_out || res.cancelled || res.stdout_truncated {
        return Err(io::Error::other(format!(
            "{label} failed (exit {:?}, timed out {}, truncated {})",
            res.exit_code, res.timed_out, res.stdout_truncated
        )));
    }
    Ok(res.stdout)
}

#[cfg(test)]
mod auto_merge_tests {
    use super::*;
    fn run_git(dir: &Path, args: &[&str]) {
        let mut c = std::process::Command::new("git");
        crate::process::apply_hidden_windows_flags(&mut c)
            .current_dir(dir)
            .args(args);
        assert!(c.status().unwrap().success());
    }
    fn init_repo(dir: &Path) {
        run_git(dir, &["init", "-q"]);
        run_git(dir, &["config", "user.name", "Test"]);
        run_git(dir, &["config", "user.email", "test@local"]);
        run_git(dir, &["config", "core.autocrlf", "false"]);
        fs::write(dir.join("file.txt"), "base\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "initial"]);
    }
    #[tokio::test]
    async fn auto_merge_applies_on_clean_repo_and_degrades_on_dirty_or_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        let rt = RuntimeState::open(tmp.path(), 19001).unwrap();
        let req = ManagedTaskRequest {
            isolate: true,
            auto_merge: true,
            ..Default::default()
        };
        let l1 = prepare(&repo, "t_1001_0001", &req).await.unwrap();
        create(&l1, &rt).await.unwrap();
        fs::write(l1.active_root.join("file.txt"), "base\nfrom-worker\n").unwrap();
        let mut r1 = collect(&l1, &rt, true, &Redactor::default())
            .await
            .unwrap()
            .unwrap();
        try_auto_merge(&l1, &rt, &mut r1).await;
        assert_eq!(r1.merged, Some(true));
        assert!(r1.merge_command.is_none() && r1.merge_error.is_none());
        assert_eq!(
            fs::read_to_string(repo.join("file.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "base\nfrom-worker\n"
        );
        remove(&l1, &rt).await.unwrap();
        let l2 = prepare(&repo, "t_1002_0002", &req).await.unwrap();
        create(&l2, &rt).await.unwrap();
        fs::write(l2.active_root.join("extra.txt"), "new-file\n").unwrap();
        let mut r2 = collect(&l2, &rt, true, &Redactor::default())
            .await
            .unwrap()
            .unwrap();
        fs::write(repo.join("file.txt"), "dirty-uncommitted\n").unwrap();
        try_auto_merge(&l2, &rt, &mut r2).await;
        assert_eq!(r2.merged, Some(false));
        assert!(
            r2.merge_command.is_some()
                && r2.merge_error.is_some()
                && !repo.join("extra.txt").exists()
        );
        remove(&l2, &rt).await.unwrap();
        run_git(&repo, &["checkout", "--", "file.txt"]);
        let l3 = prepare(&repo, "t_1003_0003", &req).await.unwrap();
        create(&l3, &rt).await.unwrap();
        fs::write(l3.active_root.join("file.txt"), "worker-conflict\n").unwrap();
        let mut r3 = collect(&l3, &rt, true, &Redactor::default())
            .await
            .unwrap()
            .unwrap();
        fs::write(repo.join("file.txt"), "main-conflict\n").unwrap();
        run_git(&repo, &["add", "file.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "main change"]);
        try_auto_merge(&l3, &rt, &mut r3).await;
        assert_eq!(r3.merged, Some(false));
        assert!(r3.merge_command.is_some() && r3.merge_error.is_some());
        remove(&l3, &rt).await.unwrap();
    }

    #[tokio::test]
    async fn gc_orphan_worktrees_scopes_cleanup_to_own_repo_bucket() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        let cache = tmp.path().join("worktrees");
        let repo_root = fs::canonicalize(&repo).unwrap();
        let own_hash = sha256_hex(repo_root.as_os_str().as_encoded_bytes());
        let own_bucket = cache.join(&own_hash[..16]);
        let own_active = own_bucket.join("t_active");
        let own_orphan = own_bucket.join("t_orphan");
        let other_bucket = cache.join("0000000000000000");
        let other_wt = other_bucket.join("t_other_repo");
        for dir in [&own_active, &own_orphan, &other_wt] {
            fs::create_dir_all(dir).unwrap();
        }
        let removed = gc_orphan_worktrees_in(&cache, Some(&own_active), Some(&repo)).await;
        assert_eq!(removed, 1);
        assert!(own_active.is_dir());
        assert!(!own_orphan.exists());
        assert!(other_wt.is_dir());
    }
}
