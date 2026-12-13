use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regex::Regex;
use serde::Deserialize;
use thiserror::Error;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::process::{Capture, CaptureMode, run_with_capture};
use crate::redact::{RedactionConfig, Redactor};
use crate::sandbox::{ReadRootSpec, SandboxError, SandboxPath, strip_verbatim_prefix};
use crate::write_fence::WriteFence;

pub const MAX_EXEC_TIMEOUT_MS: u64 = 18_000;
const EXEC_CAPTURE_BYTES: usize = 16 * 1024;

#[derive(Debug, Error)]
pub enum ExecError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error("invalid allowlist: {0}")]
    InvalidConfig(String),
    #[error("unknown preset: {0}")]
    UnknownPreset(String),
    #[error("execution rejected: {0}")]
    Rejected(String),
    #[error(
        "allowlist {0} is inside --root; the model could edit it, so keep it outside the exposed workspace"
    )]
    AllowlistInsideRoot(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowlistConfig {
    #[serde(default = "default_timeout")]
    max_timeout_ms: u64,
    #[serde(default = "default_response_bytes")]
    max_response_bytes: usize,
    #[serde(default)]
    allow_shell_exec: bool,
    #[serde(default)]
    enable_delegate: bool,
    #[serde(default)]
    enable_async_jobs: bool,
    #[serde(default)]
    allow_unrestricted_fs: bool,
    #[serde(default, rename = "allow_read_image")]
    _allow_read_image: bool,
    #[serde(default, deserialize_with = "deserialize_extra_read_roots")]
    extra_read_roots: Vec<ReadRootSpec>,
    #[serde(default)]
    redaction: RedactionConfig,
    #[serde(default)]
    allowed_write_globs: Vec<String>,
    #[serde(default)]
    forbidden_paths: Vec<String>,
    presets: BTreeMap<String, PresetConfig>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ExtraReadRootsField {
    List(Vec<String>),
    Map(BTreeMap<String, String>),
}

fn deserialize_extra_read_roots<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<ReadRootSpec>, D::Error> {
    Ok(match ExtraReadRootsField::deserialize(d)? {
        ExtraReadRootsField::List(paths) => paths
            .into_iter()
            .map(|p| ReadRootSpec {
                alias: None,
                path: PathBuf::from(p),
            })
            .collect(),
        ExtraReadRootsField::Map(map) => map
            .into_iter()
            .map(|(a, p)| ReadRootSpec {
                alias: Some(a),
                path: PathBuf::from(p),
            })
            .collect(),
    })
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetConfig {
    program: String,
    #[serde(default)]
    fixed_args: Vec<String>,
    #[serde(default)]
    default_args: Vec<String>,
    allow_extra_args: Option<bool>,
    #[serde(default)]
    allowed_subcommands: Vec<String>,
    allowed_arg_pattern: Option<String>,
    #[serde(default)]
    read_only: bool,
}

#[derive(Clone, Debug)]
struct Preset {
    config: PresetConfig,
    arg_pattern: Option<Regex>,
}

#[derive(Clone, Debug)]
pub struct AllowlistExecutor {
    sandbox: SandboxPath,
    presets: BTreeMap<String, Preset>,
    max_timeout_ms: u64,
    max_response_bytes: usize,
    allow_shell_exec: bool,
    enable_delegate: bool,
    enable_async_jobs: bool,
    allow_unrestricted_fs: bool,
    extra_read_roots: Vec<ReadRootSpec>,
    redaction: RedactionConfig,
    redactor: Arc<Redactor>,
    write_fence: WriteFence,
    cargo_target_dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecStatus {
    Pass,
    Fail,
    Cancelled,
    TimedOut,
}

#[derive(Clone, Debug)]
pub struct PreparedCommand {
    pub program: String,
    pub args: Vec<String>,
    pub workdir: PathBuf,
    pub cargo_target_dir: Option<PathBuf>,
}

impl PreparedCommand {
    pub fn to_tokio_command(&self) -> Command {
        let mut cmd = Command::new(crate::process::resolve_toolchain_program(&self.program));
        cmd.args(&self.args)
            .current_dir(strip_verbatim_prefix(&self.workdir))
            .env("GIT_PAGER", "")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("CARGO_TERM_COLOR", "never");
        crate::process::augment_toolchain_env(&mut cmd);
        if let Some(target) = &self.cargo_target_dir {
            cmd.env("CARGO_TARGET_DIR", strip_verbatim_prefix(target));
        }
        cmd
    }
}

#[derive(Clone, Debug)]
pub struct ExecResult {
    pub status: ExecStatus,
    pub exit_code: Option<i32>,
    pub output: String,
    pub redacted: usize,
    pub elapsed_ms: u128,
}
impl ExecResult {
    pub fn passed(&self) -> bool {
        self.status == ExecStatus::Pass
    }
    pub fn render(&self) -> String {
        format!(
            "status: {:?}; exit_code: {:?}; elapsed_ms: {}\n{}",
            self.status, self.exit_code, self.elapsed_ms, self.output
        )
    }
}

fn default_timeout() -> u64 {
    MAX_EXEC_TIMEOUT_MS
}
fn default_response_bytes() -> usize {
    crate::tools::TOOL_RESPONSE_BYTES
}

impl AllowlistExecutor {
    pub fn ensure_outside_root(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
    ) -> Result<(), ExecError> {
        let (root, config) = (fs::canonicalize(root)?, fs::canonicalize(config_path)?);
        if config.starts_with(&root) {
            return Err(ExecError::AllowlistInsideRoot(config.display().to_string()));
        }
        Ok(())
    }

    pub fn load(root: impl AsRef<Path>, config_path: impl AsRef<Path>) -> Result<Self, ExecError> {
        Self::load_with_unrestricted(root, config_path, false)
    }

    pub fn load_with_unrestricted(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
        cli_unrestricted: bool,
    ) -> Result<Self, ExecError> {
        let config: AllowlistConfig = toml::from_str(&fs::read_to_string(&config_path)?)
            .map_err(|e| ExecError::InvalidConfig(e.to_string()))?;
        let unrestricted = cli_unrestricted || config.allow_unrestricted_fs;
        if !unrestricted {
            Self::ensure_outside_root(root.as_ref(), config_path.as_ref())?;
        }
        if config.max_timeout_ms == 0 || config.max_response_bytes == 0 || config.presets.is_empty()
        {
            return Err(ExecError::InvalidConfig(
                "positive limits and at least one preset are required".into(),
            ));
        }
        let write_fence = WriteFence::new(config.allowed_write_globs, config.forbidden_paths)
            .map_err(|e| ExecError::InvalidConfig(e.to_string()))?;
        let redactor = Redactor::new(&config.redaction, Some(root.as_ref()))
            .map_err(|e| ExecError::InvalidConfig(e.to_string()))?;
        let mut presets = BTreeMap::new();
        for (name, cfg) in config.presets {
            validate_program(&cfg.program)?;
            for arg in cfg
                .fixed_args
                .iter()
                .chain(&cfg.default_args)
                .chain(&cfg.allowed_subcommands)
            {
                validate_argument(arg)?;
            }
            let arg_pattern = cfg
                .allowed_arg_pattern
                .as_ref()
                .map(|p| {
                    Regex::new(&format!(r"\A(?:{p})\z"))
                        .map_err(|e| ExecError::InvalidConfig(format!("{name}: {e}")))
                })
                .transpose()?;
            let preset = Preset {
                config: cfg,
                arg_pattern,
            };
            if !preset.config.fixed_args.is_empty() || !preset.config.default_args.is_empty() {
                let mut def = preset.config.fixed_args.clone();
                def.extend_from_slice(&preset.config.default_args);
                validate_final_args(&preset, &def)?;
            }
            presets.insert(name, preset);
        }
        Ok(Self {
            sandbox: SandboxPath::new(root)?.with_unrestricted(unrestricted),
            presets,
            max_timeout_ms: config.max_timeout_ms.min(MAX_EXEC_TIMEOUT_MS),
            max_response_bytes: config.max_response_bytes,
            allow_shell_exec: config.allow_shell_exec,
            enable_delegate: config.enable_delegate,
            enable_async_jobs: config.enable_async_jobs,
            allow_unrestricted_fs: config.allow_unrestricted_fs,
            extra_read_roots: config.extra_read_roots,
            redaction: config.redaction,
            redactor: Arc::new(redactor),
            write_fence,
            cargo_target_dir: None,
        })
    }

    pub fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }
    pub fn redaction_config(&self) -> &RedactionConfig {
        &self.redaction
    }
    pub(crate) fn set_redactor(&mut self, redactor: Arc<Redactor>) {
        self.redactor = redactor;
    }
    pub(crate) fn set_cargo_target_dir(&mut self, directory: Option<PathBuf>) {
        self.cargo_target_dir = directory;
    }
    pub fn write_fence(&self) -> WriteFence {
        self.write_fence.clone()
    }
    pub fn allow_shell_exec(&self) -> bool {
        self.allow_shell_exec
    }
    pub fn enable_delegate(&self) -> bool {
        self.enable_delegate
    }
    pub fn enable_async_jobs(&self) -> bool {
        self.enable_async_jobs
    }
    pub fn redactor(&self) -> &Arc<Redactor> {
        &self.redactor
    }
    pub fn allow_unrestricted_fs(&self) -> bool {
        self.allow_unrestricted_fs
    }
    pub fn extra_read_roots(&self) -> &[ReadRootSpec] {
        &self.extra_read_roots
    }

    pub fn prepare_command(
        &self,
        name: &str,
        args: &[String],
        subpath: Option<&str>,
    ) -> Result<PreparedCommand, ExecError> {
        let (preset, final_args) = self.prepare(name, args)?;
        let workdir = match subpath.map(str::trim).filter(|s| !s.is_empty()) {
            Some(rel) => {
                let r = self.sandbox.resolve_existing(rel)?;
                if !r.is_dir() {
                    return Err(ExecError::Rejected(format!(
                        "subpath is not a directory: {rel}"
                    )));
                }
                r
            }
            None => self.sandbox.resolve_existing(".")?,
        };
        Ok(PreparedCommand {
            program: crate::process::resolve_toolchain_program(&preset.program),
            args: final_args,
            workdir,
            cargo_target_dir: self.cargo_target_dir.clone(),
        })
    }

    pub fn validate(&self, preset: &str, args: &[String]) -> Result<(), ExecError> {
        self.prepare(preset, args).map(|_| ())
    }
    pub fn validate_verify(&self, name: &str) -> Result<(), ExecError> {
        self.validate_readonly(name, &[])
    }
    pub fn validate_readonly(&self, name: &str, args: &[String]) -> Result<(), ExecError> {
        let preset = self
            .presets
            .get(name)
            .ok_or_else(|| ExecError::UnknownPreset(name.into()))?;
        if !preset.config.read_only {
            return Err(ExecError::Rejected(format!(
                "preset {name} is not marked read_only"
            )));
        }
        self.validate(name, args)
    }

    pub async fn execute(
        &self,
        name: &str,
        args: &[String],
        timeout_ms: Option<u64>,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        self.execute_with_override(
            name,
            args,
            None,
            timeout_ms
                .unwrap_or(self.max_timeout_ms)
                .min(self.max_timeout_ms),
            cancel_token,
        )
        .await
    }

    pub async fn execute_with_override(
        &self,
        name: &str,
        args: &[String],
        workdir_override: Option<&Path>,
        timeout_ms_override: u64,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let workdir = match workdir_override {
            Some(d) => d.to_path_buf(),
            None => self.sandbox.resolve_existing(".")?,
        };
        let (preset, final_args) = self.prepare(name, args)?;
        if timeout_ms_override == 0 {
            return Err(ExecError::Rejected("timeout_ms must be positive".into()));
        }
        if cancel_token.is_cancelled() {
            return Ok(ExecResult {
                status: ExecStatus::Cancelled,
                exit_code: None,
                output: String::new(),
                redacted: 0,
                elapsed_ms: 0,
            });
        }
        let prepared = PreparedCommand {
            program: crate::process::resolve_toolchain_program(&preset.program),
            args: final_args,
            workdir,
            cargo_target_dir: self.cargo_target_dir.clone(),
        };
        let mut proc_res = run_with_capture(
            prepared.to_tokio_command(),
            timeout_ms_override,
            1024 * 1024,
            CaptureMode::HeadTail,
            cancel_token,
        )
        .await?;
        let redacted = self
            .redactor
            .filter_process(crate::redact::TextKind::Output, &mut proc_res);
        let status = if proc_res.cancelled {
            ExecStatus::Cancelled
        } else if proc_res.timed_out {
            ExecStatus::TimedOut
        } else if proc_res.exit_code == Some(0) {
            ExecStatus::Pass
        } else {
            ExecStatus::Fail
        };
        let mut capture = Capture::new(EXEC_CAPTURE_BYTES, CaptureMode::HeadTail);
        capture.push(proc_res.stdout.as_bytes());
        if !proc_res.stderr.is_empty() {
            if !proc_res.stdout.is_empty() && !proc_res.stdout.ends_with('\n') {
                capture.push(b"\n");
            }
            capture.push(proc_res.stderr.as_bytes());
        }
        let (mut output, omitted) = capture.finish();
        if omitted > 0 {
            output = output.replacen("bytes omitted", "bytes omitted; output truncated", 1);
        }
        Ok(ExecResult {
            status,
            exit_code: proc_res.exit_code,
            output,
            redacted,
            elapsed_ms: u128::from(proc_res.duration_ms),
        })
    }

    fn prepare(
        &self,
        name: &str,
        args: &[String],
    ) -> Result<(&PresetConfig, Vec<String>), ExecError> {
        let preset = self
            .presets
            .get(name)
            .ok_or_else(|| ExecError::UnknownPreset(name.into()))?;
        if !args.is_empty()
            && !preset
                .config
                .allow_extra_args
                .unwrap_or(!preset.config.allowed_subcommands.is_empty())
        {
            return Err(ExecError::Rejected(format!(
                "preset {name} does not allow extra arguments"
            )));
        }
        let mut final_args = preset.config.fixed_args.clone();
        final_args.extend_from_slice(if args.is_empty() {
            &preset.config.default_args
        } else {
            args
        });
        validate_final_args(preset, &final_args)?;
        if program_name(&preset.config.program) == "git"
            && matches!(final_args.first().map(String::as_str), Some("diff" | "log"))
        {
            final_args.splice(1..1, ["--no-ext-diff".into(), "--no-textconv".into()]);
        }
        Ok((&preset.config, final_args))
    }
}

fn program_name(program: &str) -> String {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}

fn validate_program(program: &str) -> Result<(), ExecError> {
    let name = program_name(program);
    const BLOCKED: &[&str] = &[
        "cmd",
        "command.com",
        "powershell",
        "powershell_ise",
        "pwsh",
        "sh",
        "bash",
        "dash",
        "zsh",
        "ksh",
        "fish",
        "csh",
        "tcsh",
        "wsl",
        "env",
        "busybox",
        "nu",
        "sash",
    ];
    if program.trim().is_empty()
        || program != program.trim()
        || program
            .chars()
            .any(|c| c.is_control() || "|&;><$`\"".contains(c))
        || BLOCKED.contains(&name.as_str())
        || [".bat", ".cmd", ".ps1", ".sh"]
            .iter()
            .any(|ext| name.ends_with(ext))
    {
        return Err(ExecError::InvalidConfig(format!(
            "shell/interpreter program is forbidden: {program}"
        )));
    }
    Ok(())
}

fn validate_argument(arg: &str) -> Result<(), ExecError> {
    if arg.chars().any(|c| c.is_control() || "|&;><$`".contains(c)) {
        return Err(ExecError::Rejected(format!("forbidden argument: {arg:?}")));
    }
    Ok(())
}

fn validate_final_args(preset: &Preset, args: &[String]) -> Result<(), ExecError> {
    for arg in args {
        validate_argument(arg)?;
        if preset
            .arg_pattern
            .as_ref()
            .is_some_and(|p| !p.is_match(arg))
        {
            return Err(ExecError::Rejected(format!(
                "argument does not match allowed_arg_pattern: {arg:?}"
            )));
        }
    }
    if !preset.config.allowed_subcommands.is_empty()
        && !args
            .first()
            .is_some_and(|a| preset.config.allowed_subcommands.contains(a))
    {
        return Err(ExecError::Rejected(
            "subcommand is not in allowed_subcommands".into(),
        ));
    }
    if program_name(&preset.config.program) == "git" && preset.config.read_only {
        validate_readonly_git(args)?;
    }
    Ok(())
}

fn validate_readonly_git(args: &[String]) -> Result<(), ExecError> {
    let allowed: &[&str] = match args.first().map(String::as_str) {
        Some("status") => &[
            "--short",
            "-s",
            "--branch",
            "-b",
            "--porcelain",
            "--porcelain=v1",
            "--",
            ".",
        ],
        Some("diff") => &[
            "--stat",
            "--shortstat",
            "--numstat",
            "--name-only",
            "--name-status",
            "--cached",
            "--staged",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            ".",
        ],
        Some("log") => &[
            "--oneline",
            "--stat",
            "--no-decorate",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            ".",
        ],
        Some("branch") => &[
            "--list",
            "-a",
            "--all",
            "-r",
            "--remotes",
            "-v",
            "-vv",
            "--show-current",
        ],
        None => {
            return Err(ExecError::Rejected(
                "git needs a read-only subcommand".into(),
            ));
        }
        _ => {
            return Err(ExecError::Rejected(
                "git subcommand is not read-only".into(),
            ));
        }
    };
    if args[1..].iter().any(|a| !allowed.contains(&a.as_str())) {
        return Err(ExecError::Rejected(
            "git read-only preset rejects mutating or unapproved options/operands".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn config(source: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let path = temp.path().join("allowlist.toml");
        fs::write(&path, source).unwrap();
        (temp, root, path)
    }

    fn sv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn rejects_missing_malformed_and_shell_presets_at_startup() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        assert!(AllowlistExecutor::load(&root, temp.path().join("missing")).is_err());
        for src in [
            "broken = [",
            "[presets.bad]\nprogram='cmd.exe'",
            "[presets.bad]\nprogram='C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe'",
            "[presets.bad]\nprogram='sh'",
            "[presets.bad]\nprogram='test.cmd'",
            "[presets.bad]\nprogram='cargo'\nallowed_arg_pattern='['",
        ] {
            let (_t, r, p) = config(src);
            assert!(AllowlistExecutor::load(&r, p).is_err(), "{src}");
        }
    }

    #[test]
    fn rejects_allowlist_inside_the_sandboxed_root() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("nested")).unwrap();
        let inside = root.join("nested").join("allowlist.toml");
        fs::write(&inside, include_str!("../allowlist.toml")).unwrap();
        assert!(matches!(
            AllowlistExecutor::load(&root, &inside),
            Err(ExecError::AllowlistInsideRoot(_))
        ));
        assert!(AllowlistExecutor::load(root.join("nested").join(".."), &inside).is_err());
        let outside = temp.path().join("allowlist.toml");
        fs::write(&outside, include_str!("../allowlist.toml")).unwrap();
        assert!(AllowlistExecutor::load(&root, &outside).is_ok());
    }

    #[test]
    fn rejects_unknown_presets_subcommands_injection_and_git_mutations() {
        let (_t, root, path) = config(include_str!("../allowlist.toml"));
        let ex = AllowlistExecutor::load(&root, path).unwrap();
        assert!(ex.validate("cmd", &[]).is_err());
        assert!(ex.validate("cargo_check", &sv(&["--help"])).is_err());
        assert!(
            ex.validate("git_readonly", &sv(&["reset", "--hard"]))
                .is_err()
        );
        for bad in [
            "a|b", "a&b", "a;b", ">file", "<file", "$HOME", "`id`", "a\nb", "a/b",
        ] {
            assert!(ex.validate("cargo_test", &sv(&[bad])).is_err(), "{bad}");
        }
        for args in [
            &["branch", "new"][..],
            &["branch", "-D", "main"],
            &["diff", "--output=file"],
            &["diff", "--ext-diff"],
        ] {
            assert!(ex.validate("git_readonly", &sv(args)).is_err());
        }
        assert!(ex.validate("cargo_test", &sv(&["some_test::name"])).is_ok());
        assert!(
            ex.validate("git_readonly", &sv(&["status", "--short"]))
                .is_ok()
        );
        assert!(ex.validate_verify("cargo_check").is_ok());
        assert!(ex.validate_verify("cargo_test").is_err());
    }

    #[test]
    fn shipped_allowlist_is_read_only_and_omits_writable_presets() {
        let (_t, root, path) = config(include_str!("../allowlist.toml"));
        let ex = AllowlistExecutor::load(&root, path).unwrap();
        for name in ["cargo_any", "git_any"] {
            assert!(ex.validate(name, &[]).is_err(), "{name} must not ship");
        }
        for name in ["cargo_check", "git_readonly"] {
            assert!(ex.validate_readonly(name, &[]).is_ok(), "{name}");
        }
        assert!(ex.validate_verify("cargo_test").is_err());
        assert!(ex.validate("cargo_test", &sv(&["some_test::name"])).is_ok());
    }

    #[test]
    fn writable_development_presets_keep_subcommand_and_verifier_boundaries() {
        let (_t, root, path) = config(include_str!("../examples/allowlist.writable.toml"));
        let ex = AllowlistExecutor::load(&root, path).unwrap();
        assert_eq!(ex.max_timeout_ms, 18_000);
        for (name, defaults, cmd) in [
            (
                "cargo_any",
                &["check", "--message-format=short"][..],
                "test",
            ),
            ("git_any", &["status", "--short"][..], "status"),
        ] {
            assert_eq!(ex.prepare(name, &[]).unwrap().1, defaults);
            assert!(ex.validate_verify(name).is_err() && ex.validate_readonly(name, &[]).is_err());
            for bad in [
                "a|b", "a&b", "a;b", ">file", "<file", "$HOME", "`id`", "a\nb",
            ] {
                assert!(ex.validate(name, &sv(&[bad])).is_err());
                assert!(ex.validate(name, &sv(&[cmd, bad])).is_err());
            }
        }
        for cmd in ["build", "check", "clippy", "fmt", "run", "test"] {
            assert!(ex.validate("cargo_any", &sv(&[cmd])).is_ok());
        }
        for args in [
            &["build", "--release"][..],
            &["fmt", "--", "--check"],
            &["clippy", "--", "-D", "warnings"],
            &["test", "--manifest-path", "目录 with spaces/Cargo.toml"],
        ] {
            assert!(ex.validate("cargo_any", &sv(args)).is_ok());
        }
        for cmd in [
            "status",
            "diff",
            "log",
            "show",
            "branch",
            "add",
            "commit",
            "switch",
            "checkout",
            "restore",
            "stash",
            "merge",
            "rebase",
            "rev-parse",
            "ls-files",
            "ls-tree",
            "blame",
            "describe",
            "tag",
        ] {
            assert!(ex.validate("git_any", &sv(&[cmd])).is_ok());
        }
        assert!(
            ex.validate("git_any", &sv(&["commit", "-m", "test message"]))
                .is_ok()
        );
        for cmd in ["install", "publish", "clean", "not-a-command"] {
            assert!(ex.validate("cargo_any", &sv(&[cmd])).is_err());
        }
        for cmd in [
            "push",
            "pull",
            "fetch",
            "reset",
            "clean",
            "config",
            "not-a-command",
        ] {
            assert!(ex.validate("git_any", &sv(&[cmd])).is_err());
        }
        assert!(
            ex.validate("git_any", &sv(&["-C", "..", "status"]))
                .is_err()
        );
        assert!(ex.validate_verify("cargo_any").is_err() && ex.validate_verify("git_any").is_err());
        assert!(ex.validate("cargo_any", &[]).is_ok() && ex.validate("git_any", &[]).is_ok());
    }

    #[test]
    fn git_readonly_defaults_preserve_explicit_commands() {
        let (_t, root, path) = config(include_str!("../allowlist.toml"));
        let ex = AllowlistExecutor::load(&root, path).unwrap();
        assert!(ex.validate_verify("git_readonly").is_ok());
        assert_eq!(
            ex.prepare("git_readonly", &[]).unwrap().1,
            ["status", "--short"]
        );
        for (args, expected) in [
            (&["status", "--short"][..], &["status", "--short"][..]),
            (
                &["diff", "--stat"],
                &["diff", "--no-ext-diff", "--no-textconv", "--stat"],
            ),
            (
                &["log", "--oneline"],
                &["log", "--no-ext-diff", "--no-textconv", "--oneline"],
            ),
            (&["branch", "--list"], &["branch", "--list"]),
        ] {
            assert_eq!(ex.prepare("git_readonly", &sv(args)).unwrap().1, expected);
        }
        assert!(
            ex.validate("git_readonly", &sv(&["status", "& whoami"]))
                .is_err()
        );
    }

    #[test]
    fn default_arguments_are_validated_at_startup() {
        for defaults in [
            "['reset', '--hard']",
            "['branch', '-D', 'main']",
            "['status', '& whoami']",
            "['status', '--output=file']",
        ] {
            let src = format!(
                "[presets.git_readonly]\nprogram='git'\nread_only=true\nallowed_subcommands=['status','diff','branch']\ndefault_args={defaults}\n"
            );
            let (_t, r, p) = config(&src);
            assert!(AllowlistExecutor::load(&r, p).is_err(), "{src}");
        }
        let (_t, r, p) = config(
            "[presets.git]\nprogram='git'\nread_only=true\nallowed_subcommands=['status']\ndefault_args=['status','--short']\nallowed_arg_pattern='status'\n",
        );
        assert!(AllowlistExecutor::load(&r, p).is_err());
    }

    #[test]
    fn defaults_extend_fixed_arguments_but_do_not_authorize_extra_arguments() {
        let (_t, r, p) = config(
            "[presets.check]\nprogram='cargo'\nfixed_args=['check']\ndefault_args=['--message-format=short']\nread_only=true\nallow_extra_args=false\n",
        );
        let ex = AllowlistExecutor::load(&r, p).unwrap();
        assert_eq!(
            ex.prepare("check", &[]).unwrap().1,
            ["check", "--message-format=short"]
        );
        assert!(
            ex.validate("check", &sv(&["--help"])).is_err() && ex.validate_verify("check").is_ok()
        );
    }

    #[test]
    fn subcommand_presets_without_defaults_still_require_arguments() {
        let (_t, r, p) = config(
            "[presets.git]\nprogram='git'\nread_only=true\nallowed_subcommands=['status']\n",
        );
        let ex = AllowlistExecutor::load(&r, p).unwrap();
        assert!(ex.validate_verify("git").is_err() && ex.validate("git", &sv(&["status"])).is_ok());
    }

    #[test]
    fn config_cannot_raise_the_18_second_hard_limit() {
        let (_t, r, p) = config(
            "max_timeout_ms=60000\n[presets.version]\nprogram='rustc'\nfixed_args=['--version']\n",
        );
        assert_eq!(
            AllowlistExecutor::load(&r, p).unwrap().max_timeout_ms,
            18_000
        );
    }

    #[test]
    fn retains_exact_head_and_tail_with_bounded_memory() {
        let mut capture = Capture::new(EXEC_CAPTURE_BYTES, CaptureMode::HeadTail);
        capture.push(&vec![b'A'; 8192]);
        capture.push(&vec![b'B'; 30_000]);
        capture.push(&vec![b'Z'; 8192]);
        let (out, omitted) = capture.finish();
        assert_eq!(omitted, 30_000);
        assert!(
            out.starts_with(&"A".repeat(8192))
                && out.contains("bytes omitted")
                && out.ends_with(&"Z".repeat(8192))
        );
    }

    #[test]
    fn bundled_allowlist_examples_load_cleanly() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "allowlist.toml",
                &["cargo_check", "git_readonly"],
                &["cargo_test"],
            ),
            (
                "examples/allowlist.writable.toml",
                &[],
                &["cargo_any", "git_any"],
            ),
            (
                "examples/allowlist.python.toml",
                &["ruff_check", "mypy_check", "git_readonly"],
                &["pytest_run"],
            ),
            (
                "examples/allowlist.node.toml",
                &["tsc_check", "eslint_check", "git_readonly"],
                &["vitest_run", "npm_test"],
            ),
            (
                "examples/allowlist.go.toml",
                &["go_vet", "git_readonly"],
                &["go_test"],
            ),
        ];
        for (rel, readonly, writable) in cases {
            let ex = AllowlistExecutor::load(&root, manifest_dir.join(rel))
                .unwrap_or_else(|e| panic!("failed to load {rel}: {e}"));
            for p in *readonly {
                assert!(ex.validate_verify(p).is_ok(), "{rel}: {p}");
            }
            for p in *writable {
                assert!(
                    ex.validate_verify(p).is_err() && ex.validate(p, &[]).is_ok(),
                    "{rel}: {p}"
                );
            }
        }
    }

    #[tokio::test]
    async fn execute_strips_verbatim_workdir_and_runs_via_process_supervisor() {
        let (_t, root, path) = config(
            "[presets.rustc_ver]\nprogram='rustc'\nfixed_args=['--version']\nread_only=true\n",
        );
        let ex = AllowlistExecutor::load(&root, path).unwrap();
        let verbatim_root = if cfg!(windows) {
            PathBuf::from(format!(r"\\?\{}", strip_verbatim_prefix(&root).display()))
        } else {
            root.clone()
        };
        let res = ex
            .execute_with_override(
                "rustc_ver",
                &[],
                Some(&verbatim_root),
                5_000,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            res.passed() && res.exit_code == Some(0) && res.output.contains("rustc"),
            "{}",
            res.render()
        );
    }

    #[test]
    fn python_allowlist_blocks_mutating_flags_and_allows_source_paths() {
        let (_t, r, p) = config(include_str!("../examples/allowlist.python.toml"));
        let ex = AllowlistExecutor::load(&r, p).unwrap();
        assert!(ex.validate("ruff_check", &sv(&["--fix"])).is_err());
        assert!(ex.validate("ruff_check", &sv(&["--unsafe-fixes"])).is_err());
        assert!(ex.validate("ruff_check", &sv(&["src/app.py"])).is_ok());
        assert!(
            ex.validate("mypy_check", &sv(&["--install-types"]))
                .is_err()
        );
        assert!(ex.validate("mypy_check", &sv(&["src/app.py"])).is_ok());
    }

    #[test]
    fn allowlist_parses_legacy_read_image_and_extra_read_roots_array_and_table() {
        let base = include_str!("../allowlist.toml");
        let (_t1, r1, p1) = config(&format!(
            "allow_read_image = true\nextra_read_roots = [\"D:/Shots\", \"E:/Refs\"]\n{base}"
        ));
        let ex1 = AllowlistExecutor::load(&r1, p1).unwrap();
        assert_eq!(
            ex1.extra_read_roots(),
            &[
                ReadRootSpec {
                    alias: None,
                    path: PathBuf::from("D:/Shots")
                },
                ReadRootSpec {
                    alias: None,
                    path: PathBuf::from("E:/Refs")
                },
            ]
        );
        let (_t2, r2, p2) = config(&format!(
            "allow_read_image = false\n{base}\n[extra_read_roots]\nshots = \"D:/Shots\"\nrefs = \"E:/Refs\"\n"
        ));
        let ex2 = AllowlistExecutor::load(&r2, p2).unwrap();
        assert_eq!(
            ex2.extra_read_roots(),
            &[
                ReadRootSpec {
                    alias: Some("refs".into()),
                    path: PathBuf::from("E:/Refs")
                },
                ReadRootSpec {
                    alias: Some("shots".into()),
                    path: PathBuf::from("D:/Shots")
                },
            ]
        );
    }

    #[test]
    fn prepared_command_to_tokio_command_applies_cwd_args_and_augmented_path() {
        let (_t, root, path) = config(include_str!("../allowlist.toml"));
        let ex = AllowlistExecutor::load(&root, path).unwrap();
        let prepared = ex.prepare_command("cargo_check", &[], None).unwrap();
        let cmd = prepared.to_tokio_command();
        let std_cmd = cmd.as_std();
        let expected_cwd = strip_verbatim_prefix(&prepared.workdir);
        assert_eq!(std_cmd.get_current_dir(), Some(expected_cwd.as_path()));
        let args: Vec<&std::ffi::OsStr> = std_cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                std::ffi::OsStr::new("check"),
                std::ffi::OsStr::new("--message-format=short")
            ]
        );
        let has_path_env = std_cmd.get_envs().any(|(k, v)| k == "PATH" && v.is_some());
        assert!(
            has_path_env,
            "PreparedCommand::to_tokio_command must inject augmented PATH"
        );
    }
}
