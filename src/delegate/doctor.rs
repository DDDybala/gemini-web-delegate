use super::{CdpProbeResult, probe_cdp_status, session::HealthResponse};
use crate::{
    delegate::pool::{ConvPool, SlotStatus},
    fs_util::process_alive,
    gemini_dom::PageProbe,
    local_http::{get_json_retry, request_raw},
};
use DoctorCheckStatus::{Fail, Pass, Skip, Warn};
use axum::http::uri::Authority;
use serde::{Deserialize, Serialize};
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};

const CDP_CHECKS: [&str; 4] = [
    "gemini_tab",
    "gemini_language",
    "gemini_login",
    "gemini_input",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorFormat {
    Text,
    Json,
}
#[derive(Clone, Debug)]
pub struct DoctorOptions {
    pub port: u16,
    pub cdp_port: u16,
    pub selectors_path: Option<PathBuf>,
    pub format: DoctorFormat,
    pub skip_cdp: bool,
    pub oauth_dir: Option<PathBuf>,
    pub public_host: Option<String>,
    pub fix: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorCheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}
impl DoctorCheckStatus {
    fn label(self) -> &'static str {
        match self {
            Pass => "PASS",
            Warn => "WARN",
            Fail => "FAIL",
            Skip => "SKIP",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: DoctorCheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
struct TunnelProbe {
    active: bool,
    provider: Option<String>,
    public_origin: Option<String>,
    source: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
struct DoctorReport {
    ok: bool,
    port: u16,
    cdp_port: u16,
    skip_cdp: bool,
    gateway: Option<HealthResponse>,
    toolchains: crate::process::ToolchainStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    tunnel: Option<TunnelProbe>,
    cdp: Option<CdpProbeResult>,
    checks: Vec<DoctorCheck>,
    next_steps: Vec<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RuntimeState {
    tunnel: Option<RuntimeTunnel>,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RuntimeTunnel {
    id: u32,
    provider: Option<String>,
    domain: Option<String>,
}

fn chk(
    name: &str,
    status: DoctorCheckStatus,
    detail: impl Into<String>,
    hint: Option<String>,
) -> DoctorCheck {
    DoctorCheck {
        name: name.into(),
        status,
        detail: detail.into(),
        hint,
    }
}

fn https_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let raw = rest.split(['/', '?', '#']).next()?;
    if !scheme.eq_ignore_ascii_case("https") || raw.contains(['@', '\\', '%']) {
        return None;
    }
    let auth: Authority = raw.parse().ok()?;
    if auth.host().is_empty() || (auth.as_str() != auth.host() && auth.port_u16().is_none()) {
        return None;
    }
    Some(format!("https://{auth}"))
}

async fn read_runtime_tunnel(base: &Path) -> Option<TunnelProbe> {
    let path = base.join(".runtime").join("processes.json");
    if !tokio::fs::symlink_metadata(&path).await.ok()?.is_file() {
        return None;
    }
    let tunnel = serde_json::from_slice::<RuntimeState>(&tokio::fs::read(path).await.ok()?)
        .ok()?
        .tunnel?;
    let provider = tunnel.provider.map(|p| p.trim().to_owned()).filter(|p| {
        !p.is_empty()
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
    });
    let public_origin = tunnel.domain.as_deref().and_then(|d| {
        let d = d.trim();
        if d.contains("://") {
            https_origin(d)
        } else {
            https_origin(&format!("https://{d}"))
        }
    });
    if (provider.is_none() && public_origin.is_none())
        || tunnel.id == 0
        || !process_alive(tunnel.id)
    {
        return None;
    }
    Some(TunnelProbe {
        active: true,
        provider,
        public_origin,
        source: Some("runtime_state".into()),
    })
}

async fn probe_local_tunnel(
    gateway_ok: bool,
    port: u16,
    public_host: Option<&str>,
) -> Option<TunnelProbe> {
    if let Some(s) = super::bootstrap::probe_tailscale_funnel_status(Some(port)).await
        && s.port_matched
        && s.funnel_on
    {
        let origin = s
            .host
            .as_deref()
            .or_else(|| public_host.map(str::trim).filter(|h| !h.is_empty()))
            .and_then(|h| https_origin(&format!("https://{h}")));
        return Some(TunnelProbe {
            active: true,
            provider: Some("tailscale-funnel".into()),
            public_origin: origin,
            source: Some("tailscale_cli".into()),
        });
    }
    if !gateway_ok {
        return None;
    }
    if let Ok(cwd) = env::current_dir()
        && let Some(t) = read_runtime_tunnel(&cwd).await
    {
        return Some(t);
    }
    read_runtime_tunnel(env::current_exe().ok()?.parent()?).await
}

fn probe_git_proxy_check(fix: bool) -> DoctorCheck {
    let st = super::bootstrap::probe_git_proxy_status();
    if let (Some(sys), Some(gp)) = (&st.system_proxy, &st.global_git_proxy)
        && !sys.eq_ignore_ascii_case(gp)
    {
        if fix {
            let _ = super::bootstrap::set_global_git_proxy(sys);
            return chk(
                "git_proxy",
                Pass,
                format!("fixed global git proxy from '{gp}' to '{sys}'"),
                None,
            );
        }
        return chk(
            "git_proxy",
            Warn,
            format!("global git proxy '{gp}' mismatches system proxy '{sys}'"),
            Some(format!(
                "Run `git config --global http.https://github.com.proxy {sys}` or pass `gemlatch doctor --fix`."
            )),
        );
    }
    let detail = match (st.global_git_proxy, st.system_proxy) {
        (Some(g), Some(s)) => format!("aligned ({g} == {s})"),
        (Some(g), None) => format!("configured ({g})"),
        (None, Some(s)) => format!("system proxy ({s}), no stale global git override"),
        (None, None) => "direct (no proxy override)".into(),
    };
    chk("git_proxy", Pass, detail, None)
}

async fn probe_oauth_check(port: u16, oauth_dir: Option<&Path>) -> DoctorCheck {
    let dir = oauth_dir.map(PathBuf::from).or_else(|| {
        env::var_os("USERPROFILE")
            .or_else(|| env::var_os("HOME"))
            .map(|h| {
                PathBuf::from(h)
                    .join(".config")
                    .join("gemini-long-tx-proxy")
            })
    });
    let healthz = request_raw(port, "GET", "/healthz", None, Duration::from_secs(2))
        .await
        .is_ok_and(|r| r.status == 200);
    let Some(dir) = dir else {
        return chk("oauth_gateway", Skip, "oauth_dir not configured", None);
    };
    let all = ["master_bearer", "owner_code", "cookie_secret"]
        .iter()
        .all(|f| dir.join(f).is_file());
    match (healthz, all) {
        (true, true) => chk(
            "oauth_gateway",
            Pass,
            format!(
                "OAuth /healthz active on 127.0.0.1:{port} (store={})",
                dir.display()
            ),
            None,
        ),
        (false, true) => chk(
            "oauth_gateway",
            Warn,
            format!(
                "OAuth secrets exist at {} but /healthz not active on port {port}",
                dir.display()
            ),
            Some(format!(
                "Start gemlatch with `--oauth-dir \"{}\" --public-host <host>` on port {port}.",
                dir.display()
            )),
        ),
        _ => chk(
            "oauth_gateway",
            Skip,
            format!("no OAuth dir initialized at {}", dir.display()),
            None,
        ),
    }
}

fn probe_pool_check() -> DoctorCheck {
    match ConvPool::open_default().reap_dead_leases() {
        Ok(s) => chk(
            "conv_pool",
            Pass,
            format!(
                "total={} (idle={}, busy={})",
                s.slots.len(),
                s.slots
                    .iter()
                    .filter(|x| x.status == SlotStatus::Idle)
                    .count(),
                s.slots
                    .iter()
                    .filter(|x| x.status == SlotStatus::Busy)
                    .count()
            ),
            None,
        ),
        Err(e) => chk(
            "conv_pool",
            Warn,
            format!("cannot inspect conv_pool.json: {e}"),
            None,
        ),
    }
}

fn cdp_launch_hint(cdp_port: u16) -> String {
    format!(
        "Run `gemlatch ensure-ready --cdp-port {cdp_port}` or launch Chrome with a dedicated --user-data-dir (Chrome 136+ requirement). Manual PowerShell launch: $chrome = @(\"$env:ProgramFiles\\Google\\Chrome\\Application\\chrome.exe\", \"${{env:ProgramFiles(x86)}}\\Google\\Chrome\\Application\\chrome.exe\", \"$env:LOCALAPPDATA\\Google\\Chrome\\Application\\chrome.exe\") | Where-Object {{ Test-Path $_ }} | Select-Object -First 1; & $chrome --remote-debugging-port={cdp_port} --user-data-dir=\"$env:LOCALAPPDATA\\gemlatch-chrome-profile\" (macOS: open -na \"Google Chrome\" --args --remote-debugging-port={cdp_port} --user-data-dir=\"$HOME/.gemlatch-chrome-profile\"; Linux: google-chrome --remote-debugging-port={cdp_port} --user-data-dir=\"$HOME/.gemlatch-chrome-profile\")"
    )
}

fn probe_toolchains_check(s: &crate::process::ToolchainStatus) -> DoctorCheck {
    let detail = format!("cargo={}, git={}, python={}", s.cargo, s.git, s.python);
    if s.cargo && s.git && s.python {
        chk("toolchains", Pass, detail, None)
    } else {
        chk("toolchains", Warn, detail, Some("Install missing toolchains (cargo/git/python) or ensure their bin directories are on PATH.".into()))
    }
}

fn finalize_report(
    opts: &DoctorOptions,
    gateway: Option<HealthResponse>,
    tunnel: Option<TunnelProbe>,
    cdp: Option<CdpProbeResult>,
    checks: Vec<DoctorCheck>,
) -> DoctorReport {
    let ok = !checks.iter().any(|c| c.status == Fail);
    let next_steps = checks
        .iter()
        .filter(|c| matches!(c.status, Fail | Warn))
        .filter_map(|c| c.hint.clone())
        .collect();
    let toolchains = gateway
        .as_ref()
        .and_then(|g| g.toolchains.clone())
        .unwrap_or_else(crate::process::probe_toolchains);
    DoctorReport {
        ok,
        port: opts.port,
        cdp_port: opts.cdp_port,
        skip_cdp: opts.skip_cdp,
        gateway,
        toolchains,
        tunnel,
        cdp,
        checks,
        next_steps,
    }
}

fn build_doctor_report(
    opts: &DoctorOptions,
    health_res: Result<HealthResponse, String>,
    tunnel_res: Option<TunnelProbe>,
    cdp_res: Option<Result<CdpProbeResult, String>>,
) -> DoctorReport {
    let port = opts.port;
    let gateway = match &health_res {
        Ok(h) if h.status == "ok" => chk(
            "gateway",
            Pass,
            format!(
                "reachable on 127.0.0.1:{port} (version={}, tools={}, fs_mode={}, root={})",
                h.version.as_deref().unwrap_or("unknown"),
                h.tools.map_or_else(|| "unknown".into(), |t| t.to_string()),
                h.fs_mode.as_deref().unwrap_or("unknown"),
                h.root.as_deref().unwrap_or("unknown")
            ),
            None,
        ),
        Ok(h) => chk(
            "gateway",
            Fail,
            format!("gateway returned status='{}' on 127.0.0.1:{port}", h.status),
            Some(format!(
                "Restart gemlatch gateway on port {port} (e.g. `gemlatch ensure-ready --port {port}`)."
            )),
        ),
        Err(e) => chk(
            "gateway",
            Fail,
            format!("unreachable on 127.0.0.1:{port}: {e}"),
            Some(format!(
                "Start the gateway first: `gemlatch ensure-ready --port {port}` (or `gemlatch --root <dir> --port {port} --enable-delegate`)."
            )),
        ),
    };
    let tunnel = match tunnel_res.as_ref().filter(|t| t.active) {
        Some(t) => { let p = t.provider.as_deref().unwrap_or("unknown provider"); chk("tunnel", Pass, t.public_origin.as_deref().map_or_else(|| format!("active ({p})"), |o| format!("active ({p}, {o})")), None) }
        None => chk("tunnel", Warn, "no local public HTTPS tunnel detected", Some("Gemini Web requires a public HTTPS tunnel (localhost is not accepted). Run `tailscale funnel --bg <port>` or `cloudflared tunnel --url http://127.0.0.1:<port>`.".into())),
    };
    let delegate = if opts.skip_cdp {
        chk("delegate_mode", Skip, "skipped (--skip-cdp)", None)
    } else if gateway.status != Pass {
        chk(
            "delegate_mode",
            Skip,
            "skipped because gateway check failed",
            None,
        )
    } else if health_res.as_ref().ok().and_then(|h| h.delegate) == Some(true) {
        chk(
            "delegate_mode",
            Pass,
            "enable_delegate=true (get_pending_task & report_task_done active)",
            None,
        )
    } else {
        chk("delegate_mode", Fail, "delegate mode is disabled on the running gateway", Some("Restart the gateway with --enable-delegate (or set enable_delegate = true in allowlist.toml), or pass --skip-cdp to check Mode 1 only.".into()))
    };
    let mut checks = vec![gateway, tunnel, delegate];
    if let Ok(h) = &health_res {
        let pending = h.snapshot_recovery.as_ref().is_some_and(|v| {
            v.get("error").is_some()
                || v.get("pending")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|a| !a.is_empty())
        });
        if pending
            || h.managed_recovery.as_ref().is_some_and(|v| !v.is_null())
            || h.lease_error.is_some()
        {
            checks.push(chk("recovery", Fail, format!("managed={:?}; snapshots={:?}; lease={:?}", h.managed_recovery, h.snapshot_recovery, h.lease_error), Some("Inspect /health recovery records. Retry rollback_last with the recorded snapshot ID; for retained worktrees preserve the raw artifacts and stop the identified worker before retrying recovery.".into())));
        }
    }
    append_cdp_checks(&mut checks, opts, cdp_res.as_ref());
    finalize_report(
        opts,
        health_res.ok(),
        tunnel_res,
        cdp_res.and_then(Result::ok),
        checks,
    )
}

fn append_cdp_checks(
    checks: &mut Vec<DoctorCheck>,
    opts: &DoctorOptions,
    cdp: Option<&Result<CdpProbeResult, String>>,
) {
    let cp = opts.cdp_port;
    let (status, detail) = match cdp.filter(|_| !opts.skip_cdp) {
        Some(Ok(c)) if c.error.is_none() || c.page_tabs > 0 || c.gemini_tab_found => (
            Pass,
            format!("connected to 127.0.0.1:{cp} ({} page tab(s))", c.page_tabs),
        ),
        Some(Ok(c)) => (
            Fail,
            format!(
                "cannot connect to 127.0.0.1:{cp}: {}",
                c.error.as_deref().unwrap_or("CDP unavailable")
            ),
        ),
        Some(Err(e)) => (Fail, format!("CDP probe failed: {e}")),
        None if opts.skip_cdp => (Skip, "skipped (--skip-cdp)".into()),
        None => (Skip, "CDP connection was not probed".into()),
    };
    checks.push(chk(
        "cdp_connection",
        status,
        detail,
        (status == Fail).then(|| cdp_launch_hint(cp)),
    ));
    let Some(Ok(c)) = cdp.filter(|_| status == Pass) else {
        let reason = if opts.skip_cdp {
            "skipped (--skip-cdp)"
        } else {
            "skipped because CDP connection is unavailable"
        };
        checks.extend(CDP_CHECKS.map(|n| chk(n, Skip, reason, None)));
        return;
    };
    if !c.gemini_tab_found {
        checks.push(chk(
            "gemini_tab",
            Fail,
            "no gemini.google.com page tab found",
            Some("Open https://gemini.google.com/app in the debug Chrome window.".into()),
        ));
        checks.extend(CDP_CHECKS[1..].iter().map(|n| {
            chk(
                n,
                Skip,
                "skipped because gemini.google.com tab was not found",
                None,
            )
        }));
        return;
    }
    checks.push(chk(
        "gemini_tab",
        Pass,
        c.gemini_tab.as_ref().map_or_else(
            || "found".into(),
            |t| format!("found '{}' ({})", t.title, t.url),
        ),
        None,
    ));
    match (&c.error, &c.probe) {
        (Some(e), _) => checks.extend([
            chk(
                "gemini_language",
                Skip,
                "skipped because DOM probe failed",
                None,
            ),
            chk(
                "gemini_login",
                Fail,
                format!("failed to probe Gemini tab: {e}"),
                Some("Reload https://gemini.google.com/app in Chrome and retry.".into()),
            ),
            chk(
                "gemini_input",
                Skip,
                "skipped because DOM probe failed",
                None,
            ),
        ]),
        (None, Some(p)) => checks.extend(probe_dom_checks(p)),
        (None, None) => checks.extend(
            CDP_CHECKS[1..]
                .iter()
                .map(|n| chk(n, Skip, "Gemini DOM probe unavailable", None)),
        ),
    }
}

fn probe_dom_checks(p: &PageProbe) -> [DoctorCheck; 3] {
    let lang = match p.page_lang.as_deref().filter(|l| !l.is_empty()) {
        None => chk("gemini_language", Skip, "page lang attribute not reported", None),
        Some(l) if l.eq_ignore_ascii_case("zh") || l.to_ascii_lowercase().starts_with("zh-") => chk("gemini_language", Pass, format!("page lang='{l}' (zh-CN UI)"), None),
        Some(l) if l.eq_ignore_ascii_case("en") || l.to_ascii_lowercase().starts_with("en-") => chk("gemini_language", Pass, format!("page lang='{l}' (English UI)"), None),
        Some(l) => chk("gemini_language", Warn, format!("page lang='{l}' (untested UI language)"), Some("Switch Google Account / Gemini UI language to zh-CN or en-US at myaccount.google.com/language and reload Gemini.".into())),
    };
    let login = if p.rate_limited {
        chk(
            "gemini_login",
            Warn,
            "Gemini Web model limit detected",
            Some(format!(
                "Retry after {} seconds.",
                p.retry_after_sec
                    .unwrap_or(crate::runtime_state::DEFAULT_RETRY_AFTER_SEC)
            )),
        )
    } else if p.captcha_required {
        chk(
            "gemini_login",
            Fail,
            "CAPTCHA prompt detected",
            Some(
                "Complete the verification challenge in the debug Chrome window and retry.".into(),
            ),
        )
    } else if p.logged_in && !p.login_redirect {
        chk(
            "gemini_login",
            Pass,
            format!("logged in (ready_state={})", p.ready_state),
            None,
        )
    } else {
        chk("gemini_login", Fail, format!("not signed in (logged_in={}, login_redirect={})", p.logged_in, p.login_redirect), Some("Sign in to your personal Google account at https://gemini.google.com/app in the debug Chrome profile.".into()))
    };
    let input = if login.status != Pass {
        chk(
            "gemini_input",
            Skip,
            "skipped because Gemini login check failed",
            None,
        )
    } else if p.input_ready {
        chk(
            "gemini_input",
            Pass,
            format!(
                "input_ready=true, ui_mode={}, web_model={}, url={}",
                p.ui_mode.as_deref().unwrap_or("unknown"),
                p.web_model.as_deref().unwrap_or("unknown"),
                p.url
            ),
            None,
        )
    } else {
        chk("gemini_input", Fail, format!("input box not ready at {}", p.url), Some("Refresh https://gemini.google.com/app or pass --selectors <path> if Gemini Web DOM changed.".into()))
    };
    [lang, login, input]
}

pub async fn run_doctor(opts: DoctorOptions) -> i32 {
    let health =
        get_json_retry::<HealthResponse>(opts.port, "/health", Duration::from_millis(2500))
            .await
            .map_err(|e| e.to_string());
    let (gw_ok, fix) = (health.as_ref().is_ok_and(|h| h.status == "ok"), opts.fix);
    let (tunnel, cdp, oauth, git, pool) = tokio::join!(
        probe_local_tunnel(gw_ok, opts.port, opts.public_host.as_deref()),
        async {
            (!opts.skip_cdp)
                .then(|| probe_cdp_status(opts.cdp_port, opts.selectors_path.as_deref()))
        },
        probe_oauth_check(opts.port, opts.oauth_dir.as_deref()),
        async move {
            tokio::task::spawn_blocking(move || probe_git_proxy_check(fix))
                .await
                .unwrap_or_else(|e| {
                    chk(
                        "git_proxy",
                        Warn,
                        format!("git_proxy probe failed: {e}"),
                        None,
                    )
                })
        },
        async {
            tokio::task::spawn_blocking(probe_pool_check)
                .await
                .unwrap_or_else(|e| {
                    chk(
                        "conv_pool",
                        Warn,
                        format!("conv_pool probe failed: {e}"),
                        None,
                    )
                })
        },
    );
    let cdp_res = match cdp {
        Some(fut) => Some(fut.await),
        None => None,
    };
    let mut r = build_doctor_report(&opts, health, tunnel, cdp_res);
    let tc = probe_toolchains_check(&r.toolchains);
    r.checks.extend([tc, oauth, git, pool]);
    let r = finalize_report(&opts, r.gateway, r.tunnel, r.cdp, r.checks);
    match opts.format {
        DoctorFormat::Json => println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default()),
        DoctorFormat::Text => {
            for c in &r.checks {
                println!("[{}] {}: {}", c.status.label(), c.name, c.detail);
                if let Some(h) = &c.hint {
                    println!("  Hint: {h}");
                }
            }
            let ports = format!(
                "port={}, cdp_port={}, skip_cdp={}",
                r.port, r.cdp_port, r.skip_cdp
            );
            if r.ok {
                let w = r.checks.iter().filter(|c| c.status == Warn).count();
                if w == 0 {
                    println!("Summary: all active checks passed ({ports}).");
                } else {
                    println!("Summary: all required checks passed ({ports}, warnings={w}).");
                }
            } else {
                println!(
                    "Summary: {} check(s) failed; resolve the Hint(s) above and re-run `gemlatch doctor`.",
                    r.checks.iter().filter(|c| c.status == Fail).count()
                );
            }
        }
    }
    if r.ok { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn options(skip_cdp: bool) -> DoctorOptions {
        DoctorOptions {
            port: 3006,
            cdp_port: 9222,
            selectors_path: None,
            format: DoctorFormat::Json,
            skip_cdp,
            oauth_dir: None,
            public_host: None,
            fix: false,
        }
    }
    fn healthy_gateway(delegate: bool) -> Result<HealthResponse, String> {
        Ok(HealthResponse {
            managed_recovery: None,
            snapshot_recovery: None,
            lease_error: None,
            status: "ok".into(),
            version: Some("0.5.1".into()),
            tools: Some(10),
            delegate: Some(delegate),
            shell_exec: Some(false),
            redaction: None,
            root: Some("D:\\repo".into()),
            fs_mode: Some("sandbox".into()),
            toolchains: None,
        })
    }
    fn ready_cdp(lang: Option<&str>) -> CdpProbeResult {
        CdpProbeResult {
            ok: true,
            cdp_port: 9222,
            page_tabs: 1,
            gemini_tab_found: true,
            gemini_tab: None,
            error: None,
            hint: None,
            probe: Some(PageProbe {
                url: "https://gemini.google.com/app/abc".into(),
                ready_state: "complete".into(),
                logged_in: true,
                input_ready: true,
                ui_mode: Some("task".into()),
                web_model: Some("Hydrogen".into()),
                page_lang: lang.map(str::to_owned),
                ..Default::default()
            }),
        }
    }
    fn named<'a>(r: &'a DoctorReport, name: &str) -> &'a DoctorCheck {
        r.checks.iter().find(|c| c.name == name).unwrap()
    }
    #[tokio::test]
    async fn runtime_tunnel_uses_live_metadata_and_rejects_invalid_state() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_runtime_tunnel(dir.path()).await.is_none());
        let rt = dir.path().join(".runtime");
        std::fs::create_dir(&rt).unwrap();
        let (st, id) = (rt.join("processes.json"), std::process::id());
        std::fs::write(&st, serde_json::json!({"Tunnel": {"Id": id, "Provider": "cloudflared", "Domain": "HTTPS://public.example/path?query"}}).to_string()).unwrap();
        let t = read_runtime_tunnel(dir.path()).await.unwrap();
        assert!(
            t.active
                && (
                    t.provider.as_deref(),
                    t.public_origin.as_deref(),
                    t.source.as_deref()
                ) == (
                    Some("cloudflared"),
                    Some("https://public.example"),
                    Some("runtime_state")
                )
        );
        for meta in [
            serde_json::json!({"Tunnel": null}),
            serde_json::json!({"Tunnel": {"Id": 0, "Provider": "cloudflared"}}),
            serde_json::json!({"Tunnel": {"Id": id, "Provider": " ", "Domain": ""}}),
        ] {
            std::fs::write(&st, meta.to_string()).unwrap();
            assert!(read_runtime_tunnel(dir.path()).await.is_none());
        }
    }
    #[test]
    fn recovery_records_fail_doctor_even_if_gateway_is_healthy() {
        for snap in [
            serde_json::json!({"pending": [{"snapshot_id": "20260101_000000_000"}]}),
            serde_json::json!({"error": "journal unreadable"}),
        ] {
            let mut h = healthy_gateway(false).unwrap();
            h.snapshot_recovery = Some(snap);
            let r = build_doctor_report(&options(true), Ok(h), None, None);
            assert!(
                !r.ok
                    && named(&r, "gateway").status == Pass
                    && named(&r, "recovery").status == Fail
            );
        }
        let mut h = healthy_gateway(false).unwrap();
        h.snapshot_recovery = Some(serde_json::json!({"pending": []}));
        assert!(build_doctor_report(&options(true), Ok(h), None, None).ok);
    }
    #[test]
    fn tunnel_absence_warns_without_failing_even_when_cdp_is_skipped() {
        let r = build_doctor_report(&options(true), healthy_gateway(false), None, None);
        assert!(
            r.ok && named(&r, "gateway").status == Pass
                && named(&r, "tunnel").status == Warn
                && named(&r, "tunnel")
                    .hint
                    .as_deref()
                    .unwrap()
                    .contains("public HTTPS tunnel")
        );
        assert!(
            r.checks[2..].iter().all(|c| c.status == Skip)
                && r.next_steps == [named(&r, "tunnel").hint.clone().unwrap()]
                && serde_json::to_value(r).unwrap().get("tunnel").is_none()
        );
    }
    #[test]
    fn active_tunnel_passes_and_serializes_provider_origin_and_source() {
        let t = TunnelProbe {
            active: true,
            provider: Some("tailscale-funnel".into()),
            public_origin: Some("https://test.ts.net".into()),
            source: Some("tailscale_cli".into()),
        };
        let r = build_doctor_report(&options(true), healthy_gateway(false), Some(t), None);
        assert!(
            r.ok && r.next_steps.is_empty()
                && named(&r, "tunnel").status == Pass
                && named(&r, "tunnel").detail.contains("tailscale-funnel")
                && named(&r, "tunnel").detail.contains("https://test.ts.net")
        );
        let j = serde_json::to_value(r).unwrap();
        assert_eq!(
            (
                &j["tunnel"]["active"],
                &j["tunnel"]["provider"],
                &j["tunnel"]["public_origin"],
                &j["tunnel"]["source"]
            ),
            (
                &serde_json::json!(true),
                &serde_json::json!("tailscale-funnel"),
                &serde_json::json!("https://test.ts.net"),
                &serde_json::json!("tailscale_cli")
            )
        );
    }
    #[test]
    fn detects_language_without_making_non_english_ui_a_failure() {
        for (lang, exp) in [
            (Some("zh-CN"), Pass),
            (Some("zh"), Pass),
            (Some("en-US"), Pass),
            (Some("EN"), Pass),
            (Some("fr-FR"), Warn),
            (Some("english"), Warn),
            (Some(""), Skip),
            (None, Skip),
        ] {
            let r = build_doctor_report(
                &options(false),
                healthy_gateway(true),
                None,
                Some(Ok(ready_cdp(lang))),
            );
            assert!(r.ok && named(&r, "gemini_language").status == exp);
            if exp == Warn {
                assert!(
                    named(&r, "gemini_language")
                        .hint
                        .as_deref()
                        .unwrap()
                        .contains("myaccount.google.com/language")
                );
            }
            assert!(
                named(&r, "gemini_input").status == Pass
                    && named(&r, "gemini_input").detail.contains("ui_mode=task")
                    && named(&r, "gemini_input")
                        .detail
                        .contains("web_model=Hydrogen")
            );
        }
    }
    #[test]
    fn skips_language_when_cdp_tab_or_dom_probe_is_unavailable() {
        let mut un = ready_cdp(None);
        (
            un.page_tabs,
            un.gemini_tab_found,
            un.probe,
            un.error,
            un.hint,
        ) = (
            0,
            false,
            None,
            Some("connection refused".into()),
            Some("generic".into()),
        );
        let r = build_doctor_report(&options(false), healthy_gateway(true), None, Some(Ok(un)));
        assert!(
            !r.ok
                && named(&r, "gemini_language").status == Skip
                && named(&r, "cdp_connection").status == Fail
        );
        let h = named(&r, "cdp_connection").hint.as_deref().unwrap();
        for n in [
            "gemlatch ensure-ready --cdp-port 9222",
            "--remote-debugging-port=9222",
            "--user-data-dir",
            "open -na \"Google Chrome\"",
            "google-chrome --remote-debugging-port",
        ] {
            assert!(h.contains(n));
        }
        let (mut m, mut e) = (ready_cdp(None), ready_cdp(None));
        (m.gemini_tab_found, m.probe, e.probe, e.error) =
            (false, None, None, Some("DOM error".into()));
        for cdp in [Ok(m), Ok(e), Err("CDP error".into())] {
            let r = build_doctor_report(&options(false), healthy_gateway(true), None, Some(cdp));
            assert!(!r.ok && named(&r, "gemini_language").status == Skip);
        }
    }
    #[test]
    fn doctor_report_includes_toolchains_status_and_check() {
        let mut h = healthy_gateway(false).unwrap();
        h.toolchains = Some(crate::process::ToolchainStatus {
            cargo: true,
            git: true,
            python: false,
        });
        let r = build_doctor_report(&options(true), Ok(h), None, None);
        assert_eq!(
            r.toolchains,
            crate::process::ToolchainStatus {
                cargo: true,
                git: true,
                python: false
            }
        );
        assert_eq!(probe_toolchains_check(&r.toolchains).status, Warn);
        assert_eq!(
            probe_toolchains_check(&crate::process::ToolchainStatus {
                cargo: true,
                git: true,
                python: true
            })
            .status,
            Pass
        );
    }
}
