#[cfg(test)]
mod mcp_tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use rmcp::{ServerHandler, model::*};
    use tempfile::{TempDir, tempdir};
    use tokio_util::sync::CancellationToken;

    use crate::guard::{ExecutionGuard, HARD_TIMEOUT_MS};
    use crate::sandbox::{ReadRootSpec, SandboxPath};
    use crate::task_bus::{
        FinalizeTaskRequest, SubmitTaskRequest, TaskBus, TaskStatus, TaskTemplate,
    };
    use crate::tools::{
        AgentTools, CodeSearchArgs, McpServer, PatchEdit, RollbackLastArgs, SafePatchArgs,
        ScopedExecArgs, ShellExecArgs, WorkspaceSnapshotArgs, acceptance_guard_timeout_ms,
        tool_definitions,
    };

    struct TestEnv {
        dir: TempDir,
        root: PathBuf,
        allowlist: PathBuf,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = tempdir().unwrap();
            let root = dir.path().join("root");
            fs::create_dir(&root).unwrap();
            let allowlist = dir.path().join("allowlist.toml");
            fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
            Self {
                dir,
                root,
                allowlist,
            }
        }
        fn core(&self) -> AgentTools {
            AgentTools::new(&self.root, &self.allowlist).unwrap()
        }
        fn server(&self) -> McpServer {
            McpServer::new(self.core(), ExecutionGuard::new())
        }
        fn server_with_shell(&self) -> McpServer {
            McpServer::new(self.core().with_shell_exec(true), ExecutionGuard::new())
        }
    }

    fn edit(path: &str, old: &str, new: &str) -> PatchEdit {
        PatchEdit {
            path: path.into(),
            old_str: old.into(),
            new_str: new.into(),
            expect: None,
            expected_sha256: None,
            create: false,
        }
    }
    fn create_edit(path: &str, new: &str) -> PatchEdit {
        PatchEdit {
            path: path.into(),
            old_str: String::new(),
            new_str: new.into(),
            expect: None,
            expected_sha256: None,
            create: true,
        }
    }

    #[tokio::test]
    async fn non_isolated_readonly_task_blocks_mutation_tools_but_keeps_reads_available() {
        let env = TestEnv::new();
        fs::write(env.root.join("note.txt"), "Inspect this read-only content").unwrap();
        let bus = std::sync::Arc::new(TaskBus::load(&env.root).unwrap());
        let core = env.core().with_shell_exec(true).with_task_bus(bus.clone());
        let cancel = CancellationToken::new();

        for (template, label) in [
            (TaskTemplate::Recon, "recon"),
            (TaskTemplate::Review, "review"),
        ] {
            let mut req: SubmitTaskRequest = serde_json::from_value(
                serde_json::json!({ "prompt": "Inspect only", "template": label }),
            )
            .unwrap();
            req.template = Some(template);
            let task = bus.submit_task(req).unwrap();
            assert!(core.check_mutation().is_err());

            let patch_err = core
                .safe_patch(
                    SafePatchArgs {
                        edits: vec![
                            edit("note.txt", "Inspect", "Mutated"),
                            create_edit("new.txt", "created"),
                        ],
                        verify: None,
                    },
                    cancel.clone(),
                )
                .await;
            assert!(patch_err.starts_with("[ERROR]"), "{patch_err}");
            assert_eq!(
                fs::read_to_string(env.root.join("note.txt")).unwrap(),
                "Inspect this read-only content"
            );
            assert!(!env.root.join("new.txt").exists());

            assert!(
                core.rollback_last(RollbackLastArgs::default())
                    .await
                    .starts_with("[ERROR]")
            );
            assert!(
                core.scoped_exec(
                    ScopedExecArgs {
                        preset: "cargo_check".into(),
                        args: None,
                        timeout_ms: None
                    },
                    cancel.clone()
                )
                .await
                .starts_with("[ERROR]")
            );

            let shell_err = core
                .shell_exec(
                    ShellExecArgs {
                        command: "echo should_not_run > ran.txt".into(),
                        subpath: None,
                        shell: None,
                        timeout_ms: None,
                    },
                    cancel.clone(),
                )
                .await;
            assert!(
                serde_json::from_str::<serde_json::Value>(&shell_err).unwrap()["error"].is_string(),
                "{shell_err}"
            );
            assert!(!env.root.join("ran.txt").exists());

            assert!(
                core.code_search(CodeSearchArgs {
                    pattern: "Inspect".into(),
                    subpath: None,
                    glob: None,
                    context: Some(0),
                    max_hits: Some(1),
                })
                .contains("Inspect")
            );

            bus.finalize_task(
                &task.task_id,
                FinalizeTaskRequest {
                    status: TaskStatus::Completed,
                    summary: None,
                    changed_files: vec![],
                    verification: None,
                    blockers: vec![],
                    questions: vec![],
                    risk_points: vec![],
                    abort_inflight: false,
                    approval_card: false,
                },
            )
            .unwrap();
        }
        let after = core
            .safe_patch(
                SafePatchArgs {
                    edits: vec![edit("note.txt", "Inspect", "Updated")],
                    verify: None,
                },
                cancel,
            )
            .await;
        assert!(after.starts_with("[SNAPSHOT]"), "{after}");
    }

    #[test]
    fn safe_mode_hides_shell_exec_and_full_mode_exposes_it() {
        let env = TestEnv::new();
        let safe = env.server();
        assert!(!safe.allow_shell_exec());
        let info = safe.get_info();
        assert_eq!(info.protocol_version, ProtocolVersion::V_2025_11_25);
        assert!(info.instructions.as_deref().unwrap().contains("safe mode"));
        assert_eq!(safe.supported_protocol_versions().len(), 2);
        let safe_defs = tool_definitions(false);
        assert_eq!(
            safe_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "code_search",
                "batch_read",
                "git_diff",
                "safe_patch",
                "scoped_exec",
                "rollback_last"
            ]
        );
        assert!(safe.get_tool("shell_exec").is_none());

        let full = env.server_with_shell();
        assert!(full.allow_shell_exec());
        assert!(
            full.get_info()
                .instructions
                .as_deref()
                .unwrap()
                .contains("full mode")
        );
        let full_defs = tool_definitions(true);
        assert_eq!(
            full_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "code_search",
                "batch_read",
                "git_diff",
                "safe_patch",
                "scoped_exec",
                "shell_exec",
                "rollback_last"
            ]
        );
        assert!(full.get_tool("shell_exec").is_some());
        for (i, tool) in full_defs.iter().enumerate() {
            let wire = serde_json::to_value(tool).unwrap();
            assert_eq!(wire["annotations"]["readOnlyHint"], i < 5);
            assert_eq!(wire["annotations"]["destructiveHint"], i >= 5);
            assert_eq!(wire["inputSchema"]["type"], "object");
            assert_eq!(wire["inputSchema"]["additionalProperties"], false);
        }
    }

    #[tokio::test]
    async fn safe_mode_rejects_direct_shell_exec_without_executing() {
        let env = TestEnv::new();
        let server = env.server();
        let err = server
            .guarded_call(
                CallToolRequestParams::new("shell_exec"),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::METHOD_NOT_FOUND);
        assert!(err.message.contains("shell_exec is disabled"), "{err:?}");
        assert_eq!(server.guard.cancel_all(), 0);
    }

    #[tokio::test]
    async fn abort_cancels_guarded_calls_and_cleans_registry() {
        let env = TestEnv::new();
        let server = env.server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let running = server.clone();
        let call = tokio::spawn(async move {
            running
                .guarded_call(
                    CallToolRequestParams::new("workspace_snapshot"),
                    CancellationToken::new(),
                )
                .await
        });
        while server.guard.cancel_all() == 0 {
            tokio::task::yield_now().await;
        }
        let out = serde_json::to_value(ServerResult::from(call.await.unwrap().unwrap())).unwrap();
        assert_eq!(out["isError"], true);
        assert!(
            out["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("cancelled")
        );
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[tokio::test]
    async fn dropped_handler_does_not_leak_guard_registration() {
        let env = TestEnv::new();
        let server = env.server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let running = server.clone();
        let call = tokio::spawn(async move {
            running
                .guarded_call(
                    CallToolRequestParams::new("workspace_snapshot"),
                    CancellationToken::new(),
                )
                .await
        });
        while server.next_call.load(Ordering::Relaxed) == 1 {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_mcp_call_can_run_longer_than_the_ordinary_twenty_second_guard() {
        let env = TestEnv::new();
        let server = env.server_with_shell();
        let mut req = CallToolRequestParams::new("shell_exec");
        req.arguments = Some(
            serde_json::from_value(serde_json::json!({
                "command": "Start-Sleep -Seconds 21; [Console]::Write('completed after 20s')",
                "timeout_ms": 60_000,
            }))
            .unwrap(),
        );
        let res = server
            .guarded_call(req, CancellationToken::new())
            .await
            .unwrap();
        let wire = serde_json::to_value(ServerResult::from(res)).unwrap();
        assert_ne!(wire["isError"], true, "{wire}");
        let body: serde_json::Value =
            serde_json::from_str(wire["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["timed_out"], false);
        assert_eq!(body["exit_code"], 0);
        assert!(
            body["stdout"]
                .as_str()
                .unwrap()
                .contains("completed after 20s")
        );
        assert_eq!(server.guard.cancel_all(), 0);
    }

    #[tokio::test]
    async fn queued_tool_really_times_out_at_twenty_seconds() {
        let env = TestEnv::new();
        let server = env.server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let start = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(25),
            server.guarded_call(
                CallToolRequestParams::new("workspace_snapshot"),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(HARD_TIMEOUT_MS));
        let wire = serde_json::to_value(ServerResult::from(out)).unwrap();
        assert_eq!(wire["isError"], true);
        assert!(
            wire["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("20000")
        );
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[test]
    fn acceptance_guard_timeout_scales_across_multiple_commands_up_to_one_hour() {
        assert_eq!(acceptance_guard_timeout_ms(180, 1), 210_000);
        assert_eq!(acceptance_guard_timeout_ms(300, 3), 930_000);
        assert_eq!(acceptance_guard_timeout_ms(600, 10), 3_600_000);
    }

    #[test]
    fn code_search_unrestricted_applies_relative_glob_outside_sandbox_root() {
        let env = TestEnv::new();
        let external = env.dir.path().join("external");
        fs::create_dir_all(external.join("nested")).unwrap();
        fs::write(
            external.join("nested/hit.rs"),
            "const TARGET_TOKEN: i32 = 42;\n",
        )
        .unwrap();
        fs::write(
            external.join("nested/skip.txt"),
            "const TARGET_TOKEN: i32 = 99;\n",
        )
        .unwrap();
        let core =
            AgentTools::new_with_options(&env.root, &env.allowlist, true, Vec::new()).unwrap();
        let out = core.code_search(CodeSearchArgs {
            pattern: "TARGET_TOKEN".into(),
            subpath: Some(external.to_string_lossy().into_owned()),
            glob: Some("*.rs".into()),
            context: Some(0),
            max_hits: Some(10),
        });
        assert!(out.contains("hit.rs"), "expected hit.rs in: {out}");
        assert!(!out.contains("skip.txt"), "unexpected skip.txt in: {out}");
    }

    #[tokio::test]
    async fn extra_read_roots_isolation_and_alias_rendering() {
        let env = TestEnv::new();
        let shots = env.dir.path().join("shots");
        fs::create_dir_all(&shots).unwrap();
        let core = AgentTools::new_with_read_options(
            &env.root,
            &env.allowlist,
            false,
            vec![env.allowlist.clone()],
            vec![ReadRootSpec {
                alias: Some("shots".into()),
                path: shots.clone(),
            }],
            false,
        )
        .unwrap();
        let mcp = McpServer::new(core, ExecutionGuard::new());
        let (cancel, c) = (CancellationToken::new(), mcp.core());
        let sb = SandboxPath::new(&env.root)
            .unwrap()
            .with_read_roots(vec![ReadRootSpec {
                alias: Some("shots".into()),
                path: shots.clone(),
            }])
            .unwrap();
        assert!(crate::shell::resolve_cwd_with_sandbox(&sb, Some("@shots")).is_err());
        assert!(
            c.safe_patch(
                SafePatchArgs {
                    edits: vec![create_edit("@shots/new.txt", "bad")],
                    verify: None
                },
                cancel
            )
            .await
            .starts_with("[ERROR]")
        );
        let raw_shots = shots.to_string_lossy().to_string();
        let snap = c.workspace_snapshot(WorkspaceSnapshotArgs::default()).await;
        assert!(
            snap.contains("@shots") && !snap.contains(&raw_shots),
            "{snap}"
        );
        let instr = mcp.get_info().instructions.unwrap();
        assert!(
            instr.contains("@shots") && !instr.contains(&raw_shots),
            "{instr}"
        );
    }
}
