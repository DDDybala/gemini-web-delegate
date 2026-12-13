pub mod attach;
pub mod bootstrap;
#[path = "doctor.rs"]
mod doctor;
mod monitor;
pub mod orchestrate;
pub mod pool;
mod report;
mod session;
#[cfg(test)]
mod tests;
mod watchdog;
pub mod worktree;

pub use bootstrap::{
    EnsureReadyOptions, EnsureReadyReport, ensure_delegate_ready, run_daemon_command,
    run_ensure_ready,
};
pub use doctor::{DoctorCheck, DoctorCheckStatus, DoctorFormat, DoctorOptions, run_doctor};
pub use orchestrate::{OrchestrateRequest, SubtaskSpec, run_cross_review_loop, run_subtasks_dag};
pub use report::{
    DelegateReport, FullDelegateReport, serialize_bounded_json, update_managed_full_report,
};
pub use session::{count_idle_warm_blank_tabs, ensure_warm_blank_tab, is_specific_gemini_chat_url};
pub use watchdog::{
    PreparedDelegate, execute_prepared, execute_prepared_with_cancel, prepare_delegate,
};

use crate::{
    cdp::{CdpClient, CdpTarget, list_targets},
    gemini_dom::{DomSelectors, PageProbe, probe_page},
    guard::truncate_utf8,
    local_http::{LocalHttpError, get_json, post_json},
    sandbox::strip_verbatim_prefix,
    task_bus::{TaskStatus, TaskTemplate},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) const GEMINI_APP_URL: &str = "https://gemini.google.com/app";
pub const MAX_COMPACT_REPORT_BYTES: usize = 3 * 1024;
pub const EXIT_COMPLETED: i32 = 0;
pub const EXIT_LOCAL_ERROR: i32 = 1;
pub const EXIT_FAILED: i32 = 2;
pub const EXIT_NEEDS_INPUT: i32 = 3;
pub const EXIT_NEEDS_HUMAN: i32 = 4;
pub const EXIT_TIMED_OUT: i32 = 5;
pub const EXIT_CANCELLED: i32 = 6;
pub const EXIT_COMPLETED_UNREPORTED: i32 = 7;
pub const EXIT_GATEWAY_UNREACHABLE: i32 = 10;
pub const EXIT_WORKSPACE_CONFLICT: i32 = 11;
pub const EXIT_CDP_UNAVAILABLE: i32 = 12;
pub const EXIT_GATE_MISMATCH: i32 = 13;
pub const EXIT_RATE_LIMITED: i32 = 15;

fn default_true() -> bool {
    true
}
fn default_one() -> u32 {
    1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CrossReviewConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub fail_on_blocker: bool,
    #[serde(default = "default_one")]
    pub max_fix_rounds: u32,
}
impl Default for CrossReviewConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            fail_on_blocker: true,
            max_fix_rounds: 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReviewVerdict {
    pub approved: bool,
    pub blockers: Vec<String>,
    pub summary: String,
}

pub fn should_run_cross_review(
    template: Option<TaskTemplate>,
    build_result: &Value,
    cfg: CrossReviewConfig,
) -> bool {
    cfg.enabled
        && matches!(
            template,
            Some(TaskTemplate::Build | TaskTemplate::ReconBuild)
        )
        && build_result.get("status").and_then(Value::as_str) == Some("completed")
        && build_result
            .get("acceptance_passed")
            .and_then(Value::as_bool)
            != Some(false)
}
pub fn parse_review_verdict(res: &Value) -> ReviewVerdict {
    let (sum, exc) = (
        res.get("summary").and_then(Value::as_str).unwrap_or(""),
        res.get("web_reply_excerpt")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let text = if sum.trim().is_empty() { exc } else { sum };
    let mut blockers = Vec::new();
    let push = |list: &mut Vec<String>, s: &str| {
        let c = truncate_utf8(s, 240, "…");
        if !list.contains(&c) {
            list.push(c);
        }
    };
    if let Some(arr) = res.get("blockers").and_then(Value::as_array) {
        for s in arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
        {
            push(&mut blockers, s);
        }
    }
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let u = line.to_ascii_uppercase();
        if [
            "BLOCKER",
            "- BLOCKER",
            "* BLOCKER",
            "[BLOCKER]",
            "- [BLOCKER]",
            "**BLOCKER**",
            "- **BLOCKER**",
        ]
        .iter()
        .any(|p| u.starts_with(p))
            || u.contains("[BLOCKER]")
            || u.contains("BLOCKER:")
        {
            push(&mut blockers, line);
            if blockers.len() >= 8 {
                break;
            }
        }
    }
    let u = text.to_ascii_uppercase();
    let ok = matches!(
        res.get("status").and_then(Value::as_str),
        Some("completed" | "completed_unreported")
    );
    ReviewVerdict {
        approved: ok
            && !u.contains("VERDICT: CHANGES_REQUESTED")
            && !u.contains("VERDICT:CHANGES_REQUESTED")
            && blockers.is_empty(),
        blockers,
        summary: truncate_utf8(text.trim(), 512, "…"),
    }
}
pub fn build_cross_review_prompt(original_prompt: &str, res: &Value) -> String {
    let mut parts = vec!["Cross-review the completed build changes (read-only). Inspect the diff with `git_diff` and relevant files with `batch_read`.".to_owned(), format!("Original task:\n{}", truncate_utf8(original_prompt.trim(), 600, "…"))];
    if let Some(a) = res.get("changed_files").and_then(Value::as_array) {
        let n: Vec<_> = a.iter().filter_map(Value::as_str).take(20).collect();
        if !n.is_empty() {
            parts.push(format!("Changed files: {}", n.join(", ")));
        }
    }
    if let Some(b) = res
        .get("isolation_branch")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("Isolation branch: {b}"));
    }
    if let Some(st) = res
        .get("git_diff_stat")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("Diff stat:\n{}", truncate_utf8(st, 500, "…")));
    }
    parts.push("Tag findings as BLOCKER / WARNING / NIT and end with `VERDICT: APPROVE` or `VERDICT: CHANGES_REQUESTED`.".into());
    parts.join("\n\n")
}
pub fn build_review_fix_prompt(v: &ReviewVerdict, round: u32) -> String {
    let body = if v.blockers.is_empty() {
        v.summary.clone()
    } else {
        v.blockers.iter().map(|b| format!("- {b}\n")).collect()
    };
    format!(
        "Cross-review round {round} requested changes. Fix every BLOCKER below, re-verify, and call `report_task_done`:\n{body}"
    )
}
pub fn apply_cross_review_outcome(
    res: &mut Value,
    v: &ReviewVerdict,
    id: Option<&str>,
    rounds: u32,
    fail_on_blocker: bool,
) {
    let mut meta = json!({"verdict": if v.approved { "approve" } else { "changes_requested" }, "rounds": rounds, "blockers": v.blockers});
    if let Some(id) = id {
        meta["review_task_id"] = json!(id);
    }
    if !v.summary.is_empty() {
        meta["summary"] = json!(truncate_utf8(&v.summary, 300, "…"));
    }
    let Some(obj) = res.as_object_mut() else {
        return;
    };
    obj.insert("cross_review".into(), meta);
    if v.approved {
        return;
    }
    let (field, fb) = if fail_on_blocker {
        obj.insert("status".into(), json!("failed"));
        obj.insert("exit_code".into(), json!(EXIT_FAILED));
        obj.insert("exit_reason".into(), json!("review_blocker"));
        ("blockers", "cross-review requested changes")
    } else {
        (
            "risk_points",
            "cross-review requested changes (non-blocking)",
        )
    };
    if let Some(arr) = obj
        .entry(field.to_owned())
        .or_insert_with(|| json!([]))
        .as_array_mut()
    {
        if v.blockers.is_empty() {
            arr.push(json!(fb));
        } else {
            arr.extend(v.blockers.iter().map(|b| json!(b)));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelegateErrorKind {
    RateLimited,
    LocalError,
    GatewayUnreachable,
    WorkspaceConflict,
    CdpUnavailable,
    GateMismatch,
}
impl DelegateErrorKind {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::RateLimited => EXIT_RATE_LIMITED,
            Self::LocalError => EXIT_LOCAL_ERROR,
            Self::GatewayUnreachable => EXIT_GATEWAY_UNREACHABLE,
            Self::WorkspaceConflict => EXIT_WORKSPACE_CONFLICT,
            Self::CdpUnavailable => EXIT_CDP_UNAVAILABLE,
            Self::GateMismatch => EXIT_GATE_MISMATCH,
        }
    }
    pub fn reason(self) -> &'static str {
        exit_reason_for_code(self.exit_code())
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct DelegateError {
    pub kind: DelegateErrorKind,
    pub message: String,
    pub retry_after_sec: Option<u64>,
}
impl DelegateError {
    pub fn new(kind: DelegateErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_sec: None,
        }
    }
}

pub fn parse_web_model_candidates(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in values
        .iter()
        .flat_map(|r| r.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !out.iter().any(|e| e.eq_ignore_ascii_case(p)) {
            out.push(p.to_owned());
        }
    }
    out
}
pub fn exit_reason_for_code(code: i32) -> &'static str {
    match code {
        EXIT_COMPLETED => "completed",
        EXIT_FAILED => "failed",
        EXIT_NEEDS_INPUT => "needs_input",
        EXIT_NEEDS_HUMAN => "needs_human",
        EXIT_TIMED_OUT => "timed_out",
        EXIT_CANCELLED => "cancelled",
        EXIT_COMPLETED_UNREPORTED => "completed_unreported",
        EXIT_GATEWAY_UNREACHABLE => "gateway_unreachable",
        EXIT_WORKSPACE_CONFLICT => "workspace_conflict",
        EXIT_CDP_UNAVAILABLE => "cdp_unavailable",
        EXIT_GATE_MISMATCH => "gate_mismatch",
        EXIT_RATE_LIMITED => "rate_limited",
        _ => "local_error",
    }
}
pub fn exit_code_for_status(status: TaskStatus) -> i32 {
    match status {
        TaskStatus::Completed => EXIT_COMPLETED,
        TaskStatus::Failed => EXIT_FAILED,
        TaskStatus::NeedsInput => EXIT_NEEDS_INPUT,
        TaskStatus::NeedsHuman => EXIT_NEEDS_HUMAN,
        TaskStatus::TimedOut => EXIT_TIMED_OUT,
        TaskStatus::RateLimited => EXIT_RATE_LIMITED,
        TaskStatus::Cancelled => EXIT_CANCELLED,
        TaskStatus::CompletedUnreported => EXIT_COMPLETED_UNREPORTED,
        _ => EXIT_LOCAL_ERROR,
    }
}
pub fn exit_reason_for_status(status: TaskStatus) -> &'static str {
    exit_reason_for_code(exit_code_for_status(status))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OutputFormat {
    #[default]
    Json,
    Markdown,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct DelegateOptions {
    pub prompt: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub acceptance_commands: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: u64,
    pub max_acceptance_retries: u32,
    pub template: Option<TaskTemplate>,
    pub context_files: Vec<String>,
    pub attachments: Vec<String>,
    pub attach_any: bool,
    pub review_feedback: Option<String>,
    pub port: u16,
    pub cdp_port: u16,
    pub mention: Option<String>,
    pub ui_mode: Option<String>,
    pub web_model_candidates: Vec<String>,
    #[serde(default)]
    pub thinking_tier: Option<String>,
    #[serde(default)]
    pub auto_approve_safe_tools: bool,
    #[serde(default)]
    pub use_pool: bool,
    #[serde(default)]
    pub pool_dir: Option<PathBuf>,
    #[serde(default)]
    pub excluded_conv_urls: Vec<String>,
    pub continue_chat: bool,
    pub force: bool,
    pub timeout_sec: u64,
    pub approval_timeout_sec: u64,
    pub nudge_once: bool,
    pub allow_text_sentinel: bool,
    pub format: OutputFormat,
    pub selectors_path: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub report_path: Option<PathBuf>,
    pub max_stdout_bytes: usize,
    pub persist_session: bool,
    pub allowed_write_globs: Vec<String>,
    pub forbidden_paths: Vec<String>,
    pub managed: Option<crate::runtime_state::ManagedTaskRequest>,
    pub detach: bool,
    #[serde(default)]
    pub auto_bootstrap: bool,
    #[doc(hidden)]
    pub lease_owner: Option<String>,
}
impl DelegateOptions {
    pub fn base(prompt: String, port: u16, cdp_port: u16) -> Self {
        Self {
            prompt,
            port,
            cdp_port,
            acceptance_timeout_sec: 180,
            max_acceptance_retries: 3,
            use_pool: true,
            pool_dir: orchestrate::default_pool_dir_override(),
            timeout_sec: 600,
            approval_timeout_sec: 180,
            nudge_once: true,
            max_stdout_bytes: MAX_COMPACT_REPORT_BYTES,
            persist_session: true,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct TaskSubmitOptions {
    pub prompt: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub acceptance_commands: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: u64,
    pub max_acceptance_retries: u32,
    pub template: Option<TaskTemplate>,
    pub context_files: Vec<String>,
    pub review_feedback: Option<String>,
    pub force: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CdpTabInfo {
    pub id: String,
    pub title: String,
    pub url: String,
}
#[derive(Clone, Debug, serde::Serialize)]
pub struct CdpProbeResult {
    pub ok: bool,
    pub cdp_port: u16,
    pub page_tabs: usize,
    pub gemini_tab_found: bool,
    pub gemini_tab: Option<CdpTabInfo>,
    pub probe: Option<PageProbe>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

pub async fn probe_cdp_status(
    cdp_port: u16,
    selectors_path: Option<&Path>,
) -> Result<CdpProbeResult, String> {
    let selectors = DomSelectors::load_optional(selectors_path).map_err(|e| e.to_string())?;
    let targets = match list_targets(cdp_port, Duration::from_secs(3)).await {
        Ok(t) => t,
        Err(e) => {
            return Ok(CdpProbeResult {
                ok: false,
                cdp_port,
                page_tabs: 0,
                gemini_tab_found: false,
                gemini_tab: None,
                probe: None,
                error: Some(e.to_string()),
                hint: Some(format!(
                    "Start Chrome with --remote-debugging-port={cdp_port} and a dedicated --user-data-dir (required since Chrome 136)"
                )),
            });
        }
    };
    let pages: Vec<&CdpTarget> = targets.iter().filter(|t| t.target_type == "page").collect();
    let tab = pages
        .iter()
        .find(|t| t.url.contains("gemini.google.com/app"))
        .or_else(|| pages.iter().find(|t| t.url.contains("gemini.google.com")))
        .copied();
    let (mut probe_res, mut probe_err) = (None, None);
    if let Some(t) = tab
        && let Some(ws) = &t.web_socket_debugger_url
    {
        match CdpClient::connect(ws, Duration::from_secs(5)).await {
            Ok(cdp) => match probe_page(&cdp, &selectors).await {
                Ok(p) => probe_res = Some(p),
                Err(e) => probe_err = Some(e.to_string()),
            },
            Err(e) => probe_err = Some(e.to_string()),
        }
    }
    Ok(CdpProbeResult {
        ok: probe_err.is_none(),
        cdp_port,
        page_tabs: pages.len(),
        gemini_tab_found: tab.is_some(),
        gemini_tab: tab.map(|t| CdpTabInfo {
            id: t.id.clone(),
            title: t.title.clone(),
            url: t.url.clone(),
        }),
        probe: probe_res,
        error: probe_err,
        hint: None,
    })
}

fn print_json_cmd(cmd: &str, res: Result<Value, LocalHttpError>) -> i32 {
    match res {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("gemlatch {cmd}: {e}");
            1
        }
    }
}
pub async fn run_probe_cdp(cdp_port: u16, sel: Option<&Path>) -> i32 {
    match probe_cdp_status(cdp_port, sel).await {
        Ok(r) => {
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
            i32::from(!r.ok)
        }
        Err(e) => {
            eprintln!("gemlatch task probe-cdp: {e}");
            1
        }
    }
}
pub async fn run_task_status(port: u16, id: Option<&str>) -> i32 {
    print_json_cmd(
        "task status",
        get_json(
            port,
            &id.map_or_else(|| "/local/tasks".into(), |i| format!("/local/tasks/{i}")),
            Duration::from_secs(5),
        )
        .await,
    )
}
pub async fn run_task_cancel(port: u16, id: &str, abort_inflight: bool) -> i32 {
    print_json_cmd(
        "task cancel",
        post_json(
            port,
            &format!("/local/tasks/{id}/cancel"),
            &json!({"abort_inflight": abort_inflight}),
            Duration::from_secs(5),
        )
        .await,
    )
}
pub async fn run_task_submit(port: u16, opts: TaskSubmitOptions) -> i32 {
    print_json_cmd(
        "task submit",
        post_json(
            port,
            "/local/tasks",
            &serde_json::to_value(&opts).unwrap_or_default(),
            Duration::from_secs(5),
        )
        .await,
    )
}
pub async fn run_workspace_get(port: u16) -> i32 {
    print_json_cmd(
        "workspace get",
        get_json(port, "/local/workspace", Duration::from_secs(5)).await,
    )
}
pub async fn run_workspace_set(port: u16, path: &Path) -> i32 {
    if path.as_os_str().is_empty() || !path.is_dir() {
        eprintln!(
            "gemlatch workspace set: path must be a non-empty existing directory: {}",
            path.display()
        );
        return 1;
    }
    let Ok(canon) = fs::canonicalize(path).map(strip_verbatim_prefix) else {
        eprintln!("gemlatch workspace set: cannot resolve {}", path.display());
        return 1;
    };
    print_json_cmd(
        "workspace set",
        post_json(
            port,
            "/local/workspace",
            &json!({"root": canon.display().to_string()}),
            Duration::from_secs(5),
        )
        .await,
    )
}

pub fn emit_error_json(err: &DelegateError) -> String {
    let mut v = json!({"ok": false, "exit_code": err.kind.exit_code(), "reason": err.kind.reason(), "detail": err.message});
    if let Some(r) = err.retry_after_sec {
        v["retry_after_sec"] = r.into();
    }
    v.to_string()
}
pub fn bound_report_value(report: &DelegateReport, max_bytes: Option<usize>) -> Value {
    match max_bytes {
        Some(l) => serde_json::from_str(&serialize_bounded_json(report, l))
            .unwrap_or_else(|_| serde_json::to_value(report).unwrap_or_default()),
        None => serde_json::to_value(report).unwrap_or_default(),
    }
}
pub async fn run_wait(port: u16, id: &str, timeout: u64, format: OutputFormat) -> i32 {
    match wait_for_report(port, id, timeout).await {
        Ok(r) => {
            report::emit_report(&r, format, MAX_COMPACT_REPORT_BYTES - 1);
            r.exit_code
        }
        Err(e) => {
            if format == OutputFormat::Json {
                println!("{}", emit_error_json(&e));
            } else {
                eprintln!("gemlatch wait: {}", e.message);
            }
            e.kind.exit_code()
        }
    }
}
pub async fn wait_for_report(
    port: u16,
    id: &str,
    timeout: u64,
) -> Result<DelegateReport, DelegateError> {
    crate::runtime_state::validate_task_id(id)
        .map_err(|e| DelegateError::new(DelegateErrorKind::LocalError, e.to_string()))?;
    let (deadline, mut seq) = (
        tokio::time::Instant::now() + Duration::from_secs(timeout.clamp(1, 86400)),
        0,
    );
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Ok(DelegateReport {
                task_id: id.into(),
                status: TaskStatus::TimedOut,
                exit_code: EXIT_TIMED_OUT,
                exit_reason: "wait_timeout".into(),
                summary: "wait timed out; the delegated task may still be running".into(),
                ..Default::default()
            });
        }
        let interval = rem.min(Duration::from_secs(25));
        let env = match get_json::<session::TaskEnvelope>(
            port,
            &format!(
                "/local/tasks/{id}/wait?after_seq={seq}&timeout_ms={}",
                interval.as_millis() as u64
            ),
            interval + Duration::from_secs(2),
        )
        .await
        {
            Ok(e) => e,
            Err(LocalHttpError::Timeout(_) | LocalHttpError::Io(_))
                if rem > Duration::from_millis(500) =>
            {
                tokio::time::sleep(Duration::from_millis(350)).await;
                continue;
            }
            Err(e) => {
                return Err(session::classify_http_error(
                    &e,
                    "waiting for delegated task",
                ));
            }
        };
        seq = env.seq;
        if let Some(r) = env.delegate_report {
            return Ok(r);
        }
        if env.task.status.is_terminal() {
            if env.task.managed {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            let st = env.task.status;
            let mut r = DelegateReport {
                task_id: id.into(),
                status: st,
                exit_code: exit_code_for_status(st),
                exit_reason: exit_reason_for_status(st).into(),
                ..Default::default()
            };
            if let Some(s) = env.task.report {
                (
                    r.summary,
                    r.changed_files,
                    r.blockers,
                    r.acceptance_passed,
                    r.acceptance_attempts,
                ) = (
                    s.summary,
                    s.changed_files,
                    s.blockers,
                    s.acceptance_passed,
                    env.task.acceptance_attempts,
                );
            }
            return Ok(r);
        }
    }
}

pub(crate) async fn filter_models(
    opts: &mut DelegateOptions,
    enabled: bool,
) -> Result<(), DelegateError> {
    if !enabled {
        return Ok(());
    }
    let cd = get_json::<BTreeMap<String, u64>>(
        opts.port,
        "/local/models/cooldowns",
        Duration::from_secs(4),
    )
    .await
    .map_err(|e| session::classify_http_error(&e, "reading model cooldowns"))?;
    if let Some(r) = cd.get("*") {
        return Err(rate_limit_error(*r));
    }
    if opts.web_model_candidates.is_empty() {
        return Ok(());
    }
    let mut earliest = None::<u64>;
    opts.web_model_candidates
        .retain(|c| match model_retry(&cd, c) {
            Some(r) => {
                earliest = Some(earliest.map_or(r, |p| p.min(r)));
                false
            }
            None => true,
        });
    if opts.web_model_candidates.is_empty()
        && let Some(r) = earliest
    {
        return Err(rate_limit_error(r));
    }
    Ok(())
}
fn model_retry(cd: &BTreeMap<String, u64>, model: &str) -> Option<u64> {
    let norm = crate::runtime_state::normalize_model(model);
    cd.iter()
        .filter(|(l, _)| {
            **l == "*" || **l == norm || crate::gemini_dom::web_model_matches(Some(l), &norm)
        })
        .map(|(_, s)| *s)
        .max()
}
pub(crate) async fn ensure_observed_model_ready(
    port: u16,
    model: &str,
) -> Result<(), DelegateError> {
    match get_json::<BTreeMap<String, u64>>(port, "/local/models/cooldowns", Duration::from_secs(4))
        .await
    {
        Ok(c) => model_retry(&c, model).map_or(Ok(()), |r| Err(rate_limit_error(r))),
        Err(LocalHttpError::HttpStatus { status: 404, .. }) => Ok(()),
        Err(e) => Err(session::classify_http_error(
            &e,
            "reading the selected model's cooldown",
        )),
    }
}
pub(crate) fn rate_limit_error(seconds: u64) -> DelegateError {
    let mut e = DelegateError::new(
        DelegateErrorKind::RateLimited,
        format!("Gemini Web model is cooling down; retry after {seconds}s"),
    );
    e.retry_after_sec = Some(seconds);
    e
}

async fn dispatch_via_gateway(
    mut opts: DelegateOptions,
) -> Result<Result<DelegateReport, Value>, DelegateError> {
    if opts.auto_bootstrap {
        ensure_delegate_ready(EnsureReadyOptions {
            port: opts.port,
            cdp_port: opts.cdp_port,
            workspace: opts.workspace.clone(),
            public_host: None,
            force_restart_stale: false,
        })
        .await?;
        opts.auto_bootstrap = false;
    }
    if opts.pool_dir.is_none() {
        opts.pool_dir = orchestrate::default_pool_dir_override();
    }
    let (detach, timeout) = (
        opts.detach,
        Duration::from_secs(if opts.detach {
            90
        } else {
            opts.timeout_sec.saturating_add(180).min(7200)
        }),
    );
    let val = post_json::<Value>(
        opts.port,
        "/local/delegate",
        &serde_json::to_value(&opts)
            .map_err(|e| DelegateError::new(DelegateErrorKind::LocalError, e.to_string()))?,
        timeout,
    )
    .await
    .map_err(|e| decode_gw_err(&e))?;
    if detach {
        Ok(Err(val))
    } else {
        serde_json::from_value(val).map(Ok).map_err(|e| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("invalid gateway delegate report: {e}"),
            )
        })
    }
}
fn decode_gw_err(err: &LocalHttpError) -> DelegateError {
    if let LocalHttpError::HttpStatus { body, .. } = err
        && let Ok(v) = serde_json::from_str::<Value>(body)
        && let Some(r) = v.get("reason").and_then(Value::as_str)
    {
        let kind = match r {
            "rate_limited" => DelegateErrorKind::RateLimited,
            "gateway_unreachable" => DelegateErrorKind::GatewayUnreachable,
            "workspace_conflict" => DelegateErrorKind::WorkspaceConflict,
            "cdp_unavailable" => DelegateErrorKind::CdpUnavailable,
            "gate_mismatch" => DelegateErrorKind::GateMismatch,
            _ => DelegateErrorKind::LocalError,
        };
        let mut out = DelegateError::new(
            kind,
            v.get("detail")
                .or_else(|| v.get("message"))
                .and_then(Value::as_str)
                .unwrap_or(body),
        );
        out.retry_after_sec = v.get("retry_after_sec").and_then(Value::as_u64);
        return out;
    }
    session::classify_http_error(err, "gateway delegate dispatch")
}
async fn dispatch_either(
    opts: DelegateOptions,
) -> Result<Result<DelegateReport, Value>, DelegateError> {
    if opts.managed.is_some() || opts.detach {
        Box::pin(dispatch_via_gateway(opts)).await
    } else {
        Box::pin(watchdog::execute_delegate_internal(opts))
            .await
            .map(Ok)
    }
}
pub async fn delegate_to_value(opts: DelegateOptions) -> Result<Value, DelegateError> {
    let max_b = (opts.max_stdout_bytes < usize::MAX).then_some(opts.max_stdout_bytes);
    match dispatch_either(opts).await? {
        Ok(r) => Ok(bound_report_value(&r, max_b)),
        Err(d) => Ok(d),
    }
}
pub fn wait_to_value_bounded(
    port: u16,
    id: &str,
    timeout: u64,
    max_bytes: Option<usize>,
) -> impl std::future::Future<Output = Result<Value, DelegateError>> + Send {
    let id = id.to_owned();
    async move {
        Ok(bound_report_value(
            &wait_for_report(port, &id, timeout).await?,
            max_bytes,
        ))
    }
}
pub fn wait_to_value(
    port: u16,
    id: &str,
    timeout: u64,
) -> impl std::future::Future<Output = Result<Value, DelegateError>> + Send {
    wait_to_value_bounded(port, id, timeout, Some(2048))
}
pub async fn run_delegate(opts: DelegateOptions) -> i32 {
    let (fmt, max_b) = (opts.format, opts.max_stdout_bytes);
    match dispatch_either(opts).await {
        Ok(Ok(r)) => {
            report::emit_report(&r, fmt, max_b);
            r.exit_code
        }
        Ok(Err(d)) => {
            println!("{d}");
            EXIT_COMPLETED
        }
        Err(e) => {
            eprintln!("gemlatch delegate: {}", e.message);
            if fmt == OutputFormat::Json {
                println!("{}", emit_error_json(&e));
            }
            e.kind.exit_code()
        }
    }
}
