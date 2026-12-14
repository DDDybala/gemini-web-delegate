use super::{DelegateError, DelegateErrorKind, GEMINI_APP_URL, pool::ConvPool};
use crate::{
    cdp::{CdpClient, CdpTarget, open_tab},
    gemini_dom::{DomError, DomSelectors, PageProbe, probe_page},
    local_http::{LocalHttpError, post_json},
    task_bus::{McpHeartbeat, TaskRecord, TaskStatus},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const SESSION_REL_PATH: &str = ".mcp-trash/delegate-session.json";

#[derive(Clone, Debug, Default)]
pub(super) struct WebSessionMeta {
    pub(super) ui_mode: Option<String>,
    pub(super) web_model: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct DelegateSession {
    pub(super) target_id: String,
    pub(super) chat_url: String,
    pub(super) mentioned_app: Option<String>,
    #[serde(default)]
    pub(super) ui_mode: Option<String>,
    #[serde(default)]
    pub(super) web_model: Option<String>,
    pub(super) updated_at: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct HealthResponse {
    #[serde(default)]
    pub(super) managed_recovery: Option<Value>,
    #[serde(default)]
    pub(super) snapshot_recovery: Option<Value>,
    #[serde(default)]
    pub(super) lease_error: Option<Value>,
    pub(super) status: String,
    #[serde(default)]
    pub(super) version: Option<String>,
    #[serde(default)]
    pub(super) tools: Option<usize>,
    pub(super) delegate: Option<bool>,
    #[serde(default)]
    pub(super) shell_exec: Option<bool>,
    #[serde(default)]
    pub(super) redaction: Option<bool>,
    pub(super) root: Option<String>,
    #[serde(default)]
    pub(super) fs_mode: Option<String>,
    #[serde(default)]
    pub(super) toolchains: Option<crate::process::ToolchainStatus>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SubmitResponse {
    pub task_id: String,
    pub seq: u64,
    #[serde(default)]
    pub nonce: Option<String>,
    #[serde(default)]
    pub report_path: Option<PathBuf>,
    #[serde(default)]
    pub root: Option<PathBuf>,
    #[serde(default)]
    pub isolation_branch: Option<String>,
}
#[derive(Clone, Debug, Deserialize)]
pub(super) struct TaskEnvelope {
    pub(super) task: TaskRecord,
    pub(super) mcp_heartbeat: McpHeartbeat,
    pub(super) seq: u64,
    #[serde(default)]
    pub(super) delegate_report: Option<super::DelegateReport>,
    pub(super) ledger_summary: Option<String>,
}
pub(super) struct FinalizeRemoteInput<'a> {
    pub(super) status: TaskStatus,
    pub(super) summary: Option<&'a str>,
    pub(super) changed_files: &'a [String],
    pub(super) verification: Option<&'a str>,
    pub(super) blockers: &'a [String],
    pub(super) questions: &'a [String],
    pub(super) risk_points: &'a [String],
    pub(super) abort_inflight: bool,
    pub(super) approval_card: bool,
}
impl<'a> FinalizeRemoteInput<'a> {
    pub(super) fn new(status: TaskStatus, summary: &'a str) -> Self {
        Self {
            status,
            summary: Some(summary),
            changed_files: &[],
            verification: None,
            blockers: &[],
            questions: &[],
            risk_points: &[],
            abort_inflight: false,
            approval_card: false,
        }
    }
}

pub(super) fn now_timestamp() -> String {
    crate::fs_util::now_iso()
}
pub(super) fn classify_http_error(err: &LocalHttpError, ctx: &str) -> DelegateError {
    match err {
        LocalHttpError::HttpStatus { status: 409, body } => DelegateError::new(
            DelegateErrorKind::WorkspaceConflict,
            format!("{ctx}: HTTP 409: {body}"),
        ),
        LocalHttpError::HttpStatus { status: 403, body } => DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("{ctx}: HTTP 403: {body}"),
        ),
        LocalHttpError::HttpStatus { status: 400, body } => DelegateError::new(
            DelegateErrorKind::LocalError,
            format!("{ctx}: HTTP 400: {body}"),
        ),
        _ => DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("{ctx}: {err}"),
        ),
    }
}
pub(super) fn classify_dom_error(err: DomError) -> DelegateError {
    let kind = match &err {
        DomError::UiModeMismatch { .. }
        | DomError::ModelMismatch { .. }
        | DomError::ModelCandidatesMismatch { .. } => DelegateErrorKind::GateMismatch,
        DomError::Selectors(_) => DelegateErrorKind::LocalError,
        _ => DelegateErrorKind::CdpUnavailable,
    };
    DelegateError::new(kind, err.to_string())
}

fn gemini_url_segments(url: &str) -> Option<Vec<&str>> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))?;
    if rest.is_empty() {
        return None;
    }
    let (auth, pq) = rest
        .find(['/', '?', '#'])
        .map_or((rest, ""), |i| (&rest[..i], &rest[i..]));
    if !auth
        .split(':')
        .next()
        .unwrap_or("")
        .eq_ignore_ascii_case("gemini.google.com")
    {
        return None;
    }
    Some(
        pq.split(['?', '#'])
            .next()
            .unwrap_or("")
            .split('/')
            .filter(|s| !s.is_empty())
            .collect(),
    )
}
pub fn is_specific_gemini_chat_url(url: &str) -> bool {
    matches!(gemini_url_segments(url).as_deref(), Some(["app", id]) if !id.is_empty())
        || matches!(gemini_url_segments(url).as_deref(), Some(["u", u, "app", id]) if !u.is_empty() && u.bytes().all(|b| b.is_ascii_digit()) && !id.is_empty())
}
pub fn is_fresh_gemini_app_url(url: &str) -> bool {
    matches!(gemini_url_segments(url).as_deref(), Some(["app"]))
        || matches!(gemini_url_segments(url).as_deref(), Some(["u", u, "app"]) if !u.is_empty() && u.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn maybe_update_session_chat_url(
    persist: bool,
    ws: Option<&Path>,
    session: &mut DelegateSession,
    last_saved: &mut String,
    cand: &str,
) {
    if !is_specific_gemini_chat_url(cand) || cand == *last_saved {
        return;
    }
    session.chat_url = cand.to_owned();
    session.updated_at = now_timestamp();
    if persist && let Some(root) = ws {
        let _ = save_session(root, session);
    }
    *last_saved = cand.to_owned();
}
pub(super) async fn refresh_final_chat_url(
    persist: bool,
    cdp: &CdpClient,
    selectors: &DomSelectors,
    current_url: &mut String,
    ws: Option<&Path>,
    session: &mut DelegateSession,
    last_saved: &mut String,
) {
    if is_specific_gemini_chat_url(current_url) {
        maybe_update_session_chat_url(persist, ws, session, last_saved, current_url);
        return;
    }
    let fast = tokio::time::timeout(
        Duration::from_millis(800),
        cdp.eval_json("location.href || ''"),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .and_then(|v| v.as_str().map(str::to_owned))
    .filter(|u| is_specific_gemini_chat_url(u));
    let fresh = match fast {
        Some(u) => Some(u),
        None => tokio::time::timeout(Duration::from_millis(800), probe_page(cdp, selectors))
            .await
            .ok()
            .and_then(Result::ok)
            .map(|p| p.url)
            .filter(|u| is_specific_gemini_chat_url(u)),
    };
    if let Some(u) = fresh {
        *current_url = u.clone();
        maybe_update_session_chat_url(persist, ws, session, last_saved, &u);
    }
}

pub(super) struct TabSelection {
    pub(super) target: CdpTarget,
    pub(super) skip_mention: bool,
    pub(super) opened_new_tab: bool,
    pub(super) reused_pool_slot: bool,
    pub(super) reused_slot_ui_mode: Option<String>,
    pub(super) cdp: Option<CdpClient>,
    pub(super) initial_probe: Option<PageProbe>,
}
fn probe_is_idle(p: &PageProbe) -> bool {
    p.input_ready
        && !p.generating
        && !p.approval_card_visible
        && !p.login_redirect
        && !p.captcha_required
        && !p.rate_limited
}
async fn connect_and_probe(
    ws_url: &str,
    selectors: &DomSelectors,
) -> Option<(CdpClient, PageProbe)> {
    let cdp = CdpClient::connect(ws_url, Duration::from_secs(2))
        .await
        .ok()?;
    let probe = tokio::time::timeout(Duration::from_secs(2), probe_page(&cdp, selectors))
        .await
        .ok()?
        .ok()?;
    Some((cdp, probe))
}
async fn connect_and_probe_idle_with_retry(
    ws_url: &str,
    selectors: &DomSelectors,
) -> Option<(CdpClient, PageProbe)> {
    if let Some((cdp, probe)) = connect_and_probe(ws_url, selectors).await {
        if probe_is_idle(&probe) {
            return Some((cdp, probe));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Ok(Ok(p2)) =
            tokio::time::timeout(Duration::from_secs(2), probe_page(&cdp, selectors)).await
            && probe_is_idle(&p2)
        {
            return Some((cdp, p2));
        }
        return None;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (cdp, probe) = connect_and_probe(ws_url, selectors).await?;
    probe_is_idle(&probe).then_some((cdp, probe))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn select_or_open_tab(
    cdp_port: u16,
    targets: &[CdpTarget],
    session: Option<&DelegateSession>,
    continue_chat: bool,
    selectors: &DomSelectors,
    pool: Option<&ConvPool>,
    ws: Option<&Path>,
    mention: Option<&str>,
    ui_mode: Option<&str>,
    web_model: Option<&str>,
    thinking: Option<&str>,
    excluded: &[String],
) -> Result<TabSelection, String> {
    let pages: Vec<CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
        .cloned()
        .collect();
    if continue_chat {
        if let Some(s) = session
            && let Some(f) = pages
                .iter()
                .find(|t| t.id == s.target_id || t.url == s.chat_url)
        {
            return Ok(TabSelection {
                target: f.clone(),
                skip_mention: true,
                opened_new_tab: false,
                reused_pool_slot: false,
                reused_slot_ui_mode: None,
                cdp: None,
                initial_probe: None,
            });
        }
        return Err("no matching previous delegate session tab found for --continue; start a fresh chat with --new-chat".into());
    }
    let snap = pool.and_then(|p| p.snapshot_and_reap().ok());
    let busy: Vec<String> = snap
        .as_ref()
        .map(|s| {
            s.slots
                .iter()
                .filter(|sl| sl.status == super::pool::SlotStatus::Busy)
                .map(|sl| sl.target_id.clone())
                .collect()
        })
        .unwrap_or_default();
    if let (Some(pool_ref), Some(ws_root)) = (pool, ws) {
        for _ in 0..4 {
            let Ok(Some(slot)) = pool_ref.lease_idle_slot(ws_root, mention, ui_mode, excluded)
            else {
                break;
            };
            if let Some(tab) = pages
                .iter()
                .find(|t| {
                    t.id == slot.target_id || (!slot.chat_url.is_empty() && t.url == slot.chat_url)
                })
                .cloned()
                && let Some(ws_url) = tab.web_socket_debugger_url.as_deref()
                && let Some((cdp, probe)) =
                    connect_and_probe_idle_with_retry(ws_url, selectors).await
            {
                return Ok(TabSelection {
                    target: tab,
                    skip_mention: true,
                    opened_new_tab: false,
                    reused_pool_slot: true,
                    reused_slot_ui_mode: slot.ui_mode.clone(),
                    cdp: Some(cdp),
                    initial_probe: Some(probe),
                });
            }
            let _ = pool_ref.release_slot(&slot.target_id, &slot.chat_url, false, None);
        }
    }
    let fresh: Vec<CdpTarget> = pages
        .iter()
        .filter(|t| {
            is_fresh_gemini_app_url(&t.url)
                && !busy.iter().any(|b| b == &t.id)
                && !excluded.iter().any(|u| u == &t.url)
        })
        .cloned()
        .collect();
    if fresh.len() > 4 {
        for stale in &fresh[4..] {
            let _ = crate::cdp::close_tab(cdp_port, &stale.id, Duration::from_secs(2)).await;
        }
    }
    let mut fallback = None;
    for cand in fresh.into_iter().take(4) {
        let Some(ws_url) = cand.web_socket_debugger_url.as_deref() else {
            continue;
        };
        let Some((cdp, probe)) = connect_and_probe(ws_url, selectors).await else {
            continue;
        };
        if (probe.url.is_empty() || is_fresh_gemini_app_url(&probe.url))
            && probe.reply_count == 0
            && probe_is_idle(&probe)
        {
            if probe.web_model.is_some() {
                if let Some(p) = pool
                    && !p
                        .try_claim_tab(
                            &cand.id, &cand.url, ws, mention, ui_mode, web_model, thinking,
                        )
                        .unwrap_or(true)
                {
                    continue;
                }
                return Ok(TabSelection {
                    target: cand,
                    skip_mention: false,
                    opened_new_tab: false,
                    reused_pool_slot: false,
                    reused_slot_ui_mode: None,
                    cdp: Some(cdp),
                    initial_probe: Some(probe),
                });
            }
            if fallback.is_none() {
                fallback = Some((cand, cdp, probe));
            }
        }
    }
    if let Some((cand, cdp, probe)) = fallback
        && pool.is_none_or(|p| {
            p.try_claim_tab(
                &cand.id, &cand.url, ws, mention, ui_mode, web_model, thinking,
            )
            .unwrap_or(true)
        })
    {
        return Ok(TabSelection {
            target: cand,
            skip_mention: false,
            opened_new_tab: false,
            reused_pool_slot: false,
            reused_slot_ui_mode: None,
            cdp: Some(cdp),
            initial_probe: Some(probe),
        });
    }
    let tab = open_tab(cdp_port, GEMINI_APP_URL, Duration::from_secs(5))
        .await
        .map_err(|e| format!("failed to open Gemini tab via CDP: {e}"))?;
    if let Some(p) = pool {
        let _ = p.mark_busy(&tab.id, &tab.url, ws, mention, ui_mode, web_model, thinking);
    }
    Ok(TabSelection {
        target: tab,
        skip_mention: false,
        opened_new_tab: true,
        reused_pool_slot: false,
        reused_slot_ui_mode: None,
        cdp: None,
        initial_probe: None,
    })
}

pub fn count_idle_warm_blank_tabs(targets: &[CdpTarget], busy_ids: &[&str]) -> usize {
    targets
        .iter()
        .filter(|t| {
            t.target_type == "page"
                && t.web_socket_debugger_url.is_some()
                && is_fresh_gemini_app_url(&t.url)
                && !busy_ids.contains(&t.id.as_str())
        })
        .count()
}

async fn hydrate_tab(cdp: &CdpClient, selectors: &DomSelectors, wait_secs: u64, step_ms: u64) {
    let _ = cdp.emulate_focus(true).await;
    let _ = cdp.set_web_lifecycle_active().await;
    let dl = tokio::time::Instant::now() + Duration::from_secs(wait_secs);
    while tokio::time::Instant::now() < dl {
        tokio::time::sleep(Duration::from_millis(step_ms)).await;
        if let Ok(Ok(p)) =
            tokio::time::timeout(Duration::from_secs(2), probe_page(cdp, selectors)).await
            && (p.login_redirect || p.captcha_required || (p.input_ready && p.web_model.is_some()))
        {
            break;
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), cdp.emulate_focus(false)).await;
}

pub async fn ensure_warm_blank_tab(
    cdp_port: u16,
    selectors: &DomSelectors,
) -> Result<bool, String> {
    let Ok(targets) = crate::cdp::list_targets(cdp_port, Duration::from_secs(2)).await else {
        return Ok(false);
    };
    let pages: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
        .collect();
    if !pages
        .iter()
        .any(|t| t.url.to_ascii_lowercase().contains("gemini.google.com"))
    {
        return Ok(false);
    }
    let (snap, expired) = ConvPool::open_default()
        .reap_and_collect_expired()
        .map_or((None, Vec::new()), |(s, e)| (Some(s), e));
    let busy: Vec<&str> = snap
        .as_ref()
        .map(|s| {
            s.slots
                .iter()
                .filter(|sl| sl.status == super::pool::SlotStatus::Busy)
                .map(|sl| sl.target_id.as_str())
                .collect()
        })
        .unwrap_or_default();
    for id in &expired {
        if !busy.contains(&id.as_str()) && pages.iter().any(|p| p.id == *id) {
            let _ = crate::cdp::close_tab(cdp_port, id, Duration::from_secs(2)).await;
        }
    }
    let idle: Vec<&CdpTarget> = pages
        .iter()
        .copied()
        .filter(|t| is_fresh_gemini_app_url(&t.url) && !busy.contains(&t.id.as_str()))
        .collect();
    if idle.len() > 2 {
        for s in &idle[2..] {
            let _ = crate::cdp::close_tab(cdp_port, &s.id, Duration::from_secs(2)).await;
        }
    }
    if let Some(existing) = idle.first().copied() {
        if let Some(ws) = existing.web_socket_debugger_url.as_deref()
            && let Ok(cdp) = CdpClient::connect(ws, Duration::from_secs(2)).await
            && let Ok(Ok(p)) =
                tokio::time::timeout(Duration::from_secs(2), probe_page(&cdp, selectors)).await
            && (!p.input_ready || p.web_model.is_none())
            && !p.login_redirect
            && !p.captcha_required
        {
            hydrate_tab(&cdp, selectors, 4, 400).await;
        }
        return Ok(false);
    }
    let tab = open_tab(cdp_port, GEMINI_APP_URL, Duration::from_secs(5))
        .await
        .map_err(|e| format!("failed to open pre-warmed Gemini tab: {e}"))?;
    if let Some(ws) = tab.web_socket_debugger_url.as_deref()
        && let Ok(cdp) = CdpClient::connect(ws, Duration::from_secs(3)).await
    {
        hydrate_tab(&cdp, selectors, 8, 500).await;
    }
    Ok(true)
}

pub(super) async fn cancel_remote(
    port: u16,
    task_id: &str,
    abort_inflight: bool,
) -> Result<(), String> {
    post_json::<Value>(
        port,
        &format!("/local/tasks/{task_id}/cancel"),
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(3),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}
pub(super) async fn finalize_remote(
    port: u16,
    task_id: &str,
    input: FinalizeRemoteInput<'_>,
) -> Result<(), String> {
    let mut payload = json!({
        "status": input.status, "summary": input.summary, "changed_files": input.changed_files, "verification": input.verification,
        "blockers": input.blockers, "questions": input.questions, "risk_points": input.risk_points, "abort_inflight": input.abort_inflight,
    });
    if input.approval_card {
        payload["approval_card"] = Value::Bool(true);
    }
    post_json::<Value>(
        port,
        &format!("/local/tasks/{task_id}/finalize"),
        &payload,
        Duration::from_secs(3),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}
fn session_path(root: &Path) -> Option<PathBuf> {
    let (trash, file) = (root.join(".mcp-trash"), root.join(SESSION_REL_PATH));
    if [&trash, &file]
        .iter()
        .any(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
    {
        return None;
    }
    Some(file)
}
pub(super) fn load_session(root: &Path) -> Option<DelegateSession> {
    serde_json::from_slice(&fs::read(session_path(root)?).ok()?).ok()
}
pub(super) fn save_session(root: &Path, session: &DelegateSession) -> Result<(), String> {
    let path = session_path(root).ok_or("unsafe session storage path")?;
    fs::create_dir_all(path.parent().ok_or("missing parent")?).map_err(|e| e.to_string())?;
    crate::fs_util::write_atomic(
        &path,
        &serde_json::to_vec_pretty(session).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_idle_warm_blank_tabs_excluding_busy_and_chat_tabs() {
        let mk = |id: &str, url: &str| CdpTarget {
            id: id.into(),
            target_type: "page".into(),
            title: "Gemini".into(),
            url: url.into(),
            web_socket_debugger_url: Some(format!("ws://127.0.0.1:9222/devtools/page/{id}")),
        };
        let targets = vec![
            mk("t_warm", "https://gemini.google.com/app"),
            mk("t_busy", "https://gemini.google.com/app"),
            mk("t_chat", "https://gemini.google.com/app/abc123"),
        ];
        assert_eq!(count_idle_warm_blank_tabs(&targets, &["t_busy"]), 1);
        assert_eq!(
            count_idle_warm_blank_tabs(&targets, &["t_busy", "t_warm"]),
            0
        );
    }
}
