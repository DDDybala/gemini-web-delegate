use super::AppResult;
use clap::{Args, Parser, Subcommand, ValueEnum};
use gemlatch::{
    delegate::MAX_COMPACT_REPORT_BYTES,
    setup_agent::SetupTargetAgent,
    task_bus::{DEFAULT_ACCEPTANCE_TIMEOUT_SEC, DEFAULT_MAX_ACCEPTANCE_RETRIES, TaskTemplate},
};
use std::{fs, io, path::PathBuf};

#[derive(Parser)]
#[command(
    about = "Turn Gemini Web into a local Coding Agent & Antigravity Subagent",
    version,
    subcommand_negates_reqs = true
)]
pub(super) struct Cli {
    #[command(subcommand)]
    pub(super) command: Option<Commands>,
    #[arg(long, value_parser = parse_root)]
    pub(super) root: Option<PathBuf>,
    #[arg(long, default_value = "127.0.0.1")]
    pub(super) host: String,
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    #[arg(long)]
    pub(super) allowlist: Option<PathBuf>,
    #[arg(long)]
    pub(super) key_file: Option<PathBuf>,
    #[arg(long)]
    pub(super) enable_shell_exec: bool,
    #[arg(long)]
    pub(super) enable_delegate: bool,
    #[arg(long)]
    pub(super) enable_async_jobs: bool,
    #[arg(long)]
    pub(super) oauth_dir: Option<PathBuf>,
    #[arg(long)]
    pub(super) public_host: Option<String>,
    #[arg(long)]
    pub(super) unrestricted_fs: bool,
    #[arg(long = "read-root", value_name = "DIR_OR_ALIAS_EQ_DIR")]
    pub(super) read_roots: Vec<String>,
    #[arg(long)]
    pub(super) allow_broad_read_root: bool,
    #[arg(long)]
    pub(super) no_redact: bool,
    #[arg(long)]
    pub(super) rotate_key: bool,
}

pub(super) fn parse_read_root_arg(raw: &str) -> Result<gemlatch::sandbox::ReadRootSpec, String> {
    if raw.is_empty() {
        return Err("--read-root value cannot be empty".into());
    }
    if let Some(eq) = raw.find('=')
        && raw.find(['/', '\\']).is_none_or(|sep| eq < sep)
    {
        let (alias, dir) = (&raw[..eq], &raw[eq + 1..]);
        if alias.is_empty() || dir.is_empty() {
            return Err(format!("invalid --read-root '{raw}': expected alias=DIR"));
        }
        return Ok(gemlatch::sandbox::ReadRootSpec {
            alias: Some(alias.to_owned()),
            path: PathBuf::from(dir),
        });
    }
    Ok(gemlatch::sandbox::ReadRootSpec {
        alias: None,
        path: PathBuf::from(raw),
    })
}

#[derive(Subcommand)]
pub(super) enum Commands {
    Delegate(Box<DelegateArgs>),
    Wait {
        task_id: String,
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=86400))]
        timeout: u64,
        #[arg(long, value_enum, default_value_t = CliFormat::Json)]
        format: CliFormat,
    },
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    Doctor(DoctorArgs),
    EnsureReady(EnsureReadyArgs),
    McpStdio(McpStdioArgs),
    SetupAgent(SetupAgentArgs),
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
}

#[derive(Subcommand)]
pub(super) enum DaemonAction {
    Install {
        #[arg(long, default_value_t = 18020)]
        port: u16,
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
    },
    Uninstall {
        #[arg(long, default_value_t = 18020)]
        port: u16,
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
    },
}

#[derive(Args)]
pub(super) struct McpStdioArgs {
    #[arg(long, default_value_t = 18020)]
    pub(super) port: u16,
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    #[arg(long, default_value = "agy")]
    pub(super) mention: String,
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    #[arg(long = "web-model", default_value = "Neon,Hydrogen")]
    pub(super) web_models: Vec<String>,
    #[arg(long, default_value = "high")]
    pub(super) thinking: String,
    #[arg(long)]
    pub(super) auto_approve_safe_tools: bool,
}

#[derive(Args)]
pub(super) struct SetupAgentArgs {
    #[arg(long, value_enum, default_value_t = SetupTargetAgent::All)]
    pub(super) agent: SetupTargetAgent,
    #[arg(long, default_value_t = 18020)]
    pub(super) port: u16,
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    #[arg(long, default_value = "agy")]
    pub(super) mention: String,
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    #[arg(long, default_value = "Neon,Hydrogen")]
    pub(super) web_model: String,
    #[arg(long, default_value = "high")]
    pub(super) thinking: String,
    #[arg(long)]
    pub(super) dry_run: bool,
    #[arg(long, default_value_t = true, num_args = 0..=1, default_missing_value = "true")]
    pub(super) sync_rules: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum DoctorCliFormat {
    Text,
    Json,
}
#[derive(Clone, Copy, ValueEnum)]
pub(super) enum CliFormat {
    Json,
    Markdown,
}

#[derive(Args)]
pub(super) struct DoctorArgs {
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = DoctorCliFormat::Text)]
    pub(super) format: DoctorCliFormat,
    #[arg(long)]
    pub(super) skip_cdp: bool,
    #[arg(long)]
    pub(super) oauth_dir: Option<PathBuf>,
    #[arg(long)]
    pub(super) public_host: Option<String>,
    #[arg(long)]
    pub(super) fix: bool,
}

#[derive(Args)]
pub(super) struct EnsureReadyArgs {
    #[arg(long, default_value_t = 18020)]
    pub(super) port: u16,
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    #[arg(long)]
    pub(super) workspace: Option<PathBuf>,
    #[arg(long)]
    pub(super) public_host: Option<String>,
    #[arg(long, value_enum, default_value_t = DoctorCliFormat::Json)]
    pub(super) format: DoctorCliFormat,
}

#[derive(Subcommand)]
pub(super) enum WorkspaceAction {
    Get {
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
    Set {
        path: PathBuf,
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
}

#[derive(Args)]
pub(super) struct DelegateArgs {
    #[arg(long, conflicts_with = "prompt")]
    pub(super) task_file: Option<PathBuf>,
    #[arg(long, conflicts_with = "task_file")]
    pub(super) prompt: Option<String>,
    #[arg(long = "constraint")]
    pub(super) constraints: Vec<String>,
    #[arg(long = "acceptance")]
    pub(super) acceptance_commands: Vec<String>,
    #[arg(long = "acceptance-note")]
    pub(super) acceptance_criteria: Vec<String>,
    #[arg(long)]
    pub(super) acceptance_cwd: Option<String>,
    #[arg(long, default_value_t = DEFAULT_ACCEPTANCE_TIMEOUT_SEC)]
    pub(super) acceptance_timeout_sec: u64,
    #[arg(long, default_value_t = DEFAULT_MAX_ACCEPTANCE_RETRIES)]
    pub(super) max_acceptance_retries: u32,
    #[arg(long, value_enum)]
    pub(super) template: Option<TaskTemplate>,
    #[arg(long = "context-file")]
    pub(super) context_files: Vec<String>,
    #[arg(long = "attach", value_name = "FILE")]
    pub(super) attachments: Vec<String>,
    #[arg(long)]
    pub(super) attach_any: bool,
    #[arg(long)]
    pub(super) isolate: bool,
    #[arg(long, requires = "isolate")]
    pub(super) base_ref: Option<String>,
    #[arg(long, requires = "isolate")]
    pub(super) export_patch_only: bool,
    #[arg(long, requires = "isolate")]
    pub(super) share_cargo_target: bool,
    #[arg(long)]
    pub(super) detach: bool,
    #[arg(long = "allow-write")]
    pub(super) allowed_write_globs: Vec<String>,
    #[arg(long = "forbid-write")]
    pub(super) forbidden_paths: Vec<String>,
    #[arg(long)]
    pub(super) review_feedback: Option<String>,
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    #[arg(long)]
    pub(super) mention: Option<String>,
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    #[arg(long = "web-model")]
    pub(super) web_models: Vec<String>,
    #[arg(long)]
    pub(super) thinking: Option<String>,
    #[arg(long)]
    pub(super) auto_approve_safe_tools: bool,
    #[arg(long)]
    pub(super) no_pool: bool,
    #[arg(long, conflicts_with = "continue_chat")]
    pub(super) new_chat: bool,
    #[arg(long = "continue", conflicts_with = "new_chat")]
    pub(super) continue_chat: bool,
    #[arg(long)]
    pub(super) force: bool,
    #[arg(long, default_value_t = 600)]
    pub(super) timeout_sec: u64,
    #[arg(long, default_value_t = 180)]
    pub(super) approval_timeout_sec: u64,
    #[arg(long)]
    pub(super) no_nudge: bool,
    #[arg(long)]
    pub(super) allow_text_sentinel: bool,
    #[arg(long, value_enum, default_value_t = CliFormat::Json)]
    pub(super) format: CliFormat,
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
    #[arg(long)]
    pub(super) workspace: Option<PathBuf>,
    #[arg(long)]
    pub(super) report_path: Option<PathBuf>,
    #[arg(long, default_value_t = MAX_COMPACT_REPORT_BYTES)]
    pub(super) max_stdout_bytes: usize,
    #[arg(long)]
    pub(super) auto_bootstrap: bool,
}

#[derive(Subcommand)]
pub(super) enum TaskAction {
    ProbeCdp {
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
        #[arg(long)]
        selectors: Option<PathBuf>,
    },
    Status {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        task_id: Option<String>,
    },
    Cancel {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        task_id: String,
        #[arg(long)]
        abort_inflight: bool,
    },
    Submit {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, conflicts_with = "prompt")]
        task_file: Option<PathBuf>,
        #[arg(long, conflicts_with = "task_file")]
        prompt: Option<String>,
        #[arg(long = "constraint")]
        constraints: Vec<String>,
        #[arg(long = "acceptance")]
        acceptance_commands: Vec<String>,
        #[arg(long = "acceptance-note")]
        acceptance_criteria: Vec<String>,
        #[arg(long)]
        acceptance_cwd: Option<String>,
        #[arg(long, default_value_t = DEFAULT_ACCEPTANCE_TIMEOUT_SEC)]
        acceptance_timeout_sec: u64,
        #[arg(long, default_value_t = DEFAULT_MAX_ACCEPTANCE_RETRIES)]
        max_acceptance_retries: u32,
        #[arg(long, value_enum)]
        template: Option<TaskTemplate>,
        #[arg(long = "context-file")]
        context_files: Vec<String>,
        #[arg(long)]
        review_feedback: Option<String>,
        #[arg(long)]
        force: bool,
    },
}

fn parse_root(value: &str) -> Result<PathBuf, std::convert::Infallible> {
    Ok(PathBuf::from(value))
}
pub(super) fn resolve_prompt(
    task_file: Option<PathBuf>,
    prompt: Option<String>,
) -> AppResult<String> {
    if let Some(p) = task_file {
        return Ok(fs::read_to_string(p)?);
    }
    prompt.ok_or_else(|| io::Error::other("either --task-file or --prompt must be provided").into())
}
