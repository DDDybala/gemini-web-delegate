pub use crate::git_diff::GitDiffArgs;
use crate::{
    async_jobs::AsyncJobManager,
    exec::AllowlistExecutor,
    guard::{ExecutionGuard, HARD_TIMEOUT_MS},
    redact::Redactor,
    sandbox::{ReadRoot, ReadRootSpec, SandboxPath},
    snapshot::SnapshotManager,
    state::WorkspaceLedger,
    task_bus::{ReportStatus, TaskBus},
    write_fence::WriteFence,
};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, model::*, service::RequestContext};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

mod args;
mod exec_delegate;
mod helpers;
mod patch;
mod read;
#[cfg(test)]
mod tests;
pub use args::*;
pub(crate) use helpers::{reject_reserved, reject_reserved_with_mode};
pub(crate) use read::sha256_hex;

pub const TOOL_RESPONSE_BYTES: usize = 96 * 1024;
const MUTATION_RESPONSE_BYTES: usize = 32 * 1024;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const TRUNCATED: &str =
    "\n[output truncated at configured byte limit; narrow the requested range/subpath]";
const EXCLUDED: &[&str] = &[".git", ".mcp-trash", "target", "node_modules"];
type ToolError = Box<dyn std::error::Error + Send + Sync>;
type ToolResult<T> = Result<T, ToolError>;

pub const SERVER_INSTRUCTIONS: &str = "Path-checked workspace MCP (96 KiB read cap). Start with workspace_snapshot/code_outline, then code_search/batch_read (follow BATCH_READ_TRUNCATION ranges). Use git_diff for patches. Batch edits in safe_patch (verify='cargo_check' for Rust; rollback_last undoes snapshots only). scoped_exec runs allowlist presets. shell_exec is unrestricted OS shell (requires approval; inspect exit_code/tail).";
pub const DELEGATE_INSTRUCTIONS: &str = " Delegation active: call get_pending_task first.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolOptions {
    pub allow_shell_exec: bool,
    pub enable_delegate: bool,
    pub enable_async_jobs: bool,
}

pub fn tool_definitions(allow_shell_exec: bool) -> Vec<Tool> {
    tool_definitions_with_options(ToolOptions {
        allow_shell_exec,
        ..Default::default()
    })
}
fn tdef<A: JsonSchema>(name: &'static str, desc: &'static str, ann: ToolAnnotations) -> Tool {
    Tool::new(
        name,
        desc,
        schemars::schema_for!(A)
            .to_value()
            .as_object()
            .expect("schema object")
            .clone(),
    )
    .with_annotations(ann)
}
fn rw<A: JsonSchema>(name: &'static str, desc: &'static str, ro: bool) -> Tool {
    tdef::<A>(
        name,
        desc,
        ToolAnnotations::new().read_only(ro).destructive(!ro),
    )
}

pub fn tool_definitions_with_options(opts: ToolOptions) -> Vec<Tool> {
    static ALL: LazyLock<(Vec<Tool>, Vec<Tool>, Vec<Tool>)> = LazyLock::new(|| {
        (
            vec![
                rw::<WorkspaceSnapshotArgs>(
                    "workspace_snapshot",
                    "Bounded workspace tree, scoped git status/diff, and recent ledger.",
                    true,
                ),
                rw::<CodeOutlineArgs>(
                    "code_outline",
                    "Multi-language top-level symbols (Rust/TS/JS/Python/Go/C#) with line numbers.",
                    true,
                ),
                rw::<CodeSearchArgs>(
                    "code_search",
                    "Regex search across workspace with optional glob/subpath/context (96 KiB cap).",
                    true,
                ),
                rw::<BatchReadArgs>(
                    "batch_read",
                    "Read up to 8 file ranges (1-based). Truncation emits BATCH_READ_TRUNCATION JSON.",
                    true,
                ),
                rw::<GitDiffArgs>(
                    "git_diff",
                    "Unified Git diff by literal relative paths (staged/base_ref/context_lines).",
                    true,
                ),
                rw::<SafePatchArgs>(
                    "safe_patch",
                    "Atomic multi-edit patch (or create=true) with snapshot + optional verify='cargo_check'.",
                    false,
                ),
                rw::<ScopedExecArgs>(
                    "scoped_exec",
                    "Run configured allowlist preset without shell.",
                    false,
                ),
                rw::<ShellExecArgs>(
                    "shell_exec",
                    "Unrestricted OS shell (timeout 60s..300s; not a sandbox).",
                    false,
                ),
                rw::<RollbackLastArgs>(
                    "rollback_last",
                    "Restore latest or specified snapshot_id (undoes safe_patch only).",
                    false,
                ),
            ],
            vec![
                tdef::<GetPendingTaskArgs>(
                    "get_pending_task",
                    "Read pending delegated task spec, constraints, acceptance criteria and context files.",
                    ToolAnnotations::new().read_only(true).destructive(false),
                ),
                tdef::<ReportTaskDoneArgs>(
                    "report_task_done",
                    "Report completion, failure, or questions for build/test delegated tasks.",
                    ToolAnnotations::new()
                        .read_only(false)
                        .destructive(false)
                        .idempotent(true),
                ),
            ],
            vec![
                tdef::<StartVerifyJobArgs>(
                    "start_verify_job",
                    "Start allowlisted verify preset asynchronously (<100ms). Follow with wait_job_step.",
                    ToolAnnotations::new()
                        .read_only(false)
                        .destructive(true)
                        .idempotent(false),
                ),
                tdef::<WaitJobStepArgs>(
                    "wait_job_step",
                    "Wait up to max_wait_sec (default 20, clamped 1..25) for an async job.",
                    ToolAnnotations::new()
                        .read_only(true)
                        .destructive(false)
                        .idempotent(true),
                ),
                tdef::<CancelVerifyJobArgs>(
                    "cancel_verify_job",
                    "Terminate a running async job process tree.",
                    ToolAnnotations::new()
                        .read_only(false)
                        .destructive(true)
                        .idempotent(true),
                ),
            ],
        )
    });
    let mut tools = ALL.0.clone();
    if !opts.allow_shell_exec {
        tools.retain(|t| t.name != "shell_exec");
    }
    if opts.enable_delegate {
        tools.extend(ALL.1.iter().cloned());
    }
    if opts.enable_async_jobs {
        tools.extend(ALL.2.iter().cloned());
    }
    tools
}

#[derive(Clone)]
pub struct McpServer {
    workspace: Arc<RwLock<Arc<AgentTools>>>,
    guard: ExecutionGuard,
    async_jobs: Arc<AsyncJobManager>,
    next_call: Arc<AtomicU64>,
    options: ToolOptions,
}
struct HeartbeatGuard {
    bus: Arc<TaskBus>,
    tool: String,
    started: std::time::Instant,
    finished: bool,
}
impl HeartbeatGuard {
    fn start(bus: Arc<TaskBus>, tool: String) -> Self {
        bus.on_tool_start(&tool);
        Self {
            bus,
            tool,
            started: std::time::Instant::now(),
            finished: false,
        }
    }
    fn finish(mut self, ok: bool) {
        self.finished = true;
        self.bus
            .on_tool_finish(&self.tool, ok, self.started.elapsed().as_millis() as u64);
    }
}
impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.bus
                .on_tool_finish(&self.tool, false, self.started.elapsed().as_millis() as u64);
        }
    }
}
struct ActiveCall {
    guard: ExecutionGuard,
    id: String,
    cancel: CancellationToken,
}
impl Drop for ActiveCall {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.guard.remove(&self.id);
    }
}

impl McpServer {
    pub fn new(core: AgentTools, guard: ExecutionGuard) -> Self {
        let opts = core.options;
        Self::from_shared(Arc::new(RwLock::new(Arc::new(core))), guard, opts)
    }
    pub fn from_shared(
        workspace: Arc<RwLock<Arc<AgentTools>>>,
        guard: ExecutionGuard,
        options: ToolOptions,
    ) -> Self {
        Self {
            workspace,
            guard,
            async_jobs: Arc::new(AsyncJobManager::new()),
            next_call: Arc::new(AtomicU64::new(1)),
            options,
        }
    }
    pub fn async_jobs(&self) -> Arc<AsyncJobManager> {
        self.async_jobs.clone()
    }
    pub fn core(&self) -> Arc<AgentTools> {
        self.workspace
            .read()
            .expect("workspace RwLock poisoned")
            .clone()
    }
    pub fn execution_guard(&self) -> ExecutionGuard {
        self.guard.clone()
    }
    pub fn allow_shell_exec(&self) -> bool {
        self.options.allow_shell_exec
    }
    pub fn enable_delegate(&self) -> bool {
        self.options.enable_delegate
    }
    pub fn enable_async_jobs(&self) -> bool {
        self.options.enable_async_jobs
    }
    pub fn tool_options(&self) -> ToolOptions {
        self.options
    }
    pub fn task_bus(&self) -> Option<Arc<TaskBus>> {
        self.core().task_bus()
    }
    pub fn ledger_summary(&self) -> String {
        self.core().ledger_summary()
    }
    pub fn root(&self) -> PathBuf {
        self.core().root().to_path_buf()
    }

    fn check_enabled(&self, name: &str) -> Result<(), McpError> {
        let msg = match name {
            "shell_exec" if !self.options.allow_shell_exec => Some(
                "shell_exec is disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true",
            ),
            "get_pending_task" | "report_task_done" if !self.options.enable_delegate => Some(
                "delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true",
            ),
            "start_verify_job" | "wait_job_step" | "cancel_verify_job"
                if !self.options.enable_async_jobs =>
            {
                Some(
                    "async job tools are disabled; restart with --enable-async-jobs or set enable_async_jobs = true",
                )
            }
            _ if !tool_definitions_with_options(self.options)
                .iter()
                .any(|t| t.name == name) =>
            {
                Some("unknown tool")
            }
            _ => None,
        };
        msg.map_or(Ok(()), |m| {
            Err(McpError::new(ErrorCode::METHOD_NOT_FOUND, m, None))
        })
    }
    async fn guarded_call(
        &self,
        req: CallToolRequestParams,
        client_cancel: CancellationToken,
    ) -> Result<CallToolResponse, McpError> {
        self.check_enabled(req.name.as_ref())?;
        let core = self.core();
        let hb = core
            .task_bus()
            .map(|bus| HeartbeatGuard::start(bus, req.name.to_string()));
        let (id, cancel) = (
            format!("tool-{}", self.next_call.fetch_add(1, Ordering::Relaxed)),
            client_cancel.child_token(),
        );
        let _active = ActiveCall {
            guard: self.guard.clone(),
            id: id.clone(),
            cancel: cancel.clone(),
        };
        let (wc, jobs, name) = (cancel.clone(), self.async_jobs.clone(), req.name.as_ref());
        let direct = matches!(name, "shell_exec" | "wait_job_step");
        let is_json = matches!(
            name,
            "shell_exec"
                | "get_pending_task"
                | "report_task_done"
                | "start_verify_job"
                | "wait_job_step"
                | "cancel_verify_job"
        );
        let output = self.guard.run_with_limit(id, call_timeout_ms(&core, &req), async move {
            if direct { return dispatch_tool(core, jobs, req, wc).await; }
            tokio::select! { biased; _ = cancel.cancelled() => Ok(ToolOutput::failure("execution was cancelled", is_json)), out = dispatch_tool(core, jobs, req, wc) => out }
        }).await;
        let out = match output {
            Ok(res) => res?,
            Err(err) => ToolOutput::failure(
                &format!("{err}; inspect workspace_snapshot before retrying a mutation"),
                is_json,
            ),
        };
        if let Some(hb) = hb {
            hb.finish(!out.is_error);
        }
        Ok(if out.is_error {
            CallToolResult::error(out.content)
        } else {
            CallToolResult::success(out.content)
        }
        .into())
    }
}

fn call_timeout_ms(core: &AgentTools, req: &CallToolRequestParams) -> u64 {
    match req.name.as_ref() {
        "shell_exec" => req
            .arguments
            .as_ref()
            .and_then(|a| a.get("timeout_ms"))
            .and_then(|v| v.as_u64())
            .unwrap_or(60_000)
            .min(300_000)
            .saturating_add(5_000),
        "wait_job_step" => 30_000,
        "report_task_done" => {
            if let Some(a) = req.arguments.clone().and_then(|a| {
                serde_json::from_value::<ReportTaskDoneArgs>(serde_json::Value::Object(a)).ok()
            }) && a.status == ReportStatus::Completed
                && let Some(bus) = core.task_bus()
                && let Ok(s) = bus.get_task(&a.task_id)
                && !s.task.acceptance_commands.is_empty()
            {
                acceptance_guard_timeout_ms(
                    s.task.acceptance_timeout_sec,
                    s.task.acceptance_commands.len(),
                )
            } else {
                HARD_TIMEOUT_MS
            }
        }
        _ => HARD_TIMEOUT_MS,
    }
}
fn acceptance_guard_timeout_ms(timeout_sec: u64, count: usize) -> u64 {
    timeout_sec
        .saturating_mul(count as u64)
        .saturating_add(30)
        .min(3600)
        .saturating_mul(1000)
}

struct ToolOutput {
    content: Vec<ContentBlock>,
    is_error: bool,
}
impl ToolOutput {
    fn failure(msg: &str, json: bool) -> Self {
        if json {
            Self::json(serde_json::json!({"error": msg}).to_string())
        } else {
            Self::text(format!("[ERROR] {msg}"))
        }
    }
    fn json(text: String) -> Self {
        let mut out = Self::text(text);
        out.is_error |= out
            .content
            .first()
            .and_then(|b| b.as_text())
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t.text).ok())
            .is_some_and(|v| v["error"].is_string());
        out
    }
    fn text(text: String) -> Self {
        Self {
            is_error: text.starts_with("[ERROR]"),
            content: vec![ContentBlock::text(text)],
        }
    }
}
pub(crate) struct ToolText {
    pub text: String,
    pub redacted: usize,
}
impl From<String> for ToolText {
    fn from(text: String) -> Self {
        Self { text, redacted: 0 }
    }
}
fn text_output(out: ToolText) -> ToolOutput {
    let is_error = out.text.starts_with("[ERROR]");
    let mut content = vec![ContentBlock::text(out.text)];
    if out.redacted > 0 {
        content.push(ContentBlock::text(format!(
            "[redacted {} secret(s)]",
            out.redacted
        )));
    }
    ToolOutput { content, is_error }
}
fn async_job_json(res: Result<serde_json::Value, String>) -> ToolOutput {
    ToolOutput::json(res.map_or_else(
        |e| serde_json::json!({"ok": false, "error": e}).to_string(),
        |v| v.to_string(),
    ))
}
fn arguments<A: DeserializeOwned>(args: Option<JsonObject>) -> Result<A, McpError> {
    serde_json::from_value(serde_json::Value::Object(args.unwrap_or_default()))
        .map_err(|e| McpError::invalid_params(e.to_string(), None))
}
async fn run_blocking(
    f: impl FnOnce() -> ToolText + Send + 'static,
) -> Result<ToolOutput, McpError> {
    tokio::task::spawn_blocking(f)
        .await
        .map(text_output)
        .map_err(|_| McpError::internal_error("tool worker failed", None))
}

async fn dispatch_tool(
    core: Arc<AgentTools>,
    jobs: Arc<AsyncJobManager>,
    req: CallToolRequestParams,
    cancel: CancellationToken,
) -> Result<ToolOutput, McpError> {
    let a = req.arguments;
    Ok(match req.name.as_ref() {
        "workspace_snapshot" => text_output(
            core.bounded_text(core.workspace_snapshot_inner(arguments(a)?, &cancel).await),
        ),
        "code_outline" => {
            let p: CodeOutlineArgs = arguments(a)?;
            run_blocking(move || core.bounded_text(core.code_outline_inner(p, &cancel))).await?
        }
        "code_search" => {
            let p: CodeSearchArgs = arguments(a)?;
            run_blocking(move || core.bounded_text(core.code_search_inner(p, &cancel))).await?
        }
        "batch_read" => {
            let p: BatchReadArgs = arguments(a)?;
            run_blocking(move || core.bounded_text(core.batch_read_inner(p, &cancel))).await?
        }
        "git_diff" => text_output(core.git_diff_inner(arguments(a)?, cancel).await),
        "shell_exec" => ToolOutput::json(core.shell_exec(arguments(a)?, cancel).await),
        "safe_patch" => text_output(
            core.bounded_mutation_text(core.safe_patch_inner(arguments(a)?, cancel).await),
        ),
        "scoped_exec" => text_output(
            core.bounded_mutation_text(core.scoped_exec_inner(arguments(a)?, cancel).await),
        ),
        "rollback_last" => ToolOutput::text(core.rollback_last(arguments(a)?).await),
        "get_pending_task" => ToolOutput::json(core.get_pending_task(arguments(a)?)),
        "report_task_done" => ToolOutput::json(core.report_task_done(arguments(a)?, cancel).await),
        "start_verify_job" => {
            let p: StartVerifyJobArgs = arguments(a)?;
            async_job_json(jobs.start_job(
                core.executor(),
                core.root(),
                &p.preset,
                &p.args.unwrap_or_default(),
                p.subpath.as_deref(),
                p.timeout_sec,
            ))
        }
        "wait_job_step" => {
            let p: WaitJobStepArgs = arguments(a)?;
            async_job_json(jobs.wait_job(&p.job_id, p.max_wait_sec).await)
        }
        "cancel_verify_job" => {
            let p: CancelVerifyJobArgs = arguments(a)?;
            async_job_json(jobs.cancel_job(&p.job_id).await)
        }
        _ => {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unknown tool",
                None,
            ));
        }
    })
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        let mut instr = format!(
            "{SERVER_INSTRUCTIONS} [{}]",
            if self.options.allow_shell_exec {
                "full mode: shell_exec enabled"
            } else {
                "safe mode: shell_exec disabled"
            }
        );
        if self.options.enable_delegate {
            instr.push_str(DELEGATE_INSTRUCTIONS);
        }
        if self.options.enable_async_jobs {
            instr.push_str(" Use start_verify_job+wait_job_step (<=25s) for >15s builds/tests instead of scoped_exec.");
        }
        let core = self.core();
        if let Some(b) = &core.isolation_branch {
            instr.push_str(&format!(
                " [isolated workspace: {b}; workspace paths refer to the temporary checkout]"
            ));
        }
        if core.is_unrestricted() {
            instr.push_str(" [unrestricted_fs enabled: absolute and cross-directory paths are allowed; allowlist.toml and secret.key remain protected]");
        }
        if core.redactor().is_enabled() {
            instr.push_str(" [secret redaction enabled: detected secrets are replaced by [REDACTED...] placeholders in tool output; never write those placeholders back with safe_patch]");
        }
        let aliases = core.read_root_aliases();
        if !aliases.is_empty() {
            instr.push_str(&format!(" [extra_read_roots (read-only: batch_read, code_outline, code_search, workspace_snapshot; never writable): {}]", aliases.join(", ")));
        }
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new("gemlatch", env!("CARGO_PKG_VERSION")))
            .with_instructions(instr)
    }
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![
            ProtocolVersion::V_2025_11_25,
            ProtocolVersion::V_2025_03_26,
        ])
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(
            tool_definitions_with_options(self.options),
        ))
    }
    fn get_tool(&self, name: &str) -> Option<Tool> {
        tool_definitions_with_options(self.options)
            .into_iter()
            .find(|t| t.name == name)
    }
    async fn call_tool(
        &self,
        req: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.guarded_call(req, ctx.ct).await
    }
}

pub struct AgentTools {
    sandbox: SandboxPath,
    snapshots: SnapshotManager,
    executor: AllowlistExecutor,
    response_bytes: usize,
    ledger: Mutex<WorkspaceLedger>,
    mutation: tokio::sync::Mutex<()>,
    options: ToolOptions,
    task_bus: Option<Arc<TaskBus>>,
    redactor: Arc<Redactor>,
    fence: WriteFence,
    isolation_branch: Option<String>,
    cargo_target_dir: Option<PathBuf>,
    retired: AtomicBool,
}
impl AgentTools {
    pub fn new(root: impl AsRef<Path>, allowlist: impl AsRef<Path>) -> ToolResult<Self> {
        Self::new_with_options(root, allowlist, false, Vec::new())
    }
    pub fn new_with_options(
        root: impl AsRef<Path>,
        allowlist: impl AsRef<Path>,
        unrestricted: bool,
        protected: Vec<PathBuf>,
    ) -> ToolResult<Self> {
        Self::new_with_read_options(root, allowlist, unrestricted, protected, Vec::new(), false)
    }
    pub fn new_with_read_options(
        root: impl AsRef<Path>,
        allowlist: impl AsRef<Path>,
        cli_unrestricted_fs: bool,
        protected: Vec<PathBuf>,
        cli_read_roots: Vec<ReadRootSpec>,
        allow_broad: bool,
    ) -> ToolResult<Self> {
        let root = root.as_ref();
        let executor =
            AllowlistExecutor::load_with_unrestricted(root, allowlist, cli_unrestricted_fs)?;
        let unrestricted = cli_unrestricted_fs || executor.allow_unrestricted_fs();
        let mut read_roots = executor.extra_read_roots().to_vec();
        read_roots.extend(cli_read_roots);
        let sandbox = SandboxPath::new(root)?
            .with_unrestricted(unrestricted)
            .with_allow_broad_read_root(allow_broad)
            .with_protected_paths(protected.clone())
            .with_read_roots(read_roots)?;
        let (snapshots, redactor) = (
            SnapshotManager::with_sandbox(sandbox.clone()),
            Arc::new(Redactor::new(executor.redaction_config(), Some(root))?),
        );
        let ledger = WorkspaceLedger::load(root)?
            .with_unrestricted(unrestricted)
            .with_protected_paths(protected)
            .with_redactor(redactor.clone());
        let options = ToolOptions {
            allow_shell_exec: executor.allow_shell_exec(),
            enable_delegate: executor.enable_delegate(),
            enable_async_jobs: executor.enable_async_jobs(),
        };
        let task_bus = options
            .enable_delegate
            .then(|| {
                TaskBus::load(root).map(|b| {
                    Arc::new(
                        b.with_unrestricted(unrestricted)
                            .with_redactor(redactor.clone()),
                    )
                })
            })
            .transpose()?;
        let (fence, response_bytes) = (executor.write_fence(), executor.max_response_bytes());
        Ok(Self {
            sandbox,
            snapshots,
            response_bytes,
            executor,
            ledger: Mutex::new(ledger),
            mutation: tokio::sync::Mutex::new(()),
            options,
            task_bus,
            redactor,
            fence,
            isolation_branch: None,
            cargo_target_dir: None,
            retired: AtomicBool::new(false),
        })
    }
    pub fn is_unrestricted(&self) -> bool {
        self.sandbox.is_unrestricted()
    }
    pub fn mutation_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.mutation
    }
    pub fn sandbox(&self) -> &SandboxPath {
        &self.sandbox
    }
    pub fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }
    pub fn allow_shell_exec(&self) -> bool {
        self.options.allow_shell_exec
    }
    pub fn with_shell_exec(mut self, enabled: bool) -> Self {
        self.options.allow_shell_exec = enabled;
        self
    }
    pub fn enable_delegate(&self) -> bool {
        self.options.enable_delegate
    }
    pub fn enable_async_jobs(&self) -> bool {
        self.options.enable_async_jobs
    }
    pub fn with_async_jobs(mut self, enabled: bool) -> Self {
        self.options.enable_async_jobs = enabled;
        self
    }
    pub fn executor(&self) -> &AllowlistExecutor {
        &self.executor
    }
    pub fn read_roots(&self) -> &[ReadRoot] {
        self.sandbox.read_roots()
    }
    pub fn protected_paths(&self) -> &[PathBuf] {
        self.sandbox.protected_paths()
    }
    pub fn read_root_aliases(&self) -> Vec<String> {
        self.sandbox.read_root_aliases()
    }
    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }
    pub fn write_fence(&self) -> &WriteFence {
        &self.fence
    }
    pub fn task_bus(&self) -> Option<Arc<TaskBus>> {
        self.task_bus.clone()
    }
    pub fn root(&self) -> &Path {
        self.sandbox.root()
    }
    pub fn recovery_status(&self) -> serde_json::Value {
        match self.snapshots.pending_restore_summaries() {
            Ok(r) => serde_json::json!({"pending": r}),
            Err(e) => serde_json::json!({"error": e.to_string()}),
        }
    }
    fn check_mutation(&self) -> ToolResult<()> {
        self.check_mutation_for_restore()?;
        self.snapshots.ensure_no_pending_restore()?;
        Ok(())
    }
    fn check_mutation_for_restore(&self) -> ToolResult<()> {
        if self.retired.load(Ordering::Acquire) {
            return Err(helpers::problem(
                "workspace changed before the tool started",
            ));
        }
        if let Some(bus) = &self.task_bus {
            bus.check_mutation(self.isolation_branch.as_deref())
                .map_err(helpers::problem)?;
        }
        Ok(())
    }
    pub fn with_task_bus(mut self, bus: Arc<TaskBus>) -> Self {
        bus.set_redactor(self.redactor.clone());
        (self.task_bus, self.options.enable_delegate) = (Some(bus), true);
        self
    }
    pub fn with_global_task_store(mut self, path: PathBuf) -> ToolResult<Self> {
        if let Some(bus) = self.task_bus.take() {
            self.task_bus = Some(Arc::new(
                Arc::into_inner(bus)
                    .ok_or_else(|| std::io::Error::other("task bus already shared during startup"))?
                    .with_global_storage(path)?,
            ));
        }
        Ok(self)
    }
    pub fn with_isolation(mut self, branch: String, target: Option<PathBuf>) -> Self {
        self.isolation_branch = Some(branch);
        self.executor.set_cargo_target_dir(target.clone());
        self.cargo_target_dir = target;
        self
    }
    pub fn with_redaction(
        mut self,
        no_redact: bool,
        gateway_secret: Option<&str>,
    ) -> ToolResult<Self> {
        let mut r = self.redactor.as_ref().clone();
        if no_redact {
            r = r.with_enabled(false);
        }
        if let Some(s) = gateway_secret {
            r = r.with_exact_secret(s);
        }
        let r = Arc::new(r);
        self.lock_ledger()?.set_redactor(r.clone());
        if let Some(bus) = &self.task_bus {
            bus.set_redactor(r.clone());
        }
        self.executor.set_redactor(r.clone());
        self.redactor = r;
        Ok(self)
    }
    pub fn redaction_config(&self) -> crate::redact::RedactionConfig {
        let mut c = self.executor.redaction_config().clone();
        c.enabled = self.redactor.is_enabled();
        c
    }
    pub fn with_delegate(mut self, enabled: bool) -> ToolResult<Self> {
        self.options.enable_delegate = enabled;
        if enabled && self.task_bus.is_none() {
            self.task_bus = Some(Arc::new(
                TaskBus::load(self.sandbox.root())?
                    .with_unrestricted(self.sandbox.is_unrestricted())
                    .with_redactor(self.redactor.clone()),
            ));
        } else if !enabled {
            self.task_bus = None;
        }
        Ok(self)
    }
    pub fn ledger_summary(&self) -> String {
        self.ledger
            .lock()
            .map(|l| l.render_summary())
            .unwrap_or_else(|_| "[WORKSPACE LEDGER]\n(unavailable)\n".to_owned())
    }
}
