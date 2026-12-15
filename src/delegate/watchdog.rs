use super::{
    DelegateError, DelegateErrorKind, DelegateOptions,
    attach::{AttachmentPolicy, WorkspaceInfoResponse, resolve_attachments},
    bootstrap::{EnsureReadyOptions, ensure_delegate_ready},
    monitor::{Observation, observe_page, observe_reply, observe_task_owned},
    pool::ConvPool,
    report::{
        DelegateReport, ReportAssemblyInput, ReportContext, ReportPersistence,
        assemble_and_persist_reports, build_final_report, build_human_report,
        compute_git_diff_stat, has_partial_output, update_persisted_full_report,
    },
    session::{
        DelegateSession, FinalizeRemoteInput, HealthResponse, SubmitResponse, TabSelection,
        TaskEnvelope, WebSessionMeta, cancel_remote, classify_dom_error, classify_http_error,
        finalize_remote, is_specific_gemini_chat_url, load_session, maybe_update_session_chat_url,
        now_timestamp, refresh_final_chat_url, save_session, select_or_open_tab,
    },
};
use crate::{
    cdp::{CdpClient, CdpTarget, close_tab, list_targets},
    gemini_dom::{
        DomError, DomSelectors, PageProbe, SentinelDone, attach_files, click_safe_approval_button,
        ensure_thinking_tier, ensure_ui_mode, ensure_web_model, extract_nonce_result,
        parse_sentinel, probe_unblocked_page, read_last_reply, send_prompt,
        thinking_tier_already_active, ui_mode_matches, web_model_matches,
    },
    local_http::{get_json_retry, post_json},
    redact::{Redactor, TextKind},
    sandbox::{ReadRootSpec, strip_verbatim_prefix},
    task_bus::{McpHeartbeat, ReportStatus, TaskStatus, TaskTemplate, result_delimiters},
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const DEFAULT_READY_TIMEOUT_SEC: u64 = 60;
const GW_OBS_TIMEOUT: Duration = Duration::from_millis(2500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HydrationAction {
    None,
    WakeBackground,
    ReloadIgnoreCache,
}
pub(crate) struct HydrationTracker {
    started_at: Instant,
    unready_since: Option<Instant>,
    focus_emulated: bool,
    reloaded: bool,
}
impl HydrationTracker {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            started_at: now,
            unready_since: None,
            focus_emulated: false,
            reloaded: false,
        }
    }
    pub(crate) fn observe(
        &mut self,
        now: Instant,
        input_ready: bool,
        needs_model: bool,
        has_model: bool,
    ) -> HydrationAction {
        if input_ready && (!needs_model || has_model) {
            self.unready_since = None;
            return HydrationAction::None;
        }
        let since = *self.unready_since.get_or_insert(now);
        if !self.focus_emulated && now.saturating_duration_since(since) >= Duration::from_secs(3) {
            self.focus_emulated = true;
            return HydrationAction::WakeBackground;
        }
        if !self.reloaded
            && now.saturating_duration_since(self.started_at) >= Duration::from_secs(15)
        {
            self.reloaded = true;
            return HydrationAction::ReloadIgnoreCache;
        }
        HydrationAction::None
    }
    #[cfg(test)]
    pub(crate) fn focus_emulated(&self) -> bool {
        self.focus_emulated
    }
}

fn derr(kind: DelegateErrorKind, msg: impl Into<String>) -> DelegateError {
    DelegateError::new(kind, msg)
}
pub(super) fn parse_ready_timeout_secs(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_READY_TIMEOUT_SEC)
        .clamp(1, 300)
}

struct DelegatePage<'a> {
    opts: &'a DelegateOptions,
    cdp: CdpClient,
    selectors: &'a DomSelectors,
    task_id: &'a str,
    current_url: String,
    web_meta: WebSessionMeta,
    workspace_root: Option<&'a Path>,
    validated_attachments: &'a [PathBuf],
    redactor: &'a Redactor,
    started: Instant,
    reused_pool_slot: bool,
    reused_slot_ui_mode: Option<String>,
    sandbox_safe_for_auto_approve: bool,
}

#[derive(Clone, Copy)]
enum HumanBlock {
    ApprovalCard,
    Login,
    Captcha,
    RateLimited(u64),
}
impl HumanBlock {
    fn from_probe(p: &PageProbe) -> Option<Self> {
        if p.approval_card_visible {
            Some(Self::ApprovalCard)
        } else if p.login_redirect {
            Some(Self::Login)
        } else if p.captcha_required {
            Some(Self::Captcha)
        } else if p.rate_limited {
            Some(Self::RateLimited(
                p.retry_after_sec
                    .unwrap_or(crate::runtime_state::DEFAULT_RETRY_AFTER_SEC),
            ))
        } else {
            None
        }
    }
    fn reason(self) -> &'static str {
        match self {
            Self::ApprovalCard => "Gemini Web is showing an Allow/Deny approval card in Chrome.",
            Self::Login => "Chrome redirected to Google login. Sign in to Gemini Web and retry.",
            Self::Captcha => "Gemini Web displayed a captcha. Resolve it in Chrome.",
            Self::RateLimited(_) => "Gemini Web reached the selected model's rate limit.",
        }
    }
}
enum StartError {
    NeedsHuman {
        block: HumanBlock,
        url: String,
        last_reply_preview: String,
    },
    Delegate(DelegateError),
}
impl StartError {
    fn from_dom(err: DomError) -> Self {
        match err {
            DomError::ApprovalRequired {
                url,
                last_reply_preview,
            } => Self::NeedsHuman {
                block: HumanBlock::ApprovalCard,
                url,
                last_reply_preview,
            },
            _ => Self::Delegate(classify_dom_error(err)),
        }
    }
}

impl DelegatePage<'_> {
    fn report_context<'a>(&'a self, envelope: Option<&'a TaskEnvelope>) -> ReportContext<'a> {
        ReportContext {
            task_id: self.task_id,
            started: self.started,
            chat_url: Some(self.current_url.clone()),
            web_meta: &self.web_meta,
            requested_models: &self.opts.web_model_candidates,
            envelope,
            workspace_root: self.workspace_root,
            report_path_override: self.opts.report_path.as_deref(),
            redactor: self.redactor,
        }
    }
    fn git_stat(&self) -> String {
        self.workspace_root
            .map(compute_git_diff_stat)
            .unwrap_or_default()
    }
    async fn capture_reply(&self, fb: &str) -> String {
        match read_last_reply(&self.cdp, self.selectors).await {
            Ok(r) if !r.is_empty() => r,
            _ => fb.to_owned(),
        }
    }
    async fn cdp_monitor_error(&self, err: DomError) -> DelegateError {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            cancel_remote(self.opts.port, self.task_id, false),
        )
        .await;
        classify_dom_error(err)
    }
    fn session(&self, target_id: String) -> DelegateSession {
        DelegateSession {
            target_id,
            chat_url: self.current_url.clone(),
            mentioned_app: self.opts.mention.clone(),
            ui_mode: self.web_meta.ui_mode.clone(),
            web_model: self.web_meta.web_model.clone(),
            updated_at: now_timestamp(),
        }
    }
    async fn record_model_cooldown(&self, retry: u64) {
        let m = self
            .web_meta
            .web_model
            .as_deref()
            .or_else(|| self.opts.web_model_candidates.first().map(String::as_str))
            .unwrap_or("*");
        let _ = post_json::<Value>(
            self.opts.port,
            "/local/models/cooldowns",
            &json!({"model": m, "retry_after_sec": retry}),
            Duration::from_secs(4),
        )
        .await;
    }
    async fn finalize(&self, input: FinalizeRemoteInput<'_>) {
        let _ = finalize_remote(self.opts.port, self.task_id, input).await;
    }
    async fn resolve_envelope(&self, existing: Option<&TaskEnvelope>) -> Option<TaskEnvelope> {
        if let Some(e) = existing {
            return Some(e.clone());
        }
        get_json_retry::<TaskEnvelope>(
            self.opts.port,
            &format!("/local/tasks/{}", self.task_id),
            GW_OBS_TIMEOUT,
        )
        .await
        .ok()
    }
    fn matching_sentinel(&self, reply: Option<&str>) -> Option<SentinelDone> {
        self.opts
            .allow_text_sentinel
            .then(|| {
                reply
                    .and_then(parse_sentinel)
                    .filter(|s| s.task_id.as_deref() == Some(self.task_id))
            })
            .flatten()
    }
    fn persist_nonce(
        &self,
        env: Option<&TaskEnvelope>,
        status: TaskStatus,
        summary: &str,
        partial: Option<String>,
    ) -> ReportPersistence {
        let risk_points = if partial.is_some() {
            vec![summary.to_owned()]
        } else {
            Vec::new()
        };
        assemble_and_persist_reports(
            &self.report_context(env),
            status,
            ReportAssemblyInput {
                summary: summary.to_owned(),
                git_stat: self.git_stat(),
                risk_points,
                web_reply_excerpt: partial,
                allow_compact_excerpt: true,
                ..Default::default()
            },
        )
    }
    async fn finish_nonce(
        &self,
        env: Option<&TaskEnvelope>,
        status: TaskStatus,
        summary: &str,
        partial: Option<String>,
    ) -> DelegateReport {
        let r = self.persist_nonce(env, status, summary, partial).report;
        self.finalize(FinalizeRemoteInput {
            blockers: &r.blockers,
            risk_points: &r.risk_points,
            ..FinalizeRemoteInput::new(r.status, &r.summary)
        })
        .await;
        r
    }
    async fn finish_human(
        &self,
        env: Option<&TaskEnvelope>,
        block: HumanBlock,
        preview: &str,
    ) -> DelegateReport {
        let reason = block.reason();
        if let HumanBlock::RateLimited(retry) = block {
            self.record_model_cooldown(retry).await;
            self.finalize(FinalizeRemoteInput::new(TaskStatus::RateLimited, reason))
                .await;
            let mut r = build_final_report(
                &self.report_context(env),
                TaskStatus::RateLimited,
                Some(self.capture_reply(preview).await),
                Some(reason.into()),
            );
            r.retry_after_sec = Some(retry);
            update_persisted_full_report(&mut r);
            return r;
        }
        let approval_card = matches!(block, HumanBlock::ApprovalCard);
        if matches!(block, HumanBlock::Login | HumanBlock::Captcha) {
            let _ = tokio::time::timeout(Duration::from_secs(2), self.cdp.bring_to_front()).await;
        }
        if approval_card {
            eprintln!(
                "\x07[GemLatch] Action required: Gemini Web is showing an Allow/Deny approval card. Switch to the debug Chrome window to approve or deny."
            );
            notify_approval_required();
        }
        let blockers = [reason.to_owned()];
        let (_, reply) = tokio::join!(
            self.finalize(FinalizeRemoteInput {
                blockers: &blockers,
                approval_card,
                ..FinalizeRemoteInput::new(TaskStatus::NeedsHuman, reason)
            }),
            self.capture_reply(preview)
        );
        build_human_report(&self.report_context(env), reason, reply)
    }
    async fn finish_sentinel(
        &self,
        env: Option<&TaskEnvelope>,
        s: SentinelDone,
        reply: Option<&str>,
        git_stat: Option<&str>,
    ) -> DelegateReport {
        let resolved = self.resolve_envelope(env).await;
        let env = resolved.as_ref();
        let has_acc = !self.opts.acceptance_commands.is_empty()
            || env.is_some_and(|e| !e.task.acceptance_commands.is_empty());
        let (mut risk_points, mut blockers) = (s.risk_points, s.blockers);
        let status = if has_acc && s.status == ReportStatus::Completed {
            let reason = "跳过 report_task_done，服务端验收门未执行".to_owned();
            if !risk_points.contains(&reason) {
                risk_points.push(reason.clone());
            }
            if !blockers.contains(&reason) {
                blockers.push(reason);
            }
            TaskStatus::CompletedUnreported
        } else {
            s.status.into()
        };
        let git_stat = git_stat.map_or_else(|| self.git_stat(), str::to_owned);
        self.finalize(FinalizeRemoteInput {
            changed_files: &s.changed_files,
            verification: s.verification.as_deref(),
            blockers: &blockers,
            questions: &s.questions,
            ..FinalizeRemoteInput::new(status, &s.summary)
        })
        .await;
        assemble_and_persist_reports(
            &self.report_context(env),
            status,
            ReportAssemblyInput {
                summary: s.summary,
                changed_files: s.changed_files,
                verification: s.verification,
                git_stat,
                risk_points,
                questions: s.questions,
                blockers,
                web_reply_excerpt: reply.map(str::to_owned),
                action_required: None,
                allow_compact_excerpt: false,
            },
        )
        .report
    }
    async fn finish_fallback(&self, env: Option<&TaskEnvelope>, preview: &str) -> DelegateReport {
        let (reply, git_stat) = (
            read_last_reply(&self.cdp, self.selectors).await.ok(),
            self.git_stat(),
        );
        if let Some(s) = self.matching_sentinel(reply.as_deref()) {
            return self
                .finish_sentinel(env, s, reply.as_deref(), Some(&git_stat))
                .await;
        }
        let is_q = git_stat.trim().is_empty()
            && reply
                .as_deref()
                .is_some_and(|t| t.trim_end().ends_with(['?', '？']));
        let full = reply.unwrap_or_else(|| preview.to_owned());
        let red = self.redactor.redact(TextKind::Output, &full);
        if let Some(root) = self.workspace_root
            && !red.trim().is_empty()
        {
            let d = strip_verbatim_prefix(root)
                .join(".mcp-trash")
                .join("reports");
            if fs::create_dir_all(&d).is_ok() {
                let _ = crate::runtime_state::write_atomic(
                    &d.join(format!("{}.md", self.task_id)),
                    red.as_bytes(),
                );
            }
        }
        let (status, summary) = if is_q {
            (
                TaskStatus::NeedsInput,
                "Gemini Web asked a clarifying question; see web_reply_excerpt.".into(),
            )
        } else {
            (
                TaskStatus::CompletedUnreported,
                extract_unreported_summary(&red, 3072),
            )
        };
        self.finalize(FinalizeRemoteInput::new(status, &summary))
            .await;
        let mut r = build_final_report(
            &self.report_context(self.resolve_envelope(env).await.as_ref()),
            status,
            Some(full),
            None,
        );
        if status == TaskStatus::CompletedUnreported && !summary.trim().is_empty() {
            r.summary = summary;
            update_persisted_full_report(&mut r);
        }
        r
    }
    fn observe_chat_url(
        &mut self,
        cand: &str,
        session: &mut DelegateSession,
        last_saved_url: &mut String,
    ) {
        if !cand.is_empty()
            && (is_specific_gemini_chat_url(cand)
                || !is_specific_gemini_chat_url(&self.current_url))
        {
            self.current_url = cand.to_owned();
        }
        maybe_update_session_chat_url(
            self.opts.persist_session,
            self.workspace_root,
            session,
            last_saved_url,
            cand,
        );
    }
    async fn refresh_chat_url(
        &mut self,
        session: &mut DelegateSession,
        last_saved_url: &mut String,
    ) {
        refresh_final_chat_url(
            self.opts.persist_session,
            &self.cdp,
            self.selectors,
            &mut self.current_url,
            self.workspace_root,
            session,
            last_saved_url,
        )
        .await;
    }
    async fn restore_observer(&self) {
        let _ = self.cdp.emulate_focus(true).await;
        let _ = self.cdp.set_web_lifecycle_active().await;
        crate::gemini_dom::install_observer(&self.cdp).await;
        let _ = self.cdp.enable_network(true).await;
    }
    async fn heal_cdp(&mut self, session: &mut DelegateSession) -> bool {
        if self
            .cdp
            .reconnect_for_observation(Duration::from_secs(3))
            .await
            .is_ok()
        {
            self.restore_observer().await;
            return true;
        }
        let targets = match list_targets(self.opts.cdp_port, Duration::from_secs(2)).await {
            Ok(t) => Some(t),
            Err(_)
                if self.opts.auto_bootstrap
                    && super::bootstrap::ensure_cdp_ready_for_heal(self.opts.cdp_port)
                        .await
                        .is_ok() =>
            {
                list_targets(self.opts.cdp_port, Duration::from_secs(2))
                    .await
                    .ok()
            }
            Err(_) => None,
        };
        let (Some(targets), true) = (targets, is_specific_gemini_chat_url(&self.current_url))
        else {
            return false;
        };
        let tab = match targets.into_iter().find(|t| {
            t.target_type == "page"
                && t.url == self.current_url
                && t.web_socket_debugger_url.is_some()
        }) {
            Some(found) => found,
            None => match crate::cdp::open_tab(
                self.opts.cdp_port,
                &self.current_url,
                Duration::from_secs(5),
            )
            .await
            {
                Ok(t) => t,
                Err(_) => return false,
            },
        };
        let Some(ws_url) = tab.web_socket_debugger_url.as_deref() else {
            return false;
        };
        if self
            .cdp
            .reconnect_to(ws_url, Duration::from_secs(4))
            .await
            .is_err()
        {
            return false;
        }
        session.target_id = tab.id;
        self.restore_observer().await;
        true
    }
    async fn check_stale_reused(
        &mut self,
        session: &mut DelegateSession,
        last_saved_url: &mut String,
        total_calls: u64,
        check_empty_git: bool,
    ) -> bool {
        if !self.reused_pool_slot || self.opts.continue_chat || total_calls != 0 {
            return false;
        }
        let reply = read_last_reply(&self.cdp, self.selectors).await.ok();
        let s = self.matching_sentinel(reply.as_deref());
        let stale = s.as_ref().is_some_and(|x| x.status == ReportStatus::Failed)
            || (check_empty_git && s.is_none() && self.git_stat().trim().is_empty());
        if stale {
            self.refresh_chat_url(session, last_saved_url).await;
            eprintln!(
                "[GemLatch] Reused pool slot returned no progress with 0 MCP calls; evicting slot and redispatching fresh."
            );
        }
        stale
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct PreparedDelegate {
    pub opts: DelegateOptions,
    pub submitted: SubmitResponse,
    workspace_root: Option<PathBuf>,
    #[serde(default)]
    pool_workspace_root: Option<PathBuf>,
    validated_attachments: Vec<PathBuf>,
    selectors: DomSelectors,
    targets: Vec<CdpTarget>,
    redaction_policy: Option<WorkspaceInfoResponse>,
    #[serde(default)]
    sandbox_safe_for_auto_approve: bool,
}
impl PreparedDelegate {
    pub fn session_url(&self) -> String {
        if self.opts.continue_chat {
            self.workspace_root
                .as_deref()
                .and_then(load_session)
                .map(|s| s.chat_url)
                .unwrap_or_else(|| super::GEMINI_APP_URL.into())
        } else {
            super::GEMINI_APP_URL.into()
        }
    }
}
enum WatchOutcome {
    Report(Box<DelegateReport>),
    RateLimited {
        web_model: Option<String>,
        retry_after_sec: u64,
    },
    SilentRollback {
        web_model: Option<String>,
    },
    RedispatchFresh {
        excluded_url: String,
    },
}
impl WatchOutcome {
    fn report(r: DelegateReport) -> Self {
        Self::Report(Box::new(r))
    }
}

pub(super) async fn execute_delegate_internal(
    opts: DelegateOptions,
) -> Result<DelegateReport, DelegateError> {
    let mut retried = false;
    let prepared = loop {
        if opts.auto_bootstrap {
            ensure_delegate_ready(EnsureReadyOptions {
                port: opts.port,
                cdp_port: opts.cdp_port,
                workspace: opts.workspace.clone(),
                public_host: None,
                force_restart_stale: retried,
            })
            .await?;
        }
        let mut p_opts = opts.clone();
        p_opts.auto_bootstrap = false;
        match Box::pin(prepare_delegate(p_opts)).await {
            Ok(p) => break p,
            Err(e)
                if opts.auto_bootstrap
                    && !retried
                    && matches!(
                        e.kind,
                        DelegateErrorKind::GatewayUnreachable | DelegateErrorKind::CdpUnavailable
                    ) =>
            {
                retried = true
            }
            Err(e) => return Err(e),
        }
    };
    Box::pin(execute_prepared(prepared)).await
}

pub async fn prepare_delegate(
    mut opts: DelegateOptions,
) -> Result<PreparedDelegate, DelegateError> {
    if opts.auto_bootstrap {
        ensure_delegate_ready(EnsureReadyOptions {
            port: opts.port,
            cdp_port: opts.cdp_port,
            workspace: opts.workspace.clone(),
            public_host: None,
            force_restart_stale: false,
        })
        .await?;
    }
    let selectors = DomSelectors::load_optional(opts.selectors_path.as_deref())
        .map_err(|e| derr(DelegateErrorKind::LocalError, e.to_string()))?;
    let health = match get_json_retry::<HealthResponse>(opts.port, "/health", GW_OBS_TIMEOUT).await
    {
        Ok(h) if h.status == "ok" => h,
        Ok(_) => {
            return Err(derr(
                DelegateErrorKind::GatewayUnreachable,
                format!("gateway on port {} is not healthy", opts.port),
            ));
        }
        Err(e) => {
            return Err(derr(
                DelegateErrorKind::GatewayUnreachable,
                format!("cannot reach gateway on 127.0.0.1:{}: {e}", opts.port),
            ));
        }
    };
    if !health.delegate.unwrap_or(false) {
        return Err(derr(
            DelegateErrorKind::GatewayUnreachable,
            format!(
                "gateway on port {} has delegate disabled; restart with --enable-delegate",
                opts.port
            ),
        ));
    }
    let mut workspace_root = health.root.map(PathBuf::from);
    let (ws_prep, target_ws, port, cdp_port, red_on) = (
        workspace_root.clone(),
        opts.workspace.clone(),
        opts.port,
        opts.cdp_port,
        health.redaction.is_some(),
    );
    let mut opts_m = opts.clone();
    let (ws_info_res, models_res, targets_res) = tokio::join!(
        async move {
            if let Some(tw) = &target_ws {
                let canon = match fs::canonicalize(tw) {
                    Ok(p) if p.is_dir() => strip_verbatim_prefix(p),
                    Ok(p) => {
                        return Err(derr(
                            DelegateErrorKind::LocalError,
                            format!("--workspace is not a directory: {}", p.display()),
                        ));
                    }
                    Err(e) => {
                        return Err(derr(
                            DelegateErrorKind::LocalError,
                            format!("invalid --workspace {}: {e}", tw.display()),
                        ));
                    }
                };
                let cur = ws_prep
                    .as_deref()
                    .and_then(|p| fs::canonicalize(p).ok())
                    .map(strip_verbatim_prefix);
                let same = cur.as_ref().is_some_and(|c| {
                    if cfg!(windows) {
                        c.to_string_lossy()
                            .eq_ignore_ascii_case(&canon.to_string_lossy())
                    } else {
                        c == &canon
                    }
                });
                if !same {
                    post_json::<Value>(
                        port,
                        "/local/workspace",
                        &json!({"root": canon.display().to_string()}),
                        Duration::from_secs(5),
                    )
                    .await
                    .map_err(|e| {
                        classify_http_error(
                            &e,
                            &format!("failed to switch workspace to {}", canon.display()),
                        )
                    })?;
                }
            }
            Ok(
                get_json_retry::<WorkspaceInfoResponse>(port, "/local/workspace", GW_OBS_TIMEOUT)
                    .await,
            )
        },
        async move {
            super::filter_models(&mut opts_m, red_on).await?;
            Ok::<_, DelegateError>(opts_m.web_model_candidates)
        },
        list_targets(cdp_port, Duration::from_secs(3)),
    );
    let ws_info = ws_info_res?;
    if let Ok(i) = &ws_info {
        workspace_root = Some(PathBuf::from(&i.root));
    }
    opts.web_model_candidates = models_res?;
    let redactor = match &ws_info {
        Ok(i) => i.redactor()?,
        Err(_) if !red_on => Redactor::default(),
        Err(e) => {
            return Err(classify_http_error(
                e,
                "failed to fetch gateway redaction policy",
            ));
        }
    };
    redactor.redact_list(TextKind::Source, &mut opts.constraints);
    redactor.redact_list(TextKind::Source, &mut opts.acceptance_criteria);
    if let Some(fb) = &mut opts.review_feedback {
        *fb = redactor.redact(TextKind::Source, fb);
    }
    let validated_attachments = if opts.attachments.is_empty() {
        Vec::new()
    } else {
        let ws = ws_info
            .as_ref()
            .map_err(|e| classify_http_error(e, "failed to fetch workspace policy"))?;
        resolve_attachments(
            &opts.attachments,
            &AttachmentPolicy {
                workspace_root: PathBuf::from(&ws.root),
                read_roots: ws
                    .read_roots
                    .iter()
                    .map(|rr| ReadRootSpec {
                        alias: Some(rr.alias.clone()),
                        path: PathBuf::from(&rr.root),
                    })
                    .collect(),
                protected_paths: ws.protected_paths.iter().map(PathBuf::from).collect(),
                unrestricted_fs: ws.unrestricted_fs,
                attach_any: opts.attach_any,
            },
            &redactor,
        )?
    };
    let targets = targets_res.map_err(|e| derr(DelegateErrorKind::CdpUnavailable, format!("Chrome CDP on 127.0.0.1:{} unavailable ({e}). Launch Chrome with --remote-debugging-port={}", opts.cdp_port, opts.cdp_port)))?;
    let submitted = post_json::<SubmitResponse>(opts.port, "/local/tasks", &json!({
        "prompt": opts.prompt, "mode": if opts.continue_chat { "continue" } else { "new" }, "constraints": opts.constraints, "acceptance_criteria": opts.acceptance_criteria,
        "acceptance_commands": opts.acceptance_commands, "acceptance_cwd": opts.acceptance_cwd, "acceptance_timeout_sec": opts.acceptance_timeout_sec, "max_acceptance_retries": opts.max_acceptance_retries,
        "template": opts.template, "context_files": opts.context_files, "review_feedback": opts.review_feedback, "allowed_write_globs": opts.allowed_write_globs,
        "forbidden_paths": opts.forbidden_paths, "managed": opts.managed, "lease_owner": opts.lease_owner, "workspace_root": workspace_root, "force": opts.force,
    }), Duration::from_secs(if opts.managed.is_some() { 70 } else { 5 })).await.map_err(|e| classify_http_error(&e, "failed to submit task"))?;
    let pool_workspace_root = workspace_root.clone();
    if let Some(root) = &submitted.root {
        workspace_root = Some(root.clone());
    }
    if opts.managed.is_some() {
        opts.workspace = None;
        opts.persist_session &= submitted.isolation_branch.is_none();
    }
    Ok(PreparedDelegate {
        opts,
        submitted,
        workspace_root,
        pool_workspace_root,
        validated_attachments,
        selectors,
        targets,
        redaction_policy: ws_info.ok(),
        sandbox_safe_for_auto_approve: health.shell_exec != Some(true),
    })
}

async fn try_failover_model(prepared: &mut PreparedDelegate, detail: &str) -> bool {
    if prepared.opts.continue_chat || prepared.opts.web_model_candidates.len() <= 1 {
        return false;
    }
    let dropped = prepared.opts.web_model_candidates.remove(0);
    eprintln!(
        "[GemLatch] {detail} on {dropped}; failing over to {:?}.",
        prepared.opts.web_model_candidates
    );
    if let Ok(fresh) = list_targets(prepared.opts.cdp_port, Duration::from_secs(3)).await {
        prepared.targets = fresh;
    }
    true
}
async fn release_and_close_tab(
    pool: Option<&ConvPool>,
    cdp_port: u16,
    tid: &str,
    url: &str,
    opened: bool,
) {
    if let Some(p) = pool {
        let _ = p.release_slot(tid, url, false, None);
    }
    if opened {
        let _ = close_tab(cdp_port, tid, Duration::from_secs(2)).await;
    }
}
pub(crate) fn should_evict_and_redispatch_on_start_error(
    reused: bool,
    continue_chat: bool,
    kind: DelegateErrorKind,
) -> bool {
    reused
        && !continue_chat
        && matches!(
            kind,
            DelegateErrorKind::CdpUnavailable | DelegateErrorKind::GateMismatch
        )
}
pub(crate) fn should_keep_pool_slot(report: &DelegateReport, chat_url: &str) -> bool {
    if !is_specific_gemini_chat_url(chat_url) {
        return false;
    }
    match report.status {
        TaskStatus::Completed => true,
        TaskStatus::CompletedUnreported => {
            report.retry_after_sec.is_none()
                && report.action_required.is_none()
                && !has_crash_marker(report)
        }
        _ => false,
    }
}
fn has_crash_marker(r: &DelegateReport) -> bool {
    let has = |s: &str| {
        let l = s.to_ascii_lowercase();
        [
            "network error",
            "connection reset",
            "something went wrong",
            "model crash",
            "disconnected",
            "cdp",
            "timed out",
        ]
        .iter()
        .any(|m| l.contains(m))
    };
    has(&r.summary) || r.blockers.iter().any(|b| has(b))
}

pub async fn execute_prepared(prepared: PreparedDelegate) -> Result<DelegateReport, DelegateError> {
    Box::pin(execute_prepared_with_cancel(
        prepared,
        tokio_util::sync::CancellationToken::new(),
    ))
    .await
}
pub async fn execute_prepared_with_cancel(
    mut prepared: PreparedDelegate,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<DelegateReport, DelegateError> {
    let mut redispatched = false;
    loop {
        match Box::pin(execute_prepared_outcome(&prepared, cancel.clone())).await? {
            WatchOutcome::Report(r)
                if r.status == TaskStatus::RateLimited
                    && try_failover_model(&mut prepared, "Rate limit hit").await =>
            {
                continue;
            }
            WatchOutcome::Report(r) => return Ok(*r),
            WatchOutcome::RateLimited {
                web_model,
                retry_after_sec,
            } => {
                if try_failover_model(
                    &mut prepared,
                    &format!("Rate limit hit ({web_model:?}, retry_after={retry_after_sec}s)"),
                )
                .await
                {
                    continue;
                }
                let _ = cancel_remote(prepared.opts.port, &prepared.submitted.task_id, false).await;
                let mut err = derr(
                    DelegateErrorKind::RateLimited,
                    format!(
                        "Gemini Web rate limited on {web_model:?} (retry_after={retry_after_sec}s)"
                    ),
                );
                err.retry_after_sec = Some(retry_after_sec);
                return Err(err);
            }
            WatchOutcome::SilentRollback { web_model } => {
                if try_failover_model(
                    &mut prepared,
                    &format!("Silent send rollback detected ({web_model:?})"),
                )
                .await
                {
                    continue;
                }
                let _ = cancel_remote(prepared.opts.port, &prepared.submitted.task_id, false).await;
                return Err(derr(
                    DelegateErrorKind::CdpUnavailable,
                    format!(
                        "Gemini Web silently rolled back message submission on {web_model:?} without calling MCP"
                    ),
                ));
            }
            WatchOutcome::RedispatchFresh { excluded_url } => {
                if !redispatched && !prepared.opts.continue_chat {
                    redispatched = true;
                    if !excluded_url.is_empty()
                        && !prepared.opts.excluded_conv_urls.contains(&excluded_url)
                    {
                        prepared.opts.excluded_conv_urls.push(excluded_url);
                    }
                    eprintln!(
                        "[GemLatch] Stale or broken conversation detected; redispatching once on a fresh Gemini chat."
                    );
                    if let Ok(fresh) =
                        list_targets(prepared.opts.cdp_port, Duration::from_secs(3)).await
                    {
                        prepared.targets = fresh;
                    }
                    continue;
                }
                let _ = cancel_remote(prepared.opts.port, &prepared.submitted.task_id, false).await;
                return Err(derr(
                    DelegateErrorKind::CdpUnavailable,
                    "broken conversation failed consecutive follow-ups after redispatch",
                ));
            }
        }
    }
}

async fn handle_start_failure(
    pool: Option<&ConvPool>,
    opts: &DelegateOptions,
    tid: &str,
    target_id: &str,
    url: &str,
    flags: (bool, bool),
    err: DelegateError,
) -> Result<WatchOutcome, DelegateError> {
    let (opened, reused) = flags;
    release_and_close_tab(pool, opts.cdp_port, target_id, url, opened).await;
    if should_evict_and_redispatch_on_start_error(reused, opts.continue_chat, err.kind) {
        eprintln!(
            "[GemLatch] Reused pool slot failed pre-send ({err}); evicting slot and opening a fresh tab."
        );
        return Ok(WatchOutcome::RedispatchFresh {
            excluded_url: url.to_owned(),
        });
    }
    let _ = cancel_remote(opts.port, tid, false).await;
    Err(err)
}

async fn execute_prepared_outcome(
    prepared: &PreparedDelegate,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<WatchOutcome, DelegateError> {
    let (started, mut opts, submitted, ws_root) = (
        Instant::now(),
        prepared.opts.clone(),
        &prepared.submitted,
        prepared.workspace_root.as_deref(),
    );
    let redactor = prepared
        .redaction_policy
        .as_ref()
        .map(WorkspaceInfoResponse::redactor)
        .transpose()?
        .unwrap_or_default();
    opts.prompt = redactor.redact(TextKind::Source, &opts.prompt);
    if let Some(p) = &submitted.report_path {
        opts.report_path = Some(p.clone());
    }
    let task_id = submitted.task_id.as_str();
    let session = opts
        .continue_chat
        .then(|| ws_root.and_then(load_session))
        .flatten();
    let pool = (opts.use_pool && !opts.continue_chat).then(|| {
        opts.pool_dir
            .clone()
            .map(ConvPool::open_in)
            .unwrap_or_else(ConvPool::open_default)
    });
    let TabSelection {
        target,
        skip_mention,
        opened_new_tab,
        reused_pool_slot,
        reused_slot_ui_mode,
        cdp: pre_cdp,
        initial_probe,
    } = select_or_open_tab(
        opts.cdp_port,
        &prepared.targets,
        session.as_ref(),
        opts.continue_chat,
        &prepared.selectors,
        pool.as_ref(),
        prepared.pool_workspace_root.as_deref().or(ws_root),
        opts.mention.as_deref(),
        opts.ui_mode.as_deref(),
        opts.web_model_candidates.first().map(String::as_str),
        opts.thinking_tier.as_deref(),
        &opts.excluded_conv_urls,
    )
    .await
    .map_err(|e| derr(DelegateErrorKind::CdpUnavailable, e))?;
    let Some(ws_url) = target.web_socket_debugger_url.as_deref() else {
        return handle_start_failure(
            pool.as_ref(),
            &opts,
            task_id,
            &target.id,
            &target.url,
            (opened_new_tab, reused_pool_slot),
            derr(
                DelegateErrorKind::CdpUnavailable,
                "selected Chrome tab has no webSocketDebuggerUrl",
            ),
        )
        .await;
    };
    let cdp = match pre_cdp {
        Some(c) => c,
        None => match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
            Ok(c) => c,
            Err(e) => {
                return handle_start_failure(
                    pool.as_ref(),
                    &opts,
                    task_id,
                    &target.id,
                    &target.url,
                    (opened_new_tab, reused_pool_slot),
                    derr(
                        DelegateErrorKind::CdpUnavailable,
                        format!("CDP connect failed: {e}"),
                    ),
                )
                .await;
            }
        },
    };
    let mut page = DelegatePage {
        opts: &opts,
        cdp,
        selectors: &prepared.selectors,
        task_id,
        current_url: target.url.clone(),
        web_meta: WebSessionMeta::default(),
        workspace_root: ws_root,
        validated_attachments: &prepared.validated_attachments,
        redactor: &redactor,
        started,
        reused_pool_slot,
        reused_slot_ui_mode,
        sandbox_safe_for_auto_approve: prepared.sandbox_safe_for_auto_approve,
    };
    let prep_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            release_and_close_tab(pool.as_ref(), opts.cdp_port, &target.id, &page.current_url, opened_new_tab).await;
            let _ = cancel_remote(opts.port, task_id, true).await;
            return Ok(WatchOutcome::report(build_final_report(&page.report_context(None), TaskStatus::Cancelled, None, Some("Cancelled".into()))));
        }
        res = Box::pin(page.prepare_and_send(session.as_ref(), skip_mention, initial_probe)) => res,
    };
    let baseline = match prep_res {
        Ok(b) => b,
        Err(StartError::NeedsHuman {
            block,
            url,
            last_reply_preview,
        }) => {
            if !url.is_empty() {
                page.current_url = url;
            }
            if let HumanBlock::RateLimited(retry) = block
                && !opts.continue_chat
                && opts.web_model_candidates.len() > 1
            {
                page.record_model_cooldown(retry).await;
                release_and_close_tab(
                    pool.as_ref(),
                    opts.cdp_port,
                    &target.id,
                    &page.current_url,
                    opened_new_tab,
                )
                .await;
                return Ok(WatchOutcome::RateLimited {
                    web_model: page.web_meta.web_model.clone(),
                    retry_after_sec: retry,
                });
            }
            let r = page.finish_human(None, block, &last_reply_preview).await;
            if let Some(p) = &pool {
                let _ = p.release_slot(&target.id, &page.current_url, false, None);
            }
            if matches!(block, HumanBlock::ApprovalCard)
                && opts.persist_session
                && is_specific_gemini_chat_url(&page.current_url)
                && let Some(root) = page.workspace_root
            {
                let _ = save_session(root, &page.session(target.id));
            }
            return Ok(WatchOutcome::report(r));
        }
        Err(StartError::Delegate(e)) => {
            return handle_start_failure(
                pool.as_ref(),
                &opts,
                task_id,
                &target.id,
                &page.current_url,
                (opened_new_tab, reused_pool_slot),
                e,
            )
            .await;
        }
    };
    let mut sess = page.session(target.id.clone());
    let mut last_url = if is_specific_gemini_chat_url(&sess.chat_url) {
        sess.chat_url.clone()
    } else {
        String::new()
    };
    if opts.persist_session
        && let Some(root) = ws_root
    {
        let _ = save_session(root, &sess);
    }
    match Box::pin(watchdog_loop(
        page,
        baseline,
        submitted.seq,
        submitted.nonce.as_deref(),
        &mut sess,
        &mut last_url,
        cancel,
    ))
    .await?
    {
        WatchOutcome::Report(r) => {
            if let Some(p) = &pool {
                let _ = p.release_slot(
                    &target.id,
                    &sess.chat_url,
                    should_keep_pool_slot(&r, &sess.chat_url),
                    sess.ui_mode.as_deref(),
                );
            }
            Ok(WatchOutcome::Report(r))
        }
        other => {
            release_and_close_tab(
                pool.as_ref(),
                opts.cdp_port,
                &target.id,
                &sess.chat_url,
                opened_new_tab,
            )
            .await;
            Ok(other)
        }
    }
}

impl DelegatePage<'_> {
    async fn prepare_and_send(
        &mut self,
        session: Option<&DelegateSession>,
        skip_mention: bool,
        initial_probe: Option<PageProbe>,
    ) -> Result<ReplyBaseline, StartError> {
        let Self {
            opts,
            cdp,
            selectors,
            task_id,
            current_url,
            web_meta,
            validated_attachments,
            reused_pool_slot,
            reused_slot_ui_mode,
            ..
        } = self;
        let (reuse, timeout) = (
            opts.continue_chat || *reused_pool_slot,
            Duration::from_secs(parse_ready_timeout_secs(
                std::env::var("GEMLATCH_READY_TIMEOUT_SEC").ok().as_deref(),
            )),
        );
        let (has_gates, dl) = (
            opts.ui_mode.is_some() || !opts.web_model_candidates.is_empty(),
            Instant::now() + timeout,
        );
        let (
            mut i_streak,
            mut no_gates,
            mut seeded,
            mut approve_streak,
            mut sso_since,
            mut hydration,
        ) = (
            0u8,
            None::<Instant>,
            initial_probe,
            0u8,
            None::<Instant>,
            HydrationTracker::new(Instant::now()),
        );
        let mut baseline = loop {
            let p = if let Some(p) = seeded.take()
                && p.ready_state != "interactive"
            {
                p
            } else {
                observe_page(cdp, selectors)
                    .await
                    .map_err(StartError::from_dom)?
                    .value
            };
            if p.approval_card_visible {
                if opts.auto_approve_safe_tools
                    && self.sandbox_safe_for_auto_approve
                    && approve_streak < 2
                    && click_safe_approval_button(cdp, selectors)
                        .await
                        .unwrap_or(false)
                {
                    approve_streak += 1;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    continue;
                }
            } else {
                approve_streak = 0;
            }
            if p.login_redirect && !p.captcha_required && !p.approval_card_visible {
                let grace = std::env::var("GEMLATCH_SSO_GRACE_MS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(2000)
                    .min(15_000);
                if sso_since.get_or_insert_with(Instant::now).elapsed()
                    < Duration::from_millis(grace)
                    && Instant::now() < dl
                {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    continue;
                }
            } else {
                sso_since = None;
            }
            if let Some(block) = HumanBlock::from_probe(&p) {
                web_meta.web_model = p.web_model;
                return Err(StartError::NeedsHuman {
                    block,
                    url: p.url,
                    last_reply_preview: p.last_reply_preview,
                });
            }
            if !p.url.is_empty() {
                current_url.clone_from(&p.url);
            }
            let fresh = reuse || (p.reply_count == 0 && !p.url.starts_with("about:"));
            let gates = (reuse || opts.ui_mode.is_none() || p.ui_mode.is_some())
                && (opts.web_model_candidates.is_empty() || p.web_model.is_some());
            let ready = if p.input_ready && !p.generating && fresh {
                if p.ready_state.is_empty() || p.ready_state == "complete" {
                    gates
                        || no_gates.get_or_insert_with(Instant::now).elapsed()
                            >= Duration::from_secs(5)
                } else if p.ready_state == "interactive" {
                    i_streak = i_streak.saturating_add(1);
                    i_streak >= 2 && (!has_gates || gates)
                } else {
                    false
                }
            } else {
                i_streak = 0;
                false
            };
            if ready {
                let baseline = ReplyBaseline::from_probe(&p);
                (web_meta.ui_mode, web_meta.web_model) = (p.ui_mode, p.web_model);
                break baseline;
            }
            match hydration.observe(
                Instant::now(),
                p.input_ready,
                !opts.web_model_candidates.is_empty(),
                p.web_model.is_some(),
            ) {
                HydrationAction::WakeBackground => {
                    let _ = cdp.emulate_focus(true).await;
                    let _ = cdp.set_web_lifecycle_active().await;
                }
                HydrationAction::ReloadIgnoreCache => {
                    let _ = cdp.reload_ignore_cache().await;
                }
                HydrationAction::None => {}
            }
            if Instant::now() >= dl {
                return Err(StartError::Delegate(derr(
                    DelegateErrorKind::CdpUnavailable,
                    format!(
                        "Gemini Web input box did not become ready within {}s (ready_state={:?}, input_ready={}, generating={}, ui_mode={:?}, web_model={:?}, url={:?})",
                        timeout.as_secs(),
                        p.ready_state,
                        p.input_ready,
                        p.generating,
                        p.ui_mode,
                        p.web_model,
                        p.url
                    ),
                )));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let (mut mutated, mut ui_mode_switched) = (false, false);
        if let Some(req) = opts.ui_mode.as_deref() {
            if opts.continue_chat && web_meta.ui_mode.is_none() {
                let saved = session.and_then(|s| s.ui_mode.as_deref());
                if ui_mode_matches(saved, req) {
                    web_meta.ui_mode = saved.map(str::to_owned);
                } else {
                    return Err(StartError::Delegate(derr(
                        DelegateErrorKind::GateMismatch,
                        format!(
                            "cannot verify required --ui-mode '{req}' on --continue tab (saved session ui_mode: {saved:?}); start a fresh tab with --new-chat"
                        ),
                    )));
                }
            } else if *reused_pool_slot && web_meta.ui_mode.is_none() {
                match reused_slot_ui_mode.as_deref() {
                    Some(slot) if !ui_mode_matches(Some(slot), req) => {
                        return Err(StartError::Delegate(derr(
                            DelegateErrorKind::GateMismatch,
                            format!(
                                "reused pool slot ui_mode '{slot}' does not match required --ui-mode '{req}'"
                            ),
                        )));
                    }
                    slot => web_meta.ui_mode = Some(slot.unwrap_or(req).to_owned()),
                }
            } else if !ui_mode_matches(web_meta.ui_mode.as_deref(), req) {
                mutated = true;
                ui_mode_switched = true;
                web_meta.ui_mode = Some(
                    ensure_ui_mode(cdp, selectors, req)
                        .await
                        .map_err(StartError::from_dom)?,
                );
            }
        }
        if let Some(first) = opts.web_model_candidates.first()
            && !web_model_matches(web_meta.web_model.as_deref(), first)
        {
            mutated = true;
            web_meta.web_model = Some(
                ensure_web_model(cdp, selectors, &opts.web_model_candidates)
                    .await
                    .map_err(StartError::from_dom)?,
            );
        }
        if let Some(tier) = opts.thinking_tier.as_deref()
            && !thinking_tier_already_active(web_meta.web_model.as_deref(), tier)
        {
            mutated = true;
            let _ = ensure_thinking_tier(cdp, selectors, tier, web_meta.web_model.as_deref()).await;
        }
        if mutated && has_gates {
            let v = probe_unblocked_page(cdp, selectors)
                .await
                .map_err(StartError::from_dom)?;
            if let Some(req) = opts.ui_mode.as_deref()
                && (!reuse || v.ui_mode.is_some())
                && !ui_mode_matches(v.ui_mode.as_deref(), req)
            {
                return Err(StartError::Delegate(derr(
                    DelegateErrorKind::GateMismatch,
                    format!(
                        "pre-send verification failed for --ui-mode '{req}' (observed: {:?})",
                        v.ui_mode
                    ),
                )));
            }
            if !opts.web_model_candidates.is_empty()
                && !opts
                    .web_model_candidates
                    .iter()
                    .any(|c| web_model_matches(v.web_model.as_deref(), c))
                && !web_meta.web_model.as_deref().is_some_and(|w| {
                    v.web_model
                        .as_deref()
                        .is_some_and(|o| web_model_matches(Some(o), w))
                })
            {
                return Err(StartError::Delegate(derr(
                    DelegateErrorKind::GateMismatch,
                    format!(
                        "pre-send verification failed for --web-model {:?} (observed: {:?})",
                        opts.web_model_candidates, v.web_model
                    ),
                )));
            }
            baseline = ReplyBaseline::from_probe(&v);
            if v.ui_mode.is_some() {
                web_meta.ui_mode = v.ui_mode;
            }
            if v.web_model.is_some() {
                web_meta.web_model = v.web_model;
            }
        }
        if let Some(m) = web_meta.web_model.as_deref() {
            super::ensure_observed_model_ready(opts.port, m)
                .await
                .map_err(StartError::Delegate)?;
        }
        if !validated_attachments.is_empty() {
            attach_files(cdp, selectors, validated_attachments)
                .await
                .map_err(StartError::from_dom)?;
        }
        let mut trig = if opts.template.is_some_and(TaskTemplate::is_read_only) {
            format!(
                "Call `get_pending_task` (task_id=\"{task_id}\"). Read-only tools only; wrap final answer with the nonce delimiters from task instructions."
            )
        } else if opts.allow_text_sentinel {
            format!(
                "Call `get_pending_task` (task_id=\"{task_id}\"), batch edits into minimal `safe_patch` calls with verification, then call `report_task_done` (task_id=\"{task_id}\"). Fallback only if report_task_done fails: GEMLATCH_DONE: {{\"task_id\":\"{task_id}\",\"status\":\"completed\",\"summary\":\"...\"}}"
            )
        } else {
            format!(
                "Call `get_pending_task` (task_id=\"{task_id}\"), batch edits into minimal `safe_patch` calls with verification, then call `report_task_done` (task_id=\"{task_id}\")."
            )
        };
        if self.reused_pool_slot {
            trig = format!("NEW TASK (ignore prior messages): {trig}");
        }
        if !validated_attachments.is_empty() {
            trig.push_str(&format!(" Note: {} file(s) are attached directly to this message; inspect them alongside the task instructions.", validated_attachments.len()));
        }
        let trig = self.redactor.redact(TextKind::Source, &trig);
        let mention = (!skip_mention).then_some(opts.mention.as_deref()).flatten();
        let map_send_err = |err: DomError| match err {
            DomError::ApprovalRequired { .. } => StartError::from_dom(err),
            _ => StartError::Delegate(derr(
                DelegateErrorKind::CdpUnavailable,
                format!("failed to send trigger prompt: {err}"),
            )),
        };
        if let Err(err) = send_prompt(cdp, selectors, mention, &trig, 2, false).await {
            if matches!(err, DomError::SendFailed)
                && ui_mode_switched
                && !reuse
                && cdp.reload_ignore_cache().await.is_ok()
            {
                let reload_dl = Instant::now() + Duration::from_secs(15);
                let mut reloaded_ok = false;
                while Instant::now() < reload_dl {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    if let Ok(p) = probe_unblocked_page(cdp, selectors).await
                        && p.input_ready
                        && !p.generating
                        && opts
                            .ui_mode
                            .as_deref()
                            .is_none_or(|req| ui_mode_matches(p.ui_mode.as_deref(), req))
                    {
                        baseline = ReplyBaseline::from_probe(&p);
                        reloaded_ok = true;
                        break;
                    }
                }
                if reloaded_ok {
                    send_prompt(cdp, selectors, mention, &trig, 2, false)
                        .await
                        .map_err(map_send_err)?;
                    return Ok(baseline);
                }
            }
            return Err(map_send_err(err));
        }
        Ok(baseline)
    }
}

pub(crate) fn extract_unreported_summary(raw_reply: &str, max_bytes: usize) -> String {
    let (mut cleaned, mut blanks) = (Vec::new(), 0usize);
    for line in raw_reply.lines() {
        let t = line.trim();
        if matches!(
            t,
            "Show thinking" | "Hide thinking" | "显示思路" | "隐藏思路" | "Copy code" | "复制代码"
        ) {
            continue;
        }
        if t.is_empty() {
            blanks += 1;
            if blanks <= 1 && !cleaned.is_empty() {
                cleaned.push("");
            }
        } else {
            blanks = 0;
            cleaned.push(line.trim_end());
        }
    }
    while cleaned.last().is_some_and(|l| l.is_empty()) {
        cleaned.pop();
    }
    if cleaned.is_empty() {
        return "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat.".into();
    }
    let (joined, cap) = (cleaned.join("\n"), max_bytes.clamp(512, 4096));
    if joined.len() <= cap {
        joined
    } else {
        crate::guard::truncate_utf8(&joined, cap, "\n[truncated]")
    }
}

#[cfg(any(test, windows, target_os = "macos", target_os = "linux"))]
fn desktop_notify_disabled(v: Option<&str>) -> bool {
    v.is_some_and(|s| s == "1" || s.eq_ignore_ascii_case("true"))
}
fn notify_approval_required() {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    if !cfg!(test) && !desktop_notify_disabled(std::env::var("GEMLATCH_NO_NOTIFY").ok().as_deref())
    {
        let mut cmd = {
            #[cfg(windows)]
            {
                let mut c = std::process::Command::new("powershell.exe");
                crate::process::apply_hidden_windows_flags(&mut c).args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", "try { Add-Type -AssemblyName System.Windows.Forms,System.Drawing; $i = New-Object System.Windows.Forms.NotifyIcon; try { $i.Icon = [System.Drawing.SystemIcons]::Information; $i.BalloonTipTitle = 'GemLatch - Approval Required'; $i.BalloonTipText = 'Gemini Web is waiting for your Allow / Deny decision in Chrome.'; $i.Visible = $true; $i.ShowBalloonTip(8000); Start-Sleep -Seconds 9 } finally { $i.Dispose() } } catch {}"]);
                c
            }
            #[cfg(target_os = "macos")]
            {
                let mut c = std::process::Command::new("osascript");
                c.args(["-e", r#"display notification "Gemini Web is waiting for your Allow / Deny decision in Chrome." with title "GemLatch - Approval Required""#]);
                c
            }
            #[cfg(target_os = "linux")]
            {
                let mut c = std::process::Command::new("notify-send");
                c.args([
                    "GemLatch - Approval Required",
                    "Gemini Web is waiting for your Allow / Deny decision in Chrome.",
                ]);
                c
            }
        };
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let _ = tokio::process::Command::from(cmd).spawn();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReplyBaseline {
    reply_count: usize,
    user_query_count: usize,
    last_reply_len: usize,
    last_reply_fingerprint: u32,
}
impl ReplyBaseline {
    fn from_probe(p: &PageProbe) -> Self {
        Self {
            reply_count: p.reply_count,
            user_query_count: p.user_query_count,
            last_reply_len: p.last_reply_len,
            last_reply_fingerprint: p.last_reply_fingerprint,
        }
    }
    fn has_new_reply(self, p: &PageProbe, total_calls: u64, read_only: bool) -> bool {
        let grew = p.reply_count > self.reply_count;
        let changed = (p.user_query_count > self.user_query_count || total_calls > 0)
            && p.last_reply_len > 0
            && (p.last_reply_len != self.last_reply_len
                || p.last_reply_fingerprint != self.last_reply_fingerprint);
        (grew || changed) && (read_only || p.last_reply_len > 0)
    }
}

#[derive(Default)]
struct ReplyStability {
    previous: Option<(usize, usize, u32, String)>,
    idle_samples: u8,
    last_idle_sample_at: Option<Instant>,
    stalled_generating_since: Option<Instant>,
}
impl ReplyStability {
    fn observe(&mut self, p: &PageProbe, has_new: bool, busy: bool) -> bool {
        let same = self.previous.as_ref().is_some_and(|(c, l, f, s)| {
            *c == p.reply_count
                && *l == p.last_reply_len
                && *f == p.last_reply_fingerprint
                && *s == p.last_reply_preview
        });
        self.previous = Some((
            p.reply_count,
            p.last_reply_len,
            p.last_reply_fingerprint,
            p.last_reply_preview.clone(),
        ));
        if busy || !has_new || !same {
            self.reset_idle();
            return false;
        }
        if p.generating {
            let since = *self
                .stalled_generating_since
                .get_or_insert_with(Instant::now);
            let stall_limit = if p.last_reply_preview.contains("[[[END_GL_RESULT_") {
                Duration::from_secs(8)
            } else if p.last_reply_len > 0 {
                Duration::from_secs(90)
            } else {
                return false;
            };
            if since.elapsed() < stall_limit {
                self.idle_samples = 0;
                self.last_idle_sample_at = None;
                return false;
            }
            return true;
        }
        self.stalled_generating_since = None;
        let (gap, req) = if p.last_reply_preview.contains("[[[END_GL_RESULT_") {
            (Duration::from_millis(300), 2)
        } else {
            (Duration::from_secs(2), 3)
        };
        if self.last_idle_sample_at.is_none_or(|t| t.elapsed() >= gap) {
            self.idle_samples = self.idle_samples.saturating_add(1);
            self.last_idle_sample_at = Some(Instant::now());
        }
        self.idle_samples >= req
    }
    fn reset_idle(&mut self) {
        (
            self.idle_samples,
            self.last_idle_sample_at,
            self.stalled_generating_since,
        ) = (0, None, None);
    }
    fn last_preview(&self) -> &str {
        self.previous.as_ref().map_or("", |(_, _, _, t)| t)
    }
}
fn available_reply<'a>(preview: &'a str, saved: Option<&'a str>) -> &'a str {
    if !preview.is_empty() {
        preview
    } else {
        saved.unwrap_or("")
    }
}
fn probe_delay(ms: u64) -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_millis(ms)
}
fn recent_activity(hb: &McpHeartbeat, window: Duration) -> bool {
    hb.last_activity_at
        .as_deref()
        .and_then(|ts| ts.parse::<jiff::Timestamp>().ok())
        .is_some_and(|p| {
            Duration::try_from(jiff::Timestamp::now().duration_since(p)).is_ok_and(|d| d < window)
        })
}

struct AcceptanceDeadline {
    execution: Instant,
    execution_unix: u64,
    acceptance: Option<(u64, Instant)>,
}
impl AcceptanceDeadline {
    fn new(now: Instant, unix_now: u64, timeout_sec: u64) -> Self {
        Self {
            execution: now + Duration::from_secs(timeout_sec),
            execution_unix: unix_now.saturating_add(timeout_sec),
            acceptance: None,
        }
    }
    fn observe(
        &mut self,
        now: Instant,
        unix_now: u64,
        hb: &McpHeartbeat,
        cmd_timeout_sec: u64,
        cmd_count: usize,
    ) -> Instant {
        let start = hb.acceptance_started_unix;
        if hb.acceptance_in_flight == 0
            || start == 0
            || start > self.execution_unix
            || start > unix_now
        {
            return self.execution;
        }
        if self.acceptance.is_none_or(|(obs, _)| start > obs) {
            let allow = cmd_timeout_sec
                .clamp(1, 600)
                .saturating_mul(cmd_count.clamp(1, 16) as u64)
                .min(3600)
                .saturating_add(30);
            self.acceptance = Some((
                start,
                (now + Duration::from_secs(allow.saturating_sub(unix_now.saturating_sub(start))))
                    .min(self.execution + Duration::from_secs(allow)),
            ));
        }
        self.execution.max(self.acceptance.expect("initialized").1)
    }
}

async fn watchdog_loop(
    mut page: DelegatePage<'_>,
    mut baseline: ReplyBaseline,
    mut last_seq: u64,
    submitted_nonce: Option<&str>,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<WatchOutcome, DelegateError> {
    crate::gemini_dom::install_observer(&page.cdp).await;
    let _ = page.cdp.enable_network(true).await;
    let (mut cdp_events, sent_at) = (page.cdp.subscribe_events(), Instant::now());
    let mut deadline = AcceptanceDeadline::new(
        sent_at,
        crate::runtime_state::unix_now(),
        page.opts.timeout_sec.max(5),
    );
    let (mut eff_dl, read_only) = (
        deadline.execution,
        page.opts.template.is_some_and(TaskTemplate::is_read_only),
    );
    let mut dl_tokio = tokio::time::Instant::from_std(eff_dl);
    let (mut stability, mut saved_partial, mut nudge_dl, mut last_env) = (
        ReplyStability::default(),
        None::<String>,
        None::<Instant>,
        None::<TaskEnvelope>,
    );
    let (mut rollback_streak, mut no_prog, mut send_fails, mut approve_streak, mut last_sig) =
        (0u8, 0u8, 0u8, 0u8, (0u64, 0usize, 0u32));
    let mut last_progress_at = sent_at;
    let (mut next_probe, mut pending_wait, mut last_probe) = (
        tokio::time::Instant::now(),
        None,
        Instant::now() - Duration::from_secs(1),
    );
    loop {
        if Instant::now() >= eff_dl {
            let _ = page.cdp.enable_network(false).await;
            page.refresh_chat_url(session, last_saved_url).await;
            let (reason, blockers) = (
                "Delegation exceeded its execution or bounded acceptance deadline",
                ["Delegation exceeded its execution or bounded acceptance deadline".to_owned()],
            );
            let (_, reply) = tokio::join!(
                page.finalize(FinalizeRemoteInput {
                    blockers: &blockers,
                    abort_inflight: true,
                    ..FinalizeRemoteInput::new(TaskStatus::TimedOut, reason)
                }),
                page.capture_reply(available_reply(
                    stability.last_preview(),
                    saved_partial.as_deref()
                ))
            );
            return Ok(WatchOutcome::report(build_final_report(
                &page.report_context(last_env.as_ref()),
                TaskStatus::TimedOut,
                Some(reply),
                Some(reason.into()),
            )));
        }
        enum Ev {
            Cancelled,
            Deadline,
            Gw(Box<Result<Observation<TaskEnvelope>, crate::local_http::LocalHttpError>>),
            Probe,
            Push(Option<crate::cdp::CdpEvent>),
        }
        if pending_wait.is_none() {
            pending_wait = Some(Box::pin(observe_task_owned(
                page.opts.port,
                format!(
                    "/local/tasks/{}/wait?timeout_ms=10000&after_seq={last_seq}",
                    page.task_id
                ),
            )));
        }
        let ev = tokio::select! {
            biased;
            _ = cancel.cancelled() => Ev::Cancelled, _ = tokio::signal::ctrl_c() => Ev::Cancelled,
            _ = tokio::time::sleep_until(dl_tokio) => Ev::Deadline,
            r = pending_wait.as_mut().expect("wait") => Ev::Gw(Box::new(r)),
            e = cdp_events.recv() => Ev::Push(e.ok()),
            _ = tokio::time::sleep_until(next_probe) => Ev::Probe,
        };
        match ev {
            Ev::Cancelled => {
                let _ = page.cdp.enable_network(false).await;
                let _ = cancel_remote(page.opts.port, page.task_id, true).await;
                return Ok(WatchOutcome::report(build_final_report(
                    &page.report_context(last_env.as_ref()),
                    TaskStatus::Cancelled,
                    None,
                    Some("Cancelled".into()),
                )));
            }
            Ev::Deadline | Ev::Push(None) => continue,
            Ev::Push(Some(e)) => {
                let is_dom = e.method == "Runtime.bindingCalled"
                    && e.params.get("name").and_then(Value::as_str) == Some("__gemlatchNotify");
                let is_429 = e.method == "Network.responseReceived"
                    && e.params.pointer("/response/status").and_then(Value::as_u64) == Some(429);
                if (!is_dom && !is_429)
                    || (!is_429 && last_probe.elapsed() < Duration::from_millis(150))
                {
                    continue;
                }
            }
            Ev::Gw(res) => {
                pending_wait = None;
                let task =
                    (*res).map_err(|e| classify_http_error(&e, "Gateway observation failed"))?;
                let env = task.value;
                last_seq = env.seq;
                if task.recovered {
                    stability.reset_idle();
                }
                if env.task.status.is_terminal() {
                    let _ = page.cdp.enable_network(false).await;
                    page.refresh_chat_url(session, last_saved_url).await;
                    let st = env.task.status;
                    let reply = if has_partial_output(st) {
                        Some(
                            page.capture_reply(available_reply(
                                stability.last_preview(),
                                saved_partial.as_deref(),
                            ))
                            .await,
                        )
                    } else {
                        None
                    };
                    return Ok(WatchOutcome::report(build_final_report(
                        &page.report_context(Some(&env)),
                        st,
                        reply,
                        None,
                    )));
                }
                if env.mcp_heartbeat.total_calls_for_task > last_sig.0 {
                    last_sig.0 = env.mcp_heartbeat.total_calls_for_task;
                    no_prog = 0;
                    last_progress_at = Instant::now();
                }
                eff_dl = deadline.observe(
                    Instant::now(),
                    crate::runtime_state::unix_now(),
                    &env.mcp_heartbeat,
                    env.task.acceptance_timeout_sec,
                    env.task.acceptance_commands.len(),
                );
                dl_tokio = tokio::time::Instant::from_std(eff_dl);
                last_env = Some(env);
                continue;
            }
            Ev::Probe => {}
        }
        last_probe = Instant::now();
        let obs = match observe_page(&mut page.cdp, page.selectors).await {
            Ok(o) => o,
            Err(e) => {
                if page.heal_cdp(session).await {
                    cdp_events = page.cdp.subscribe_events();
                    stability.reset_idle();
                    next_probe = probe_delay(300);
                    continue;
                } else {
                    return Err(page.cdp_monitor_error(e).await);
                }
            }
        };
        if obs.recovered {
            stability.reset_idle();
        }
        let probe = obs.value;
        page.observe_chat_url(&probe.url, session, last_saved_url);
        let (env, fb) = (
            last_env.as_ref(),
            available_reply(&probe.last_reply_preview, saved_partial.as_deref()),
        );
        if probe.approval_card_visible {
            if page.opts.auto_approve_safe_tools
                && page.sandbox_safe_for_auto_approve
                && approve_streak < 2
                && click_safe_approval_button(&page.cdp, page.selectors)
                    .await
                    .unwrap_or(false)
            {
                approve_streak += 1;
                eprintln!(
                    "[GemLatch] Auto-approved safe sandbox Allow card (attempt {approve_streak}/2)."
                );
                stability.reset_idle();
                next_probe = probe_delay(350);
                continue;
            }
            return Ok(WatchOutcome::report(
                page.finish_human(env, HumanBlock::ApprovalCard, fb).await,
            ));
        }
        approve_streak = 0;
        if let Some(block) = HumanBlock::from_probe(&probe) {
            if probe.web_model.is_some() {
                page.web_meta.web_model = probe.web_model.clone();
            }
            if let HumanBlock::RateLimited(retry) = block
                && !page.opts.continue_chat
                && page.opts.web_model_candidates.len() > 1
            {
                page.record_model_cooldown(retry).await;
                return Ok(WatchOutcome::RateLimited {
                    web_model: page.web_meta.web_model.clone(),
                    retry_after_sec: retry,
                });
            }
            return Ok(WatchOutcome::report(
                page.finish_human(env, block, fb).await,
            ));
        }
        let total_calls = env.map_or(0, |e| e.mcp_heartbeat.total_calls_for_task);
        if total_calls > last_sig.0
            || probe.last_reply_len != last_sig.1
            || probe.last_reply_fingerprint != last_sig.2
        {
            last_sig = (
                total_calls,
                probe.last_reply_len,
                probe.last_reply_fingerprint,
            );
            no_prog = 0;
            last_progress_at = Instant::now();
        }
        let elapsed = sent_at.elapsed();
        if !page.opts.continue_chat
            && (Duration::from_secs(14)..=Duration::from_secs(24)).contains(&elapsed)
            && total_calls == 0
            && !probe.generating
            && probe.reply_count <= baseline.reply_count
            && probe.user_query_count <= baseline.user_query_count
            && !probe.approval_card_visible
        {
            rollback_streak += 1;
            if rollback_streak >= 2 {
                return Ok(WatchOutcome::SilentRollback {
                    web_model: page.web_meta.web_model.clone(),
                });
            }
        } else {
            rollback_streak = 0;
        }
        let hb_active = env.is_some_and(|e| {
            e.mcp_heartbeat.in_flight_calls > 0
                || (!read_only && recent_activity(&e.mcp_heartbeat, Duration::from_secs(15)))
        });
        let has_new = baseline.has_new_reply(&probe, total_calls, read_only);
        if !stability.observe(&probe, has_new, hb_active) {
            if read_only
                && !hb_active
                && !probe.generating
                && !has_new
                && last_progress_at.elapsed() >= Duration::from_secs(45)
            {
                if let Some(partial) = saved_partial.take() {
                    page.refresh_chat_url(session, last_saved_url).await;
                    return Ok(WatchOutcome::report(
                        page.finish_nonce(
                            env,
                            TaskStatus::CompletedUnreported,
                            "Gemini Web reply still lacks a valid nonce-delimited result after one follow-up.",
                            Some(partial),
                        )
                        .await,
                    ));
                }
                if total_calls > 0 {
                    if page.opts.nudge_once && no_prog == 0 {
                        let nonce = env
                            .and_then(|e| e.task.nonce.as_deref())
                            .or(submitted_nonce);
                        let nudge = match nonce {
                            Some(n) => {
                                let (open, close) = result_delimiters(n);
                                format!(
                                    "Please return the final read-only answer now, wrapped with {open} and {close}."
                                )
                            }
                            None => "Please return the final read-only answer now.".into(),
                        };
                        match send_prompt(&page.cdp, page.selectors, None, &nudge, 1, false).await {
                            Ok(()) => {
                                no_prog = 1;
                                last_progress_at = Instant::now();
                                baseline = ReplyBaseline::from_probe(&probe);
                                stability.reset_idle();
                                next_probe = probe_delay(450);
                                continue;
                            }
                            Err(DomError::ApprovalRequired {
                                url,
                                last_reply_preview,
                            }) => {
                                page.observe_chat_url(&url, session, last_saved_url);
                                return Ok(WatchOutcome::report(
                                    page.finish_human(
                                        env,
                                        HumanBlock::ApprovalCard,
                                        &last_reply_preview,
                                    )
                                    .await,
                                ));
                            }
                            Err(_) => {
                                no_prog = 1;
                                last_progress_at = Instant::now();
                            }
                        }
                    } else {
                        page.refresh_chat_url(session, last_saved_url).await;
                        if page.reused_pool_slot && !page.opts.continue_chat {
                            return Ok(WatchOutcome::RedispatchFresh {
                                excluded_url: page.current_url.clone(),
                            });
                        }
                        return Ok(WatchOutcome::report(
                            page.finish_nonce(
                                env,
                                TaskStatus::TimedOut,
                                "Read-only task stalled without a reply after MCP tool calls.",
                                None,
                            )
                            .await,
                        ));
                    }
                }
            }
            next_probe = probe_delay(if has_new && !probe.generating {
                450
            } else if elapsed < Duration::from_secs(16) {
                1200
            } else {
                2500
            });
            continue;
        }
        if read_only {
            let Some(nonce) = env
                .and_then(|e| e.task.nonce.as_deref())
                .or(submitted_nonce)
            else {
                next_probe = probe_delay(350);
                continue;
            };
            let Observation {
                value: (latest, reply),
                recovered,
            } = match observe_reply(&mut page.cdp, page.selectors).await {
                Ok(o) => o,
                Err(e) => return Err(page.cdp_monitor_error(e).await),
            };
            if recovered {
                stability.reset_idle();
            }
            page.observe_chat_url(&latest.url, session, last_saved_url);
            if let Some(block) = HumanBlock::from_probe(&latest) {
                return Ok(WatchOutcome::report(
                    page.finish_human(
                        env,
                        block,
                        available_reply(&reply, saved_partial.as_deref()),
                    )
                    .await,
                ));
            }
            if !stability.observe(
                &latest,
                baseline.has_new_reply(&latest, total_calls, true),
                false,
            ) {
                next_probe = probe_delay(350);
                continue;
            }
            if let Some(res) = extract_nonce_result(&reply, nonce) {
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(WatchOutcome::report(
                    page.finish_nonce(env, TaskStatus::Completed, res, None)
                        .await,
                ));
            }
            if let Some(s) = page.matching_sentinel(Some(&reply)) {
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(WatchOutcome::report(
                    page.finish_sentinel(env, s, Some(&reply), None).await,
                ));
            }
            if saved_partial.is_some() {
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(WatchOutcome::report(page.finish_nonce(env, TaskStatus::CompletedUnreported, "Gemini Web reply still lacks a valid nonce-delimited result after one follow-up.", Some(reply)).await));
            }
            let cp = page.persist_nonce(
                env,
                TaskStatus::CompletedUnreported,
                "Gemini Web reply lacks a valid nonce-delimited result.",
                Some(reply.clone()),
            );
            if !cp.saved_to_requested_path {
                page.finalize(FinalizeRemoteInput {
                    blockers: &cp.report.blockers,
                    risk_points: &cp.report.risk_points,
                    ..FinalizeRemoteInput::new(cp.report.status, &cp.report.summary)
                })
                .await;
                return Ok(WatchOutcome::report(cp.report));
            }
            let (open, close) = result_delimiters(nonce);
            match send_prompt(&page.cdp, page.selectors, None, &format!("Please resend the same result wrapped with {open} and {close}."), 1, false).await {
                Ok(()) => { saved_partial = Some(reply); baseline = ReplyBaseline::from_probe(&latest); stability.reset_idle(); last_progress_at = Instant::now(); }
                Err(DomError::ApprovalRequired { url, last_reply_preview }) => { page.observe_chat_url(&url, session, last_saved_url); return Ok(WatchOutcome::report(page.finish_human(env, HumanBlock::ApprovalCard, available_reply(&last_reply_preview, Some(&reply))).await)); }
                Err(_) => return Ok(WatchOutcome::report(page.finish_nonce(env, TaskStatus::CompletedUnreported, "Gemini Web reply lacks a valid nonce-delimited result and the follow-up could not be confirmed.", Some(page.capture_reply(&reply).await)).await)),
            }
            next_probe = probe_delay(350);
            continue;
        }
        if page
            .check_stale_reused(session, last_saved_url, total_calls, false)
            .await
        {
            return Ok(WatchOutcome::RedispatchFresh {
                excluded_url: page.current_url.clone(),
            });
        }
        if page.opts.nudge_once && no_prog < 2 && nudge_dl.is_none() {
            stability.reset_idle();
            let nudge = if no_prog == 0 {
                format!(
                    "Please continue and finish the task; call report_task_done for task_id=\"{}\" when done.",
                    page.task_id
                )
            } else {
                format!(
                    "Still waiting for task_id=\"{}\": please finish remaining edits/checks and call report_task_done now.",
                    page.task_id
                )
            };
            match send_prompt(&page.cdp, page.selectors, None, &nudge, 1, false).await {
                Ok(()) => {
                    (send_fails, no_prog, baseline) =
                        (0, no_prog + 1, ReplyBaseline::from_probe(&probe));
                    last_progress_at = Instant::now();
                    if no_prog >= 2 {
                        nudge_dl = Some(Instant::now() + Duration::from_secs(30));
                    }
                }
                Err(DomError::ApprovalRequired {
                    url,
                    last_reply_preview,
                }) => {
                    page.observe_chat_url(&url, session, last_saved_url);
                    return Ok(WatchOutcome::report(
                        page.finish_human(env, HumanBlock::ApprovalCard, &last_reply_preview)
                            .await,
                    ));
                }
                Err(_) => {
                    send_fails += 1;
                    if send_fails >= 3 && !page.opts.continue_chat {
                        return Ok(WatchOutcome::RedispatchFresh {
                            excluded_url: page.current_url.clone(),
                        });
                    }
                    nudge_dl = Some(Instant::now() + Duration::from_secs(10));
                }
            }
            next_probe = probe_delay(350);
            continue;
        }
        if nudge_dl.is_none_or(|d| Instant::now() >= d) {
            page.refresh_chat_url(session, last_saved_url).await;
            if page
                .check_stale_reused(session, last_saved_url, total_calls, true)
                .await
            {
                return Ok(WatchOutcome::RedispatchFresh {
                    excluded_url: page.current_url.clone(),
                });
            }
            return Ok(WatchOutcome::report(page.finish_fallback(env, fb).await));
        }
        next_probe = probe_delay(400);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AcceptanceDeadline, DelegateErrorKind, DelegateReport, Duration, HumanBlock,
        HydrationAction, HydrationTracker, Instant, McpHeartbeat, PageProbe, ReplyBaseline,
        ReplyStability, TaskStatus, desktop_notify_disabled, extract_unreported_summary,
        should_evict_and_redispatch_on_start_error, should_keep_pool_slot,
    };

    #[test]
    fn healthy_acceptance_extends_deadline_without_heartbeat_renewal() {
        let (start, mut budget) = (
            Instant::now(),
            AcceptanceDeadline::new(Instant::now(), 1000, 60),
        );
        budget.execution = start + Duration::from_secs(60);
        let mut hb = McpHeartbeat {
            acceptance_in_flight: 1,
            acceptance_started_unix: 1050,
            ..Default::default()
        };
        let dl = budget.observe(start + Duration::from_secs(62), 1062, &hb, 600, 2);
        assert_eq!(dl, start + Duration::from_secs(1280));
        assert_eq!(
            budget.observe(start + Duration::from_secs(600), 1600, &hb, 600, 2),
            dl
        );
        hb.last_tool_name = Some("batch_read".into());
        assert_eq!(
            budget.observe(start + Duration::from_secs(601), 1601, &hb, 600, 2),
            dl
        );
        assert_eq!(
            budget.observe(start + Duration::from_secs(700), 1060, &hb, 600, 2),
            dl
        );
        assert!(start + Duration::from_secs(1281) > dl);
    }
    #[test]
    fn acceptance_retry_before_execution_deadline_gets_its_own_bounded_phase() {
        let now = Instant::now();
        let (mut budget, mut hb) = (
            AcceptanceDeadline::new(now, 1000, 600),
            McpHeartbeat {
                acceptance_in_flight: 1,
                acceptance_started_unix: 1010,
                ..Default::default()
            },
        );
        let first = budget.observe(now + Duration::from_secs(11), 1011, &hb, 600, 2);
        hb.acceptance_started_unix = 1500;
        let second = budget.observe(now + Duration::from_secs(501), 1501, &hb, 600, 2);
        assert!(second > first && second == now + Duration::from_secs(1730));
        hb.acceptance_started_unix = 1601;
        assert_eq!(
            budget.observe(now + Duration::from_secs(602), 1602, &hb, 600, 2),
            now + Duration::from_secs(600)
        );
    }
    #[test]
    fn ordinary_activity_late_acceptance_and_finished_acceptance_do_not_extend() {
        let now = Instant::now();
        let (mut budget, exec) = (
            AcceptanceDeadline::new(now, 1000, 60),
            now + Duration::from_secs(60),
        );
        let mut hb = McpHeartbeat {
            in_flight_calls: 3,
            completed_calls: 100,
            last_tool_name: Some("report_task_done".into()),
            ..Default::default()
        };
        assert_eq!(budget.observe(now, 1000, &hb, 600, 16), exec);
        (hb.acceptance_in_flight, hb.acceptance_started_unix) = (1, 1061);
        assert_eq!(
            budget.observe(now + Duration::from_secs(62), 1062, &hb, 600, 16),
            exec
        );
        hb.acceptance_started_unix = 1050;
        assert!(budget.observe(now + Duration::from_secs(63), 1063, &hb, 600, 16) > exec);
        hb.acceptance_in_flight = 0;
        assert_eq!(
            budget.observe(now + Duration::from_secs(64), 1064, &hb, 600, 16),
            exec
        );
    }
    #[test]
    fn acceptance_budget_is_capped_and_expired_phase_cannot_gain_time() {
        let now = Instant::now();
        let hb = McpHeartbeat {
            acceptance_in_flight: 1,
            acceptance_started_unix: 1050,
            ..Default::default()
        };
        assert_eq!(
            AcceptanceDeadline::new(now, 1000, 60).observe(
                now + Duration::from_secs(62),
                1062,
                &hb,
                u64::MAX,
                usize::MAX
            ),
            now + Duration::from_secs(3680)
        );
        let obs = now + Duration::from_secs(4000);
        assert_eq!(
            AcceptanceDeadline::new(now, 1000, 60).observe(obs, 5000, &hb, 600, 16),
            obs.min(now + Duration::from_secs(3690))
        );
    }
    #[test]
    fn approval_card_takes_precedence_over_other_page_states() {
        let p = PageProbe {
            approval_card_visible: true,
            login_redirect: true,
            captcha_required: true,
            generating: true,
            ..Default::default()
        };
        assert!(matches!(
            HumanBlock::from_probe(&p),
            Some(HumanBlock::ApprovalCard)
        ));
    }
    #[test]
    fn reply_stability_requires_three_idle_samples_and_resets_on_content_changes() {
        let (mut st, mut probe) = (
            ReplyStability::default(),
            PageProbe {
                generating: true,
                reply_count: 1,
                last_reply_len: 4,
                last_reply_preview: "abcd".into(),
                ..Default::default()
            },
        );
        for _ in 0..3 {
            assert!(!st.observe(&probe, true, false));
        }
        probe.generating = false;
        assert!(!st.observe(&probe, true, false));
        st.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
        assert!(!st.observe(&probe, true, false));
        probe.last_reply_preview = "efgh".into();
        assert!(!st.observe(&probe, true, false));
        for exp in [false, false, true] {
            st.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
            assert_eq!(st.observe(&probe, true, false), exp);
        }
    }
    #[test]
    fn reply_baseline_detects_changed_reply_on_reused_tab_without_count_growth() {
        let base = ReplyBaseline::from_probe(&PageProbe {
            reply_count: 3,
            user_query_count: 3,
            last_reply_len: 120,
            last_reply_fingerprint: 111,
            ..Default::default()
        });
        let unchanged = PageProbe {
            reply_count: 3,
            user_query_count: 4,
            last_reply_len: 120,
            last_reply_fingerprint: 111,
            ..Default::default()
        };
        assert!(!base.has_new_reply(&unchanged, 1, true));
        let collapsed_new = PageProbe {
            reply_count: 3,
            user_query_count: 4,
            last_reply_len: 250,
            last_reply_fingerprint: 222,
            ..Default::default()
        };
        assert!(base.has_new_reply(&collapsed_new, 0, true));
        assert!(base.has_new_reply(&collapsed_new, 1, false));
    }
    #[test]
    fn reply_stability_breaks_stuck_generating_when_nonce_end_delimiter_stalls() {
        let mut st = ReplyStability::default();
        let probe = PageProbe {
            generating: true,
            reply_count: 2,
            last_reply_len: 80,
            last_reply_fingerprint: 99,
            last_reply_preview: "answer\n[[[END_GL_RESULT_0123456789abcdef]]]".into(),
            ..Default::default()
        };
        assert!(!st.observe(&probe, true, false));
        assert!(!st.observe(&probe, true, false));
        st.stalled_generating_since = Some(Instant::now() - Duration::from_secs(9));
        assert!(st.observe(&probe, true, false));
    }
    #[test]
    fn reply_stability_resets_when_only_the_full_reply_fingerprint_changes() {
        let (mut st, mut probe) = (
            ReplyStability::default(),
            PageProbe {
                reply_count: 1,
                last_reply_len: 300,
                last_reply_fingerprint: 1,
                last_reply_preview: "x".repeat(240),
                ..Default::default()
            },
        );
        assert!(!st.observe(&probe, true, false));
        for exp in [false, false, true] {
            st.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
            assert_eq!(st.observe(&probe, true, false), exp);
        }
        probe.last_reply_fingerprint = 2;
        assert!(!st.observe(&probe, true, false) && st.idle_samples == 0);
    }
    #[test]
    fn desktop_notify_disabled_parses_env_values() {
        for v in ["1", "true", "TRUE", "TrUe"] {
            assert!(desktop_notify_disabled(Some(v)), "{v}");
        }
        assert!(!desktop_notify_disabled(Some("0")) && !desktop_notify_disabled(None));
    }
    #[test]
    fn extract_unreported_summary_strips_chrome_and_respects_budget() {
        let s = extract_unreported_summary(
            "Show thinking\n\n## Summary\n- Fixed bug A\n\n\n\nCopy code\n- Added tests\n",
            3072,
        );
        assert!(
            s.contains("## Summary")
                && s.contains("- Fixed bug A")
                && s.contains("- Added tests")
                && !s.contains("Show thinking")
                && !s.contains("Copy code")
        );
        let capped = extract_unreported_summary(
            &format!("# Report\n{}", "中文摘要内容。".repeat(600)),
            2048,
        );
        assert!(capped.len() <= 2048 && capped.ends_with("[truncated]"));
        assert!(
            extract_unreported_summary("   \nShow thinking\n  ", 2048).contains("report_task_done")
        );
    }
    #[test]
    fn pool_slot_eviction_and_keep_policies_handle_reuse_and_unreported() {
        assert!(should_evict_and_redispatch_on_start_error(
            true,
            false,
            DelegateErrorKind::CdpUnavailable
        ));
        assert!(should_evict_and_redispatch_on_start_error(
            true,
            false,
            DelegateErrorKind::GateMismatch
        ));
        assert!(!should_evict_and_redispatch_on_start_error(
            false,
            false,
            DelegateErrorKind::CdpUnavailable
        ));
        assert!(!should_evict_and_redispatch_on_start_error(
            true,
            true,
            DelegateErrorKind::CdpUnavailable
        ));
        assert!(!should_evict_and_redispatch_on_start_error(
            true,
            false,
            DelegateErrorKind::LocalError
        ));
        let url = "https://gemini.google.com/app/abc123456789";
        assert!(should_keep_pool_slot(
            &DelegateReport {
                status: TaskStatus::Completed,
                ..Default::default()
            },
            url
        ));
        assert!(!should_keep_pool_slot(
            &DelegateReport {
                status: TaskStatus::Completed,
                ..Default::default()
            },
            "https://gemini.google.com/app"
        ));
        assert!(should_keep_pool_slot(
            &DelegateReport {
                status: TaskStatus::CompletedUnreported,
                summary: "Finished edits".into(),
                ..Default::default()
            },
            url
        ));
        assert!(!should_keep_pool_slot(
            &DelegateReport {
                status: TaskStatus::CompletedUnreported,
                summary: "Something went wrong".into(),
                ..Default::default()
            },
            url
        ));
        assert!(!should_keep_pool_slot(
            &DelegateReport {
                status: TaskStatus::Failed,
                ..Default::default()
            },
            url
        ));
    }
    #[test]
    fn hydration_tracker_wakes_at_3s_and_reloads_once_at_15s() {
        let t0 = Instant::now();
        let mut tracker = HydrationTracker::new(t0);
        assert!(!tracker.focus_emulated());
        assert_eq!(
            tracker.observe(t0 + Duration::from_secs(1), false, true, false),
            HydrationAction::None
        );
        assert_eq!(
            tracker.observe(t0 + Duration::from_secs(3), false, true, false),
            HydrationAction::None
        );
        assert_eq!(
            tracker.observe(t0 + Duration::from_secs(4), false, true, false),
            HydrationAction::WakeBackground
        );
        assert!(tracker.focus_emulated());
        assert_eq!(
            tracker.observe(t0 + Duration::from_secs(10), true, true, false),
            HydrationAction::None
        );
        assert_eq!(
            tracker.observe(t0 + Duration::from_secs(15), true, true, false),
            HydrationAction::ReloadIgnoreCache
        );
        assert_eq!(
            tracker.observe(t0 + Duration::from_secs(20), false, true, false),
            HydrationAction::None
        );
        assert_eq!(
            tracker.observe(t0 + Duration::from_secs(21), true, true, true),
            HydrationAction::None
        );
    }
}
