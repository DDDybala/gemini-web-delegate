use super::{
    MAX_MCP_BODY_BYTES,
    auth::{McpAuthState, SecretKey, authenticate_mcp, local_only},
    oauth::{self, OAuthState},
};
use axum::{
    Json, Router,
    extract::{Path as AxumPath, Query, State},
    http::StatusCode,
    middleware,
    routing::{get, post},
};
use gemlatch::{
    delegate::{
        DelegateError, DelegateErrorKind, DelegateOptions, DelegateReport, EXIT_COMPLETED,
        bound_report_value, execute_prepared_with_cancel, exit_code_for_status,
        exit_reason_for_status,
        orchestrate::{OrchestrateRequest, run_cross_review_loop, run_subtasks_dag},
        prepare_delegate, worktree,
    },
    exec::AllowlistExecutor,
    guard::ExecutionGuard,
    redact::TextKind,
    runtime_state::{
        DEFAULT_GC_MAX_AGE, DEFAULT_GC_MAX_BYTES, Isolation, Lease, ManagedTaskRequest,
        RuntimeState, new_managed_id, process_alive, unix_now, write_atomic,
    },
    sandbox::{ReadRootSpec, strip_verbatim_prefix},
    task_bus::{
        CancelTaskRequest, FinalizeTaskRequest, SubmitTaskRequest, TaskBus, TaskBusError,
        TaskRecord, TaskSnapshot, TaskStatus, TaskTemplate,
    },
    tools::{AgentTools, McpServer, tool_definitions_with_options},
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

type HttpError = (StatusCode, Json<Value>);
type HttpResult<T> = Result<T, HttpError>;
#[derive(Deserialize)]
struct WaitQuery {
    timeout_ms: Option<u64>,
    after_seq: Option<u64>,
}
#[derive(Deserialize)]
struct SwitchWorkspaceRequest {
    root: String,
}
#[derive(Deserialize)]
struct CooldownRequest {
    model: String,
    retry_after_sec: u64,
}

fn task_bus_status(e: &TaskBusError) -> StatusCode {
    match e {
        TaskBusError::Conflict(_) => StatusCode::CONFLICT,
        TaskBusError::NotFound(_) => StatusCode::NOT_FOUND,
        TaskBusError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
fn fs_mode(u: bool) -> &'static str {
    if u { "unrestricted" } else { "sandbox" }
}
fn err_json(s: StatusCode, c: &str, m: impl std::fmt::Display) -> HttpError {
    (s, Json(json!({"error": c, "message": m.to_string()})))
}
fn internal(m: impl std::fmt::Display) -> HttpError {
    err_json(StatusCode::INTERNAL_SERVER_ERROR, "runtime_error", m)
}
fn workspace_conflict(m: impl std::fmt::Display) -> HttpError {
    err_json(StatusCode::CONFLICT, "workspace_conflict", m)
}
fn busy_err(m: impl Into<String>, id: Option<String>) -> HttpError {
    (
        StatusCode::CONFLICT,
        Json(json!({"error": "workspace_busy", "message": m.into(), "active_task_id": id})),
    )
}
fn bus_err(e: TaskBusError) -> HttpError {
    (task_bus_status(&e), Json(json!({"error": e.to_string()})))
}
fn require_bus(srv: &McpServer) -> HttpResult<Arc<TaskBus>> {
    srv.task_bus().ok_or_else(|| {
        (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "delegate mode is disabled; restart with --enable-delegate"})),
        )
    })
}
fn task_action_resp(r: Result<TaskRecord, TaskBusError>, ab: usize) -> HttpResult<Json<Value>> {
    r.map(|r| Json(json!({"task_id": r.task_id, "status": r.status, "aborted_inflight": ab})))
        .map_err(bus_err)
}
fn has_retained_worktree(r: &DelegateReport) -> bool {
    r.isolation
        .as_ref()
        .is_some_and(|i| i.retained_worktree.is_some())
}
fn delegate_http_err(e: &DelegateError) -> HttpError {
    let st = match e.kind {
        DelegateErrorKind::WorkspaceConflict => StatusCode::CONFLICT,
        DelegateErrorKind::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        DelegateErrorKind::GateMismatch | DelegateErrorKind::LocalError => StatusCode::BAD_REQUEST,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    let mut b = json!({"ok": false, "exit_code": e.kind.exit_code(), "reason": e.kind.reason(), "detail": e.message});
    if let Some(r) = e.retry_after_sec {
        b["retry_after_sec"] = r.into();
    }
    (st, Json(b))
}
fn failure_report(id: &str, e: &DelegateError) -> DelegateReport {
    DelegateReport {
        task_id: id.into(),
        status: if e.kind == DelegateErrorKind::RateLimited {
            TaskStatus::RateLimited
        } else {
            TaskStatus::Failed
        },
        exit_code: e.kind.exit_code(),
        exit_reason: e.kind.reason().into(),
        summary: e.message.clone(),
        retry_after_sec: e.retry_after_sec,
        ..Default::default()
    }
}
pub(super) fn resolve_git_head(root: &Path) -> Option<String> {
    let mut c = std::process::Command::new("git");
    gemlatch::process::apply_hidden_windows_flags(&mut c)
        .current_dir(strip_verbatim_prefix(root))
        .args(["rev-parse", "--short", "HEAD"])
        .envs([("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0")]);
    c.output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub(super) struct WorkspaceManager {
    pub(super) workspace_lock: Mutex<HashMap<PathBuf, gemlatch::runtime_state::WorkspaceLock>>,
    pub(super) current: Arc<std::sync::RwLock<Arc<AgentTools>>>,
    pub(super) switch_lock: tokio::sync::Mutex<()>,
    pub(super) in_process: Mutex<HashMap<String, CancellationToken>>,
    pub(super) orchestrate_jobs: Mutex<HashMap<String, Value>>,
    pub(super) allowlist_path: PathBuf,
    pub(super) key_file_path: PathBuf,
    pub(super) allow_shell_exec: bool,
    pub(super) enable_delegate: bool,
    pub(super) unrestricted_fs: bool,
    pub(super) protected_paths: Vec<PathBuf>,
    pub(super) cli_read_roots: Vec<ReadRootSpec>,
    pub(super) allow_broad_read_root: bool,
    pub(super) no_redact: bool,
    pub(super) runtime: Option<Arc<RuntimeState>>,
    pub(super) redaction_key: Option<String>,
}

impl WorkspaceManager {
    pub(super) fn claim_workspace(&self, root: &Path) -> std::io::Result<()> {
        let root = std::fs::canonicalize(root)?;
        let mut locks = self
            .workspace_lock
            .lock()
            .map_err(|_| std::io::Error::other("workspace lock poisoned"))?;
        if let std::collections::hash_map::Entry::Vacant(e) = locks.entry(root) {
            let l = gemlatch::runtime_state::WorkspaceLock::acquire(e.key())?;
            e.insert(l);
        }
        Ok(())
    }
    pub(super) fn current_tools(&self) -> Arc<AgentTools> {
        self.current.read().expect("workspace RwLock").clone()
    }
    pub(super) fn replace_tools(&self, tools: AgentTools) {
        let mut s = self.current.write().expect("workspace RwLock");
        s.retire();
        *s = Arc::new(tools);
    }
    pub(super) fn build_tools(&self, root: &Path) -> super::AppResult<AgentTools> {
        let t = AgentTools::new_with_read_options(
            root,
            &self.allowlist_path,
            self.unrestricted_fs,
            self.protected_paths.clone(),
            self.cli_read_roots.clone(),
            self.allow_broad_read_root,
        )?
        .with_shell_exec(self.allow_shell_exec)
        .with_redaction(self.no_redact, self.redaction_key.as_deref())?;
        if self.runtime.is_some()
            && let Some(bus) = self.current_tools().task_bus()
        {
            Ok(t.with_task_bus(bus))
        } else {
            t.with_delegate(self.enable_delegate)
        }
    }
    fn build_tools_for(
        &self,
        root: &Path,
        iso: Option<&Isolation>,
    ) -> super::AppResult<AgentTools> {
        let mut t = self.build_tools(root)?;
        if let Some(i) = iso {
            t = t.with_isolation(i.branch.clone(), i.cargo_target_dir.clone());
        }
        Ok(t)
    }
    fn restore_original_tools(&self, orig: &Path) -> HttpResult<()> {
        if self.current_tools().root() != orig {
            self.replace_tools(self.build_tools(orig).map_err(internal)?);
        }
        Ok(())
    }
    fn retain_workspace_lock(&self, keep: &Path) -> HttpResult<()> {
        self.workspace_lock
            .lock()
            .map_err(internal)?
            .retain(|r, _| r == keep);
        Ok(())
    }
    fn managed_lease(&self) -> HttpResult<Option<Lease>> {
        self.runtime
            .as_ref()
            .map_or(Ok(None), |rt| rt.lease())
            .map_err(internal)
    }
    fn runtime(&self) -> HttpResult<&RuntimeState> {
        self.runtime.as_deref().ok_or_else(|| {
            err_json(
                StatusCode::FORBIDDEN,
                "delegate_disabled",
                "managed tasks require --enable-delegate",
            )
        })
    }
    fn active_lease_for(&self, id: &str, msg: &str) -> HttpResult<Lease> {
        self.managed_lease()?
            .filter(|l| l.task_id == id)
            .ok_or_else(|| workspace_conflict(msg))
    }
    pub(super) fn cancel_in_process(&self, id: &str) -> bool {
        self.in_process
            .lock()
            .ok()
            .and_then(|m| m.get(id).cloned())
            .is_some_and(|t| {
                t.cancel();
                true
            })
    }
    fn has_in_process(&self, id: &str) -> bool {
        self.in_process
            .lock()
            .ok()
            .is_some_and(|m| m.contains_key(id))
    }

    pub(super) async fn switch_root(&self, new_root: &Path) -> HttpResult<Value> {
        let _sg = self.switch_lock.lock().await;
        if let Some(l) = self.managed_lease()? {
            return Err(workspace_conflict(format!(
                "workspace is leased to task {}",
                l.task_id
            )));
        }
        let cur = self.current_tools();
        if let Some(bus) = cur.task_bus() {
            if let Some(aid) = bus.active_task_id() {
                return Err(busy_err(
                    format!("cannot switch workspace while task {aid} is active"),
                    Some(aid),
                ));
            }
            if bus.in_flight_calls() > 0 {
                return Err(busy_err(
                    "cannot switch workspace while MCP tool calls are in flight",
                    None,
                ));
            }
        }
        let Ok(_mg) = cur.mutation_lock().try_lock() else {
            return Err(busy_err(
                "cannot switch workspace while a tool operation is running",
                cur.task_bus().and_then(|b| b.active_task_id()),
            ));
        };
        if new_root.as_os_str().is_empty() || !new_root.is_dir() {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "invalid_root",
                "root must be a non-empty existing directory",
            ));
        }
        if !self.unrestricted_fs {
            AllowlistExecutor::ensure_outside_root(new_root, &self.allowlist_path)
                .map_err(|e| err_json(StatusCode::BAD_REQUEST, "allowlist_inside_root", e))?;
            if self.key_file_path.exists() {
                AllowlistExecutor::ensure_outside_root(new_root, &self.key_file_path).map_err(
                    |e| {
                        err_json(
                            StatusCode::BAD_REQUEST,
                            "key_file_inside_root",
                            format!("secret.key cannot reside inside --root in sandbox mode: {e}"),
                        )
                    },
                )?;
            }
        }
        self.claim_workspace(new_root).map_err(workspace_conflict)?;
        let prev = strip_verbatim_prefix(cur.root()).display().to_string();
        let next = self.build_tools(new_root).map_err(|e| {
            let _ = self.retain_workspace_lock(cur.root());
            err_json(StatusCode::BAD_REQUEST, "workspace_init_failed", e)
        })?;
        let disp = strip_verbatim_prefix(next.root()).display().to_string();
        self.replace_tools(next);
        self.retain_workspace_lock(self.current_tools().root())?;
        Ok(
            json!({"status": "ok", "previous_root": prev, "root": disp, "fs_mode": fs_mode(self.unrestricted_fs), "unrestricted_fs": self.unrestricted_fs}),
        )
    }

    pub(super) async fn submit_task(&self, mut req: SubmitTaskRequest) -> HttpResult<Value> {
        let _sg = self.switch_lock.lock().await;
        let cur = self.current_tools();
        let bus = cur.task_bus().ok_or_else(|| {
            err_json(
                StatusCode::FORBIDDEN,
                "delegate_disabled",
                "restart with --enable-delegate",
            )
        })?;
        if let Some(exp) = &req.workspace_root
            && std::fs::canonicalize(exp).ok().as_deref() != Some(cur.root())
        {
            return Err(workspace_conflict(
                "gateway workspace changed during delegate preflight",
            ));
        }
        match self.managed_lease()? {
            Some(l)
                if req.lease_owner.as_deref() == Some(&l.task_id)
                    && req.template == Some(TaskTemplate::Review)
                    && req.managed.is_none()
                    && !req.force
                    && bus
                        .get_task(&l.task_id)
                        .is_ok_and(|s| s.task.status == TaskStatus::Completed) => {}
            Some(l) => {
                return Err(workspace_conflict(format!(
                    "workspace is leased to task {}",
                    l.task_id
                )));
            }
            None if req.lease_owner.is_some() => {
                return Err(workspace_conflict("managed task lease is no longer active"));
            }
            None => {}
        }
        let map_bus = |e: TaskBusError| {
            (
                task_bus_status(&e),
                Json(json!({"error": cur.redactor().redact(TextKind::Source, &e.to_string())})),
            )
        };
        let Some(mreq) = req.managed.clone() else {
            if req.base_head.is_none() {
                req.base_head = resolve_git_head(cur.root());
            }
            let rt = req
                .lease_owner
                .as_ref()
                .map(|_| self.runtime())
                .transpose()?;
            let rec = bus
                .submit_task_at(req, cur.sandbox(), None, None)
                .map_err(map_bus)?;
            let mut resp = json!({"task_id": rec.task_id, "status": rec.status, "seq": rec.seq, "nonce": rec.nonce, "base_head": rec.base_head});
            if let Some(rt) = rt {
                resp["report_path"] = json!(strip_verbatim_prefix(
                    rt.full_report_path(&rec.task_id).map_err(internal)?
                ));
            }
            return Ok(resp);
        };
        let rt = self.runtime()?;
        let _mg = cur
            .mutation_lock()
            .try_lock()
            .map_err(|_| workspace_conflict("a workspace mutation is in progress"))?;
        if bus.in_flight_calls() != 0 || bus.active_task_id().is_some_and(|_| !req.force) {
            return Err(workspace_conflict(
                "a delegated task or tool call is in progress",
            ));
        }
        let id = new_managed_id();
        let lease = worktree::prepare(cur.root(), &id, &mreq)
            .await
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, "invalid_isolation", e))?;
        let pre_registered = mreq.worker_pid == Some(std::process::id());
        if pre_registered && let Ok(mut m) = self.in_process.lock() {
            m.insert(id.clone(), CancellationToken::new());
        }
        rt.set_lease(&lease).map_err(|e| {
            if pre_registered && let Ok(mut m) = self.in_process.lock() {
                m.remove(&id);
            }
            internal(e)
        })?;
        let prep = async {
            worktree::create(&lease, rt).await.map_err(internal)?;
            self.claim_workspace(&lease.original_root).map_err(internal)?; self.claim_workspace(&lease.active_root).map_err(internal)?;
            let tools = lease.isolation.as_ref().map(|iso| self.build_tools_for(&lease.active_root, Some(iso))).transpose().map_err(internal)?;
            req.base_head = lease.isolation.as_ref().map(|i| i.base.clone()).or_else(|| resolve_git_head(cur.root()));
            let rec = bus.submit_task_at(req, tools.as_ref().map_or(cur.sandbox(), |t| t.sandbox()), Some(id.clone()), lease.isolation.as_ref().map(|i| i.branch.clone())).map_err(map_bus)?;
            if let Some(tools) = tools { self.replace_tools(tools); }
            Ok(json!({"task_id": rec.task_id, "status": rec.status, "seq": rec.seq, "nonce": rec.nonce, "base_head": rec.base_head, "report_path": strip_verbatim_prefix(rt.full_report_path(&id).map_err(internal)?), "root": strip_verbatim_prefix(&lease.active_root), "isolation_branch": rec.isolation_branch}))
        }.await;
        if prep.is_err() {
            if pre_registered && let Ok(mut m) = self.in_process.lock() {
                m.remove(&id);
            }
            if worktree::remove(&lease, rt).await.is_ok() {
                rt.clear_lease().map_err(internal)?;
                self.retain_workspace_lock(cur.root())?;
            } else {
                let mut l = lease;
                (l.worker_pid, l.expires_at) = (None, jiff::Timestamp::now());
                rt.set_lease(&l).map_err(internal)?;
            }
        }
        prep
    }

    pub(super) fn task_response(&self, snap: TaskSnapshot, ledger: String) -> HttpResult<Value> {
        let report = if snap.task.managed && snap.task.status.is_terminal() {
            let saved = self
                .runtime()?
                .completed_report(&snap.task.task_id)
                .map_err(internal)?;
            saved.filter(|r| {
                !self
                    .managed_lease()
                    .ok()
                    .flatten()
                    .is_some_and(|l| l.task_id == snap.task.task_id)
                    || has_retained_worktree(r)
            })
        } else {
            None
        };
        Ok(
            json!({"task": snap.task, "mcp_heartbeat": snap.mcp_heartbeat, "seq": snap.seq, "ledger_summary": ledger, "delegate_report": report}),
        )
    }
    pub(super) async fn resume_managed_workspace(&self) -> super::AppResult<()> {
        let Some(rt) = &self.runtime else {
            return Ok(());
        };
        if let Some(l) = rt.lease()? {
            self.claim_workspace(&l.original_root)?;
            if l.active_root.is_dir() {
                self.claim_workspace(&l.active_root)?;
            }
            let stale = l.expired() || l.worker_pid.is_some_and(|p| !process_alive(p));
            let (root, iso) = if l.active_root.is_dir() && !stale {
                (&l.active_root, l.isolation.as_ref())
            } else {
                (&l.original_root, None)
            };
            self.replace_tools(self.build_tools_for(root, iso)?);
        }
        Ok(())
    }
    pub(super) fn monitor_managed_tasks(
        self: &Arc<Self>,
        guard: ExecutionGuard,
        shutdown: CancellationToken,
    ) {
        if self.runtime.is_none() {
            return;
        }
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            mgr.run_gc().await;
            let (mut timer, mut ticks) = (tokio::time::interval(Duration::from_secs(2)), 0u64);
            loop {
                tokio::select! { _ = shutdown.cancelled() => return, _ = timer.tick() => { mgr.monitor_tick(&guard).await; ticks = ticks.saturating_add(1); if ticks.is_multiple_of(300) { mgr.run_gc().await; } } }
            }
        });
    }
    async fn run_gc(&self) {
        let Some(rt) = &self.runtime else {
            return;
        };
        let (lease, cur) = (rt.lease().ok().flatten(), self.current_tools());
        let repo = lease
            .as_ref()
            .and_then(|l| l.isolation.as_ref())
            .map(|i| i.repo_root.as_path())
            .or_else(|| Some(cur.root()));
        let _ = rt.gc_reports(
            DEFAULT_GC_MAX_AGE,
            DEFAULT_GC_MAX_BYTES,
            lease.as_ref().map(|l| l.task_id.as_str()),
        );
        let _ = worktree::gc_orphan_worktrees(
            lease
                .as_ref()
                .and_then(|l| l.isolation.as_ref())
                .map(|i| i.worktree_path.as_path()),
            repo,
        )
        .await;
    }
    async fn monitor_tick(&self, guard: &ExecutionGuard) {
        let _sg = self.switch_lock.lock().await;
        let Some(rt) = &self.runtime else {
            return;
        };
        if let Ok(Some(r)) = rt.recovery_diagnostic()
            && r.next_retry_unix > unix_now()
        {
            return;
        }
        let Ok(Some(lease)) = self.managed_lease() else {
            return;
        };
        if self.has_in_process(&lease.task_id) {
            return;
        }
        let dead = lease
            .worker_pid
            .is_some_and(|p| p != std::process::id() && !process_alive(p));
        if !lease.expired() && !dead && lease.worker_pid != Some(std::process::id()) {
            return;
        }
        guard.cancel_all();
        if let Some(bus) = self.current_tools().task_bus() {
            if let Some(a) = bus.active_task_id() {
                let _ = bus.finalize_task(
                    &a,
                    FinalizeTaskRequest {
                        status: TaskStatus::TimedOut,
                        summary: Some("managed execution deadline or owner lost".into()),
                        abort_inflight: true,
                        ..Default::default()
                    },
                );
            }
            if bus.in_flight_calls() > 0 {
                return;
            }
        }
        if let Err((_, body)) = self.recover(&lease).await {
            let _ = rt.record_recovery(
                Some(&lease.task_id),
                "blocked",
                &self
                    .current_tools()
                    .redactor()
                    .redact(TextKind::Source, &body.0.to_string()),
            );
        }
    }
    async fn recover(&self, lease: &Lease) -> HttpResult<()> {
        let (rt, bus) = (
            self.runtime()?,
            self.current_tools()
                .task_bus()
                .ok_or_else(|| internal("task bus is unavailable"))?,
        );
        if let Some(a) = bus.active_task_id()
            && a != lease.task_id
        {
            bus.cancel_task(&a).map_err(internal)?;
        }
        if let Some(saved) = rt.completed_report(&lease.task_id).map_err(internal)? {
            return if has_retained_worktree(&saved) {
                self.finish(lease, saved).await.map(|_| ())
            } else {
                self.release(lease, rt).await
            };
        }
        if bus.get_task(&lease.task_id).is_err() {
            return self.release(lease, rt).await;
        }
        let st = TaskStatus::TimedOut;
        self.finish(
            lease,
            DelegateReport {
                task_id: lease.task_id.clone(),
                status: st,
                exit_code: exit_code_for_status(st),
                exit_reason: exit_reason_for_status(st).into(),
                summary: "The gateway recovered the managed task lease.".into(),
                partial_output: true,
                ..Default::default()
            },
        )
        .await
        .map(|_| ())
    }
    async fn finish(
        &self,
        lease: &Lease,
        mut report: DelegateReport,
    ) -> HttpResult<DelegateReport> {
        let (rt, cur) = (self.runtime()?, self.current_tools());
        let bus = cur
            .task_bus()
            .ok_or_else(|| internal("task bus is unavailable"))?;
        let _mg = cur.mutation_lock().lock().await;
        let mut val = serde_json::to_value(&report).map_err(internal)?;
        for f in [
            "summary",
            "changed_files",
            "git_diff_stat",
            "acceptance_summary",
            "blockers",
            "questions",
            "risk_points",
            "review",
            "web_reply_excerpt",
            "action_required",
        ] {
            if let Some(v) = val.get_mut(f) {
                cur.redactor().redact_value(v);
            }
        }
        report = serde_json::from_value(val).map_err(internal)?;
        if !report.status.is_terminal() {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "invalid_status",
                "terminal report required",
            ));
        }
        let snap = bus.get_task(&lease.task_id).map_err(internal)?;
        let success =
            report.exit_code == EXIT_COMPLETED && snap.task.status == TaskStatus::Completed;
        report.isolation = worktree::collect(lease, rt, success, cur.redactor())
            .await
            .map_err(internal)?;
        let acc_ok = snap.task.acceptance_commands.is_empty()
            || report.acceptance_passed == Some(true)
            || snap.task.report.as_ref().and_then(|r| r.acceptance_passed) == Some(true);
        if success
            && acc_ok
            && lease.isolation.as_ref().is_some_and(|i| i.auto_merge)
            && let Some(iso) = report.isolation.as_mut()
        {
            worktree::try_auto_merge(lease, rt, iso).await;
        }
        if !snap.task.status.is_terminal() {
            bus.finalize_task(
                &lease.task_id,
                FinalizeTaskRequest {
                    status: report.status,
                    summary: Some(report.summary.clone()),
                    changed_files: report.changed_files.clone(),
                    blockers: report.blockers.clone(),
                    questions: report.questions.clone(),
                    risk_points: report.risk_points.clone(),
                    ..Default::default()
                },
            )
            .map_err(internal)?;
        }
        let fp = rt.full_report_path(&lease.task_id).map_err(internal)?;
        gemlatch::delegate::update_managed_full_report(&fp, &report).map_err(internal)?;
        report.report_path = Some(strip_verbatim_prefix(&fp).display().to_string());
        rt.set_completed_report(&report).map_err(internal)?;
        if has_retained_worktree(&report) {
            rt.record_recovery(
                Some(&lease.task_id),
                "blocked",
                "artifact preservation incomplete; worktree retained",
            )
            .map_err(internal)?;
            self.restore_original_tools(&lease.original_root)?;
        } else {
            self.release(lease, rt).await?;
        }
        Ok(report)
    }
    async fn finish_by_id(&self, id: &str, report: DelegateReport) -> HttpResult<DelegateReport> {
        let _sg = self.switch_lock.lock().await;
        let rt = self.runtime()?;
        if let Some(saved) = rt.completed_report(id).map_err(internal)? {
            if let Some(l) = self.managed_lease()?.filter(|l| l.task_id == id)
                && !has_retained_worktree(&saved)
            {
                self.release(&l, rt).await?;
            }
            return Ok(saved);
        }
        self.finish(
            &self.active_lease_for(id, "task lease is no longer active")?,
            report,
        )
        .await
    }
    async fn release(&self, lease: &Lease, rt: &RuntimeState) -> HttpResult<()> {
        self.restore_original_tools(&lease.original_root)?;
        if rt
            .completed_report(&lease.task_id)
            .map_err(internal)?
            .is_some_and(|r| has_retained_worktree(&r))
        {
            return Err(workspace_conflict(
                "recovery artifact is incomplete; worktree retained",
            ));
        }
        worktree::remove(lease, rt).await.map_err(internal)?;
        rt.clear_lease().map_err(internal)?;
        self.retain_workspace_lock(&std::fs::canonicalize(&lease.original_root).map_err(internal)?)
    }
    async fn run_in_process_delegate(
        self: &Arc<Self>,
        mut opts: DelegateOptions,
        port: u16,
        shutdown: CancellationToken,
    ) -> Result<Result<DelegateReport, Value>, DelegateError> {
        (opts.port, opts.auto_bootstrap) = (port, false);
        let (detach, override_path) = (opts.detach, opts.report_path.clone());
        let mut managed = opts.managed.take().unwrap_or_else(|| ManagedTaskRequest {
            timeout_sec: opts.timeout_sec.saturating_add(60),
            ..Default::default()
        });
        managed.worker_pid = Some(std::process::id());
        opts.managed = Some(managed);
        let prepared = Box::pin(prepare_delegate(opts)).await?;
        let (id, session_url, cancel) = (
            prepared.submitted.task_id.clone(),
            prepared.session_url(),
            shutdown.child_token(),
        );
        if let Ok(mut m) = self.in_process.lock() {
            m.insert(id.clone(), cancel.clone());
        }
        let ((tx, rx), mgr, tid) = (
            tokio::sync::oneshot::channel(),
            Arc::clone(self),
            id.clone(),
        );
        tokio::spawn(async move {
            struct Guard(Arc<WorkspaceManager>, String);
            impl Drop for Guard {
                fn drop(&mut self) {
                    if let Ok(mut m) = self.0.in_process.lock() {
                        m.remove(&self.1);
                    }
                }
            }
            let _guard = Guard(Arc::clone(&mgr), tid.clone());
            let raw = match Box::pin(execute_prepared_with_cancel(prepared, cancel)).await {
                Ok(r) => r,
                Err(e) => failure_report(&tid, &e),
            };
            let res = match mgr.finish_by_id(&tid, raw).await {
                Ok(mut r) => {
                    if let (Some(target), Some(src)) = (override_path, r.report_path.as_deref()) {
                        let ok = (|| -> std::io::Result<()> {
                            if let Some(p) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
                                std::fs::create_dir_all(p)?;
                            }
                            write_atomic(
                                &std::path::absolute(target)?,
                                &gemlatch::budgets::read_file(
                                    Path::new(src),
                                    gemlatch::budgets::REPORT_BYTES,
                                )?,
                            )
                        })()
                        .is_ok();
                        if !ok {
                            r.blockers.push("could not copy the report to --report-path; the runtime copy is available".into());
                        }
                    }
                    Ok(r)
                }
                Err((_, b)) => Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    b.0.to_string(),
                )),
            };
            drop(_guard);
            let _ = tx.send(res);
        });
        if detach {
            return Ok(Err(
                json!({"task_id": id, "status": "running", "in_process": true, "worker_pid": std::process::id(), "session_url": session_url}),
            ));
        }
        Ok(Ok(rx.await.map_err(|_| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                "in-process delegate channel closed",
            )
        })??))
    }
}

#[derive(Clone)]
pub(super) struct LocalAppState {
    pub(super) server: McpServer,
    pub(super) manager: Arc<WorkspaceManager>,
    pub(super) port: u16,
    pub(super) shutdown: CancellationToken,
}
#[cfg(test)]
#[allow(dead_code)]
pub(super) fn app(
    s: McpServer,
    m: Arc<WorkspaceManager>,
    k: SecretKey,
    p: u16,
    sh: CancellationToken,
) -> Router {
    app_inner(s, m, k, p, sh, MAX_MCP_BODY_BYTES, None)
}
pub(super) fn app_with_oauth(
    s: McpServer,
    m: Arc<WorkspaceManager>,
    k: SecretKey,
    p: u16,
    sh: CancellationToken,
    oauth: Option<(OAuthState, String)>,
) -> Router {
    app_inner(s, m, k, p, sh, MAX_MCP_BODY_BYTES, oauth)
}
#[cfg(test)]
pub(super) fn app_with_max_mcp_body(
    s: McpServer,
    m: Arc<WorkspaceManager>,
    k: SecretKey,
    p: u16,
    sh: CancellationToken,
    max: usize,
) -> Router {
    app_inner(s, m, k, p, sh, max, None)
}

async fn post_delegate(
    State(st): State<LocalAppState>,
    Json(opts): Json<DelegateOptions>,
) -> HttpResult<Json<Value>> {
    match st
        .manager
        .run_in_process_delegate(opts, st.port, st.shutdown.clone())
        .await
    {
        Ok(Ok(r)) => Ok(Json(serde_json::to_value(r).map_err(internal)?)),
        Ok(Err(d)) => Ok(Json(d)),
        Err(e) => Err(delegate_http_err(&e)),
    }
}
async fn run_orchestrate_inner(
    st: LocalAppState,
    req: OrchestrateRequest,
) -> Result<Value, DelegateError> {
    let max_b = (req.opts.max_stdout_bytes < usize::MAX).then_some(req.opts.max_stdout_bytes);
    let run_one = {
        let st = st.clone();
        move |mut opts: DelegateOptions| {
            let st = st.clone();
            async move {
                opts.detach = false;
                let mb = (opts.max_stdout_bytes < usize::MAX).then_some(opts.max_stdout_bytes);
                match st
                    .manager
                    .run_in_process_delegate(opts, st.port, st.shutdown.clone())
                    .await?
                {
                    Ok(r) => Ok(bound_report_value(&r, mb)),
                    Err(v) => Ok(v),
                }
            }
        }
    };
    if !req.subtasks.is_empty() {
        return run_subtasks_dag(req, move |sub, cr| {
            let f = run_one.clone();
            async move {
                let mut v = f(sub.clone()).await?;
                run_cross_review_loop(&sub, &mut v, cr, f).await;
                Ok(v)
            }
        })
        .await
        .map_err(|m| DelegateError::new(DelegateErrorKind::LocalError, m));
    }
    let mut build_val = match st
        .manager
        .run_in_process_delegate(req.opts.clone(), st.port, st.shutdown.clone())
        .await?
    {
        Ok(r) => bound_report_value(&r, max_b),
        Err(v) => return Ok(v),
    };
    run_cross_review_loop(&req.opts, &mut build_val, req.cross_review, run_one).await;
    Ok(build_val)
}
async fn post_orchestrate(
    State(st): State<LocalAppState>,
    Json(mut req): Json<OrchestrateRequest>,
) -> HttpResult<Json<Value>> {
    req.opts.port = st.port;
    if req.opts.detach && (!req.subtasks.is_empty() || req.cross_review.enabled) {
        req.opts.detach = false;
        let jid = new_managed_id();
        if let Ok(mut m) = st.manager.orchestrate_jobs.lock() {
            m.insert(jid.clone(), json!({"job_id": jid, "status": "running"}));
        }
        let (st2, j2) = (st.clone(), jid.clone());
        tokio::spawn(async move {
            let out = match run_orchestrate_inner(st2.clone(), req).await {
                Ok(v) => json!({"job_id": j2, "status": "completed", "result": v}),
                Err(e) => {
                    json!({"job_id": j2, "status": "failed", "reason": e.kind.reason(), "detail": e.message, "exit_code": e.kind.exit_code()})
                }
            };
            if let Ok(mut m) = st2.manager.orchestrate_jobs.lock() {
                m.insert(j2, out);
            }
        });
        return Ok(Json(json!({"job_id": jid, "status": "running"})));
    }
    run_orchestrate_inner(st, req)
        .await
        .map(Json)
        .map_err(|e| delegate_http_err(&e))
}

fn app_inner(
    server: McpServer,
    manager: Arc<WorkspaceManager>,
    key: SecretKey,
    port: u16,
    shutdown: CancellationToken,
    max_body_bytes: usize,
    oauth: Option<(OAuthState, String)>,
) -> Router {
    let (allow_shell, enable_del, enable_jobs, tool_count) = (
        server.allow_shell_exec(),
        server.enable_delegate(),
        server.enable_async_jobs(),
        tool_definitions_with_options(server.tool_options()).len(),
    );
    let mut origins = vec![
        "https://gemini.google.com:443".into(),
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
    ];
    if let Some((_, ref h)) = oauth {
        origins.extend([format!("https://{h}"), format!("https://{h}:443")]);
    }
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(Some(Duration::from_secs(15)))
        .with_cancellation_token(shutdown.clone())
        .disable_allowed_hosts()
        .with_allowed_origins(origins)
        .enforce_origin_validation();
    let (guard, local_state) = (
        server.execution_guard(),
        LocalAppState {
            server: server.clone(),
            manager,
            port,
            shutdown,
        },
    );
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let mcp = Router::new()
        .route_service("/mcp/{secret_key}", service.clone())
        .route_layer(middleware::from_fn_with_state(
            McpAuthState {
                key: Arc::new(key),
                max_body_bytes,
            },
            authenticate_mcp,
        ));
    let oauth_router = oauth.map(|(os, _)| {
        oauth::routes(os.clone()).merge(Router::new().route_service("/mcp", service).route_layer(
            middleware::from_fn_with_state(os, oauth::authenticate_bearer_or_cors),
        ))
    });
    let local = Router::new()
        .route("/health", get(move |State(st): State<LocalAppState>| async move {
            let t = st.manager.current_tools(); let (bus, unf) = (t.task_bus(), t.is_unrestricted());
            Json(json!({
                "status": "ok", "version": env!("CARGO_PKG_VERSION"), "tools": tool_count, "shell_exec": allow_shell, "delegate": enable_del, "async_jobs": enable_jobs,
                "redaction": t.redactor().is_enabled(), "snapshot_recovery": t.recovery_status(),
                "managed_recovery": st.manager.runtime.as_ref().map(|rt| match rt.recovery_diagnostic() { Ok(v) => json!(v), Err(e) => json!({"status": "blocked", "reason": e.to_string()}) }),
                "lease_error": st.manager.managed_lease().err().map(|(_, b)| b.0),
                "isolation_lease": st.manager.managed_lease().ok().flatten().and_then(|l| l.isolation.map(|i| json!({"task_id": l.task_id, "branch": i.branch, "expires_at": l.expires_at.to_string()}))),
                "extra_read_roots_count": t.read_roots().len(), "root": strip_verbatim_prefix(t.root()).display().to_string(), "fs_mode": fs_mode(unf), "unrestricted_fs": unf,
                "toolchains": gemlatch::process::probe_toolchains(), "active_task_id": bus.as_ref().and_then(|b| b.active_task_id()), "in_flight_calls": bus.as_ref().map_or(0, |b| b.in_flight_calls()),
            }))
        }))
        .route("/local/workspace", get(|State(st): State<LocalAppState>| async move {
            let t = st.manager.current_tools(); let unf = t.is_unrestricted();
            Json(json!({ "root": strip_verbatim_prefix(t.root()).display().to_string(), "fs_mode": fs_mode(unf), "unrestricted_fs": unf, "read_roots": t.read_roots().iter().map(|rr| json!({"alias": rr.alias, "root": strip_verbatim_prefix(&rr.root).display().to_string()})).collect::<Vec<_>>(), "protected_paths": t.protected_paths().iter().map(|p| strip_verbatim_prefix(p).display().to_string()).collect::<Vec<_>>(), "redaction": t.redaction_config(), "redaction_key_file": st.manager.redaction_key.as_ref().map(|_| &st.manager.key_file_path) }))
        }).post(|State(st): State<LocalAppState>, Json(r): Json<SwitchWorkspaceRequest>| async move { st.manager.switch_root(Path::new(&r.root)).await.map(Json) }))
        .route("/abort", post(move || { let g = guard.clone(); async move { Json(json!({"cancelled": g.cancel_all()})) } }))
        .route("/local/delegate", post(post_delegate))
        .route("/local/orchestrate", post(post_orchestrate))
        .route("/local/jobs/{id}", get(|State(st): State<LocalAppState>, AxumPath(id): AxumPath<String>| async move { st.manager.orchestrate_jobs.lock().map_err(internal)?.get(&id).cloned().map(Json).ok_or_else(|| err_json(StatusCode::NOT_FOUND, "not_found", format!("job not found: {id}"))) }))
        .route("/local/models/cooldowns", get(|State(st): State<LocalAppState>| async move { st.manager.runtime()?.cooldowns().map(Json).map_err(internal) }).post(|State(st): State<LocalAppState>, Json(r): Json<CooldownRequest>| async move { let m = st.manager.current_tools().redactor().redact(TextKind::Source, &r.model); st.manager.runtime()?.record_cooldown(&m, r.retry_after_sec).map_err(internal)?; Ok::<_, HttpError>(Json(json!({"recorded": true}))) }))
        .route("/local/tasks", post(|State(st): State<LocalAppState>, Json(r): Json<SubmitTaskRequest>| async move { st.manager.submit_task(r).await.map(Json) }).get(|State(st): State<LocalAppState>| async move { let b = require_bus(&st.server)?; Ok::<_, HttpError>(Json(json!({"active_task_id": b.active_task_id(), "in_flight_calls": b.in_flight_calls(), "latest": b.latest_task().map(|s| b.public_snapshot(s)), "recent": b.recent_tasks(3), "ledger_summary": st.server.ledger_summary()}))) }))
        .route("/local/tasks/{id}", get(|State(st): State<LocalAppState>, AxumPath(id): AxumPath<String>| async move { let b = require_bus(&st.server)?; st.manager.task_response(b.public_snapshot(b.get_task(&id).map_err(bus_err)?), st.server.ledger_summary()).map(Json) }))
        .route("/local/tasks/{id}/wait", get(|State(st): State<LocalAppState>, AxumPath(id): AxumPath<String>, Query(q): Query<WaitQuery>| async move { let b = require_bus(&st.server)?; let snap = b.wait_for_change(&id, q.after_seq.unwrap_or(0), Duration::from_millis(q.timeout_ms.unwrap_or(25_000).min(30_000))).await.map_err(bus_err)?; st.manager.task_response(b.public_snapshot(snap), st.server.ledger_summary()).map(Json) }))
        .route("/local/tasks/{id}/cancel", post(|State(st): State<LocalAppState>, AxumPath(id): AxumPath<String>, body: Option<Json<CancelTaskRequest>>| async move { let b = require_bus(&st.server)?; st.manager.cancel_in_process(&id); let ab = if body.map(|Json(v)| v).unwrap_or_default().abort_inflight { st.server.execution_guard().cancel_all() } else { 0 }; task_action_resp(b.cancel_task(&id), ab) }))
        .route("/local/tasks/{id}/finalize", post(|State(st): State<LocalAppState>, AxumPath(id): AxumPath<String>, Json(r): Json<FinalizeTaskRequest>| async move { let b = require_bus(&st.server)?; let ab = if r.abort_inflight { st.server.execution_guard().cancel_all() } else { 0 }; task_action_resp(b.finalize_task(&id, r), ab) }))
        .route("/local/tasks/{id}/finish", post(|State(st): State<LocalAppState>, AxumPath(id): AxumPath<String>, Json(r): Json<DelegateReport>| async move { if r.task_id != id { return Err(err_json(StatusCode::BAD_REQUEST, "invalid_task_id", "report task ID does not match the URL")); } st.manager.finish_by_id(&id, r).await.map(Json) }))
        .route("/local/tasks/{id}/recover", post(|State(st): State<LocalAppState>, AxumPath(id): AxumPath<String>| async move {
            let _sg = st.manager.switch_lock.lock().await;
            let (rt, lease) = (st.manager.runtime()?, st.manager.active_lease_for(&id, "no retained lease for this task")?);
            if st.manager.has_in_process(&id) { return Err(workspace_conflict("in-process task is still running")); }
            if st.manager.current_tools().task_bus().is_some_and(|b| b.in_flight_calls() != 0) { return Err(workspace_conflict("wait for in-flight calls to exit before recovery")); }
            if let Some(saved) = rt.completed_report(&id).map_err(internal)? { return st.manager.finish(&lease, saved).await.map(Json); }
            st.manager.recover(&lease).await?;
            rt.completed_report(&id).map_err(internal)?.ok_or_else(|| internal("recovery has no task report")).map(Json)
        }))
        .with_state(local_state).route_layer(middleware::from_fn(local_only));
    let mut router = Router::new().merge(mcp).merge(local);
    if let Some(or) = oauth_router {
        router = router.merge(or);
    }
    router.fallback(|| async { StatusCode::NOT_FOUND })
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use gemlatch::runtime_state::{IsolationResult, WorkspaceLock};
    use jiff::{SignedDuration, Timestamp};
    fn fixture() -> (tempfile::TempDir, WorkspaceManager, Lease) {
        let temp = tempfile::tempdir().unwrap();
        let (root, al) = (temp.path().join("root"), temp.path().join("allowlist.toml"));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&al, include_str!("../../allowlist.toml")).unwrap();
        let tools = AgentTools::new_with_options(&root, &al, false, vec![al.clone()])
            .unwrap()
            .with_delegate(true)
            .unwrap();
        let rt = Arc::new(RuntimeState::open(temp.path(), 3011).unwrap());
        let mgr = WorkspaceManager {
            workspace_lock: Mutex::new(HashMap::new()),
            current: Arc::new(std::sync::RwLock::new(Arc::new(tools))),
            switch_lock: tokio::sync::Mutex::new(()),
            in_process: Mutex::new(HashMap::new()),
            orchestrate_jobs: Mutex::new(HashMap::new()),
            allowlist_path: al,
            key_file_path: temp.path().join("key"),
            allow_shell_exec: false,
            enable_delegate: true,
            unrestricted_fs: false,
            protected_paths: vec![],
            cli_read_roots: vec![],
            allow_broad_read_root: false,
            no_redact: false,
            redaction_key: None,
            runtime: Some(rt),
        };
        let lease = Lease {
            task_id: "t_abc".into(),
            original_root: root.clone(),
            active_root: root,
            worker_pid: Some(std::process::id()),
            expires_at: Timestamp::now() + SignedDuration::from_secs(600),
            isolation: None,
        };
        (temp, mgr, lease)
    }
    #[tokio::test]
    async fn workspace_switch_claim_is_transactional_across_instances() {
        let (temp, mgr, lease) = fixture();
        let target = temp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        mgr.claim_workspace(&lease.original_root).unwrap();
        let cur = mgr.current_tools();
        let comp = WorkspaceLock::acquire(&target).unwrap();
        assert_eq!(
            mgr.switch_root(&target).await.unwrap_err().0,
            StatusCode::CONFLICT
        );
        assert!(Arc::ptr_eq(&cur, &mgr.current_tools()));
        drop(comp);
        mgr.switch_root(&target).await.unwrap();
        assert_eq!(
            mgr.current_tools().root(),
            std::fs::canonicalize(&target).unwrap()
        );
        drop(mgr);
        drop(WorkspaceLock::acquire(&target).expect("release"));
    }
    #[test]
    fn task_report_waits_for_cleanup_but_exposes_retained_worktree() {
        let (_t, mgr, mut lease) = fixture();
        let bus = mgr.current_tools().task_bus().unwrap();
        let task = bus
            .submit_task(serde_json::from_value(json!({"prompt":"build"})).unwrap())
            .unwrap();
        bus.cancel_task(&task.task_id).unwrap();
        let mut snap = bus.get_task(&task.task_id).unwrap();
        snap.task.managed = true;
        lease.task_id = task.task_id.clone();
        let rt = mgr.runtime.as_ref().unwrap();
        rt.set_lease(&lease).unwrap();
        let mut r = DelegateReport {
            task_id: task.task_id,
            status: TaskStatus::Cancelled,
            isolation: Some(IsolationResult {
                artifact_status: Some("verified".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        rt.set_completed_report(&r).unwrap();
        assert!(
            mgr.task_response(snap.clone(), String::new()).unwrap()["delegate_report"].is_null()
        );
        r.isolation.as_mut().unwrap().retained_worktree = Some(lease.active_root.clone());
        rt.set_completed_report(&r).unwrap();
        assert_eq!(
            mgr.task_response(snap.clone(), String::new()).unwrap()["delegate_report"]["retained_worktree"],
            json!(lease.active_root)
        );
        rt.clear_lease().unwrap();
        assert!(mgr.task_response(snap, String::new()).unwrap()["delegate_report"].is_object());
    }
}
