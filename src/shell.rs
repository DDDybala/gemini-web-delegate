use crate::{
    process::{self, ProcessResult},
    sandbox::{SandboxError, SandboxPath, strip_verbatim_prefix},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::Deserialize;
use std::{
    io,
    path::{Component, Path, PathBuf},
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
pub const MAX_TIMEOUT_MS: u64 = 300_000;
pub const MAX_ACCEPTANCE_TIMEOUT_MS: u64 = 600_000;
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Shell {
    #[serde(rename = "powershell", alias = "power_shell", alias = "PowerShell")]
    PowerShell,
    #[serde(alias = "Cmd", alias = "CMD")]
    Cmd,
    #[serde(alias = "Sh", alias = "SH")]
    Sh,
}
impl Default for Shell {
    fn default() -> Self {
        Self::platform_default()
    }
}
impl Shell {
    pub fn platform_default() -> Self {
        #[cfg(windows)]
        {
            Self::PowerShell
        }
        #[cfg(not(windows))]
        {
            Self::Sh
        }
    }
}

pub async fn execute(
    root: &Path,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: Option<u64>,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    execute_with_sandbox(
        &SandboxPath::new(root).map_err(sandbox_error)?,
        command,
        subpath,
        shell,
        timeout_ms,
        cancel,
    )
    .await
}
pub async fn execute_with_sandbox(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: Option<u64>,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    execute_configured(
        sandbox,
        command,
        subpath,
        shell,
        (timeout_ms, MAX_TIMEOUT_MS),
        cancel,
        None,
    )
    .await
}
pub async fn execute_with_sandbox_limit(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: u64,
    max_timeout_ms: u64,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    execute_configured(
        sandbox,
        command,
        subpath,
        shell,
        (Some(timeout_ms), max_timeout_ms),
        cancel,
        None,
    )
    .await
}
pub(crate) async fn execute_configured(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    (timeout_ms, max_ms): (Option<u64>, u64),
    cancel: CancellationToken,
    cargo_target_dir: Option<&Path>,
) -> io::Result<ProcessResult> {
    let timeout_ms = validate_arguments_with_limit(command, timeout_ms, max_ms)?;
    let cwd = resolve_cwd_with_sandbox(sandbox, subpath)?;
    let mut inv = build_command(command, shell)?;
    inv.current_dir(strip_verbatim_prefix(cwd));
    if let Some(p) = cargo_target_dir {
        inv.env("CARGO_TARGET_DIR", strip_verbatim_prefix(p));
    }
    process::run(inv, timeout_ms, MAX_OUTPUT_BYTES, cancel).await
}

fn validate_arguments_with_limit(
    command: &str,
    timeout_ms: Option<u64>,
    max_ms: u64,
) -> io::Result<u64> {
    if command.trim().is_empty() {
        return Err(invalid("command must not be empty"));
    }
    if command.contains('\0') {
        return Err(invalid("command must not contain NUL"));
    }
    let ms = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    if ms == 0 {
        return Err(invalid("timeout_ms must be positive"));
    }
    Ok(ms.min(max_ms))
}

pub(crate) fn resolve_cwd_with_sandbox(
    sandbox: &SandboxPath,
    subpath: Option<&str>,
) -> io::Result<PathBuf> {
    let rel = subpath.unwrap_or(".");
    if sandbox.is_unrestricted() {
        if rel.is_empty() || rel.contains('\0') {
            return Err(invalid("subpath must not be empty or contain NUL"));
        }
    } else {
        validate_relative_subpath(rel)?;
    }
    let cwd = sandbox
        .resolve_existing_in_root(rel)
        .map_err(sandbox_error)?;
    if !cwd.is_dir() {
        return Err(invalid("subpath must name an existing directory"));
    }
    Ok(cwd)
}

fn validate_relative_subpath(subpath: &str) -> io::Result<()> {
    if subpath.is_empty()
        || subpath.contains('\0')
        || subpath.contains(':')
        || subpath.starts_with(['/', '\\'])
        || subpath.split(['/', '\\']).any(|p| p == "..")
        || Path::new(subpath).components().any(|c| {
            matches!(
                c,
                Component::Prefix(_) | Component::RootDir | Component::ParentDir
            )
        })
    {
        return Err(invalid(
            "subpath must be a safe relative path without parent traversal",
        ));
    }
    Ok(())
}

fn build_command(command: &str, shell: Shell) -> io::Result<Command> {
    let mut inv = match shell {
        Shell::PowerShell => {
            let mut c = Command::new(process::resolve_toolchain_program(if cfg!(windows) {
                "powershell.exe"
            } else {
                "pwsh"
            }));
            let cp = if cfg!(windows) {
                "chcp 65001 > $null;\n"
            } else {
                ""
            };
            let script = format!(
                "$OutputEncoding = [Console]::InputEncoding = [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false);\n{cp}{command}"
            );
            let utf16le: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
            c.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &STANDARD.encode(utf16le),
            ]);
            c
        }
        Shell::Cmd => cmd_command(command)?,
        Shell::Sh => {
            let mut c = Command::new(process::resolve_toolchain_program("sh"));
            c.args(["-c", command]);
            c
        }
    };
    process::augment_toolchain_env(&mut inv);
    Ok(inv)
}

#[cfg(windows)]
fn cmd_command(command: &str) -> io::Result<Command> {
    let cmd_exe = process::resolve_toolchain_program("cmd.exe");
    let mut c = Command::new(&cmd_exe);
    c.env("GEMLATCH_CMD", command)
        .args(["/D", "/V:ON", "/S", "/C"])
        .raw_arg(format!(
            "\"chcp 65001>nul 2>nul & \"{cmd_exe}\" /D /S /C \"!GEMLATCH_CMD!\"\""
        ));
    Ok(c)
}
#[cfg(not(windows))]
fn cmd_command(_: &str) -> io::Result<Command> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cmd is only supported on Windows",
    ))
}
fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}
fn sandbox_error(err: SandboxError) -> io::Error {
    match err {
        SandboxError::Io(e) => e,
        o => io::Error::new(io::ErrorKind::InvalidInput, o),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn resolve_cwd(root: &Path, subpath: Option<&str>) -> io::Result<PathBuf> {
        resolve_cwd_with_sandbox(&SandboxPath::new(root).map_err(sandbox_error)?, subpath)
    }
    #[test]
    fn validates_commands_and_timeout_defaults_and_cap() {
        for cmd in ["", " \r\n\t", "hello\0world"] {
            assert_eq!(
                validate_arguments_with_limit(cmd, None, MAX_TIMEOUT_MS)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            validate_arguments_with_limit("echo hi", None, MAX_TIMEOUT_MS).unwrap(),
            60_000
        );
        assert_eq!(
            validate_arguments_with_limit("echo hi", Some(u64::MAX), MAX_TIMEOUT_MS).unwrap(),
            300_000
        );
        assert!(validate_arguments_with_limit("echo hi", Some(0), MAX_TIMEOUT_MS).is_err());
        assert_eq!(
            validate_arguments_with_limit("echo hi", Some(1), MAX_TIMEOUT_MS).unwrap(),
            1
        );
    }
    #[test]
    fn rejects_absolute_drive_unc_ads_and_both_traversal_styles() {
        for p in [
            "",
            "/tmp",
            "\\tmp",
            "C:\\temp",
            "C:temp",
            "\\\\server\\share",
            "\\\\?\\C:\\temp",
            "..",
            "a/../b",
            "a\\..\\b",
            "a:stream",
            "a\0b",
        ] {
            assert!(validate_relative_subpath(p).is_err(), "accepted {p:?}");
        }
        for p in [".", "a", "a/b", "资料/子目录", "a\\b", "./a"] {
            assert!(validate_relative_subpath(p).is_ok(), "rejected {p:?}");
        }
    }
    #[test]
    fn cwd_requires_existing_in_root_directory() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("资料")).unwrap();
        std::fs::write(root.path().join("file"), "test").unwrap();
        assert_eq!(
            resolve_cwd(root.path(), None).unwrap(),
            std::fs::canonicalize(root.path()).unwrap()
        );
        assert!(
            resolve_cwd(root.path(), Some("资料"))
                .unwrap()
                .ends_with("资料")
        );
        for bad in [Some("missing"), Some("file"), root.path().to_str()] {
            assert!(resolve_cwd(root.path(), bad).is_err());
        }
    }
    #[cfg(unix)]
    #[test]
    fn cwd_rejects_symlink_escape() {
        let (root, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::os::unix::fs::symlink(out.path(), root.path().join("escape")).unwrap();
        assert!(resolve_cwd(root.path(), Some("escape")).is_err());
    }
    #[cfg(windows)]
    #[test]
    fn cwd_rejects_junction_escape() {
        let (root, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let j = root.path().join("escape");
        let o = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&j)
            .arg(out.path())
            .output()
            .unwrap();
        assert!(o.status.success());
        let res = resolve_cwd(root.path(), Some("escape"));
        let _ = std::fs::remove_dir(&j);
        assert!(res.is_err());
    }
    #[test]
    fn powershell_argument_is_utf16le_base64_with_encoding_prelude() {
        let cmd = build_command("Write-Output '中文🙂'", Shell::PowerShell).unwrap();
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert_eq!(
            &args[..4],
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand"
            ]
        );
        let bytes = STANDARD.decode(args[4]).unwrap();
        let decoded = String::from_utf16(
            &bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| u16::from_le_bytes(*p))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(
            decoded.contains("[Console]::InputEncoding = [Console]::OutputEncoding")
                && decoded.contains("$OutputEncoding")
                && decoded.ends_with("Write-Output '中文🙂'")
                && decoded.contains("chcp 65001") == cfg!(windows)
        );
    }
    #[test]
    fn shell_deserialization_and_schema() {
        assert_eq!(Shell::default(), Shell::platform_default());
        assert_eq!(
            serde_json::from_str::<Shell>("\"powershell\"").unwrap(),
            Shell::PowerShell
        );
        assert_eq!(
            serde_json::from_str::<Shell>("\"cmd\"").unwrap(),
            Shell::Cmd
        );
        assert_eq!(serde_json::from_str::<Shell>("\"sh\"").unwrap(), Shell::Sh);
        assert!(serde_json::from_str::<Shell>("\"bash\"").is_err());
        let s = serde_json::to_string(&schemars::schema_for!(Shell)).unwrap();
        assert!(s.contains("powershell") && s.contains("cmd") && s.contains("sh"));
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn cmd_outputs_utf8_even_after_cp437() {
        let root = tempfile::tempdir().unwrap();
        let res = execute(
            root.path(),
            "echo 中文正常",
            None,
            Shell::Cmd,
            Some(5000),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(res.exit_code, Some(0), "{res:?}");
        assert_eq!(res.stdout.trim(), "中文正常", "{res:?}");
        // UTF-8 for "中文正常\r\n" is 14 bytes (4*3 + 2), whereas GBK is 10 bytes and CP437 "????\r\n" is 6 bytes.
        assert_eq!(res.stdout_total_bytes, 14, "{res:?}");
    }
    #[cfg(not(windows))]
    #[test]
    fn cmd_is_explicitly_unsupported() {
        assert_eq!(
            build_command("echo test", Shell::Cmd).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}
