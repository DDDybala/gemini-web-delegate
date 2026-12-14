use clap::Parser;
use gemlatch::{
    delegate::*,
    guard::ExecutionGuard,
    setup_agent::{SetupAgentOptions, run_setup_agent},
    tools::{AgentTools, McpServer, ToolOptions, tool_definitions_with_options},
};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

#[path = "main/auth.rs"]
mod auth;
#[path = "main/cli.rs"]
mod cli;
#[path = "main/mcp_stdio.rs"]
mod mcp_stdio;
#[path = "main/oauth.rs"]
mod oauth;
#[path = "main/server.rs"]
mod server;
#[cfg(test)]
#[path = "main/tests.rs"]
mod tests;

use auth::*;
use cli::*;
use server::*;

type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const KEY_LENGTH: usize = 43;
const MAX_MCP_BODY_BYTES: usize = 16 * 1024 * 1024;

async fn run(cli: Cli) -> AppResult<()> {
    let root = match cli.root {
        Some(p) if !p.as_os_str().is_empty() && p.is_dir() => p,
        None if cli.unrestricted_fs => std::env::current_dir()?,
        _ => return Err(io::Error::other("--root must be a non-empty existing directory").into()),
    };
    if !matches!(cli.host.as_str(), "127.0.0.1" | "localhost") {
        return Err(io::Error::other("--host must be exactly 127.0.0.1 or localhost").into());
    }
    let exe_dir = std::env::current_exe()?
        .parent()
        .ok_or_else(|| io::Error::other("executable has no parent directory"))?
        .to_path_buf();
    let allowlist = std::fs::canonicalize(
        cli.allowlist
            .unwrap_or_else(|| exe_dir.join("allowlist.toml")),
    )?;
    let key_file = std::path::absolute(cli.key_file.unwrap_or_else(|| exe_dir.join("secret.key")))?;
    let cli_read_roots = cli
        .read_roots
        .iter()
        .map(|r| parse_read_root_arg(r))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    let mut protected_paths = vec![allowlist.clone(), key_file.clone()];
    for b in [&allowlist, &key_file] {
        if let Some(p) = b.parent() {
            protected_paths.extend([p.join("current-mcp-url.txt"), p.join(".runtime")]);
        }
    }
    let tools = AgentTools::new_with_read_options(
        &root,
        &allowlist,
        cli.unrestricted_fs,
        protected_paths.clone(),
        cli_read_roots.clone(),
        cli.allow_broad_read_root,
    )?;
    let (unrestricted_fs, allow_shell_exec, enable_delegate, enable_async_jobs) = (
        tools.is_unrestricted(),
        tools.allow_shell_exec() || cli.enable_shell_exec,
        tools.enable_delegate() || cli.enable_delegate,
        tools.enable_async_jobs() || cli.enable_async_jobs || cli.oauth_dir.is_some(),
    );
    let tools = tools
        .with_shell_exec(allow_shell_exec)
        .with_async_jobs(enable_async_jobs)
        .with_delegate(enable_delegate)?;
    let tool_options = ToolOptions {
        allow_shell_exec,
        enable_delegate,
        enable_async_jobs,
    };
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, cli.port)).await?;
    let address = listener.local_addr()?;
    let key = load_key(&key_file, cli.rotate_key)?;
    let tools = tools.with_redaction(cli.no_redact, Some(key.as_str()))?;
    let runtime = enable_delegate
        .then(|| {
            gemlatch::runtime_state::RuntimeState::open(
                allowlist.parent().expect("allowlist parent"),
                address.port(),
            )
            .map(Arc::new)
        })
        .transpose()?;
    let tools = if let Some(rt) = &runtime {
        tools.with_global_task_store(rt.tasks_path())?
    } else {
        tools
    };
    let (shutdown, guard) = (CancellationToken::new(), ExecutionGuard::new());
    let shared = Arc::new(std::sync::RwLock::new(Arc::new(tools)));
    let root_path = shared.read().expect("tools").root().to_path_buf();
    let ws_lock = gemlatch::runtime_state::WorkspaceLock::acquire(&root_path)?;
    let manager = Arc::new(WorkspaceManager {
        workspace_lock: std::sync::Mutex::new(std::collections::HashMap::from([(
            root_path, ws_lock,
        )])),
        current: shared.clone(),
        switch_lock: tokio::sync::Mutex::new(()),
        in_process: std::sync::Mutex::new(std::collections::HashMap::new()),
        orchestrate_jobs: std::sync::Mutex::new(std::collections::HashMap::new()),
        allowlist_path: allowlist,
        key_file_path: key_file,
        allow_shell_exec,
        enable_delegate,
        unrestricted_fs,
        protected_paths,
        cli_read_roots,
        allow_broad_read_root: cli.allow_broad_read_root,
        no_redact: cli.no_redact,
        redaction_key: Some(key.as_str().to_owned()),
        runtime,
    });
    let server = McpServer::from_shared(shared, guard.clone(), tool_options);
    let async_jobs = server.async_jobs();
    manager.resume_managed_workspace().await?;
    manager.monitor_managed_tasks(guard.clone(), shutdown.clone());
    if enable_delegate {
        spawn_warm_tab_maintainer(shutdown.clone());
    }
    let oauth_pair = cli
        .oauth_dir
        .map(|conf_dir| -> AppResult<_> {
            let host = cli
                .public_host
                .or_else(|| std::env::var("MCP_PUBLIC_HOST").ok())
                .unwrap_or_else(|| "mcp.example.com".into());
            Ok((
                oauth::OAuthState::initialize(oauth::OAuthConfig::new(conf_dir, host.clone()))?,
                host,
            ))
        })
        .transpose()?;
    let router = app_with_oauth(
        server,
        manager,
        key,
        address.port(),
        shutdown.clone(),
        oauth_pair,
    );
    if unrestricted_fs {
        eprintln!(
            "WARNING: gemlatch --unrestricted-fs is ENABLED (allowlist.toml and secret.key remain protected)"
        );
    }
    eprintln!(
        "gemlatch listening on {address}; tools={}; shell_exec={}; delegate={}; fs_mode={}; stateless Streamable HTTP; private path redacted",
        tool_definitions_with_options(tool_options).len(),
        if allow_shell_exec {
            "enabled"
        } else {
            "disabled"
        },
        if enable_delegate {
            "enabled"
        } else {
            "disabled"
        },
        if unrestricted_fs {
            "unrestricted"
        } else {
            "sandbox"
        }
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        async_jobs.cancel_all();
        guard.cancel_all();
        shutdown.cancel();
    })
    .await?;
    Ok(())
}

fn spawn_warm_tab_maintainer(shutdown: CancellationToken) {
    if std::env::var("GEMLATCH_DISABLE_WARM_TAB")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return;
    }
    let cdp_port = std::env::var("GEMLATCH_CDP_PORT")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(9222);
    tokio::spawn(async move {
        let sel = gemlatch::gemini_dom::DomSelectors;
        tokio::select! { _ = shutdown.cancelled() => return, _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {} }
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(45));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! { _ = shutdown.cancelled() => break, _ = interval.tick() => { let _ = ensure_warm_blank_tab(cdp_port, &sel).await; } }
        }
    });
}

fn main() {
    gemlatch::process::augment_current_process_path();
    let cli = Cli::parse();
    let handle = std::thread::Builder::new()
        .name("gemlatch-main".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .expect("tokio runtime")
                .block_on(async_main(cli));
        })
        .expect("spawn main thread");
    if handle.join().is_err() {
        std::process::exit(1);
    }
}

fn normalize_non_empty(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn resolve_mcp_ui_mode(cli: Option<String>, env_val: Option<String>) -> Option<String> {
    match normalize_non_empty(cli.or(env_val)) {
        Some(m) if m.eq_ignore_ascii_case("none") || m.eq_ignore_ascii_case("auto") => None,
        Some(m) => Some(m),
        None => Some("task".into()),
    }
}

async fn async_main(cli: Cli) {
    let fmt = |f| match f {
        CliFormat::Json => OutputFormat::Json,
        CliFormat::Markdown => OutputFormat::Markdown,
    };
    let code = match cli.command {
        Some(Commands::Wait {
            task_id,
            port,
            timeout,
            format,
        }) => run_wait(port, &task_id, timeout, fmt(format)).await,
        Some(Commands::Delegate(args)) => {
            let a = *args;
            let format = fmt(a.format);
            let prompt = match resolve_prompt(a.task_file, a.prompt) {
                Ok(p) => p,
                Err(e) => {
                    let err = DelegateError::new(DelegateErrorKind::LocalError, e.to_string());
                    eprintln!("gemlatch delegate: {}", err.message);
                    if format == OutputFormat::Json {
                        println!("{}", emit_error_json(&err));
                    }
                    std::process::exit(1);
                }
            };
            let web_model_candidates = if !a.web_models.is_empty() {
                parse_web_model_candidates(&a.web_models)
            } else if let Ok(v) = std::env::var("GEMLATCH_WEB_MODEL") {
                parse_web_model_candidates(&[v])
            } else {
                Vec::new()
            };
            if a.isolate {
                eprintln!(
                    "gemlatch isolate: the checkout uses {}; it excludes uncommitted workspace changes.",
                    a.base_ref.as_deref().unwrap_or("HEAD")
                );
            }
            let managed =
                (a.isolate || a.detach).then(|| gemlatch::runtime_state::ManagedTaskRequest {
                    isolate: a.isolate,
                    base_ref: a.base_ref,
                    export_patch_only: a.export_patch_only,
                    share_cargo_target: a.share_cargo_target,
                    auto_merge: false,
                    timeout_sec: a.timeout_sec.saturating_add(60),
                    worker_pid: (!a.detach).then(std::process::id),
                });
            Box::pin(run_delegate(DelegateOptions {
                constraints: a.constraints,
                acceptance_criteria: a.acceptance_criteria,
                acceptance_commands: a.acceptance_commands,
                acceptance_cwd: a.acceptance_cwd,
                acceptance_timeout_sec: a.acceptance_timeout_sec,
                max_acceptance_retries: a.max_acceptance_retries,
                template: a.template,
                context_files: a.context_files,
                attachments: a.attachments,
                attach_any: a.attach_any,
                review_feedback: a.review_feedback,
                mention: a.mention.or_else(|| std::env::var("GEMLATCH_MENTION").ok()),
                ui_mode: normalize_non_empty(
                    a.ui_mode.or_else(|| std::env::var("GEMLATCH_UI_MODE").ok()),
                ),
                web_model_candidates,
                thinking_tier: a
                    .thinking
                    .or_else(|| std::env::var("GEMLATCH_THINKING").ok()),
                auto_approve_safe_tools: a.auto_approve_safe_tools,
                use_pool: !a.no_pool,
                continue_chat: a.continue_chat,
                force: a.force,
                timeout_sec: a.timeout_sec,
                approval_timeout_sec: a.approval_timeout_sec,
                nudge_once: !a.no_nudge,
                allow_text_sentinel: a.allow_text_sentinel,
                format,
                selectors_path: a.selectors,
                workspace: a.workspace,
                report_path: a.report_path,
                max_stdout_bytes: a.max_stdout_bytes,
                managed,
                detach: a.detach,
                auto_bootstrap: a.auto_bootstrap
                    || std::env::var("GEMLATCH_AUTO_BOOTSTRAP")
                        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
                allowed_write_globs: a.allowed_write_globs,
                forbidden_paths: a.forbidden_paths,
                ..DelegateOptions::base(prompt, a.port, a.cdp_port)
            }))
            .await
        }
        Some(Commands::Workspace { action }) => match action {
            WorkspaceAction::Get { port } => run_workspace_get(port).await,
            WorkspaceAction::Set { path, port } => run_workspace_set(port, &path).await,
        },
        Some(Commands::Doctor(a)) => {
            Box::pin(run_doctor(DoctorOptions {
                port: a.port,
                cdp_port: a.cdp_port,
                selectors_path: a.selectors,
                format: match a.format {
                    DoctorCliFormat::Text => DoctorFormat::Text,
                    DoctorCliFormat::Json => DoctorFormat::Json,
                },
                skip_cdp: a.skip_cdp,
                oauth_dir: a.oauth_dir,
                public_host: a.public_host,
                fix: a.fix,
            }))
            .await
        }
        Some(Commands::EnsureReady(a)) => {
            Box::pin(run_ensure_ready(
                EnsureReadyOptions {
                    port: a.port,
                    cdp_port: a.cdp_port,
                    workspace: a.workspace,
                    public_host: a.public_host,
                    force_restart_stale: true,
                },
                matches!(a.format, DoctorCliFormat::Json),
            ))
            .await
        }
        Some(Commands::McpStdio(a)) => {
            mcp_stdio::run_mcp_stdio(mcp_stdio::McpStdioConfig {
                port: a.port,
                cdp_port: a.cdp_port,
                mention: a.mention,
                ui_mode: resolve_mcp_ui_mode(a.ui_mode, std::env::var("GEMLATCH_UI_MODE").ok()),
                web_models: parse_web_model_candidates(&a.web_models),
                thinking: a.thinking,
                auto_approve_safe_tools: a.auto_approve_safe_tools,
            })
            .await
        }
        Some(Commands::SetupAgent(a)) => run_setup_agent(SetupAgentOptions {
            agent: a.agent,
            port: a.port,
            cdp_port: a.cdp_port,
            mention: a.mention,
            ui_mode: normalize_non_empty(a.ui_mode),
            web_model: a.web_model,
            thinking: a.thinking,
            dry_run: a.dry_run,
            sync_rules: a.sync_rules,
        }),
        Some(Commands::Daemon { action }) => match action {
            DaemonAction::Install { port, cdp_port } => run_daemon_command(true, port, cdp_port),
            DaemonAction::Uninstall { port, cdp_port } => run_daemon_command(false, port, cdp_port),
        },
        Some(Commands::Task { action }) => match action {
            TaskAction::ProbeCdp {
                cdp_port,
                selectors,
            } => run_probe_cdp(cdp_port, selectors.as_deref()).await,
            TaskAction::Status { port, task_id } => run_task_status(port, task_id.as_deref()).await,
            TaskAction::Cancel {
                port,
                task_id,
                abort_inflight,
            } => run_task_cancel(port, &task_id, abort_inflight).await,
            TaskAction::Submit {
                port,
                task_file,
                prompt,
                constraints,
                acceptance_commands,
                acceptance_criteria,
                acceptance_cwd,
                acceptance_timeout_sec,
                max_acceptance_retries,
                template,
                context_files,
                review_feedback,
                force,
            } => match resolve_prompt(task_file, prompt) {
                Ok(prompt) => {
                    run_task_submit(
                        port,
                        TaskSubmitOptions {
                            prompt,
                            constraints,
                            acceptance_criteria,
                            acceptance_commands,
                            acceptance_cwd,
                            acceptance_timeout_sec,
                            max_acceptance_retries,
                            template,
                            context_files,
                            review_feedback,
                            force,
                        },
                    )
                    .await
                }
                Err(e) => {
                    eprintln!("gemlatch task submit: {e}");
                    1
                }
            },
        },
        None => match run(cli).await {
            Ok(()) => return,
            Err(e) => {
                eprintln!("gemlatch: {e}");
                1
            }
        },
    };
    std::process::exit(code);
}
