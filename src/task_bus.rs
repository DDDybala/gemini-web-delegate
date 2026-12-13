use crate::{
    guard::truncate_utf8,
    redact::{Redactor, TextKind},
    runtime_state::ManagedTaskRequest,
    sandbox::{SandboxError, SandboxPath},
    write_fence::WriteFence,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, RwLock},
    time::Duration,
};
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::sync::watch;

const TASKS_PATH: &str = ".mcp-trash/tasks.json";
const MAX_TASK_HISTORY: usize = 20;
const MAX_RECENT_TOOLS: usize = 16;
const MAX_REPORT_SUMMARY_BYTES: usize = 8 * 1024;
const MAX_PROMPT_BYTES: usize = 64 * 1024;
pub const DEFAULT_ACCEPTANCE_TIMEOUT_SEC: u64 = 180;
pub const MAX_ACCEPTANCE_TIMEOUT_SEC: u64 = 600;
pub const DEFAULT_MAX_ACCEPTANCE_RETRIES: u32 = 3;
pub const MAX_ACCEPTANCE_RETRIES_LIMIT: u32 = 10;

fn default_acceptance_timeout_sec() -> u64 {
    DEFAULT_ACCEPTANCE_TIMEOUT_SEC
}
fn default_max_acceptance_retries() -> u32 {
    DEFAULT_MAX_ACCEPTANCE_RETRIES
}

#[derive(Debug, Error)]
pub enum TaskBusError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("task storage must not be a symbolic link: {0}")]
    UnsafeStorage(PathBuf),
    #[error("an active task is already running: {0}")]
    Conflict(String),
    #[error("task not found: {0}")]
    NotFound(String),
    #[error("invalid task request: {0}")]
    InvalidInput(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Pending,
    Claimed,
    Running,
    Completed,
    Failed,
    NeedsInput,
    CompletedUnreported,
    NeedsHuman,
    Cancelled,
    TimedOut,
    RateLimited,
}
impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Claimed | Self::Running)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReportStatus {
    Completed,
    Failed,
    NeedsInput,
}
impl From<ReportStatus> for TaskStatus {
    fn from(v: ReportStatus) -> Self {
        match v {
            ReportStatus::Completed => Self::Completed,
            ReportStatus::Failed => Self::Failed,
            ReportStatus::NeedsInput => Self::NeedsInput,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum TaskTemplate {
    Recon,
    Build,
    #[value(alias = "recon_build")]
    ReconBuild,
    Test,
    Review,
}
impl TaskTemplate {
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Recon | Self::Review)
    }
    pub fn instructions(self) -> &'static str {
        match self {
            Self::Recon => {
                "TEMPLATE [recon]: Read-only only. Return file_path:line_number refs, key symbols, call chains, and risks."
            }
            Self::Build => {
                "TEMPLATE [build]: Batch edits into 1-2 multi-file safe_patch calls; no git commit/push; pass acceptance and note risk_points."
            }
            Self::ReconBuild => {
                "TEMPLATE [recon_build]: Single-pass recon then build: locate exact targets with code_outline/code_search/batch_read first, then batch edits into 1-2 multi-file safe_patch calls; no git commit/push; pass acceptance and note risk_points."
            }
            Self::Test => {
                "TEMPLATE [test]: Batch deterministic test writes; keep assertions strict and production logic untouched."
            }
            Self::Review => {
                "TEMPLATE [review]: Read-only (git_diff/batch_read/code_search). Tag BLOCKER/WARNING/NIT and end with VERDICT: APPROVE or CHANGES_REQUESTED."
            }
        }
    }
}
pub(crate) fn result_delimiters(nonce: &str) -> (String, String) {
    (
        format!("[[[GL_RESULT_{nonce}]]]"),
        format!("[[[END_GL_RESULT_{nonce}]]]"),
    )
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceCommandResult {
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub output_tail: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceAttempt {
    pub attempt: u32,
    pub timestamp: String,
    pub passed: bool,
    pub total_duration_ms: u64,
    pub results: Vec<AcceptanceCommandResult>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskReport {
    pub status: ReportStatus,
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
    #[serde(default)]
    pub acceptance_passed: Option<bool>,
    pub reported_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_summary: Option<String>,
}
#[derive(Clone, Debug)]
pub struct ReportSubmission {
    pub status: ReportStatus,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    pub blockers: Vec<String>,
    pub questions: Vec<String>,
    pub risk_points: Vec<String>,
    pub acceptance_passed: Option<bool>,
    pub symbol_summary: Option<String>,
}
#[derive(Clone, Debug)]
pub struct AcceptanceRecordInput {
    pub total_duration_ms: u64,
    pub results: Vec<AcceptanceCommandResult>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    pub blockers: Vec<String>,
    pub questions: Vec<String>,
    pub risk_points: Vec<String>,
    pub symbol_summary: Option<String>,
}
impl AcceptanceRecordInput {
    fn into_sub(self, status: ReportStatus, passed: bool) -> ReportSubmission {
        ReportSubmission {
            status,
            summary: self.summary,
            changed_files: self.changed_files,
            verification: self.verification,
            blockers: self.blockers,
            questions: self.questions,
            risk_points: self.risk_points,
            acceptance_passed: Some(passed),
            symbol_summary: self.symbol_summary,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub mode: String,
    pub status: TaskStatus,
    pub prompt: String,
    #[serde(default)]
    pub prompt_redactions: usize,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default = "default_acceptance_timeout_sec")]
    pub acceptance_timeout_sec: u64,
    #[serde(default = "default_max_acceptance_retries")]
    pub max_acceptance_retries: u32,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default)]
    pub acceptance_history: Vec<AcceptanceAttempt>,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub allowed_write_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_branch: Option<String>,
    #[serde(default)]
    pub managed: bool,
    pub review_feedback: Option<String>,
    pub base_head: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    pub created_at: String,
    pub claimed_at: Option<String>,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub report: Option<TaskReport>,
    #[serde(default)]
    pub seq: u64,
}
impl TaskRecord {
    fn set_status(&mut self, status: TaskStatus, ts: &str, seq: u64) {
        self.status = status;
        self.updated_at = ts.to_owned();
        if status.is_terminal() {
            self.completed_at = Some(ts.to_owned());
        }
        self.seq = seq;
    }
    fn push_acceptance(
        &mut self,
        ts: &str,
        passed: bool,
        total_duration_ms: u64,
        results: Vec<AcceptanceCommandResult>,
    ) -> u32 {
        self.acceptance_attempts = self.acceptance_attempts.saturating_add(1);
        self.acceptance_history.push(AcceptanceAttempt {
            attempt: self.acceptance_attempts,
            timestamp: ts.to_owned(),
            passed,
            total_duration_ms,
            results,
        });
        self.acceptance_attempts
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitTaskRequest {
    pub prompt: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default)]
    pub acceptance_timeout_sec: Option<u64>,
    #[serde(default)]
    pub max_acceptance_retries: Option<u32>,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub allowed_write_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    #[serde(default)]
    pub managed: Option<ManagedTaskRequest>,
    #[serde(default)]
    pub lease_owner: Option<String>,
    #[serde(default)]
    pub workspace_root: Option<PathBuf>,
    #[serde(default)]
    pub review_feedback: Option<String>,
    #[serde(default)]
    pub base_head: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    #[serde(default)]
    pub force: bool,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelTaskRequest {
    #[serde(default)]
    pub abort_inflight: bool,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinalizeTaskRequest {
    pub status: TaskStatus,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
    #[serde(default)]
    pub abort_inflight: bool,
    #[serde(default)]
    pub approval_card: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolTrace {
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub timestamp: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpHeartbeat {
    pub in_flight_calls: usize,
    #[serde(default)]
    pub completed_calls: u64,
    #[serde(default)]
    pub acceptance_in_flight: usize,
    #[serde(default)]
    pub acceptance_started_unix: u64,
    pub total_calls_for_task: u64,
    pub last_tool_name: Option<String>,
    pub last_activity_at: Option<String>,
    pub recent_tools: Vec<ToolTrace>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub task: TaskRecord,
    pub mcp_heartbeat: McpHeartbeat,
    pub seq: u64,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct TaskStoreData {
    tasks: Vec<TaskRecord>,
}

fn trim_history(data: &mut TaskStoreData) {
    let mut excess = data
        .tasks
        .iter()
        .filter(|t| !t.managed && t.status.is_terminal())
        .count()
        .saturating_sub(MAX_TASK_HISTORY);
    data.tasks.retain(|t| {
        if !t.managed && t.status.is_terminal() && excess > 0 {
            excess -= 1;
            false
        } else {
            true
        }
    });
}
struct BusState {
    data: TaskStoreData,
    heartbeat: McpHeartbeat,
    seq: u64,
}
impl BusState {
    fn snapshot(&self, task: TaskRecord) -> TaskSnapshot {
        TaskSnapshot {
            task,
            mcp_heartbeat: self.heartbeat.clone(),
            seq: self.seq,
        }
    }
}

pub struct TaskBus {
    sandbox: SandboxPath,
    state: Mutex<BusState>,
    notify_tx: watch::Sender<u64>,
    redactor: RwLock<Arc<Redactor>>,
    global_storage: Option<PathBuf>,
}
impl TaskBus {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, TaskBusError> {
        let sandbox = SandboxPath::new(root)?;
        let mut data = read_store(&storage_path(&sandbox)?)?.unwrap_or_default();
        trim_history(&mut data);
        let seq = data.tasks.iter().map(|t| t.seq).max().unwrap_or(0);
        let (notify_tx, _) = watch::channel(seq);
        Ok(Self {
            sandbox,
            state: Mutex::new(BusState {
                data,
                heartbeat: McpHeartbeat::default(),
                seq,
            }),
            notify_tx,
            redactor: RwLock::new(Arc::new(Redactor::default())),
            global_storage: None,
        })
    }
    pub fn with_global_storage(mut self, path: PathBuf) -> Result<Self, TaskBusError> {
        if let Some(data) = read_store(&path)? {
            let g = self.state.get_mut().expect("task bus lock");
            (g.data, g.seq) = (data, 0);
            g.seq = g.data.tasks.iter().map(|t| t.seq).max().unwrap_or(0);
            self.notify_tx.send_replace(g.seq);
        }
        self.global_storage = Some(path);
        Ok(self)
    }
    pub fn with_unrestricted(mut self, enabled: bool) -> Self {
        self.sandbox = self.sandbox.clone().with_unrestricted(enabled);
        self
    }
    pub fn with_redactor(self, redactor: Arc<Redactor>) -> Self {
        self.set_redactor(redactor);
        self
    }
    pub fn set_redactor(&self, redactor: Arc<Redactor>) {
        *self.redactor.write().expect("redactor lock") = redactor;
    }
    fn lock(&self) -> MutexGuard<'_, BusState> {
        self.state.lock().expect("task bus lock")
    }
    fn redactor(&self) -> Arc<Redactor> {
        self.redactor.read().expect("redactor lock").clone()
    }
    fn active_idx(tasks: &[TaskRecord]) -> Option<usize> {
        tasks.iter().rposition(|t| !t.status.is_terminal())
    }
    fn find_idx(tasks: &[TaskRecord], id: &str) -> Result<usize, TaskBusError> {
        tasks
            .iter()
            .rposition(|t| t.task_id == id)
            .ok_or_else(|| TaskBusError::NotFound(id.to_owned()))
    }
    fn ensure_active(id: &str, st: TaskStatus) -> Result<(), TaskBusError> {
        if st.is_terminal() {
            Err(TaskBusError::Conflict(format!(
                "task {id} is already finalized with status {st:?}"
            )))
        } else {
            Ok(())
        }
    }
    fn make_report(&self, sub: ReportSubmission, reported_at: String) -> TaskReport {
        let safe = self.redactor().redact(TextKind::Source, &sub.summary);
        TaskReport {
            status: sub.status,
            summary: truncate_utf8(&safe, MAX_REPORT_SUMMARY_BYTES, "\n[summary truncated]"),
            changed_files: sub.changed_files,
            verification: sub.verification,
            blockers: sub.blockers,
            questions: sub.questions,
            risk_points: sub.risk_points,
            acceptance_passed: sub.acceptance_passed,
            reported_at,
            symbol_summary: sub.symbol_summary,
        }
    }
    fn persist(&self, data: &TaskStoreData) -> Result<(), TaskBusError> {
        let bytes = crate::budgets::encode_json(data, crate::budgets::TASK_STORE_BYTES)?;
        crate::budgets::check_bytes(bytes.len(), crate::budgets::TASK_STORE_BYTES, "task store")?;
        if let Some(p) = &self.global_storage {
            crate::runtime_state::write_atomic(p, &bytes)?;
            Ok(())
        } else {
            persist_local(&self.sandbox, &bytes)
        }
    }
    fn commit<T>(
        &self,
        f: impl FnOnce(&mut TaskStoreData, u64) -> Result<(bool, u64, T), TaskBusError>,
    ) -> Result<T, TaskBusError> {
        let mut g = self.lock();
        let mut next = g.data.clone();
        let (dirty, next_seq, out) = f(&mut next, g.seq)?;
        if dirty {
            if let Some(last) = next.tasks.last_mut() {
                Self::redact_task(&self.redactor(), last);
            }
            self.persist(&next)?;
            g.data = next;
            g.seq = next_seq;
            let _ = self.notify_tx.send(next_seq);
        }
        Ok(out)
    }

    pub fn active_write_fence(&self) -> Result<WriteFence, TaskBusError> {
        let g = self.lock();
        Self::active_idx(&g.data.tasks).map_or_else(
            || Ok(WriteFence::default()),
            |i| {
                task_write_fence(
                    &g.data.tasks[i].allowed_write_globs,
                    &g.data.tasks[i].forbidden_paths,
                )
            },
        )
    }
    pub(crate) fn check_mutation(&self, iso_branch: Option<&str>) -> Result<(), &'static str> {
        let g = self.lock();
        if let Some(branch) = iso_branch {
            return match Self::active_idx(&g.data.tasks).map(|i| &g.data.tasks[i]) {
                Some(t)
                    if t.isolation_branch.as_deref() == Some(branch)
                        && !t.template.is_some_and(TaskTemplate::is_read_only) =>
                {
                    Ok(())
                }
                _ => Err("isolated workspace is awaiting review or cleanup"),
            };
        }
        if g.data
            .tasks
            .iter()
            .any(|t| !t.status.is_terminal() && t.template.is_some_and(TaskTemplate::is_read_only))
        {
            return Err(
                "read-only delegated tasks cannot mutate the workspace or run mutating commands",
            );
        }
        Ok(())
    }

    pub fn submit_task(&self, req: SubmitTaskRequest) -> Result<TaskRecord, TaskBusError> {
        self.submit_task_at(req, &self.sandbox, None, None)
    }
    pub fn submit_task_at(
        &self,
        req: SubmitTaskRequest,
        sandbox: &SandboxPath,
        id: Option<String>,
        isolation_branch: Option<String>,
    ) -> Result<TaskRecord, TaskBusError> {
        let (mode, acceptance_timeout_sec, max_acceptance_retries) =
            validate_submit(&req, sandbox)?;
        let (safe_prompt, prompt_redactions) = self
            .redactor()
            .redact_counted(TextKind::Source, &req.prompt);
        let mut g = self.lock();
        let (mut next, ts, mut next_seq) = (g.data.clone(), now(), g.seq);
        if let Some(i) = Self::active_idx(&next.tasks) {
            let both_ro = req.template.is_some_and(TaskTemplate::is_read_only)
                && next
                    .tasks
                    .iter()
                    .filter(|t| !t.status.is_terminal())
                    .all(|t| t.template.is_some_and(TaskTemplate::is_read_only));
            if !both_ro {
                if !req.force {
                    return Err(TaskBusError::Conflict(next.tasks[i].task_id.clone()));
                }
                next_seq = next_seq.saturating_add(1);
                next.tasks[i].set_status(TaskStatus::Cancelled, &ts, next_seq);
            }
        }
        next_seq = next_seq.saturating_add(1);
        let mut rec = TaskRecord {
            task_id: id.unwrap_or_else(generate_task_id),
            mode,
            status: TaskStatus::Pending,
            prompt: truncate_utf8(&safe_prompt, MAX_PROMPT_BYTES, "\n[prompt truncated]"),
            prompt_redactions,
            constraints: req.constraints,
            acceptance_criteria: req.acceptance_criteria,
            acceptance_commands: req.acceptance_commands,
            acceptance_cwd: req.acceptance_cwd,
            acceptance_timeout_sec,
            max_acceptance_retries,
            acceptance_attempts: 0,
            acceptance_history: Vec::new(),
            template: req.template,
            nonce: req
                .template
                .filter(|t| t.is_read_only())
                .map(|_| generate_nonce()),
            context_files: req.context_files,
            allowed_write_globs: req.allowed_write_globs,
            forbidden_paths: req.forbidden_paths,
            isolation_branch,
            managed: req.managed.is_some(),
            review_feedback: req.review_feedback,
            base_head: req.base_head,
            batch_id: req.batch_id,
            batch_index: req.batch_index,
            created_at: ts.clone(),
            claimed_at: None,
            updated_at: ts,
            completed_at: None,
            report: None,
            seq: next_seq,
        };
        Self::redact_task(&self.redactor(), &mut rec);
        next.tasks.push(rec.clone());
        trim_history(&mut next);
        self.persist(&next)?;
        (g.data, g.seq) = (next, next_seq);
        (
            g.heartbeat.total_calls_for_task,
            g.heartbeat.last_tool_name,
            g.heartbeat.last_activity_at,
        ) = (0, None, None);
        g.heartbeat.recent_tools.clear();
        let _ = self.notify_tx.send(next_seq);
        Ok(rec)
    }

    pub fn claim_pending_task(
        &self,
        task_id: Option<&str>,
    ) -> Result<Option<TaskRecord>, TaskBusError> {
        self.commit(|data, seq| {
            let Some(i) = (match task_id {
                Some(id) => data
                    .tasks
                    .iter()
                    .rposition(|t| t.task_id == id && !t.status.is_terminal()),
                None => Self::active_idx(&data.tasks),
            }) else {
                return Ok((false, seq, None));
            };
            let t = &mut data.tasks[i];
            let (pending, needs_nonce) = (
                t.status == TaskStatus::Pending,
                t.nonce.is_none() && t.template.is_some_and(TaskTemplate::is_read_only),
            );
            let next_seq = if pending || needs_nonce {
                let (ts, s) = (now(), seq.saturating_add(1));
                if pending {
                    t.status = TaskStatus::Claimed;
                    t.claimed_at = Some(ts.clone());
                }
                if needs_nonce {
                    t.nonce = Some(generate_nonce());
                }
                t.updated_at = ts;
                t.seq = s;
                s
            } else {
                seq
            };
            Ok((pending || needs_nonce, next_seq, Some(t.clone())))
        })
    }
    pub fn report_task_done(
        &self,
        task_id: &str,
        sub: ReportSubmission,
    ) -> Result<TaskRecord, TaskBusError> {
        self.commit(|data, seq| {
            let i = Self::find_idx(&data.tasks, task_id)?;
            let target: TaskStatus = sub.status.into();
            if data.tasks[i].status == target {
                return Ok((false, seq, data.tasks[i].clone()));
            }
            Self::ensure_active(task_id, data.tasks[i].status)?;
            let (ts, s) = (now(), seq.saturating_add(1));
            data.tasks[i].set_status(target, &ts, s);
            data.tasks[i].report = Some(self.make_report(sub, ts));
            Ok((true, s, data.tasks[i].clone()))
        })
    }
    pub fn record_acceptance_pass_and_complete(
        &self,
        task_id: &str,
        mut input: AcceptanceRecordInput,
    ) -> Result<TaskRecord, TaskBusError> {
        self.commit(|data, seq| {
            let i = Self::find_idx(&data.tasks, task_id)?;
            if data.tasks[i].status == TaskStatus::Completed {
                return Ok((false, seq, data.tasks[i].clone()));
            }
            Self::ensure_active(task_id, data.tasks[i].status)?;
            let (ts, s) = (now(), seq.saturating_add(1));
            let res = std::mem::take(&mut input.results);
            data.tasks[i].push_acceptance(&ts, true, input.total_duration_ms, res);
            data.tasks[i].set_status(TaskStatus::Completed, &ts, s);
            data.tasks[i].report =
                Some(self.make_report(input.into_sub(ReportStatus::Completed, true), ts));
            Ok((true, s, data.tasks[i].clone()))
        })
    }
    pub fn record_acceptance_failure(
        &self,
        task_id: &str,
        mut input: AcceptanceRecordInput,
    ) -> Result<(TaskRecord, bool, u32), TaskBusError> {
        self.commit(|data, seq| {
            let i = Self::find_idx(&data.tasks, task_id)?;
            Self::ensure_active(task_id, data.tasks[i].status)?;
            let (ts, s) = (now(), seq.saturating_add(1));
            let failed: Vec<_> = input
                .results
                .iter()
                .filter(|r| !r.passed)
                .map(|r| {
                    if r.timed_out {
                        format!("{} (timed out after {}ms)", r.command, r.duration_ms)
                    } else {
                        format!("{} (exit={:?})", r.command, r.exit_code)
                    }
                })
                .collect();
            let res = std::mem::take(&mut input.results);
            let attempt = data.tasks[i].push_acceptance(&ts, false, input.total_duration_ms, res);
            let exhausted = attempt >= data.tasks[i].max_acceptance_retries;
            if exhausted {
                data.tasks[i].set_status(TaskStatus::Failed, &ts, s);
                input.blockers.push(format!(
                    "Acceptance gate failed {attempt}/{} times: {}",
                    data.tasks[i].max_acceptance_retries,
                    failed.join("; ")
                ));
                data.tasks[i].report =
                    Some(self.make_report(input.into_sub(ReportStatus::Failed, false), ts));
            } else {
                data.tasks[i].set_status(TaskStatus::Running, &ts, s);
            }
            Ok((true, s, (data.tasks[i].clone(), exhausted, attempt)))
        })
    }
    pub fn cancel_task(&self, task_id: &str) -> Result<TaskRecord, TaskBusError> {
        self.commit(|data, seq| {
            let i = Self::find_idx(&data.tasks, task_id)?;
            if data.tasks[i].status.is_terminal() {
                return Ok((false, seq, data.tasks[i].clone()));
            }
            let s = seq.saturating_add(1);
            data.tasks[i].set_status(TaskStatus::Cancelled, &now(), s);
            Ok((true, s, data.tasks[i].clone()))
        })
    }
    pub fn finalize_task(
        &self,
        task_id: &str,
        req: FinalizeTaskRequest,
    ) -> Result<TaskRecord, TaskBusError> {
        if !req.status.is_terminal() {
            return Err(TaskBusError::InvalidInput(format!(
                "finalize status must be terminal, got {:?}",
                req.status
            )));
        }
        self.commit(|data, seq| {
            let i = Self::find_idx(&data.tasks, task_id)?;
            let cur = data.tasks[i].status;
            if cur.is_terminal()
                && !(req.approval_card && req.status == TaskStatus::NeedsHuman && cur != req.status)
            {
                return Ok((false, seq, data.tasks[i].clone()));
            }
            let (ts, s) = (now(), seq.saturating_add(1));
            data.tasks[i].set_status(req.status, &ts, s);
            if req.summary.is_some()
                || !req.changed_files.is_empty()
                || req.verification.is_some()
                || !req.blockers.is_empty()
                || !req.questions.is_empty()
            {
                let st = match req.status {
                    TaskStatus::Completed | TaskStatus::CompletedUnreported => {
                        ReportStatus::Completed
                    }
                    TaskStatus::NeedsInput => ReportStatus::NeedsInput,
                    _ => ReportStatus::Failed,
                };
                data.tasks[i].report = Some(self.make_report(
                    ReportSubmission {
                        status: st,
                        summary: req.summary.unwrap_or_default(),
                        changed_files: req.changed_files,
                        verification: req.verification,
                        blockers: req.blockers,
                        questions: req.questions,
                        risk_points: req.risk_points,
                        acceptance_passed: None,
                        symbol_summary: None,
                    },
                    ts,
                ));
            }
            Ok((true, s, data.tasks[i].clone()))
        })
    }

    pub fn get_task(&self, task_id: &str) -> Result<TaskSnapshot, TaskBusError> {
        let g = self.lock();
        Ok(g.snapshot(g.data.tasks[Self::find_idx(&g.data.tasks, task_id)?].clone()))
    }
    pub fn latest_task(&self) -> Option<TaskSnapshot> {
        let g = self.lock();
        Some(g.snapshot(g.data.tasks.last()?.clone()))
    }
    pub fn recent_tasks(&self, limit: usize) -> Vec<TaskRecord> {
        let (g, red) = (self.lock(), self.redactor());
        g.data
            .tasks
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .map(|mut t| {
                Self::redact_task(&red, &mut t);
                t
            })
            .collect()
    }
    pub fn public_snapshot(&self, mut snap: TaskSnapshot) -> TaskSnapshot {
        Self::redact_task(&self.redactor(), &mut snap.task);
        snap
    }
    fn redact_task(red: &Redactor, task: &mut TaskRecord) {
        task.prompt = red.redact(TextKind::Source, &task.prompt);
        for l in [
            &mut task.constraints,
            &mut task.acceptance_criteria,
            &mut task.context_files,
        ] {
            red.redact_list(TextKind::Source, l);
        }
        red.redact_list(TextKind::Output, &mut task.acceptance_commands);
        if let Some(v) = &mut task.review_feedback {
            *v = red.redact(TextKind::Source, v);
        }
        if let Some(r) = &mut task.report {
            r.summary = red.redact(TextKind::Source, &r.summary);
            for l in [
                &mut r.changed_files,
                &mut r.blockers,
                &mut r.questions,
                &mut r.risk_points,
            ] {
                red.redact_list(TextKind::Source, l);
            }
            if let Some(v) = &mut r.verification {
                *v = red.redact(TextKind::Output, v);
            }
            if let Some(v) = &mut r.symbol_summary {
                *v = red.redact(TextKind::Source, v);
            }
        }
        for r in task
            .acceptance_history
            .iter_mut()
            .flat_map(|a| &mut a.results)
        {
            let k = crate::redact::text_kind_for_command(&r.command);
            (r.command, r.output_tail) = (red.redact(k, &r.command), red.redact(k, &r.output_tail));
        }
    }
    pub async fn wait_for_change(
        &self,
        task_id: &str,
        after_seq: u64,
        timeout: Duration,
    ) -> Result<TaskSnapshot, TaskBusError> {
        let (mut rx, dl) = (
            self.notify_tx.subscribe(),
            tokio::time::Instant::now() + timeout,
        );
        loop {
            let snap = self.get_task(task_id)?;
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            if snap.task.status.is_terminal() || snap.seq > after_seq || rem.is_zero() {
                return Ok(snap);
            }
            if !matches!(tokio::time::timeout(rem, rx.changed()).await, Ok(Ok(()))) {
                return self.get_task(task_id);
            }
        }
    }
    pub fn on_tool_start(&self, tool_name: &str) {
        let (mut g, ts) = (self.lock(), now());
        g.heartbeat.in_flight_calls = g.heartbeat.in_flight_calls.saturating_add(1);
        if tool_name == "report_task_done" {
            if g.heartbeat.acceptance_in_flight == 0 {
                g.heartbeat.acceptance_started_unix = crate::runtime_state::unix_now();
            }
            g.heartbeat.acceptance_in_flight = g.heartbeat.acceptance_in_flight.saturating_add(1);
        }
        (g.heartbeat.last_tool_name, g.heartbeat.last_activity_at) =
            (Some(tool_name.to_owned()), Some(ts.clone()));
        if let Some(i) = Self::active_idx(&g.data.tasks) {
            g.heartbeat.total_calls_for_task = g.heartbeat.total_calls_for_task.saturating_add(1);
            if g.data.tasks[i].status == TaskStatus::Claimed
                && !matches!(tool_name, "get_pending_task" | "report_task_done")
            {
                let s = g.seq.saturating_add(1);
                g.data.tasks[i].set_status(TaskStatus::Running, &ts, s);
                g.seq = s;
                let _ = self.notify_tx.send(s);
            }
        }
    }
    pub fn on_tool_finish(&self, tool_name: &str, ok: bool, duration_ms: u64) {
        let (mut g, ts) = (self.lock(), now());
        g.heartbeat.in_flight_calls = g.heartbeat.in_flight_calls.saturating_sub(1);
        g.heartbeat.completed_calls = g.heartbeat.completed_calls.saturating_add(1);
        if tool_name == "report_task_done" {
            g.heartbeat.acceptance_in_flight = g.heartbeat.acceptance_in_flight.saturating_sub(1);
        }
        (g.heartbeat.last_tool_name, g.heartbeat.last_activity_at) =
            (Some(tool_name.to_owned()), Some(ts.clone()));
        g.heartbeat.recent_tools.push(ToolTrace {
            tool: tool_name.to_owned(),
            ok,
            duration_ms,
            timestamp: ts,
        });
        let excess = g
            .heartbeat
            .recent_tools
            .len()
            .saturating_sub(MAX_RECENT_TOOLS);
        g.heartbeat.recent_tools.drain(..excess);
        if tool_name != "report_task_done" && Self::active_idx(&g.data.tasks).is_some() {
            g.seq = g.seq.saturating_add(1);
            let _ = self.notify_tx.send(g.seq);
        }
    }
    pub fn active_task_id(&self) -> Option<String> {
        let g = self.lock();
        Self::active_idx(&g.data.tasks).map(|i| g.data.tasks[i].task_id.clone())
    }
    pub fn in_flight_calls(&self) -> usize {
        self.lock().heartbeat.in_flight_calls
    }
}

fn validate_submit(
    req: &SubmitTaskRequest,
    sandbox: &SandboxPath,
) -> Result<(String, u64, u32), TaskBusError> {
    let bad = TaskBusError::InvalidInput;
    task_write_fence(&req.allowed_write_globs, &req.forbidden_paths)?;
    if req.template.is_some_and(TaskTemplate::is_read_only)
        && (!req.allowed_write_globs.is_empty() || !req.forbidden_paths.is_empty())
    {
        return Err(bad(
            "read-only task templates cannot configure write rules".into()
        ));
    }
    if req.prompt.trim().is_empty() {
        return Err(bad("prompt must not be empty".into()));
    }
    if req.acceptance_commands.len() > 16 {
        return Err(bad("at most 16 acceptance commands are allowed".into()));
    }
    if req
        .acceptance_commands
        .iter()
        .any(|c| c.trim().is_empty() || c.contains('\0'))
    {
        return Err(bad(
            "acceptance_commands must not be empty or contain NUL".into()
        ));
    }
    if let Some(cwd) = &req.acceptance_cwd {
        crate::shell::resolve_cwd_with_sandbox(sandbox, Some(cwd))
            .map_err(|e| bad(format!("invalid acceptance_cwd '{cwd}': {e}")))?;
    }
    let timeout = match req.acceptance_timeout_sec {
        Some(0) => {
            return Err(bad(
                "acceptance_timeout_sec must be between 1 and 600".into()
            ));
        }
        Some(s) => s.min(MAX_ACCEPTANCE_TIMEOUT_SEC),
        None => DEFAULT_ACCEPTANCE_TIMEOUT_SEC,
    };
    let retries = match req.max_acceptance_retries {
        Some(n) if !(1..=MAX_ACCEPTANCE_RETRIES_LIMIT).contains(&n) => {
            return Err(bad(format!(
                "max_acceptance_retries must be between 1 and {MAX_ACCEPTANCE_RETRIES_LIMIT}"
            )));
        }
        Some(n) => n,
        None => DEFAULT_MAX_ACCEPTANCE_RETRIES,
    };
    let mode = match req.mode.as_deref().unwrap_or("new") {
        m @ ("new" | "continue") => m.to_owned(),
        o => {
            return Err(bad(format!(
                "unsupported mode '{o}'; expected 'new' or 'continue'"
            )));
        }
    };
    Ok((mode, timeout, retries))
}
fn task_write_fence(a: &[String], f: &[String]) -> Result<WriteFence, TaskBusError> {
    WriteFence::new(a.iter().cloned(), f.iter().cloned())
        .map_err(|e| TaskBusError::InvalidInput(e.to_string()))
}
fn storage_path(sandbox: &SandboxPath) -> Result<PathBuf, TaskBusError> {
    for p in [
        sandbox.root().join(".mcp-trash"),
        sandbox.root().join(TASKS_PATH),
    ] {
        if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(TaskBusError::UnsafeStorage(p));
        }
    }
    Ok(sandbox.resolve_for_write(TASKS_PATH)?)
}
fn read_store(path: &Path) -> Result<Option<TaskStoreData>, TaskBusError> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Ok(Some(serde_json::from_slice(
            &crate::budgets::read_file(path, crate::budgets::TASK_STORE_BYTES)?,
        )?)),
        Ok(_) => Err(TaskBusError::UnsafeStorage(path.to_path_buf())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn persist_local(sandbox: &SandboxPath, bytes: &[u8]) -> Result<(), TaskBusError> {
    let path = storage_path(sandbox)?;
    fs::create_dir_all(path.parent().expect("tasks parent"))?;
    let path = storage_path(sandbox)?;
    let mut temp = NamedTempFile::new_in(path.parent().expect("tasks parent"))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    if storage_path(sandbox)? != path {
        return Err(TaskBusError::UnsafeStorage(path));
    }
    temp.persist(&path).map_err(|e| e.error)?;
    Ok(())
}
fn generate_task_id() -> String {
    let mut b = [0u8; 3];
    rand::fill(&mut b);
    format!(
        "task_{}_{:02x}{:02x}{:02x}",
        jiff::Timestamp::now().strftime("%Y%m%d_%H%M%S"),
        b[0],
        b[1],
        b[2]
    )
}
fn generate_nonce() -> String {
    let mut b = [0u8; 8];
    rand::fill(&mut b);
    format!("{:016x}", u64::from_be_bytes(b))
}
fn now() -> String {
    crate::fs_util::now_iso()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn sample_req(prompt: &str, force: bool) -> SubmitTaskRequest {
        SubmitTaskRequest {
            prompt: prompt.into(),
            mode: None,
            constraints: vec!["no unwrap".into()],
            acceptance_criteria: vec!["cargo test passes".into()],
            acceptance_commands: vec![],
            acceptance_cwd: None,
            acceptance_timeout_sec: None,
            max_acceptance_retries: None,
            template: None,
            context_files: vec!["src/main.rs".into()],
            allowed_write_globs: vec![],
            forbidden_paths: vec![],
            managed: None,
            lease_owner: None,
            workspace_root: None,
            review_feedback: None,
            base_head: Some("abc1234".into()),
            batch_id: None,
            batch_index: None,
            force,
        }
    }
    fn req_with(
        prompt: &str,
        force: bool,
        f: impl FnOnce(&mut SubmitTaskRequest),
    ) -> SubmitTaskRequest {
        let mut r = sample_req(prompt, force);
        f(&mut r);
        r
    }

    #[test]
    fn oversized_persist_keeps_previous_valid_store() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        bus.submit_task(sample_req("first", false)).unwrap();
        let before = fs::read(temp.path().join(TASKS_PATH)).unwrap();
        assert!(
            bus.submit_task(req_with("second", true, |r| r.constraints =
                vec!["x".repeat(crate::budgets::TASK_STORE_BYTES + 1)]))
                .is_err()
        );
        assert_eq!(fs::read(temp.path().join(TASKS_PATH)).unwrap(), before);
        assert_eq!(
            TaskBus::load(temp.path())
                .unwrap()
                .latest_task()
                .unwrap()
                .task
                .prompt,
            "first"
        );
    }

    #[test]
    fn read_only_result_nonce_is_unique_and_survives_claim_and_reload() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let first = bus
            .submit_task(req_with("Recon", false, |r| {
                r.template = Some(TaskTemplate::Recon)
            }))
            .unwrap();
        let nonce = first.nonce.as_deref().unwrap();
        assert!(nonce.len() == 16 && nonce.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            bus.claim_pending_task(Some(&first.task_id))
                .unwrap()
                .unwrap()
                .nonce,
            first.nonce
        );
        let reloaded = TaskBus::load(temp.path()).unwrap();
        assert_eq!(
            reloaded
                .claim_pending_task(Some(&first.task_id))
                .unwrap()
                .unwrap()
                .nonce,
            first.nonce
        );
        let second = reloaded
            .submit_task(req_with("Review", true, |r| {
                r.template = Some(TaskTemplate::Review)
            }))
            .unwrap()
            .nonce
            .unwrap();
        assert!(second.len() == 16 && second != nonce);
        assert!(
            reloaded
                .submit_task(req_with("Build", true, |r| r.template = Some(TaskTemplate::Build)))
                .unwrap()
                .nonce
                .is_none()
        );
    }

    #[test]
    fn readonly_templates_block_mutation_until_terminal() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        for template in [TaskTemplate::Recon, TaskTemplate::Review] {
            let task = bus
                .submit_task(req_with("Read-only task", false, |r| {
                    r.template = Some(template)
                }))
                .unwrap();
            assert_eq!(
                bus.check_mutation(None),
                Err(
                    "read-only delegated tasks cannot mutate the workspace or run mutating commands"
                )
            );
            bus.claim_pending_task(Some(&task.task_id)).unwrap();
            assert!(bus.check_mutation(None).is_err());
            bus.finalize_task(
                &task.task_id,
                FinalizeTaskRequest {
                    status: TaskStatus::Completed,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(bus.check_mutation(None), Ok(()));
        }
        assert_eq!(bus.check_mutation(None), Ok(()));
    }

    #[test]
    fn readonly_templates_reject_write_fence_configuration() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        for template in [TaskTemplate::Recon, TaskTemplate::Review] {
            assert!(matches!(
                bus.submit_task(req_with("RO", false, |r| {
                    r.template = Some(template);
                    r.allowed_write_globs.push("src/**".into());
                })),
                Err(TaskBusError::InvalidInput(_))
            ));
            assert!(matches!(
                bus.submit_task(req_with("RO", false, |r| {
                    r.template = Some(template);
                    r.forbidden_paths.push("secrets/**".into());
                })),
                Err(TaskBusError::InvalidInput(_))
            ));
        }
        assert!(
            bus.submit_task(req_with("RO", false, |r| {
                r.template = Some(TaskTemplate::Recon);
                r.acceptance_commands.push("cargo test".into());
            }))
            .is_ok()
        );
    }

    #[test]
    fn detected_approval_card_overrides_a_concurrent_completion() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let id = bus.submit_task(sample_req("Build", false)).unwrap().task_id;
        for (req, expected) in [
            (r#"{"status":"completed"}"#, TaskStatus::Completed),
            (r#"{"status":"needs_human"}"#, TaskStatus::Completed),
            (
                r#"{"status":"needs_human","approval_card":true,"summary":"Allow/Deny card"}"#,
                TaskStatus::NeedsHuman,
            ),
            (r#"{"status":"completed"}"#, TaskStatus::NeedsHuman),
        ] {
            assert_eq!(
                bus.finalize_task(&id, serde_json::from_str(req).unwrap())
                    .unwrap()
                    .status,
                expected
            );
        }
        assert!(bus.active_task_id().is_none());
    }

    #[tokio::test]
    async fn submit_claim_report_wakes_waiter_immediately() {
        let temp = tempdir().unwrap();
        let bus = Arc::new(TaskBus::load(temp.path()).unwrap());
        let created = bus
            .submit_task(sample_req("Implement feature", false))
            .unwrap();
        assert_eq!(
            (created.status, bus.active_task_id().as_deref()),
            (TaskStatus::Pending, Some(created.task_id.as_str()))
        );
        let claimed = bus
            .claim_pending_task(Some(&created.task_id))
            .unwrap()
            .unwrap();
        assert!(claimed.status == TaskStatus::Claimed && claimed.claimed_at.is_some());
        let (waiter_bus, task_id, seq) = (bus.clone(), created.task_id.clone(), claimed.seq);
        let waiter = tokio::spawn(async move {
            waiter_bus
                .wait_for_change(&task_id, seq, Duration::from_secs(5))
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = tokio::time::Instant::now();
        bus.report_task_done(
            &created.task_id,
            ReportSubmission {
                status: ReportStatus::Completed,
                summary: "All done".into(),
                changed_files: vec!["src/lib.rs".into()],
                verification: Some("cargo check ok".into()),
                blockers: vec![],
                questions: vec![],
                risk_points: vec![],
                acceptance_passed: None,
                symbol_summary: None,
            },
        )
        .unwrap();
        let snap = waiter.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(
            (snap.task.status, snap.task.report.unwrap().summary.as_str()),
            (TaskStatus::Completed, "All done")
        );
    }

    #[test]
    fn conflict_and_force_override_work() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let first = bus.submit_task(sample_req("First", false)).unwrap();
        assert!(
            matches!(bus.submit_task(sample_req("Second", false)).unwrap_err(), TaskBusError::Conflict(id) if id == first.task_id)
        );
        let second = bus.submit_task(sample_req("Second", true)).unwrap();
        assert_ne!(second.task_id, first.task_id);
        assert_eq!(
            bus.get_task(&first.task_id).unwrap().task.status,
            TaskStatus::Cancelled
        );
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(second.task_id.as_str())
        );
    }

    #[test]
    fn corrupt_tasks_json_fails_closed() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join(".mcp-trash")).unwrap();
        fs::write(temp.path().join(TASKS_PATH), "{not-valid-json").unwrap();
        assert!(TaskBus::load(temp.path()).is_err());
        assert_eq!(
            fs::read_to_string(temp.path().join(TASKS_PATH)).unwrap(),
            "{not-valid-json"
        );
    }

    #[test]
    fn heartbeat_tracks_inflight_and_promotes_claimed_to_running() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let task = bus.submit_task(sample_req("Analyze", false)).unwrap();
        bus.claim_pending_task(None).unwrap();
        bus.on_tool_start("code_search");
        assert_eq!(bus.in_flight_calls(), 1);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(
            (snap.task.status, snap.mcp_heartbeat.total_calls_for_task),
            (TaskStatus::Running, 1)
        );
        bus.on_tool_finish("code_search", true, 42);
        assert_eq!(bus.in_flight_calls(), 0);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(
            (
                snap.mcp_heartbeat.recent_tools.len(),
                snap.mcp_heartbeat.recent_tools[0].tool.as_str()
            ),
            (1, "code_search")
        );
    }

    #[test]
    fn legacy_tasks_json_deserializes_with_serde_defaults() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join(".mcp-trash")).unwrap();
        let legacy = serde_json::json!({"tasks": [{
            "task_id": "task_legacy_1", "mode": "new", "status": "completed", "prompt": "Legacy prompt",
            "constraints": [], "acceptance_criteria": ["old note"], "context_files": [], "review_feedback": null,
            "base_head": null, "created_at": "2026-01-01T00:00:00Z", "claimed_at": null,
            "updated_at": "2026-01-01T00:00:00Z", "completed_at": "2026-01-01T00:01:00Z",
            "report": {"status": "completed", "summary": "Done", "changed_files": [], "verification": null,
                "blockers": [], "questions": [], "reported_at": "2026-01-01T00:01:00Z"}, "seq": 1
        }]});
        fs::write(
            temp.path().join(TASKS_PATH),
            serde_json::to_string_pretty(&legacy).unwrap(),
        )
        .unwrap();
        let snap = TaskBus::load(temp.path())
            .unwrap()
            .get_task("task_legacy_1")
            .unwrap();
        assert_eq!(
            (
                snap.task.acceptance_timeout_sec,
                snap.task.max_acceptance_retries
            ),
            (
                DEFAULT_ACCEPTANCE_TIMEOUT_SEC,
                DEFAULT_MAX_ACCEPTANCE_RETRIES
            )
        );
        assert!(snap.task.acceptance_commands.is_empty() && snap.task.template.is_none());
        let rep = snap.task.report.unwrap();
        assert!(rep.risk_points.is_empty() && rep.acceptance_passed.is_none());
    }

    #[test]
    fn acceptance_cwd_validation_enforces_sandbox_and_unrestricted_mode() {
        let temp = tempdir().unwrap();
        let (root, sub, outside) = (
            temp.path().join("root"),
            temp.path().join("root/sub"),
            temp.path().join("outside"),
        );
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let sandbox_bus = TaskBus::load(&root).unwrap();
        for bad in ["../outside", "nope"] {
            assert!(matches!(
                sandbox_bus
                    .submit_task(req_with("bad", false, |r| r.acceptance_cwd = Some(bad.into()))),
                Err(TaskBusError::InvalidInput(_))
            ));
        }
        assert!(
            sandbox_bus
                .submit_task(req_with("good", true, |r| r.acceptance_cwd = Some("sub".into())))
                .is_ok()
        );
        let unrestricted_bus = TaskBus::load(&root).unwrap().with_unrestricted(true);
        assert!(
            unrestricted_bus
                .submit_task(req_with("abs", true, |r| r.acceptance_cwd =
                    Some(outside.display().to_string())))
                .is_ok()
        );
    }

    #[test]
    fn result_delimiters_avoid_html_angle_brackets() {
        let (open, close) = result_delimiters("9ca1047b3875d62e");
        assert_eq!(
            (open.as_str(), close.as_str()),
            (
                "[[[GL_RESULT_9ca1047b3875d62e]]]",
                "[[[END_GL_RESULT_9ca1047b3875d62e]]]"
            )
        );
        assert!(!open.contains(['<', '>']) && !close.contains(['<', '>']));
    }
}
