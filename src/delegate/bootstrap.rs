use super::{DelegateError, DelegateErrorKind, GEMINI_APP_URL, session::HealthResponse};
use crate::{
    cdp::{list_targets, open_tab},
    local_http::{get_json, get_json_retry, request_raw},
    runtime_state::{process_alive, process_identity},
    sandbox::strip_verbatim_prefix,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const GATEWAY_READY_TIMEOUT: Duration = Duration::from_secs(12);
const CDP_READY_TIMEOUT: Duration = Duration::from_secs(15);
const READY_CACHE_TTL: Duration = Duration::from_secs(60);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn ready_cache() -> &'static Mutex<HashMap<(u16, u16), Instant>> {
    static CACHE: OnceLock<Mutex<HashMap<(u16, u16), Instant>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone, Debug, Serialize)]
pub struct EnsureReadyReport {
    pub ok: bool,
    pub port: u16,
    pub cdp_port: u16,
    pub gateway_started: bool,
    pub gateway_restarted: bool,
    pub cdp_started: bool,
    pub gemini_tab_opened: bool,
    pub tunnel_fixed: bool,
    pub git_proxy_fixed: bool,
    pub workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_host: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct EnsureReadyOptions {
    pub port: u16,
    pub cdp_port: u16,
    pub workspace: Option<PathBuf>,
    pub public_host: Option<String>,
    pub force_restart_stale: bool,
}
#[derive(Deserialize)]
struct HealthFull {
    #[serde(flatten)]
    base: HealthResponse,
    #[serde(default)]
    active_task_id: Option<String>,
    #[serde(default)]
    in_flight_calls: usize,
}

fn derr(kind: DelegateErrorKind, msg: impl Into<String>) -> DelegateError {
    DelegateError::new(kind, msg)
}
fn local_err(msg: impl Into<String>) -> DelegateError {
    derr(DelegateErrorKind::LocalError, msg)
}
fn ensure_dir(dir: &Path, label: &str) -> Result<(), DelegateError> {
    fs::create_dir_all(dir)
        .map_err(|e| local_err(format!("cannot create {label} {}: {e}", dir.display())))
}
fn home_dir() -> Option<PathBuf> {
    env::var_os("USERPROFILE")
        .or_else(|| env::var_os("HOME"))
        .map(PathBuf::from)
}
fn default_conf_dir() -> PathBuf {
    home_dir()
        .unwrap_or_else(env::temp_dir)
        .join(".config")
        .join("gemini-long-tx-proxy")
}
fn has_oauth_secrets(conf: &Path) -> bool {
    ["master_bearer", "owner_code", "cookie_secret"]
        .iter()
        .all(|n| conf.join(n).is_file())
}
fn resolve_runtime_dir() -> PathBuf {
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        return if dir
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
            && let Some(p) = dir.parent()
        {
            p.join(".runtime")
        } else {
            dir.join(".runtime")
        };
    }
    env::temp_dir().join("gemlatch-runtime")
}
fn resolve_workspace_dir(req: Option<&Path>) -> PathBuf {
    let cand = req
        .filter(|p| p.is_dir())
        .map(PathBuf::from)
        .or_else(|| env::current_dir().ok().filter(|p| p.is_dir()))
        .unwrap_or_else(env::temp_dir);
    fs::canonicalize(&cand)
        .map(strip_verbatim_prefix)
        .unwrap_or(cand)
}
fn resolve_allowlist_path(ws: &Path, conf: &Path) -> Result<PathBuf, DelegateError> {
    let mut cands = Vec::new();
    if let Ok(exe) = env::current_exe()
        && let Some(d) = exe.parent()
    {
        cands.extend([
            d.join("allowlist.toml"),
            d.join("config").join("allowlist.toml"),
        ]);
        if let Some(p) = d.parent() {
            cands.push(p.join("config").join("allowlist.toml"));
        }
    }
    let dest = conf.join("allowlist.toml");
    cands.push(dest.clone());
    let Some(path) = cands.into_iter().find(|p| p.is_file()) else {
        ensure_dir(conf, "config dir")?;
        fs::write(&dest, "max_timeout_ms = 18000\nmax_response_bytes = 98304\nallow_shell_exec = false\nenable_delegate = true\nenable_async_jobs = true\n[redaction]\nenabled = true\nblock_sensitive_files = true\n").map_err(|e| local_err(format!("cannot write default allowlist {}: {e}", dest.display())))?;
        return Ok(dest);
    };
    let src = fs::canonicalize(&path)
        .map(strip_verbatim_prefix)
        .unwrap_or(path);
    let (nws, nsrc) = (ws.to_string_lossy(), src.to_string_lossy());
    let inside = if cfg!(windows) {
        nsrc.to_ascii_lowercase()
            .starts_with(&format!("{}\\", nws.to_ascii_lowercase()))
            || nsrc.eq_ignore_ascii_case(&nws)
    } else {
        src.starts_with(ws)
    };
    if inside && src != dest {
        ensure_dir(conf, "config dir")?;
        fs::copy(&src, &dest)
            .map_err(|e| local_err(format!("cannot copy allowlist to {}: {e}", dest.display())))?;
        return Ok(dest);
    }
    Ok(src)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TailscaleFunnelStatus {
    pub(super) host: Option<String>,
    pub(super) funnel_on: bool,
    pub(super) port_matched: bool,
}
pub(super) fn parse_tailscale_funnel_status(
    output: &str,
    port: Option<u16>,
) -> TailscaleFunnelStatus {
    let host = output.lines().find_map(|l| {
        let r = &l[l.find("https://")? + 8..];
        let c = r.split(['/', ':', ' ', '\t', '\r', '\n']).next()?;
        (!c.is_empty()).then(|| c.to_owned())
    });
    let port_matched = port.is_some_and(|p| {
        let tok = format!(":{p}");
        output.lines().any(|l| {
            l.find(&tok)
                .is_some_and(|i| !l[i + tok.len()..].starts_with(|c: char| c.is_ascii_digit()))
        })
    });
    TailscaleFunnelStatus {
        host,
        funnel_on: output.contains("Funnel on"),
        port_matched,
    }
}
fn tailscale_cli_candidates(is_macos: bool) -> &'static [&'static str] {
    if is_macos {
        &[
            "tailscale",
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        ]
    } else {
        &["tailscale"]
    }
}

pub(super) async fn probe_tailscale_funnel_status(
    port: Option<u16>,
) -> Option<TailscaleFunnelStatus> {
    Some(parse_tailscale_funnel_status(
        &run_tailscale_cmd(&["funnel", "status"], Duration::from_secs(3)).await?,
        port,
    ))
}
async fn resolve_public_host(explicit: Option<&str>) -> Option<(String, bool)> {
    if let Some(h) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some((h.to_owned(), false));
    }
    if let Ok(h) = env::var("MCP_PUBLIC_HOST")
        && !h.trim().is_empty()
    {
        return Some((h.trim().to_owned(), false));
    }
    let s = probe_tailscale_funnel_status(None).await?;
    Some((s.host?, s.funnel_on))
}
async fn run_tailscale_cmd(args: &[&str], timeout: Duration) -> Option<String> {
    for program in tailscale_cli_candidates(cfg!(target_os = "macos")) {
        let mut cmd = tokio::process::Command::new(program);
        crate::process::apply_hidden_windows_flags_tokio(&mut cmd)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match tokio::time::timeout(timeout, cmd.output()).await {
            Ok(Ok(out)) => {
                return out
                    .status
                    .success()
                    .then(|| String::from_utf8_lossy(&out.stdout).into_owned());
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(Err(_)) | Err(_) => return None,
        }
    }
    None
}

fn kill_stale_gateway_pid(runtime_dir: &Path) {
    let Some(pid) = fs::read_to_string(runtime_dir.join("gemlatch.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    else {
        return;
    };
    if pid == 0 || pid == std::process::id() || !process_alive(pid) {
        return;
    }
    let Some(exp) = fs::read_to_string(runtime_dir.join("gemlatch.pid.identity"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if process_identity(pid).as_deref() != Some(exp.as_str()) {
        return;
    }
    #[cfg(windows)]
    {
        let mut c = Command::new("taskkill");
        crate::process::apply_hidden_windows_flags(&mut c)
            .args(["/PID", &pid.to_string(), "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = c.status();
    }
    #[cfg(unix)]
    unsafe {
        if let Ok(p) = libc::pid_t::try_from(pid) {
            libc::kill(p, libc::SIGTERM);
        }
    }
    std::thread::sleep(Duration::from_millis(150));
}

#[cfg(windows)]
fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_owned();
    }
    let (mut out, mut bs) = (String::from("\""), 0usize);
    for ch in arg.chars() {
        match ch {
            '\\' => bs += 1,
            '"' => {
                out.push_str(&"\\".repeat(bs * 2 + 1));
                out.push('"');
                bs = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(bs));
                out.push(ch);
                bs = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(bs * 2));
    out.push('"');
    out
}
#[cfg(windows)]
fn spawn_via_wmi(program: &Path, args: &[String], workdir: Option<&Path>) -> Option<u32> {
    use std::io::Read;
    let mut cmdline = quote_win_arg(&strip_verbatim_prefix(program).display().to_string());
    for a in args {
        cmdline.push(' ');
        cmdline.push_str(&quote_win_arg(a));
    }
    let mut ps = Command::new("powershell.exe");
    crate::process::apply_hidden_windows_flags(&mut ps).args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", "$a = @{ CommandLine = $env:GEMLATCH_WMI_CMD }; if ($env:GEMLATCH_WMI_CWD) { $a.CurrentDirectory = $env:GEMLATCH_WMI_CWD }; $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments $a; if ($r.ReturnValue -eq 0) { Write-Output $r.ProcessId } else { exit 1 }"]).env("GEMLATCH_WMI_CMD", cmdline).stdout(Stdio::piped()).stderr(Stdio::null());
    match workdir {
        Some(d) => {
            ps.env(
                "GEMLATCH_WMI_CWD",
                strip_verbatim_prefix(d).display().to_string(),
            );
        }
        None => {
            ps.env_remove("GEMLATCH_WMI_CWD");
        }
    }
    let (mut child, dl) = (ps.spawn().ok()?, Instant::now() + Duration::from_secs(5));
    let ok = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.success(),
            Ok(None) if Instant::now() < dl => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = (child.kill(), child.wait());
                return None;
            }
        }
    };
    if !ok {
        return None;
    }
    let mut out = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    out.trim().parse().ok()
}
fn spawn_detached(
    program: &Path,
    args: &[String],
    workdir: Option<&Path>,
    #[cfg_attr(not(windows), allow(unused_variables))] win_ba: u32,
    #[cfg_attr(not(windows), allow(unused_variables))] win_fb: u32,
    stdout_f: Option<fs::File>,
    stderr_f: Option<fs::File>,
) -> std::io::Result<u32> {
    let build = |o: Option<&fs::File>, e: Option<&fs::File>| -> std::io::Result<Command> {
        let mut c = Command::new(program);
        c.args(args)
            .stdin(Stdio::null())
            .stdout(o.map_or(Ok(Stdio::null()), |x| x.try_clone().map(Stdio::from))?)
            .stderr(e.map_or(Ok(Stdio::null()), |x| x.try_clone().map(Stdio::from))?);
        if let Some(d) = workdir {
            c.current_dir(d);
        }
        Ok(c)
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut p = build(stdout_f.as_ref(), stderr_f.as_ref())?;
        p.creation_flags(win_ba);
        match p.spawn() {
            Ok(c) => Ok(c.id()),
            Err(e) => {
                if e.raw_os_error() == Some(5)
                    && let Some(pid) = spawn_via_wmi(program, args, workdir)
                {
                    return Ok(pid);
                }
                let mut fb = build(stdout_f.as_ref(), stderr_f.as_ref())?;
                fb.creation_flags(win_fb);
                fb.spawn().map(|c| c.id())
            }
        }
    }
    #[cfg(not(windows))]
    {
        let mut cmd = build(stdout_f.as_ref(), stderr_f.as_ref())?;
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
        }
        cmd.spawn().map(|c| c.id())
    }
}

fn spawn_gateway_process(
    ws: &Path,
    allowlist: &Path,
    key_file: &Path,
    conf_dir: &Path,
    runtime_dir: &Path,
    port: u16,
    public_host: Option<&str>,
) -> Result<(), DelegateError> {
    let exe = env::current_exe()
        .map_err(|e| local_err(format!("cannot resolve gemlatch executable path: {e}")))?;
    ensure_dir(runtime_dir, "runtime dir")?;
    ensure_dir(conf_dir, "config dir")?;
    let out_f = fs::File::create(runtime_dir.join("gemlatch.out.log"))
        .map_err(|e| local_err(format!("cannot open gateway stdout log: {e}")))?;
    let err_f = fs::File::create(runtime_dir.join("gemlatch.err.log"))
        .map_err(|e| local_err(format!("cannot open gateway stderr log: {e}")))?;
    let mut args = vec![
        "--root".into(),
        ws.display().to_string(),
        "--allowlist".into(),
        allowlist.display().to_string(),
        "--key-file".into(),
        key_file.display().to_string(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
        "--enable-delegate".into(),
        "--enable-async-jobs".into(),
    ];
    if has_oauth_secrets(conf_dir) {
        args.extend(["--oauth-dir".into(), conf_dir.display().to_string()]);
        if let Some(h) = public_host {
            args.extend(["--public-host".into(), h.to_owned()]);
        }
    }
    let pid = spawn_detached(
        &exe,
        &args,
        runtime_dir.parent(),
        CREATE_NO_WINDOW | 0x0100_0008,
        CREATE_NO_WINDOW | 0x0000_0008,
        Some(out_f),
        Some(err_f),
    )
    .map_err(|e| {
        derr(
            DelegateErrorKind::GatewayUnreachable,
            format!("failed to auto-start gemlatch gateway: {e}"),
        )
    })?;
    let _ = fs::write(runtime_dir.join("gemlatch.pid"), pid.to_string());
    if let Some(id) = process_identity(pid) {
        let _ = fs::write(runtime_dir.join("gemlatch.pid.identity"), id);
    }
    Ok(())
}

async fn ensure_gateway_ready(
    port: u16,
    force_restart: bool,
    ws: PathBuf,
    conf_dir: PathBuf,
    public_host: Option<String>,
) -> Result<(bool, bool, Vec<String>), DelegateError> {
    let mut actions = Vec::new();
    let existing = get_json_retry::<HealthFull>(port, "/health", Duration::from_millis(2500)).await;
    if let Ok(h) = &existing
        && h.base.status == "ok"
        && h.base.delegate == Some(true)
        && (h.base.version.as_deref() == Some(env!("CARGO_PKG_VERSION"))
            || !force_restart
            || h.active_task_id.is_some()
            || h.in_flight_calls > 0)
    {
        return Ok((false, false, actions));
    }
    let (runtime_dir, restarted) = (resolve_runtime_dir(), existing.is_ok());
    if restarted {
        kill_stale_gateway_pid(&runtime_dir);
        actions.push(format!("restarted stale gateway on 127.0.0.1:{port}"));
    } else {
        actions.push(format!("started gateway on 127.0.0.1:{port}"));
    }
    spawn_gateway_process(
        &ws,
        &resolve_allowlist_path(&ws, &conf_dir)?,
        &conf_dir.join("secret.key"),
        &conf_dir,
        &runtime_dir,
        port,
        public_host.as_deref(),
    )?;
    let (dl, req_oauth) = (
        Instant::now() + GATEWAY_READY_TIMEOUT,
        has_oauth_secrets(&conf_dir),
    );
    while Instant::now() < dl {
        if let Ok(h) = get_json::<HealthResponse>(port, "/health", Duration::from_millis(400)).await
            && h.status == "ok"
            && h.delegate == Some(true)
            && (!req_oauth
                || request_raw(port, "GET", "/healthz", None, Duration::from_millis(400))
                    .await
                    .is_ok_and(|r| r.status == 200))
        {
            return Ok((!restarted, restarted, actions));
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    Err(derr(
        DelegateErrorKind::GatewayUnreachable,
        format!(
            "auto-started gateway on 127.0.0.1:{port} did not become healthy within {}s",
            GATEWAY_READY_TIMEOUT.as_secs()
        ),
    ))
}

fn find_chrome_executable() -> Option<PathBuf> {
    let mut cands = Vec::new();
    #[cfg(windows)]
    for k in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(b) = env::var_os(k) {
            cands.push(PathBuf::from(b).join("Google\\Chrome\\Application\\chrome.exe"));
        }
    }
    #[cfg(target_os = "macos")]
    cands.push(PathBuf::from(
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    ));
    #[cfg(target_os = "linux")]
    cands.extend(
        [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
        ]
        .map(PathBuf::from),
    );
    cands
        .into_iter()
        .find(|p| p.is_file() || p.components().count() == 1)
}
fn spawn_chrome_cdp(cdp_port: u16) -> Result<(), DelegateError> {
    let chrome = find_chrome_executable().ok_or_else(|| {
        derr(
            DelegateErrorKind::CdpUnavailable,
            "Chrome executable not found in standard installation paths",
        )
    })?;
    #[cfg(windows)]
    let profile = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("gemlatch-chrome-profile");
    #[cfg(not(windows))]
    let profile = home_dir()
        .unwrap_or_else(env::temp_dir)
        .join(".gemlatch-chrome-profile");
    fs::create_dir_all(&profile).map_err(|e| {
        derr(
            DelegateErrorKind::CdpUnavailable,
            format!(
                "cannot create Chrome profile dir {}: {e}",
                profile.display()
            ),
        )
    })?;
    let args = vec![
        format!("--remote-debugging-port={cdp_port}"),
        format!("--user-data-dir={}", profile.display()),
        "--proxy-bypass-list=*.ts.net;localhost;127.0.0.1".into(),
        "--disable-background-timer-throttling".into(),
        "--disable-renderer-backgrounding".into(),
        "--disable-backgrounding-occluded-windows".into(),
        "--disable-features=HighEfficiencyModeAvailable,TabDiscarding".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        GEMINI_APP_URL.into(),
    ];
    spawn_detached(&chrome, &args, None, 0x0100_0200, 0x0000_0200, None, None).map_err(|e| {
        derr(
            DelegateErrorKind::CdpUnavailable,
            format!("failed to launch Chrome CDP on port {cdp_port}: {e}"),
        )
    })?;
    Ok(())
}
async fn ensure_cdp_ready(
    cdp_port: u16,
    actions: &mut Vec<String>,
) -> Result<(bool, bool), DelegateError> {
    let (mut started, mut targets) = (
        false,
        list_targets(cdp_port, Duration::from_millis(600)).await,
    );
    if targets.is_err() {
        spawn_chrome_cdp(cdp_port)?;
        started = true;
        actions.push(format!("launched Chrome CDP on 127.0.0.1:{cdp_port}"));
        let dl = Instant::now() + CDP_READY_TIMEOUT;
        while Instant::now() < dl {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if let Ok(f) = list_targets(cdp_port, Duration::from_millis(500)).await {
                targets = Ok(f);
                break;
            }
        }
    }
    let list = targets.map_err(|e| {
        derr(
            DelegateErrorKind::CdpUnavailable,
            format!("Chrome CDP on 127.0.0.1:{cdp_port} unreachable after auto-launch: {e}"),
        )
    })?;
    let has_gemini = list.iter().any(|t| {
        t.target_type == "page" && t.url.to_ascii_lowercase().contains("gemini.google.com/app")
    });
    if !has_gemini {
        let _ = open_tab(cdp_port, GEMINI_APP_URL, Duration::from_secs(5))
            .await
            .map_err(|e| {
                derr(
                    DelegateErrorKind::CdpUnavailable,
                    format!("failed to open Gemini tab on CDP {cdp_port}: {e}"),
                )
            })?;
        actions.push("opened https://gemini.google.com/app tab".into());
    }
    Ok((started, !has_gemini))
}
async fn ensure_tailscale_funnel(
    port: u16,
    oauth_enabled: bool,
    funnel_on: bool,
    actions: &mut Vec<String>,
) -> bool {
    if !oauth_enabled
        || funnel_on
        || probe_tailscale_funnel_status(Some(port))
            .await
            .is_some_and(|s| s.funnel_on && s.port_matched)
    {
        return false;
    }
    if run_tailscale_cmd(
        &["funnel", "--bg", &port.to_string()],
        Duration::from_secs(5),
    )
    .await
    .is_some()
    {
        actions.push(format!("enabled tailscale funnel --bg {port}"));
        return true;
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GitProxyStatus {
    pub(super) system_proxy: Option<String>,
    pub(super) global_git_proxy: Option<String>,
}
pub(super) fn probe_git_proxy_status() -> GitProxyStatus {
    let mut g = Command::new("git");
    crate::process::apply_hidden_windows_flags(&mut g).args([
        "config",
        "--global",
        "--get",
        "http.https://github.com.proxy",
    ]);
    let global_git_proxy = g
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty());
    #[cfg(windows)]
    let system_proxy = {
        const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
        let reg = |v: &str| {
            let mut c = Command::new("reg");
            crate::process::apply_hidden_windows_flags(&mut c).args(["query", KEY, "/v", v]);
            c.output().ok()
        };
        reg("ProxyEnable")
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("0x1"))
            .then(|| {
                reg("ProxyServer")
                    .filter(|o| o.status.success())
                    .and_then(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .lines()
                            .find(|l| l.contains("ProxyServer"))
                            .and_then(|l| l.split_whitespace().last())
                            .map(|s| format!("http://{s}"))
                    })
            })
            .flatten()
    };
    #[cfg(not(windows))]
    let system_proxy = None;
    GitProxyStatus {
        system_proxy,
        global_git_proxy,
    }
}
pub(super) fn set_global_git_proxy(proxy: &str) -> bool {
    let mut c = Command::new("git");
    crate::process::apply_hidden_windows_flags(&mut c)
        .args(["config", "--global", "http.https://github.com.proxy", proxy])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c.status().is_ok_and(|s| s.success())
}
fn ensure_git_proxy_aligned(actions: &mut Vec<String>) -> bool {
    let st = probe_git_proxy_status();
    if let (Some(sys), Some(cur)) = (&st.system_proxy, &st.global_git_proxy)
        && !cur.eq_ignore_ascii_case(sys)
        && set_global_git_proxy(sys)
    {
        actions.push(format!("aligned git proxy to {sys}"));
        return true;
    }
    false
}
pub(super) async fn ensure_cdp_ready_for_heal(cdp_port: u16) -> Result<(), DelegateError> {
    let mut a = Vec::new();
    let _ = ensure_cdp_ready(cdp_port, &mut a).await?;
    for x in &a {
        eprintln!("[GemLatch] self-heal: {x}");
    }
    Ok(())
}

pub async fn ensure_delegate_ready(
    opts: EnsureReadyOptions,
) -> Result<EnsureReadyReport, DelegateError> {
    let (workspace, conf_dir, key) = (
        resolve_workspace_dir(opts.workspace.as_deref()),
        default_conf_dir(),
        (opts.port, opts.cdp_port),
    );
    if !opts.force_restart_stale
        && ready_cache()
            .lock()
            .ok()
            .and_then(|m| m.get(&key).copied())
            .is_some_and(|t| t.elapsed() < READY_CACHE_TTL)
    {
        let (gw, cdp) = tokio::join!(
            get_json::<HealthResponse>(opts.port, "/health", Duration::from_millis(250)),
            list_targets(opts.cdp_port, Duration::from_millis(250))
        );
        if gw.is_ok_and(|h| h.status == "ok" && h.delegate == Some(true)) && cdp.is_ok() {
            return Ok(EnsureReadyReport {
                ok: true,
                port: opts.port,
                cdp_port: opts.cdp_port,
                gateway_started: false,
                gateway_restarted: false,
                cdp_started: false,
                gemini_tab_opened: false,
                tunnel_fixed: false,
                git_proxy_fixed: false,
                workspace: workspace.display().to_string(),
                public_host: opts.public_host,
                actions: Vec::new(),
            });
        }
    }
    let (oauth_enabled, mut actions) = (has_oauth_secrets(&conf_dir), Vec::new());
    let (host_info, cdp_res, git_res) = tokio::join!(
        resolve_public_host(opts.public_host.as_deref()),
        ensure_cdp_ready(opts.cdp_port, &mut actions),
        tokio::task::spawn_blocking(|| {
            let mut a = Vec::new();
            (ensure_git_proxy_aligned(&mut a), a)
        })
    );
    let ((cdp_started, gemini_tab_opened), (git_proxy_fixed, pa)) =
        (cdp_res?, git_res.unwrap_or((false, Vec::new())));
    actions.extend(pa);
    let (public_host, funnel_on) = host_info.map_or((None, false), |(h, on)| (Some(h), on));
    let (gw_res, (tunnel_fixed, ta)) = tokio::join!(
        ensure_gateway_ready(
            opts.port,
            opts.force_restart_stale,
            workspace.clone(),
            conf_dir,
            public_host.clone()
        ),
        async {
            let mut a = Vec::new();
            (
                ensure_tailscale_funnel(opts.port, oauth_enabled, funnel_on, &mut a).await,
                a,
            )
        }
    );
    let (gateway_started, gateway_restarted, ga) = gw_res?;
    actions.extend(ga);
    actions.extend(ta);
    if let Ok(mut map) = ready_cache().lock() {
        map.insert(key, Instant::now());
    }
    for a in &actions {
        eprintln!("[GemLatch] auto-ready: {a}");
    }
    Ok(EnsureReadyReport {
        ok: true,
        port: opts.port,
        cdp_port: opts.cdp_port,
        gateway_started,
        gateway_restarted,
        cdp_started,
        gemini_tab_opened,
        tunnel_fixed,
        git_proxy_fixed,
        workspace: workspace.display().to_string(),
        public_host,
        actions,
    })
}

pub fn run_daemon_command(install: bool, port: u16, cdp_port: u16) -> i32 {
    let exe = match env::current_exe() {
        Ok(p) => strip_verbatim_prefix(p),
        Err(e) => {
            eprintln!("gemlatch daemon: {e}");
            return 1;
        }
    };
    let verb = if install { "install" } else { "uninstall" };
    #[cfg(windows)]
    {
        let mut cmd = Command::new("schtasks");
        crate::process::apply_hidden_windows_flags(&mut cmd);
        if install {
            cmd.args([
                "/Create",
                "/F",
                "/SC",
                "ONLOGON",
                "/TN",
                "GemLatch-EnsureReady",
                "/TR",
                &format!(
                    "\"{}\" ensure-ready --port {port} --cdp-port {cdp_port}",
                    exe.display()
                ),
            ]);
        } else {
            cmd.args(["/Delete", "/F", "/TN", "GemLatch-EnsureReady"]);
        }
        match cmd.output() {
            Ok(o) if o.status.success() => {
                println!("gemlatch daemon {verb}: ok (GemLatch-EnsureReady)");
                0
            }
            Ok(o) => {
                eprintln!(
                    "gemlatch daemon: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                );
                1
            }
            Err(e) => {
                eprintln!("gemlatch daemon: {e}");
                1
            }
        }
    }
    #[cfg(not(windows))]
    {
        let Some(home) = home_dir() else {
            eprintln!("gemlatch daemon: HOME unavailable");
            return 1;
        };
        #[cfg(target_os = "macos")]
        let (path, body) = (
            home.join("Library/LaunchAgents/dev.gemlatch.ensure-ready.plist"),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict><key>Label</key><string>dev.gemlatch.ensure-ready</string><key>ProgramArguments</key><array><string>{}</string><string>ensure-ready</string><string>--port</string><string>{port}</string><string>--cdp-port</string><string>{cdp_port}</string></array><key>RunAtLoad</key><true/></dict></plist>\n",
                exe.display()
            ),
        );
        #[cfg(not(target_os = "macos"))]
        let (path, body) = (
            home.join(".config/systemd/user/gemlatch-ensure-ready.service"),
            format!(
                "[Unit]\nDescription=GemLatch EnsureReady\n[Service]\nType=oneshot\nExecStart={} ensure-ready --port {port} --cdp-port {cdp_port}\n[Install]\nWantedBy=default.target\n",
                exe.display()
            ),
        );
        let res = if install {
            path.parent()
                .map(fs::create_dir_all)
                .transpose()
                .and_then(|_| fs::write(&path, body))
        } else {
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        };
        match res {
            Ok(()) => {
                println!("gemlatch daemon {verb}: {}", path.display());
                0
            }
            Err(e) => {
                eprintln!("gemlatch daemon: {e}");
                1
            }
        }
    }
}
pub async fn run_ensure_ready(opts: EnsureReadyOptions, json_format: bool) -> i32 {
    match ensure_delegate_ready(opts).await {
        Ok(r) => {
            if json_format {
                println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
            } else if r.actions.is_empty() {
                println!(
                    "Ready: gateway=127.0.0.1:{}, cdp=127.0.0.1:{} (all services already active).",
                    r.port, r.cdp_port
                );
            } else {
                println!(
                    "Ready: gateway=127.0.0.1:{}, cdp=127.0.0.1:{} (actions: {}).",
                    r.port,
                    r.cdp_port,
                    r.actions.join("; ")
                );
            }
            0
        }
        Err(e) => {
            if json_format {
                println!("{}", super::emit_error_json(&e));
            } else {
                eprintln!("gemlatch ensure-ready: {}", e.message);
            }
            e.kind.exit_code()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_tailscale_funnel_status, tailscale_cli_candidates};
    #[test]
    fn parses_tailscale_funnel_status_output() {
        let sample =
            "https://example-host.tailnet.ts.net (Funnel on)\n|-- / proxy http://127.0.0.1:18020\n";
        let p = parse_tailscale_funnel_status(sample, Some(18020));
        assert_eq!(p.host.as_deref(), Some("example-host.tailnet.ts.net"));
        assert!(
            p.funnel_on
                && p.port_matched
                && !parse_tailscale_funnel_status(sample, Some(1802)).port_matched
        );
        assert_eq!(
            tailscale_cli_candidates(true),
            &[
                "tailscale",
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale"
            ]
        );
        assert_eq!(tailscale_cli_candidates(false), &["tailscale"]);
    }
}
