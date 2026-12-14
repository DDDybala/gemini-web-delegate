use gemlatch::{
    delegate::{
        CrossReviewConfig, DelegateError, DelegateErrorKind, DelegateOptions, EnsureReadyOptions,
        bound_report_value, delegate_to_value, ensure_delegate_ready,
        orchestrate::{OrchestrateRequest, SubtaskSpec, plan_subtask_waves},
        parse_web_model_candidates,
        pool::ConvPool,
        wait_for_report,
    },
    guard::truncate_utf8,
    local_http::{get_json, post_json},
    process::apply_hidden_windows_flags_tokio,
    runtime_state::ManagedTaskRequest,
    task_bus::TaskTemplate,
};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    task::JoinSet,
};

const PROTOCOL_VERSION: &str = "2024-11-05";
const COMPACT_WRITE_MAX_BYTES: usize = 2048;
const COMPACT_READONLY_MAX_BYTES: usize = 6144;
const PROGRESS_INTERVAL_SEC: u64 = 15;
const DEFAULT_MCP_SYNC_WAIT_SEC: u64 = 120;
const MAX_MCP_SYNC_WAIT_SEC: u64 = 150;
const DEFAULT_READONLY_TIMEOUT_SEC: u64 = 240;

type NotificationSink = Arc<dyn Fn(Value) + Send + Sync>;
struct ProgressGuard(tokio::task::JoinHandle<()>);
impl Drop for ProgressGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone, Debug)]
pub(super) struct McpStdioConfig {
    pub(super) port: u16,
    pub(super) cdp_port: u16,
    pub(super) mention: String,
    pub(super) ui_mode: Option<String>,
    pub(super) web_models: Vec<String>,
    pub(super) thinking: String,
    pub(super) auto_approve_safe_tools: bool,
}

fn tool_definitions() -> Value {
    let s = json!({"type": "string"});
    let sa = json!({"type": "array", "items": {"type": "string"}});
    let b = json!({"type": "boolean"});
    json!([
        {"name": "agy_run", "description": "Delegate coding, recon, review, or test task to Gemini Web.", "inputSchema": {
            "type": "object", "required": ["dir"], "properties": {
                "dir": s, "prompt": s, "mode": {"type": "string", "enum": ["auto", "build", "recon", "review", "test", "followup"]},
                "files": sa, "verify": sa, "review": b, "detach": b, "options": {"type": "object"},
                "subtasks": {"type": "array", "items": {"type": "object", "required": ["prompt"], "properties": {
                    "id": s, "prompt": s, "mode": s, "files": sa, "verify": sa, "depends_on": sa, "review": b
                }}}
            }
        }},
        {"name": "agy_job", "description": "Check status, wait for completion, or cancel a delegated job.", "inputSchema": {
            "type": "object", "properties": {"id": s, "action": {"type": "string", "enum": ["status", "wait", "cancel"]}, "timeout_sec": {"type": "integer"}}
        }}
    ])
}

pub(super) async fn run_mcp_stdio(cfg: McpStdioConfig) -> i32 {
    let (cfg, out_lock, mut lines, mut inflight) = (
        Arc::new(cfg),
        Arc::new(Mutex::new(())),
        BufReader::new(tokio::io::stdin()).lines(),
        JoinSet::new(),
    );
    while let Ok(Some(line)) = lines.next_line().await {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(t) else {
            write_line(
                &out_lock,
                &json!({"jsonrpc": "2.0", "id": Value::Null, "error": {"code": -32700, "message": "Parse error"}}),
            );
            continue;
        };
        let (cfg, out_lock) = (cfg.clone(), out_lock.clone());
        let sink: NotificationSink = {
            let l = out_lock.clone();
            Arc::new(move |v| write_line(&l, &v))
        };
        inflight.spawn(async move {
            if let Some(resp) = handle_request(cfg, req, sink).await {
                write_line(&out_lock, &resp);
            }
        });
        while inflight.try_join_next().is_some() {}
    }
    while inflight.join_next().await.is_some() {}
    0
}

fn write_line(out_lock: &Mutex<()>, val: &Value) {
    let s = serde_json::to_string(val).unwrap_or_else(|_| "{}".into());
    let _g = out_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{s}");
    let _ = out.flush();
}

fn spawn_progress_ticker(
    token: Option<Value>,
    sink: NotificationSink,
    interval: Duration,
    label: String,
) -> Option<ProgressGuard> {
    let token = token?;
    Some(ProgressGuard(tokio::spawn(async move {
        let (started, mut ticker, mut ticks) = (
            std::time::Instant::now(),
            tokio::time::interval(interval),
            0u64,
        );
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            ticks = ticks.saturating_add(1);
            let secs = started.elapsed().as_secs();
            sink(
                json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": token, "progress": secs.max(ticks), "message": format!("{label} running ({secs}s)")}}),
            );
        }
    })))
}

async fn handle_request(
    cfg: Arc<McpStdioConfig>,
    req: Value,
    sink: NotificationSink,
) -> Option<Value> {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let id = req.get("id").cloned()?;
    if method == "notifications/initialized" {
        return None;
    }
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    let ok = |res| Some(json!({"jsonrpc": "2.0", "id": id, "result": res}));
    let err = |msg: String| {
        Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": msg}}))
    };
    match method {
        "initialize" => {
            let ver = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-11-25"))
                .unwrap_or(PROTOCOL_VERSION);
            ok(
                json!({"protocolVersion": ver, "capabilities": {"tools": {}}, "serverInfo": {"name": "gemlatch", "version": env!("CARGO_PKG_VERSION")}}),
            )
        }
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({"tools": tool_definitions()})),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let tok = params
                .pointer("/_meta/progressToken")
                .filter(|v| v.is_string() || v.is_number())
                .cloned();
            let _guard = matches!(
                name,
                "agy_run" | "agy_job" | "dispatch" | "followup" | "wait"
            )
            .then(|| {
                spawn_progress_ticker(
                    tok,
                    sink,
                    Duration::from_secs(PROGRESS_INTERVAL_SEC),
                    name.to_owned(),
                )
            })
            .flatten();
            let res = match name {
                "agy_run" | "dispatch" => call_run(cfg, args, false).await,
                "followup" => call_run(cfg, args, true).await,
                "agy_job" => call_job(cfg, args, None).await,
                "wait" => call_job(cfg, args, Some("wait")).await,
                "status" => call_job(cfg, args, Some("status")).await,
                _ => return err(format!("Unknown tool: {name}")),
            };
            ok(res)
        }
        _ => err(format!("Method not found: {method}")),
    }
}

fn arg<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| {
        args.get(*k)
            .or_else(|| args.get("options").and_then(|o| o.get(*k)))
            .or_else(|| args.get("advanced").and_then(|o| o.get(*k)))
    })
}
fn str_vec(args: &Value, keys: &[&str]) -> Vec<String> {
    arg(args, keys)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}
fn bool_arg(args: &Value, keys: &[&str]) -> Option<bool> {
    arg(args, keys).and_then(Value::as_bool)
}

fn infer_template(
    mode: Option<&str>,
    prompt: &str,
    has_files: bool,
) -> (bool, Option<TaskTemplate>) {
    match mode.map(str::trim) {
        Some("followup") => (true, None),
        Some("recon") => (false, Some(TaskTemplate::Recon)),
        Some("review") => (false, Some(TaskTemplate::Review)),
        Some("test") => (false, Some(TaskTemplate::Test)),
        Some("build") => (false, Some(TaskTemplate::Build)),
        Some("recon_build" | "recon-build") => (false, Some(TaskTemplate::ReconBuild)),
        _ => {
            let p = prompt.to_ascii_lowercase();
            let has = |ws: &[&str]| ws.iter().any(|w| p.contains(w));
            let write = has(&[
                "fix",
                "implement",
                "add ",
                "edit",
                "update",
                "refactor",
                "write",
                "create",
                "delete",
                "remove",
                "migrate",
                "修改",
                "修复",
                "实现",
                "新增",
                "重构",
                "删除",
                "编写",
                "优化",
            ]);
            if !write && has(&["review", "audit", "审查", "评审", "审计"]) {
                (false, Some(TaskTemplate::Review))
            } else if !write
                && has(&[
                    "explain",
                    "find",
                    "locate",
                    "analyze",
                    "inspect",
                    "read",
                    "summarize",
                    "分析",
                    "排查",
                    "解释",
                    "定位",
                    "只读",
                    "调研",
                ])
            {
                (false, Some(TaskTemplate::Recon))
            } else {
                (
                    false,
                    Some(if has_files {
                        TaskTemplate::Build
                    } else {
                        TaskTemplate::ReconBuild
                    }),
                )
            }
        }
    }
}

fn detect_default_verify(ws: &Path) -> Vec<String> {
    if ws.join("Cargo.toml").is_file() {
        return vec!["cargo check --tests".into()];
    }
    if ws.join("go.mod").is_file() {
        return vec!["go test ./...".into()];
    }
    if ws.join("pyproject.toml").is_file() || ws.join("pytest.ini").is_file() {
        return vec!["pytest -q".into()];
    }
    if std::fs::read_to_string(ws.join("package.json"))
        .ok()
        .and_then(|r| serde_json::from_str::<Value>(&r).ok())
        .and_then(|v| {
            v.pointer("/scripts/test")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .is_some_and(|t| !t.trim().is_empty() && !t.contains("no test specified"))
    {
        return vec!["npm test".into()];
    }
    Vec::new()
}

async fn is_clean_git_repo(dir: PathBuf) -> bool {
    let mut cmd = tokio::process::Command::new("git");
    apply_hidden_windows_flags_tokio(&mut cmd).args([
        "-C",
        &dir.display().to_string(),
        "status",
        "--porcelain",
        "-b",
        "--",
        ".",
        ":!.gemlatch",
        ":!.mcp-trash",
    ]);
    let Ok(out) = cmd.output().await else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    lines.next().is_some_and(|b| {
        b.starts_with("## ")
            && !b.starts_with("## No commits yet")
            && !b.starts_with("## Initial commit on")
    }) && lines.next().is_none()
}

async fn ensure_fresh_ready(cfg: &McpStdioConfig, ws: &Path) -> Result<(), DelegateError> {
    let stale_idle = get_json::<Value>(cfg.port, "/health", Duration::from_millis(250))
        .await
        .ok()
        .is_some_and(|h| {
            h.get("version").and_then(Value::as_str) != Some(env!("CARGO_PKG_VERSION"))
                && h.get("active_task_id").is_none_or(Value::is_null)
                && h.get("in_flight_calls")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    == 0
        });
    ensure_delegate_ready(EnsureReadyOptions {
        port: cfg.port,
        cdp_port: cfg.cdp_port,
        workspace: Some(ws.to_path_buf()),
        public_host: None,
        force_restart_stale: stale_idle,
    })
    .await
    .map(|_| ())
}

fn parse_review(args: &Value) -> CrossReviewConfig {
    let rv = arg(args, &["review", "cross_review"]);
    CrossReviewConfig {
        enabled: rv
            .and_then(|v| {
                v.as_bool()
                    .or_else(|| v.get("enabled").and_then(Value::as_bool))
            })
            .unwrap_or(false),
        fail_on_blocker: rv
            .and_then(|v| v.get("fail_on_blocker").and_then(Value::as_bool))
            .or_else(|| bool_arg(args, &["fail_on_review_blocker"]))
            .unwrap_or(true),
        max_fix_rounds: rv
            .and_then(|v| v.get("max_fix_rounds").and_then(Value::as_u64))
            .or_else(|| arg(args, &["max_review_fix_rounds"]).and_then(Value::as_u64))
            .unwrap_or(1)
            .min(3) as u32,
    }
}

fn parse_subtasks(args: &Value) -> Result<Vec<SubtaskSpec>, String> {
    let arr = args
        .get("subtasks")
        .and_then(Value::as_array)
        .ok_or("subtasks must be an array")?;
    let specs: Vec<_> = arr
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let prompt = it
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("subtasks[{i}] missing non-empty prompt"))?
                .to_owned();
            let id = it
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or_else(|| format!("sub_{}", i + 1), str::to_owned);
            let files = str_vec(it, &["files", "context_files"]);
            let mode = it
                .get("mode")
                .or_else(|| it.get("template"))
                .and_then(Value::as_str);
            Ok::<_, String>(SubtaskSpec {
                id,
                prompt: prompt.clone(),
                template: mode.map(|m| {
                    infer_template(Some(m), &prompt, !files.is_empty())
                        .1
                        .unwrap_or(TaskTemplate::Build)
                }),
                context_files: files,
                acceptance: str_vec(it, &["verify", "acceptance"]),
                allow_write: str_vec(it, &["allow_write"]),
                forbid_write: str_vec(it, &["forbid_write"]),
                depends_on: str_vec(it, &["depends_on"]),
                cross_review: it
                    .get("review")
                    .or_else(|| it.get("cross_review"))
                    .and_then(Value::as_bool),
            })
        })
        .collect::<Result<_, _>>()?;
    plan_subtask_waves(&specs)?;
    Ok(specs)
}

fn build_opts(
    cfg: &McpStdioConfig,
    ws: PathBuf,
    args: &Value,
    is_followup: bool,
    template: Option<TaskTemplate>,
    prompt: String,
    clean_repo: bool,
) -> DelegateOptions {
    let (files, ro) = (
        str_vec(args, &["files", "context_files"]),
        template.is_some_and(TaskTemplate::is_read_only),
    );
    let acceptance_commands = match arg(args, &["verify", "acceptance"]) {
        Some(Value::Array(a)) if a.len() == 1 && a[0].as_str() == Some("auto") => {
            detect_default_verify(&ws)
        }
        Some(Value::Array(_)) => str_vec(args, &["verify", "acceptance"]),
        Some(Value::String(s)) if s == "auto" => detect_default_verify(&ws),
        None if !is_followup && !ro => detect_default_verify(&ws),
        _ => Vec::new(),
    };
    let isolate = !is_followup && bool_arg(args, &["isolate"]).unwrap_or(!ro && clean_repo);
    let auto_merge =
        isolate && bool_arg(args, &["auto_merge"]).unwrap_or(!acceptance_commands.is_empty());
    let default_timeout = if ro {
        DEFAULT_READONLY_TIMEOUT_SEC
    } else {
        600
    };
    let mut timeout_sec = arg(args, &["timeout_sec"])
        .and_then(Value::as_u64)
        .unwrap_or(default_timeout)
        .clamp(10, 3600);
    if is_followup {
        timeout_sec = timeout_sec.min(MAX_MCP_SYNC_WAIT_SEC);
    }
    let full = arg(args, &["detail_level"])
        .and_then(Value::as_str)
        .is_some_and(|v| v.eq_ignore_ascii_case("full"));
    let max_stdout_bytes = if full {
        usize::MAX
    } else if ro {
        COMPACT_READONLY_MAX_BYTES
    } else {
        COMPACT_WRITE_MAX_BYTES
    };
    let web_models = arg(args, &["web_model"])
        .and_then(Value::as_str)
        .map(|s| parse_web_model_candidates(&[s.to_owned()]))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| cfg.web_models.clone());
    let ui_mode = match arg(args, &["ui_mode"])
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(m) if m.eq_ignore_ascii_case("none") || m.eq_ignore_ascii_case("auto") => None,
        Some(m) => Some(m.to_owned()),
        None => cfg.ui_mode.clone(),
    };
    DelegateOptions {
        acceptance_commands,
        acceptance_cwd: arg(args, &["acceptance_cwd"])
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        template,
        context_files: files,
        mention: Some(cfg.mention.clone()),
        ui_mode,
        web_model_candidates: web_models,
        thinking_tier: Some(
            arg(args, &["thinking"])
                .and_then(Value::as_str)
                .map_or_else(|| cfg.thinking.clone(), str::to_owned),
        ),
        auto_approve_safe_tools: cfg.auto_approve_safe_tools,
        use_pool: !is_followup && !bool_arg(args, &["no_pool"]).unwrap_or(false),
        continue_chat: is_followup,
        timeout_sec,
        allow_text_sentinel: true,
        workspace: Some(ws),
        max_stdout_bytes,
        allowed_write_globs: str_vec(args, &["allow_write"]),
        forbidden_paths: str_vec(args, &["forbid_write"]),
        managed: (!is_followup).then(|| ManagedTaskRequest {
            isolate,
            base_ref: None,
            export_patch_only: false,
            share_cargo_target: isolate && bool_arg(args, &["share_cargo_target"]).unwrap_or(true),
            auto_merge,
            timeout_sec: timeout_sec.saturating_add(60),
            worker_pid: None,
        }),
        detach: !is_followup && bool_arg(args, &["detach"]).unwrap_or(false),
        auto_bootstrap: true,
        ..DelegateOptions::base(prompt, cfg.port, cfg.cdp_port)
    }
}

fn compact_response(val: Value, read_only: bool, full: bool) -> Value {
    if full
        || val.get("batch").and_then(Value::as_bool) == Some(true)
        || val.get("status").and_then(Value::as_str) == Some("running")
    {
        return val;
    }
    let status = val.get("status").and_then(Value::as_str).unwrap_or("");
    let ok = matches!(status, "completed" | "completed_unreported")
        && val.get("exit_code").and_then(Value::as_i64).unwrap_or(0) == 0;
    let mut out = if !ok {
        json!({"ok": false, "status": status, "exit_code": val.get("exit_code").cloned().unwrap_or(json!(1)), "reason": val.get("exit_reason").or_else(|| val.get("reason")).cloned().unwrap_or_else(|| json!("failed")), "summary": truncate_utf8(val.get("summary").and_then(Value::as_str).unwrap_or(""), 512, "…")})
    } else {
        json!({"ok": true, "summary": truncate_utf8(val.get("summary").and_then(Value::as_str).unwrap_or(""), if read_only { 6000 } else { 220 }, "…")})
    };
    if !ok {
        for k in [
            "task_id",
            "blockers",
            "questions",
            "action_required",
            "retry_after_sec",
            "cross_review",
        ] {
            if let Some(v) = val
                .get(k)
                .filter(|v| !v.is_null() && !v.as_array().is_some_and(Vec::is_empty))
            {
                out[k] = v.clone();
            }
        }
    } else if !read_only {
        for (src, dst) in [
            ("changed_files", "files"),
            ("acceptance_passed", "verified"),
            ("merged", "merged"),
            ("merge_command", "merge_command"),
            ("cross_review", "cross_review"),
        ] {
            if let Some(v) = val.get(src).filter(|v| {
                !v.is_null()
                    && !v.as_array().is_some_and(Vec::is_empty)
                    && !v.as_str().is_some_and(str::is_empty)
            }) {
                out[dst] = v.clone();
            }
        }
    }
    out
}

fn resolve_sync_wait_sec(args: &Value, task_timeout_sec: u64) -> u64 {
    let env_default = std::env::var("GEMLATCH_MCP_SYNC_WAIT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MCP_SYNC_WAIT_SEC);
    arg(args, &["sync_wait_sec"])
        .and_then(Value::as_u64)
        .unwrap_or(env_default)
        .clamp(1, MAX_MCP_SYNC_WAIT_SEC)
        .min(task_timeout_sec.max(1))
}

fn auto_detached_response(
    id_key: &str,
    id: &str,
    waited_sec: u64,
    session_url: Option<&str>,
) -> Value {
    let mut out = json!({
        "ok": true,
        "status": "running",
        "detached": true,
        "auto_detached": true,
        id_key: id,
        "waited_sec": waited_sec,
        "next_action": format!("agy_job(action=\"wait\", id=\"{id}\", timeout_sec={DEFAULT_MCP_SYNC_WAIT_SEC})"),
        "summary": format!("Task is still running after {waited_sec}s; auto-switched to async to avoid the 3m MCP client timeout. Call agy_job(action=\"wait\", id=\"{id}\", timeout_sec={DEFAULT_MCP_SYNC_WAIT_SEC}) or agy_job(action=\"status\", id=\"{id}\")."),
    });
    if let Some(u) = session_url.filter(|s| !s.is_empty()) {
        out["session_url"] = json!(u);
    }
    out
}

async fn poll_orchestrate_job(port: u16, jid: &str, wait_sec: u64) -> Option<Value> {
    let dl = tokio::time::Instant::now() + Duration::from_secs(wait_sec.max(1));
    loop {
        if let Ok(job) =
            get_json::<Value>(port, &format!("/local/jobs/{jid}"), Duration::from_secs(3)).await
            && job.get("status").and_then(Value::as_str) != Some("running")
        {
            return Some(job);
        }
        let rem = dl.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return None;
        }
        tokio::time::sleep(rem.min(Duration::from_secs(1))).await;
    }
}

fn remaining_sync_wait(sync_wait: u64, started: tokio::time::Instant) -> u64 {
    sync_wait.saturating_sub(started.elapsed().as_secs())
}

async fn wait_task_bounded(
    port: u16,
    tid: &str,
    ro: bool,
    full: bool,
    wait_sec: u64,
    waited_total_sec: u64,
    session_url: Option<&str>,
) -> Value {
    if wait_sec == 0 {
        return tool_ok(auto_detached_response(
            "task_id",
            tid,
            waited_total_sec,
            session_url,
        ));
    }
    let max_b = (!full).then_some(if ro {
        COMPACT_READONLY_MAX_BYTES
    } else {
        COMPACT_WRITE_MAX_BYTES
    });
    match wait_for_report(port, tid, wait_sec).await {
        Ok(report) if report.exit_reason == "wait_timeout" => tool_ok(auto_detached_response(
            "task_id",
            tid,
            waited_total_sec,
            session_url,
        )),
        Ok(report) => tool_ok(compact_response(
            bound_report_value(&report, max_b),
            ro,
            full,
        )),
        Err(e) => tool_err_from_delegate(&e, Some(tid)),
    }
}

async fn run_orchestrate_bounded(
    port: u16,
    mut req: OrchestrateRequest,
    explicit_detach: bool,
    sync_wait: u64,
) -> Result<Value, DelegateError> {
    req.opts.detach = true;
    let started = post_json::<Value>(
        port,
        "/local/orchestrate",
        &serde_json::to_value(&req).unwrap_or_default(),
        Duration::from_secs(30),
    )
    .await
    .map_err(|e| DelegateError::new(DelegateErrorKind::GatewayUnreachable, e.to_string()))?;
    if explicit_detach {
        return Ok(started);
    }
    let Some(jid) = started
        .get("job_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(started);
    };
    match poll_orchestrate_job(port, jid, sync_wait).await {
        Some(job) if job.get("status").and_then(Value::as_str) == Some("completed") => {
            Ok(job.get("result").cloned().unwrap_or(job))
        }
        Some(job) => Ok(job),
        None => Ok(auto_detached_response("job_id", jid, sync_wait, None)),
    }
}

async fn call_run(cfg: Arc<McpStdioConfig>, args: Value, force_followup: bool) -> Value {
    let call_started = tokio::time::Instant::now();
    let Some(dir) = args
        .get("dir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return tool_err("missing required parameter: dir");
    };
    let ws = PathBuf::from(dir);
    if !ws.is_dir() {
        return tool_err(&format!("directory does not exist: {dir}"));
    }
    let (full, cr_cfg) = (
        arg(&args, &["detail_level"])
            .and_then(Value::as_str)
            .is_some_and(|v| v.eq_ignore_ascii_case("full")),
        parse_review(&args),
    );
    if !force_followup && args.get("subtasks").is_some() {
        let specs = match parse_subtasks(&args) {
            Ok(s) => s,
            Err(e) => return tool_err(&e),
        };
        let clean = arg(&args, &["isolate"]).is_none() && is_clean_git_repo(ws.clone()).await;
        let opts = build_opts(
            &cfg,
            ws.clone(),
            &args,
            false,
            Some(TaskTemplate::Build),
            "batch".into(),
            clean,
        );
        let explicit_detach = opts.detach;
        let sync_wait = resolve_sync_wait_sec(&args, opts.timeout_sec);
        if let Err(e) = ensure_fresh_ready(&cfg, &ws).await {
            return tool_err_from_delegate(&e, None);
        }
        let rem_wait = remaining_sync_wait(sync_wait, call_started);
        if !explicit_detach && rem_wait == 0 {
            let req = OrchestrateRequest {
                opts: DelegateOptions {
                    detach: true,
                    ..opts
                },
                cross_review: cr_cfg,
                subtasks: specs,
                max_parallel: arg(&args, &["max_parallel"])
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .clamp(1, 4) as usize,
            };
            return match run_orchestrate_bounded(cfg.port, req, true, 1).await {
                Ok(started) => match started.get("job_id").and_then(Value::as_str) {
                    Some(jid) => tool_ok(auto_detached_response(
                        "job_id",
                        jid,
                        call_started.elapsed().as_secs(),
                        None,
                    )),
                    None => tool_ok(started),
                },
                Err(e) => tool_err_from_delegate(&e, None),
            };
        }
        let req = OrchestrateRequest {
            opts,
            cross_review: cr_cfg,
            subtasks: specs,
            max_parallel: arg(&args, &["max_parallel"])
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .clamp(1, 4) as usize,
        };
        return match run_orchestrate_bounded(cfg.port, req, explicit_detach, rem_wait.max(1)).await
        {
            Ok(v) => tool_ok(v),
            Err(e) => tool_err_from_delegate(&e, None),
        };
    }
    let Some(prompt) = args
        .get("prompt")
        .or_else(|| args.get("text"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return tool_err("missing required parameter: prompt");
    };
    let mode_raw = if force_followup {
        Some("followup")
    } else {
        args.get("mode")
            .or_else(|| args.get("template"))
            .and_then(Value::as_str)
    };
    let (is_followup, template) = infer_template(
        mode_raw,
        &prompt,
        !str_vec(&args, &["files", "context_files"]).is_empty(),
    );
    let ro = template.is_some_and(TaskTemplate::is_read_only);
    let clean = !is_followup
        && !ro
        && arg(&args, &["isolate"]).is_none()
        && is_clean_git_repo(ws.clone()).await;
    let mut opts = build_opts(
        &cfg,
        ws.clone(),
        &args,
        is_followup,
        template,
        prompt,
        clean,
    );
    let explicit_detach = opts.detach;
    let sync_wait = resolve_sync_wait_sec(&args, opts.timeout_sec);
    if let Err(e) = ensure_fresh_ready(&cfg, &ws).await {
        return tool_err_from_delegate(&e, None);
    }
    if !is_followup && cr_cfg.enabled {
        let rem_wait = remaining_sync_wait(sync_wait, call_started);
        let req = OrchestrateRequest {
            opts,
            cross_review: cr_cfg,
            subtasks: Vec::new(),
            max_parallel: 1,
        };
        if !explicit_detach && rem_wait == 0 {
            return match run_orchestrate_bounded(cfg.port, req, true, 1).await {
                Ok(started) => match started.get("job_id").and_then(Value::as_str) {
                    Some(jid) => tool_ok(auto_detached_response(
                        "job_id",
                        jid,
                        call_started.elapsed().as_secs(),
                        None,
                    )),
                    None => tool_ok(compact_response(started, ro, full)),
                },
                Err(e) => tool_err_from_delegate(&e, None),
            };
        }
        return match run_orchestrate_bounded(cfg.port, req, explicit_detach, rem_wait.max(1)).await
        {
            Ok(v) => tool_ok(compact_response(v, ro, full)),
            Err(e) => tool_err_from_delegate(&e, None),
        };
    }
    if !explicit_detach {
        opts.detach = true;
        let started = match delegate_to_value(opts).await {
            Ok(v) => v,
            Err(e) => return tool_err_from_delegate(&e, None),
        };
        let Some(tid) = started
            .get("task_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return tool_ok(compact_response(started, ro, full));
        };
        let session_url = started.get("session_url").and_then(Value::as_str);
        let rem_wait = remaining_sync_wait(sync_wait, call_started);
        let waited_total = call_started.elapsed().as_secs().max(sync_wait);
        return wait_task_bounded(
            cfg.port,
            &tid,
            ro,
            full,
            rem_wait,
            waited_total,
            session_url,
        )
        .await;
    }
    match delegate_to_value(opts).await {
        Ok(v) => tool_ok(compact_response(v, ro, full)),
        Err(e) => tool_err_from_delegate(&e, None),
    }
}

async fn call_job(cfg: Arc<McpStdioConfig>, args: Value, fixed_action: Option<&str>) -> Value {
    let id = args
        .get("id")
        .or_else(|| args.get("task_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match fixed_action
        .or_else(|| args.get("action").and_then(Value::as_str))
        .unwrap_or(if id.is_some() { "wait" } else { "status" })
    {
        "cancel" => {
            let Some(tid) = id else {
                return tool_err("missing required parameter: id");
            };
            post_json::<Value>(
                cfg.port,
                &format!("/local/tasks/{tid}/cancel"),
                &json!({"abort_inflight": true}),
                Duration::from_secs(5),
            )
            .await
            .map_or_else(|e| tool_err(&format!("cancel failed: {e}")), tool_ok)
        }
        "wait" => {
            let call_started = tokio::time::Instant::now();
            let Some(tid) = id else {
                return tool_err("missing required parameter: id");
            };
            let timeout = args
                .get("timeout_sec")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_MCP_SYNC_WAIT_SEC)
                .clamp(1, MAX_MCP_SYNC_WAIT_SEC);
            let full = args
                .get("detail_level")
                .and_then(Value::as_str)
                .is_some_and(|v| v.eq_ignore_ascii_case("full"));
            if let Ok(job) = get_json::<Value>(
                cfg.port,
                &format!("/local/jobs/{tid}"),
                Duration::from_secs(2),
            )
            .await
            {
                if job.get("status").and_then(Value::as_str) != Some("running") {
                    return tool_ok(job);
                }
                return match poll_orchestrate_job(cfg.port, &tid, timeout).await {
                    Some(done) => tool_ok(done),
                    None => tool_ok(auto_detached_response("job_id", &tid, timeout, None)),
                };
            }
            let is_ro = get_json::<Value>(
                cfg.port,
                &format!("/local/tasks/{tid}"),
                Duration::from_secs(2),
            )
            .await
            .ok()
            .and_then(|v| {
                v.pointer("/task/template")
                    .and_then(Value::as_str)
                    .map(|t| matches!(t, "recon" | "review"))
            })
            .unwrap_or(false);
            let rem_wait = remaining_sync_wait(timeout, call_started);
            wait_task_bounded(cfg.port, &tid, is_ro, full, rem_wait, timeout, None).await
        }
        _ => {
            let path = id.as_ref().map_or_else(
                || "/local/tasks".to_owned(),
                |t| format!("/local/tasks/{t}"),
            );
            let tasks = get_json::<Value>(cfg.port, &path, Duration::from_secs(5))
                .await
                .unwrap_or_else(|e| json!({"error": e.to_string()}));
            let mut payload =
                json!({"tasks": if id.is_none() { slim_status(tasks) } else { tasks }});
            if args
                .get("include_pool")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let pool = tokio::task::spawn_blocking(|| {
                    ConvPool::open_default()
                        .reap_dead_leases()
                        .unwrap_or_default()
                })
                .await
                .unwrap_or_default();
                payload["conv_pool"] = serde_json::to_value(pool).unwrap_or_default();
            }
            tool_ok(payload)
        }
    }
}

fn slim_task(t: &Value) -> Value {
    let rep = t.get("report");
    let mut obj = json!({"task_id": t["task_id"], "status": t["status"], "template": t["template"], "updated_at": t["updated_at"], "changed_files_count": rep.and_then(|r| r.get("changed_files")).and_then(Value::as_array).map_or(0, Vec::len)});
    if let Some(s) = rep
        .and_then(|r| r.get("summary"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        obj["summary"] = json!(truncate_utf8(s, 200, "…"));
    }
    if let Some(p) = rep
        .and_then(|r| r.get("acceptance_passed"))
        .and_then(Value::as_bool)
    {
        obj["acceptance_passed"] = json!(p);
    }
    obj
}
fn slim_status(tasks: Value) -> Value {
    if tasks.get("error").is_some() {
        return tasks;
    }
    let recent: Vec<Value> = tasks
        .get("recent")
        .and_then(Value::as_array)
        .map(|a| a.iter().take(3).map(slim_task).collect())
        .or_else(|| tasks.pointer("/latest/task").map(|t| vec![slim_task(t)]))
        .unwrap_or_default();
    json!({"active_task_id": tasks["active_task_id"], "in_flight_calls": tasks.get("in_flight_calls").cloned().unwrap_or(json!(0)), "recent": recent})
}
fn tool_ok(val: Value) -> Value {
    json!({"content": [{"type": "text", "text": serde_json::to_string(&val).unwrap_or_default()}], "isError": false})
}
fn tool_err_from_delegate(err: &DelegateError, tid: Option<&str>) -> Value {
    let mut obj = json!({"ok": false, "exit_code": err.kind.exit_code(), "reason": err.kind.reason(), "detail": truncate_utf8(&err.message, 512, "…")});
    if let Some(r) = err.retry_after_sec {
        obj["retry_after_sec"] = json!(r);
    }
    if let Some(id) = tid {
        obj["task_id"] = json!(id);
    }
    json!({"content": [{"type": "text", "text": serde_json::to_string(&obj).unwrap_or_default()}], "isError": true})
}
fn tool_err(msg: &str) -> Value {
    tool_err_from_delegate(
        &DelegateError::new(DelegateErrorKind::LocalError, msg),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_cfg() -> Arc<McpStdioConfig> {
        Arc::new(McpStdioConfig {
            port: 3006,
            cdp_port: 9222,
            mention: "agy".into(),
            ui_mode: Some("task".into()),
            web_models: vec!["Neon".into()],
            thinking: "high".into(),
            auto_approve_safe_tools: true,
        })
    }
    #[tokio::test]
    async fn mcp_stdio_exposes_two_compact_tools_and_accepts_legacy_aliases() {
        let (cfg, noop): (_, NotificationSink) = (test_cfg(), Arc::new(|_| {}));
        let init = handle_request(cfg.clone(), json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}), noop.clone()).await.unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "gemlatch");
        let list = handle_request(
            cfg.clone(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            noop.clone(),
        )
        .await
        .unwrap();
        let names: Vec<_> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names, vec!["agy_run", "agy_job"]);
        assert!(
            serde_json::to_string(&list["result"]["tools"])
                .unwrap()
                .len()
                < 1800
        );
        // Legacy aliases `dispatch`/`followup`/`wait` route to handlers instead of MethodNotFound
        let disp = handle_request(cfg.clone(), json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"dispatch","arguments":{}}}), noop.clone()).await.unwrap();
        assert_eq!(disp["result"]["isError"], true);
        let wait = handle_request(cfg, json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"wait","arguments":{}}}), noop).await.unwrap();
        assert_eq!(wait["result"]["isError"], true);
    }
    #[test]
    fn auto_mode_auto_verify_compact_output_and_subtasks_work() {
        assert_eq!(
            infer_template(None, "分析 src/main.rs 的启动流程", false),
            (false, Some(TaskTemplate::Recon))
        );
        assert_eq!(
            infer_template(None, "审查 src/main.rs 的安全隐患", false),
            (false, Some(TaskTemplate::Review))
        );
        assert_eq!(
            infer_template(None, "修复 src/main.rs 的空指针问题", false),
            (false, Some(TaskTemplate::ReconBuild))
        );
        assert_eq!(
            infer_template(None, "修复 bug", true),
            (false, Some(TaskTemplate::Build))
        );
        assert_eq!(
            infer_template(Some("followup"), "继续", false),
            (true, None)
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        assert_eq!(
            detect_default_verify(dir.path()),
            vec!["cargo check --tests"]
        );
        let compact = compact_response(
            json!({"task_id": "t_1", "status": "completed", "exit_code": 0, "summary": "Fixed bug", "changed_files": ["src/a.rs"], "acceptance_passed": true, "merged": true, "git_diff_stat": "huge".repeat(200), "chat_url": "https://gemini.google.com/app/123"}),
            false,
            false,
        );
        let s = serde_json::to_string(&compact).unwrap();
        assert!(
            s.len() < 200
                && compact["ok"] == true
                && compact["verified"] == true
                && compact["merged"] == true
                && compact.get("chat_url").is_none()
        );
        let slim = slim_status(
            json!({"active_task_id": "t_1", "in_flight_calls": 1, "recent": [{"task_id": "t_1", "status": "running", "prompt": "secret_prompt", "acceptance_history": [1]}]}),
        );
        assert!(
            !serde_json::to_string(&slim)
                .unwrap()
                .contains("secret_prompt")
        );
        let specs = parse_subtasks(&json!({"subtasks": [{"id": "a", "prompt": "p1"}, {"id": "b", "prompt": "p2", "depends_on": ["a"]}]})).unwrap();
        assert_eq!(plan_subtask_waves(&specs).unwrap(), vec![vec![0], vec![1]]);
    }
    #[test]
    fn sync_wait_and_readonly_timeout_stay_under_mcp_client_hard_limit() {
        assert_eq!(
            resolve_sync_wait_sec(&json!({}), 600),
            DEFAULT_MCP_SYNC_WAIT_SEC
        );
        assert_eq!(
            resolve_sync_wait_sec(&json!({"options": {"sync_wait_sec": 300}}), 600),
            MAX_MCP_SYNC_WAIT_SEC
        );
        assert_eq!(resolve_sync_wait_sec(&json!({}), 45), 45);
        let cfg = test_cfg();
        let ro_opts = build_opts(
            &cfg,
            PathBuf::from("."),
            &json!({}),
            false,
            Some(TaskTemplate::Recon),
            "explain".into(),
            false,
        );
        assert_eq!(ro_opts.timeout_sec, DEFAULT_READONLY_TIMEOUT_SEC);
        assert_eq!(ro_opts.ui_mode.as_deref(), Some("task"));
        let chat_opts = build_opts(
            &cfg,
            PathBuf::from("."),
            &json!({"options": {"ui_mode": "chat"}}),
            false,
            Some(TaskTemplate::Recon),
            "explain".into(),
            false,
        );
        assert_eq!(chat_opts.ui_mode.as_deref(), Some("chat"));
        let auto_opts = build_opts(
            &cfg,
            PathBuf::from("."),
            &json!({"options": {"ui_mode": "none"}}),
            false,
            Some(TaskTemplate::Recon),
            "explain".into(),
            false,
        );
        assert_eq!(auto_opts.ui_mode, None);
        let fu_opts = build_opts(
            &cfg,
            PathBuf::from("."),
            &json!({}),
            true,
            None,
            "continue".into(),
            false,
        );
        assert!(fu_opts.timeout_sec <= MAX_MCP_SYNC_WAIT_SEC);
        let handoff = auto_detached_response(
            "task_id",
            "t_demo",
            120,
            Some("https://gemini.google.com/app/abc"),
        );
        assert_eq!(handoff["ok"], true);
        assert_eq!(handoff["status"], "running");
        assert_eq!(handoff["auto_detached"], true);
        assert_eq!(handoff["task_id"], "t_demo");
        assert!(handoff["next_action"].as_str().unwrap().contains("agy_job"));
    }
    #[tokio::test]
    async fn progress_ticker_emits_and_stops_on_drop() {
        let cap: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let c2 = cap.clone();
        let guard = spawn_progress_ticker(
            Some(json!("tok")),
            Arc::new(move |v| c2.lock().unwrap().push(v)),
            Duration::from_millis(20),
            "agy_run".into(),
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(75)).await;
        drop(guard);
        let n = cap.lock().unwrap().len();
        assert!(n >= 2 && cap.lock().unwrap()[0]["method"] == "notifications/progress");
        tokio::time::sleep(Duration::from_millis(45)).await;
        assert_eq!(cap.lock().unwrap().len(), n);
    }
}
