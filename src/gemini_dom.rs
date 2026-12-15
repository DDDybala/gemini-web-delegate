use crate::{
    cdp::{CdpClient, CdpError},
    task_bus::{ReportStatus, result_delimiters},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DomError {
    #[error("CDP error: {0}")]
    Cdp(#[from] CdpError),
    #[error("failed to load selectors TOML: {0}")]
    Selectors(String),
    #[error("Gemini Web input box not found or not ready")]
    InputNotFound,
    #[error("failed to submit prompt in Gemini Web")]
    SendFailed,
    #[error("Gemini Web is showing an Allow/Deny approval card.")]
    ApprovalRequired {
        url: String,
        last_reply_preview: String,
    },
    #[error("failed to enforce Gemini Web UI mode '{expected}' (observed: {observed:?})")]
    UiModeMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error("failed to enforce Gemini Web model '{expected}' (observed: {observed:?})")]
    ModelMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error(
        "failed to select any requested Gemini Web model {requested:?} (available: {available:?}, observed: {observed:?})"
    )]
    ModelCandidatesMismatch {
        requested: Vec<String>,
        available: Vec<String>,
        observed: Option<String>,
    },
    #[error("failed to attach files in Gemini Web: {0}")]
    AttachmentFailed(String),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DomSelectors;
impl DomSelectors {
    pub fn load_optional(path: Option<&Path>) -> Result<Self, DomError> {
        let Some(p) = path else {
            return Ok(Self);
        };
        let _: toml::Value = toml::from_str(
            &fs::read_to_string(p)
                .map_err(|e| DomError::Selectors(format!("{}: {e}", p.display())))?,
        )
        .map_err(|e| DomError::Selectors(e.to_string()))?;
        Ok(Self)
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PageProbe {
    pub url: String,
    #[serde(default)]
    pub page_lang: Option<String>,
    #[serde(default)]
    pub ready_state: String,
    pub logged_in: bool,
    pub login_redirect: bool,
    #[serde(default, alias = "captcha_or_rate_limit")]
    pub captcha_required: bool,
    #[serde(default)]
    pub rate_limited: bool,
    pub retry_after_sec: Option<u64>,
    pub input_ready: bool,
    pub send_enabled: bool,
    pub generating: bool,
    pub approval_card_visible: bool,
    pub reply_count: usize,
    pub last_reply_len: usize,
    #[serde(default)]
    pub last_reply_fingerprint: u32,
    pub last_reply_preview: String,
    #[serde(default)]
    pub ui_mode: Option<String>,
    #[serde(default)]
    pub web_model: Option<String>,
    #[serde(default)]
    pub user_query_count: usize,
}
#[derive(Clone, Debug, Deserialize)]
pub struct SentinelDone {
    #[serde(default)]
    pub task_id: Option<String>,
    pub status: ReportStatus,
    pub summary: String,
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
}
pub fn parse_sentinel(reply_text: &str) -> Option<SentinelDone> {
    let (mut fence, mut last) = (None::<&str>, None);
    for t in reply_text.lines().map(str::trim) {
        if let Some(open) = fence {
            if t.starts_with(open) {
                fence = None;
            }
            continue;
        }
        if t.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if t.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        if let Some(j) = t.strip_prefix("GEMLATCH_DONE:")
            && let Ok(p) = serde_json::from_str::<SentinelDone>(j.trim())
        {
            last = Some(p);
        }
    }
    last
}
pub(crate) fn extract_nonce_result<'a>(reply: &'a str, nonce: &str) -> Option<&'a str> {
    let (o, c) = result_delimiters(nonce);
    let (before, after_open) = reply.split_once(&o)?;
    let (res, after) = after_open.split_once(&c)?;
    let res = res.trim();
    (!res.is_empty()
        && !before.contains(&c)
        && !res.contains(&o)
        && !after.contains(&o)
        && !after.contains(&c))
    .then_some(res)
}

const BRIDGE_JS: &str = include_str!("gemini_bridge.js");
const BRIDGE_VERSION: u32 = 4;
const FILE_INPUT_SELECTORS: &[&str] = &[
    "input[type=\"file\"][name=\"Filedata\"]",
    "images-files-uploader input[type=\"file\"]",
    "input[type=\"file\"].hidden-file-input",
    "input[type=\"file\"]",
];
fn js_arg<T: Serialize + ?Sized>(val: &T) -> String {
    serde_json::to_string(val).unwrap_or_else(|_| "null".into())
}

async fn eval_gl(cdp: &CdpClient, call: &str) -> Result<serde_json::Value, DomError> {
    if cdp.is_bridge_ready() {
        let val = cdp
            .eval_json(&format!(
                "globalThis.__gemlatch?.v === {BRIDGE_VERSION} ? globalThis.__gemlatch.{call} : {{\"__gl_missing\":true}}"
            ))
            .await?;
        if val.get("__gl_missing").and_then(serde_json::Value::as_bool) != Some(true) {
            return Ok(val);
        }
        cdp.reset_bridge_ready();
    }
    let res = cdp.eval_json(&format!("(() => {{ if (globalThis.__gemlatch?.v !== {BRIDGE_VERSION}) {{ {BRIDGE_JS} }} return globalThis.__gemlatch.{call}; }})()")).await?;
    cdp.mark_bridge_ready();
    Ok(res)
}
async fn eval_gl_bool(cdp: &CdpClient, call: &str) -> Result<bool, DomError> {
    Ok(eval_gl(cdp, call).await?.as_bool().unwrap_or(false))
}
async fn press_escape(cdp: &CdpClient) {
    let _ = cdp.press_key("Escape", "Escape", 27).await;
}
pub(crate) async fn install_observer(cdp: &CdpClient) {
    let _ = cdp.add_script_on_new_document(BRIDGE_JS).await;
    let _ = cdp.add_binding("__gemlatchNotify").await;
    let _ = eval_gl(cdp, "startObserver()").await;
}
async fn eval_gl_point(cdp: &CdpClient, call: &str) -> Result<Option<(f64, f64)>, DomError> {
    let val = eval_gl(cdp, call).await?;
    let f = |k| val.get(k).and_then(serde_json::Value::as_f64);
    Ok(
        match (f("x"), f("y"), f("w").unwrap_or(0.0), f("h").unwrap_or(0.0)) {
            (Some(x), Some(y), w, h) if w > 0.0 && h > 0.0 => Some((x, y)),
            _ => None,
        },
    )
}
async fn poll_until<T, F, Fut>(
    timeout: Duration,
    interval: Duration,
    mut check: F,
) -> Result<Option<T>, DomError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<T>, DomError>>,
{
    let dl = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < dl {
        if let Some(v) = check().await? {
            return Ok(Some(v));
        }
        tokio::time::sleep(interval).await;
    }
    Ok(None)
}

pub async fn probe_page(cdp: &CdpClient, _sel: &DomSelectors) -> Result<PageProbe, DomError> {
    Ok(probe_page_inner(cdp, false).await?.0)
}
pub(crate) async fn probe_page_with_reply(
    cdp: &CdpClient,
    _sel: &DomSelectors,
) -> Result<(PageProbe, String), DomError> {
    probe_page_inner(cdp, true).await
}
async fn probe_page_inner(
    cdp: &CdpClient,
    include_reply: bool,
) -> Result<(PageProbe, String), DomError> {
    let mut val = eval_gl(cdp, &format!("probe({include_reply})")).await?;
    let reply = match val.get_mut("last_reply").map(serde_json::Value::take) {
        Some(serde_json::Value::String(r)) => r,
        _ => String::new(),
    };
    Ok((
        serde_json::from_value(val)
            .map_err(|e| CdpError::Protocol(format!("invalid page probe response: {e}")))?,
        reply,
    ))
}
pub(crate) async fn probe_unblocked_page(
    cdp: &CdpClient,
    sel: &DomSelectors,
) -> Result<PageProbe, DomError> {
    let p = probe_page(cdp, sel).await?;
    if p.approval_card_visible {
        Err(DomError::ApprovalRequired {
            url: p.url,
            last_reply_preview: p.last_reply_preview,
        })
    } else {
        Ok(p)
    }
}
pub async fn read_last_reply(cdp: &CdpClient, _sel: &DomSelectors) -> Result<String, DomError> {
    Ok(eval_gl(cdp, "readLastReply()")
        .await?
        .as_str()
        .unwrap_or("")
        .to_owned())
}
async fn focus_input(cdp: &CdpClient) -> Result<(), DomError> {
    if eval_gl_bool(cdp, "focusInput()").await? {
        Ok(())
    } else {
        Err(DomError::InputNotFound)
    }
}
async fn insert_text_with_fallback(
    cdp: &CdpClient,
    chunk: &str,
    focused: &mut bool,
) -> Result<(), DomError> {
    if !eval_gl_bool(cdp, &format!("insertText({})", js_arg(chunk)))
        .await
        .unwrap_or(false)
    {
        if !*focused {
            focus_input(cdp).await?;
            *focused = true;
        }
        cdp.insert_text(chunk).await?;
    }
    Ok(())
}

fn is_send_confirmed(
    p: &PageProbe,
    pre_q: Option<usize>,
    pre_replies: Option<usize>,
    pre_was_fresh: bool,
    input_empty: bool,
) -> bool {
    p.generating
        || input_empty
        || pre_q.is_some_and(|q| p.user_query_count > q)
        || pre_replies.is_some_and(|r| p.reply_count > r)
        || (pre_was_fresh && crate::delegate::is_specific_gemini_chat_url(&p.url))
}

async fn poll_input_is_empty(cdp: &CdpClient) -> Result<bool, DomError> {
    eval_gl(cdp, "inputIsEmpty()")
        .await?
        .as_bool()
        .ok_or_else(|| CdpError::Protocol("invalid input confirmation response".into()).into())
}

pub async fn send_prompt(
    cdp: &CdpClient,
    sel: &DomSelectors,
    mention: Option<&str>,
    text: &str,
    attempts: usize,
    skip_pre_probe: bool,
) -> Result<(), DomError> {
    let pre_probe = if !skip_pre_probe {
        Some(probe_unblocked_page(cdp, sel).await?)
    } else {
        None
    };
    let pre_q = pre_probe.as_ref().map(|p| p.user_query_count);
    let pre_replies = pre_probe.as_ref().map(|p| p.reply_count);
    let pre_was_fresh = pre_probe
        .as_ref()
        .is_some_and(|p| !crate::delegate::is_specific_gemini_chat_url(&p.url));
    let _ = eval_gl(cdp, "clearInput()").await;
    let mut focused = false;
    if let Some(app) = mention.filter(|m| !m.trim().is_empty()) {
        let app = app.trim().trim_start_matches('@');
        let call = format!("clickMention({})", js_arg(&app.to_ascii_lowercase()));
        let mut clicked = false;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                focus_input(cdp).await?;
                cdp.insert_text("@").await?;
                tokio::time::sleep(Duration::from_millis(50)).await;
                cdp.insert_text(app).await?;
            } else {
                insert_text_with_fallback(cdp, "@", &mut focused).await?;
                tokio::time::sleep(Duration::from_millis(35)).await;
                insert_text_with_fallback(cdp, app, &mut focused).await?;
            }
            if poll_until(
                Duration::from_millis(1400),
                Duration::from_millis(45),
                || async { Ok(eval_gl_bool(cdp, &call).await?.then_some(())) },
            )
            .await?
            .is_some()
            {
                clicked = true;
                break;
            }
            press_escape(cdp).await;
            let _ = eval_gl(cdp, "clearInput()").await;
            focused = false;
        }
        if !clicked {
            return Err(DomError::SendFailed);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        insert_text_with_fallback(cdp, " ", &mut focused).await?;
    }
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + 16384).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        insert_text_with_fallback(cdp, &text[start..end], &mut focused).await?;
        start = end;
    }
    let _ = poll_until(
        Duration::from_millis(360),
        Duration::from_millis(40),
        || async {
            Ok(eval_gl_bool(cdp, "isSendReady()")
                .await
                .ok()
                .filter(|&b| b)
                .map(|_| ()))
        },
    )
    .await;
    for attempt in 0..attempts {
        if attempt > 0 {
            let p = probe_unblocked_page(cdp, sel).await?;
            let empty = poll_input_is_empty(cdp).await?;
            if is_send_confirmed(&p, pre_q, pre_replies, pre_was_fresh, empty) {
                return Ok(());
            }
            if !p.input_ready {
                // Input unmounted mid-navigation; wait briefly instead of double-sending.
                let nav_dl = tokio::time::Instant::now() + Duration::from_secs(3);
                while tokio::time::Instant::now() < nav_dl {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let np = probe_unblocked_page(cdp, sel).await?;
                    let n_empty = poll_input_is_empty(cdp).await?;
                    if is_send_confirmed(&np, pre_q, pre_replies, pre_was_fresh, n_empty) {
                        return Ok(());
                    }
                    if np.input_ready {
                        break;
                    }
                }
            }
        }
        if !eval_gl(cdp, "clickSend()")
            .await?
            .as_bool()
            .ok_or_else(|| CdpError::Protocol("invalid send button response".into()))?
        {
            cdp.press_key("Enter", "Enter", 13).await?;
        }
        let wait_secs = if attempt == 0 { 7 } else { 4 };
        let (dl, mut step) = (tokio::time::Instant::now() + Duration::from_secs(wait_secs), 40u64);
        while tokio::time::Instant::now() < dl {
            tokio::time::sleep(Duration::from_millis(step)).await;
            step = (step + 30).min(120);
            let p = probe_unblocked_page(cdp, sel).await?;
            let empty = poll_input_is_empty(cdp).await?;
            if is_send_confirmed(&p, pre_q, pre_replies, pre_was_fresh, empty) {
                return Ok(());
            }
        }
        if attempt + 1 < attempts {
            let _ = focus_input(cdp).await;
        }
    }
    Err(DomError::SendFailed)
}

fn normalized_tokens(text: &str) -> Vec<String> {
    let (mut toks, mut cur, mut prev) = (Vec::new(), String::new(), None::<char>);
    for ch in text.chars() {
        if !ch.is_alphanumeric() {
            if !cur.is_empty() {
                toks.push(std::mem::take(&mut cur));
            }
            prev = None;
            continue;
        }
        if prev.is_some_and(|p| {
            (p.is_lowercase() && ch.is_uppercase())
                || (p.is_ascii_digit() != ch.is_ascii_digit() && p.is_ascii() && ch.is_ascii())
                || (p.is_ascii() != ch.is_ascii())
        }) && !cur.is_empty()
        {
            toks.push(std::mem::take(&mut cur));
        }
        cur.extend(ch.to_lowercase());
        prev = Some(ch);
    }
    if !cur.is_empty() {
        toks.push(cur);
    }
    toks
}
fn web_model_pill_matches_option(pill: Option<&str>, opt_label: &str, expected: &str) -> bool {
    if web_model_matches(pill, expected) {
        return true;
    }
    if !web_model_matches(Some(opt_label), expected) {
        return false;
    }
    let Some(pill) = pill else {
        return false;
    };
    let core: Vec<_> = normalized_tokens(pill)
        .into_iter()
        .filter(|t| t != "gemini")
        .collect();
    !core.is_empty() && core.iter().any(|t| t.chars().any(|c| !c.is_ascii_digit())) && {
        let opts = normalized_tokens(opt_label);
        core.iter().all(|tok| opts.iter().any(|o| o == tok))
    }
}
pub fn ui_mode_matches(obs: Option<&str>, exp: &str) -> bool {
    let e = exp.trim();
    e.is_empty() || obs.is_some_and(|o| o.trim().eq_ignore_ascii_case(e))
}
pub fn web_model_matches(obs: Option<&str>, exp: &str) -> bool {
    let e = normalized_tokens(exp);
    e.is_empty()
        || obs.is_some_and(|o| {
            let ot = normalized_tokens(o);
            e.iter().all(|n| ot.iter().any(|h| h == n))
        })
}

pub async fn ensure_ui_mode(
    cdp: &CdpClient,
    sel: &DomSelectors,
    expected: &str,
) -> Result<String, DomError> {
    let init = probe_unblocked_page(cdp, sel).await?;
    if ui_mode_matches(init.ui_mode.as_deref(), expected) {
        return Ok(init.ui_mode.unwrap_or_else(|| expected.to_owned()));
    }
    for dom_click in [true, false] {
        if let Some((x, y)) = eval_gl_point(
            cdp,
            &format!(
                "locateMode({}, {dom_click})",
                js_arg(&expected.trim().to_ascii_lowercase())
            ),
        )
        .await?
            && !dom_click
        {
            cdp.mouse_click(x, y).await?;
        }
        if let Some(m) = poll_until(
            Duration::from_millis(1600),
            Duration::from_millis(60),
            || async {
                let p = probe_unblocked_page(cdp, sel).await?;
                Ok(ui_mode_matches(p.ui_mode.as_deref(), expected)
                    .then(|| p.ui_mode.unwrap_or_else(|| expected.to_owned())))
            },
        )
        .await?
        {
            return Ok(m);
        }
    }
    Err(DomError::UiModeMismatch {
        expected: expected.to_owned(),
        observed: probe_unblocked_page(cdp, sel).await?.ui_mode,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOptionState {
    pub label: String,
    pub disabled: bool,
}
pub async fn list_visible_model_options(
    cdp: &CdpClient,
    _sel: &DomSelectors,
) -> Result<Vec<ModelOptionState>, DomError> {
    Ok(eval_gl(cdp, "listModelOptions()")
        .await?
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let (label, disabled) = match v {
                        serde_json::Value::String(s) => (s.trim(), false),
                        serde_json::Value::Object(o) => (
                            o.get("label")?.as_str()?.trim(),
                            o.get("disabled").and_then(|d| d.as_bool()).unwrap_or(false),
                        ),
                        _ => return None,
                    };
                    (!label.is_empty()).then(|| ModelOptionState {
                        label: label.to_owned(),
                        disabled,
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}
pub fn pick_matching_candidates<'a>(cands: &'a [String], avail: &[String]) -> Vec<&'a str> {
    cands
        .iter()
        .filter(|c| avail.iter().any(|o| web_model_matches(Some(o), c)))
        .map(String::as_str)
        .collect()
}
pub fn pick_selectable_candidates<'a>(
    cands: &'a [String],
    opts: &[ModelOptionState],
) -> Vec<&'a str> {
    let s: Vec<_> = opts
        .iter()
        .filter(|o| !o.disabled)
        .map(|o| o.label.clone())
        .collect();
    pick_matching_candidates(cands, &s)
}

async fn open_model_picker_options(
    cdp: &CdpClient,
    sel: &DomSelectors,
) -> Result<Vec<ModelOptionState>, DomError> {
    let existing = list_visible_model_options(cdp, sel).await?;
    if !existing.is_empty() {
        return Ok(existing);
    }
    for dom_click in [true, false] {
        if let Some((px, py)) =
            eval_gl_point(cdp, &format!("locateModelPicker({dom_click})")).await?
            && !dom_click
        {
            cdp.mouse_click(px, py).await?;
        }
        if let Some(s) = poll_until(
            Duration::from_millis(2500),
            Duration::from_millis(150),
            || async {
                let s = list_visible_model_options(cdp, sel).await?;
                Ok((!s.is_empty()).then_some(s))
            },
        )
        .await?
        {
            return Ok(s);
        }
        press_escape(cdp).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(Vec::new())
}
async fn locate_model_option(
    cdp: &CdpClient,
    expected: &str,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    eval_gl_point(
        cdp,
        &format!(
            "locateModelOption({}, {dom_click})",
            js_arg(&normalized_tokens(expected))
        ),
    )
    .await
}
async fn wait_settled_option(
    cdp: &CdpClient,
    expected: &str,
) -> Result<Option<(f64, f64)>, DomError> {
    let (mut prev, dl) = (
        None::<(f64, f64)>,
        tokio::time::Instant::now() + Duration::from_millis(2000),
    );
    while tokio::time::Instant::now() < dl {
        if let Some((x, y)) = locate_model_option(cdp, expected, false).await? {
            if prev.is_some_and(|(px, py)| (x - px).abs() <= 2.0 && (y - py).abs() <= 2.0) {
                return Ok(Some((x, y)));
            }
            prev = Some((x, y));
            tokio::time::sleep(Duration::from_millis(80)).await;
        } else {
            prev = None;
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }
    Ok(None)
}

pub async fn ensure_web_model(
    cdp: &CdpClient,
    sel: &DomSelectors,
    candidates: &[String],
) -> Result<String, DomError> {
    let Some(first) = candidates.first() else {
        return Ok(String::new());
    };
    let init = probe_unblocked_page(cdp, sel).await?;
    if web_model_matches(init.web_model.as_deref(), first) {
        return Ok(init.web_model.unwrap_or_else(|| first.clone()));
    }
    let states = open_model_picker_options(cdp, sel).await?;
    let (last_avail, mut menu_open): (Vec<_>, _) = (
        states.iter().map(|o| o.label.clone()).collect(),
        !states.is_empty(),
    );
    for chosen in pick_selectable_candidates(candidates, &states) {
        let matched = states
            .iter()
            .find(|o| !o.disabled && web_model_matches(Some(&o.label), chosen))
            .map_or(chosen, |o| o.label.as_str());
        let cur = probe_unblocked_page(cdp, sel).await?;
        if web_model_pill_matches_option(cur.web_model.as_deref(), matched, chosen) {
            if menu_open {
                press_escape(cdp).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            return Ok(cur.web_model.unwrap_or_else(|| chosen.to_owned()));
        }
        for attempt in 0..2 {
            if !menu_open {
                menu_open = !open_model_picker_options(cdp, sel).await?.is_empty();
                if !menu_open {
                    continue;
                }
            }
            if let Some((ox, oy)) = wait_settled_option(cdp, chosen).await? {
                if attempt == 0 {
                    let _ = locate_model_option(cdp, chosen, true).await?;
                } else {
                    cdp.mouse_click(ox, oy).await?;
                }
                if let Some(m) = poll_until(
                    Duration::from_millis(if attempt == 0 { 1400 } else { 1800 }),
                    Duration::from_millis(60),
                    || async {
                        let p = probe_unblocked_page(cdp, sel).await?;
                        Ok(
                            web_model_pill_matches_option(p.web_model.as_deref(), matched, chosen)
                                .then(|| p.web_model.unwrap_or_else(|| chosen.to_owned())),
                        )
                    },
                )
                .await?
                {
                    return Ok(m);
                }
            }
            press_escape(cdp).await;
            menu_open = false;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    if menu_open {
        press_escape(cdp).await;
    }
    let fp = probe_unblocked_page(cdp, sel).await?;
    if !last_avail.is_empty()
        && let Some(a) = candidates
            .iter()
            .find(|c| web_model_matches(fp.web_model.as_deref(), c))
    {
        return Ok(fp.web_model.unwrap_or_else(|| a.clone()));
    }
    Err(DomError::ModelCandidatesMismatch {
        requested: candidates.to_vec(),
        available: last_avail,
        observed: fp.web_model,
    })
}

fn thinking_tokens(n: &str) -> &'static [&'static str] {
    match n {
        "low" | "fast" => &["低", "low", "fast"],
        "medium" | "balanced" | "mid" => &["中", "medium", "balanced"],
        _ => &["高", "high"],
    }
}
pub(crate) fn thinking_tier_already_active(obs: Option<&str>, tier: &str) -> bool {
    let n = tier.trim().to_ascii_lowercase();
    n.is_empty()
        || n == "keep"
        || obs.is_some_and(|o| {
            let t = normalized_tokens(o);
            thinking_tokens(&n).iter().any(|k| t.iter().any(|x| x == k))
        })
}
pub async fn ensure_thinking_tier(
    cdp: &CdpClient,
    _sel: &DomSelectors,
    tier: &str,
    obs: Option<&str>,
) -> Result<Option<String>, DomError> {
    let n = tier.trim().to_ascii_lowercase();
    if n.is_empty() || n == "keep" {
        return Ok(None);
    }
    if thinking_tier_already_active(obs, &n) {
        return Ok(obs.map(str::to_owned));
    }
    if eval_gl_point(cdp, "locateModelPicker(true)")
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let selected = if poll_until(
        Duration::from_millis(700),
        Duration::from_millis(40),
        || async {
            Ok(eval_gl_bool(cdp, "clickThinkingMenu()")
                .await?
                .then_some(()))
        },
    )
    .await?
    .is_some()
    {
        let call = format!("selectThinkingTier({})", js_arg(thinking_tokens(&n)));
        poll_until(
            Duration::from_millis(600),
            Duration::from_millis(40),
            || async { Ok(eval_gl(cdp, &call).await?.as_str().map(str::to_owned)) },
        )
        .await?
    } else {
        None
    };
    press_escape(cdp).await;
    Ok(selected)
}
pub async fn click_safe_approval_button(
    cdp: &CdpClient,
    _sel: &DomSelectors,
) -> Result<bool, DomError> {
    eval_gl_bool(cdp, "clickApproval()").await
}

#[derive(Clone, Debug, Default, Deserialize)]
struct AttachmentStatus {
    #[serde(default)]
    preview_count: usize,
    #[serde(default)]
    loading: bool,
    #[serde(default)]
    images_ready: bool,
    #[serde(default)]
    upload_error: String,
}
async fn probe_attachment_status(cdp: &CdpClient) -> Result<AttachmentStatus, DomError> {
    serde_json::from_value(eval_gl(cdp, "probeAttachments()").await?)
        .map_err(|e| DomError::AttachmentFailed(format!("invalid attachment status response: {e}")))
}

pub async fn attach_files(
    cdp: &CdpClient,
    sel: &DomSelectors,
    files: &[PathBuf],
) -> Result<(), DomError> {
    if files.is_empty() {
        return Ok(());
    }
    let strs: Vec<String> = files
        .iter()
        .map(|p| {
            let s = crate::sandbox::strip_verbatim_prefix(p);
            s.to_str().map(str::to_owned).ok_or_else(|| {
                DomError::AttachmentFailed(format!(
                    "attachment path is not valid UTF-8: {}",
                    s.display()
                ))
            })
        })
        .collect::<Result<_, _>>()?;
    probe_unblocked_page(cdp, sel).await?;
    let baseline = probe_attachment_status(cdp).await?.preview_count;
    for m in ["Page.enable", "DOM.enable"] {
        let _ = cdp
            .call(m, serde_json::json!({}), Duration::from_secs(3))
            .await;
    }
    let attached: Result<bool, DomError> = async {
        for s in FILE_INPUT_SELECTORS {
            if let Some(id) = cdp.query_selector_node_id(s).await? {
                cdp.set_file_input_files_by_node(id, &strs)
                    .await
                    .map_err(|e| {
                        DomError::AttachmentFailed(format!(
                            "DOM.setFileInputFiles (nodeId={id}) failed: {e}"
                        ))
                    })?;
                return Ok(true);
            }
        }
        let mut rx = cdp.subscribe_events();
        let _ = cdp.set_intercept_file_chooser_dialog(true).await;
        let ch: Result<Option<i64>, DomError> = async {
            let Some((bx, by)) = eval_gl_point(cdp, "locateUploadButton()").await? else {
                return Ok(None);
            };
            cdp.click_point(bx, by).await?;
            let mut ev = cdp
                .wait_for_event(
                    &mut rx,
                    "Page.fileChooserOpened",
                    Duration::from_millis(700),
                )
                .await
                .ok();
            if ev.is_none() {
                if poll_until(
                    Duration::from_secs(2),
                    Duration::from_millis(150),
                    || async {
                        if let Some((mx, my)) = eval_gl_point(cdp, "locateUploadMenuItem()").await?
                        {
                            cdp.click_point(mx, my).await?;
                            return Ok(Some(()));
                        }
                        Ok(None)
                    },
                )
                .await?
                .is_some()
                {
                    ev = cdp
                        .wait_for_event(&mut rx, "Page.fileChooserOpened", Duration::from_secs(5))
                        .await
                        .ok();
                }
                if ev.is_none() {
                    press_escape(cdp).await;
                }
            }
            Ok(ev.and_then(|p| p.get("backendNodeId").and_then(serde_json::Value::as_i64)))
        }
        .await;
        let _ = cdp.set_intercept_file_chooser_dialog(false).await;
        if let Some(id) = ch? {
            cdp.set_file_input_files_by_backend_node(id, &strs)
                .await
                .map_err(|e| {
                    DomError::AttachmentFailed(format!(
                        "DOM.setFileInputFiles (backendNodeId={id}) failed: {e}"
                    ))
                })?;
            return Ok(true);
        }
        Ok(false)
    }
    .await;
    for m in ["Page.disable", "DOM.disable"] {
        let _ = cdp
            .call(m, serde_json::json!({}), Duration::from_secs(2))
            .await;
    }
    if !attached? {
        return Err(DomError::AttachmentFailed(
            "could not locate Gemini Web upload button, file chooser, or file input element".into(),
        ));
    }
    let t_sec = std::env::var("GEMLATCH_ATTACH_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30)
        .clamp(1, 120);
    let (expected, dl) = (
        baseline + files.len(),
        std::time::Instant::now() + Duration::from_secs(t_sec),
    );
    let last = loop {
        let st = probe_attachment_status(cdp).await?;
        if !st.upload_error.is_empty() {
            return Err(DomError::AttachmentFailed(format!(
                "Gemini Web rejected attachment: {}",
                st.upload_error
            )));
        }
        if st.preview_count >= expected && !st.loading && st.images_ready {
            return Ok(());
        }
        if std::time::Instant::now() >= dl {
            break st;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    Err(DomError::AttachmentFailed(format!(
        "timed out after {t_sec}s waiting for {} attachment preview(s) (baseline={baseline}, observed_preview_count={}, loading={}, images_ready={})",
        files.len(),
        last.preview_count,
        last.loading,
        last.images_ready
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }
    #[test]
    fn parses_sentinel_line_and_ignores_fences() {
        let p = parse_sentinel("Summary.\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fixed bug\",\"changed_files\":[\"src/lib.rs\"],\"risk_points\":[\"Needs manual smoke check\"]}").unwrap();
        assert_eq!(
            (p.status, p.summary.as_str(), p.changed_files, p.risk_points),
            (
                ReportStatus::Completed,
                "Fixed bug",
                vec!["src/lib.rs".into()],
                vec!["Needs manual smoke check".into()]
            )
        );
        assert!(parse_sentinel("Ex:\n```json\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fake\"}\n```\nDone.").is_none());
        let p2 = parse_sentinel("```text\nGEMLATCH_DONE: {\"status\":\"failed\",\"summary\":\"Fake\"}\n```\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Real\",\"risk_points\":[\"r1\"]}").unwrap();
        assert_eq!(
            (p2.status, p2.summary.as_str(), p2.risk_points),
            (ReportStatus::Completed, "Real", vec!["r1".into()])
        );
    }
    #[test]
    fn nonce_result_requires_exact_ordered_pair() {
        let nonce = "9ca1047b3875d62e";
        let (o, c) = result_delimiters(nonce);
        let reply = format!("Start\n{o}\n# Findings\nsrc/lib.rs:12\n{c}\nEnd");
        assert_eq!(
            extract_nonce_result(&reply, nonce),
            Some("# Findings\nsrc/lib.rs:12")
        );
        for bad in [
            format!("{c} x {o}"),
            format!("{o} x"),
            format!("{o} \n {c}"),
            format!("{o} {o} x {c}"),
            format!("{c} {o} x {c}"),
            format!("{o} x {c} {c}"),
            format!("{o} x {c} {o}"),
            reply.replace("9ca1047b3875d62e", "9ca1047b3875d62f"),
        ] {
            assert_eq!(extract_nonce_result(&bad, nonce), None);
        }
    }
    #[test]
    fn matches_ui_mode_models_and_thinking_tier() {
        assert!(
            ui_mode_matches(Some("task"), "Task")
                && !ui_mode_matches(Some("chat"), "Task")
                && !ui_mode_matches(None, "task")
        );
        for (o, e) in [
            ("Hydrogen", "Hydrogen"),
            ("GeminiHydrogen", "Hydrogen"),
            ("GeminiNeon", "Neon"),
            ("Everyday help 4 Hydrogen", "hydrogen"),
            ("4 Hydrogen", "4 hydrogen"),
            ("深度思考 · Pro", "深度思考"),
        ] {
            assert!(web_model_matches(Some(o), e));
        }
        for o in [Some("Neon"), Some("GeminiNeon"), Some("Neon Medium"), None] {
            assert!(!web_model_matches(o, "Hydrogen"));
        }
        assert!(
            web_model_pill_matches_option(
                Some("GeminiNeon"),
                "更深入的分析 4 Neon",
                "更深入的分析 4 Neon"
            ) && !web_model_pill_matches_option(
                Some("GeminiHydrogen"),
                "更深入的分析 4 Neon",
                "更深入的分析 4 Neon"
            )
        );
        let opts = vec![
            ModelOptionState {
                label: "Code & complex work 4 Carbon".into(),
                disabled: true,
            },
            ModelOptionState {
                label: "Neon".into(),
                disabled: false,
            },
            ModelOptionState {
                label: "Hydrogen".into(),
                disabled: false,
            },
        ];
        assert_eq!(
            pick_selectable_candidates(&sv(&["Carbon", "Neon", "Hydrogen"]), &opts),
            vec!["Neon", "Hydrogen"]
        );
        for (o, t) in [
            (Some("Hydrogen 高"), "high"),
            (Some("Neon High"), "high"),
            (Some("Hydrogen 中"), "medium"),
            (Some("Hydrogen 低"), "low"),
            (Some("Hydrogen"), "keep"),
        ] {
            assert!(thinking_tier_already_active(o, t));
        }
        assert!(
            !thinking_tier_already_active(Some("Hydrogen"), "high")
                && !thinking_tier_already_active(None, "high")
                && BRIDGE_JS.contains("globalThis.__gemlatch")
        );
    }

    #[test]
    fn send_confirmation_accepts_chat_url_transition_or_query_growth() {
        let bare = PageProbe {
            url: "https://gemini.google.com/app".into(),
            user_query_count: 0,
            reply_count: 0,
            generating: false,
            ..Default::default()
        };
        assert!(!is_send_confirmed(&bare, Some(0), Some(0), true, false));

        // New conversation created (/app -> /app/<id>) confirms send even before Stop renders
        let navigated = PageProbe {
            url: "https://gemini.google.com/app/0d0a296ebd1b01ed".into(),
            ..bare.clone()
        };
        assert!(is_send_confirmed(&navigated, Some(0), Some(0), true, false));
        // If already in a specific chat, URL alone does not confirm
        assert!(!is_send_confirmed(&navigated, Some(1), Some(1), false, false));

        // User query or reply growth confirms
        let query_grew = PageProbe {
            user_query_count: 1,
            ..bare.clone()
        };
        assert!(is_send_confirmed(&query_grew, Some(0), Some(0), true, false));
        let reply_grew = PageProbe {
            reply_count: 1,
            ..bare
        };
        assert!(is_send_confirmed(&reply_grew, Some(0), Some(0), true, false));
    }
}
