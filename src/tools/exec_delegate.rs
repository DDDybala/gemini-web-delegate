use super::{
    AgentTools, ToolResult, ToolText,
    args::{GetPendingTaskArgs, ReportTaskDoneArgs, ScopedExecArgs, ShellExecArgs},
    helpers::{check_cancel, json_with_count, problem, read_text, tail_utf8, walk},
    sha256_hex,
};
use crate::{
    redact::{PLACEHOLDER_PREFIX, TextKind, text_kind_for_command, text_kind_for_path},
    shell::Shell,
    state::CommandRecord,
    task_bus::{
        AcceptanceCommandResult, AcceptanceRecordInput, ReportStatus, ReportSubmission, TaskStatus,
        TaskTemplate, result_delimiters,
    },
};
use std::{collections::HashSet, path::Path, time::Instant};
use tokio_util::sync::CancellationToken;

const DELEGATE_DISABLED: &str = "[ERROR] delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true";

impl AgentTools {
    pub fn get_pending_task(&self, args: GetPendingTaskArgs) -> String {
        if !self.options.enable_delegate {
            return DELEGATE_DISABLED.to_owned();
        }
        self.json_response(self.get_pending_task_inner(args), Some(self.response_bytes))
    }
    pub(super) fn get_pending_task_inner(&self, args: GetPendingTaskArgs) -> ToolResult<String> {
        let bus = self
            .task_bus
            .as_ref()
            .ok_or_else(|| problem("delegate task bus is not enabled"))?;
        let Some(task) = bus.claim_pending_task(args.task_id.as_deref())? else {
            return Ok(
                serde_json::json!({"has_task": false, "message": "No pending delegated task."})
                    .to_string(),
            );
        };
        let read_only = task.template.is_some_and(TaskTemplate::is_read_only);
        let mut template_instructions = task.template.map(|t| t.instructions().to_owned());
        if let (Some(instr), Some(nonce)) = (&mut template_instructions, &task.nonce) {
            let (o, c) = result_delimiters(nonce);
            instr.push_str(&format!("\nWrap final answer on own lines with:\n{o}\n{c}"));
        }
        let acceptance_gate_notice = (!read_only && !task.acceptance_commands.is_empty()).then(|| "ACCEPTANCE GATE: report_task_done(status='completed') runs acceptance_commands server-side; failures keep task Running for fixes.".to_owned());
        let auto_specs = if task.context_files.is_empty() {
            self.auto_discover_context(&task.prompt)
        } else {
            Vec::new()
        };
        let specs: Vec<&str> = if task.context_files.is_empty() {
            auto_specs.iter().map(String::as_str).collect()
        } else {
            task.context_files.iter().map(String::as_str).collect()
        };
        let mut proto = vec![if read_only { "Read-only tools only; return result in final message." } else if !specs.is_empty() { "Context pre-inlined below; batch edits into minimal safe_patch calls and call report_task_done." } else { "Explore efficiently, batch edits into minimal safe_patch calls with verify, and call report_task_done." }.to_owned()];
        if let Some(i) = &template_instructions {
            proto.push(i.clone());
        }
        let mut payload = serde_json::json!({
            "has_task": true, "task_id": task.task_id, "mode": task.mode, "template": task.template, "template_instructions": template_instructions,
            "prompt": task.prompt, "constraints": task.constraints, "acceptance_criteria": task.acceptance_criteria, "acceptance_commands": task.acceptance_commands,
            "acceptance_cwd": task.acceptance_cwd, "acceptance_timeout_sec": task.acceptance_timeout_sec, "max_acceptance_retries": task.max_acceptance_retries,
            "acceptance_gate_notice": acceptance_gate_notice, "context_files": task.context_files, "allowed_write_globs": task.allowed_write_globs,
            "forbidden_paths": task.forbidden_paths, "isolation_branch": task.isolation_branch, "review_feedback": task.review_feedback, "base_head": task.base_head, "protocol_reminder": proto.join("\n"),
        });
        if let Some(nonce) = task.nonce {
            payload["nonce"] = nonce.into();
        }
        let mut count = task.prompt_redactions;
        for f in [
            "prompt",
            "constraints",
            "acceptance_criteria",
            "acceptance_cwd",
            "context_files",
            "review_feedback",
        ] {
            count += self.redactor.redact_value(&mut payload[f]);
        }
        if let Some(cmds) = payload["acceptance_commands"].as_array_mut() {
            for c in cmds {
                if let Some(raw) = c.as_str() {
                    let (s, h) = self
                        .redactor
                        .redact_counted(text_kind_for_command(raw), raw);
                    *c = s.into();
                    count += h;
                }
            }
        }
        let mut loaded = Vec::new();
        for file in specs.into_iter().take(12).filter(|f| f.len() <= 512) {
            if let Ok(spec) = parse_context_file_spec(file)
                && let Ok(res) = self.resolve_read_path(spec.path)
                && let Ok(text) = read_text(&res.path)
            {
                let sha: String = sha256_hex(text.as_bytes()).chars().take(12).collect();
                let (sliced, start, end, total) = slice_lines_1based(&text, spec.line_range);
                let (safe, hits) = self
                    .redactor
                    .redact_counted(text_kind_for_path(&res.path), &sliced);
                count += hits;
                loaded.push((
                    self.redactor.redact(TextKind::Source, &res.display_path),
                    sha,
                    safe,
                    start,
                    end,
                    total,
                ));
            }
        }
        let budgets = allocate_context_budgets(
            &loaded.iter().map(|i| i.2.len()).collect::<Vec<_>>(),
            self.response_bytes.min(64 * 1024) / 2,
        );
        let inline: Vec<_> = loaded.into_iter().zip(budgets).filter(|(i, b)| *b > 0 || i.2.is_empty()).map(|((p, sha, s, st, en, tot), b)| serde_json::json!({"path": p, "sha256": sha, "start_line": st, "end_line": en, "total_lines": tot, "text": crate::guard::truncate_utf8(&s, b, "\n[context truncated]")})).collect();
        if !inline.is_empty() {
            payload["context"] = inline.into();
        }
        if task.context_files.is_empty() {
            let mut b = walk(self.root(), &self.sandbox);
            b.max_depth(Some(3));
            let files: Vec<_> = b
                .build()
                .flatten()
                .filter(|e| e.depth() > 0 && e.file_type().is_some_and(|k| k.is_file()))
                .take(81)
                .map(|e| {
                    self.redactor
                        .redact(TextKind::Source, &self.relative(e.path()))
                })
                .collect();
            if !files.is_empty() && files.len() <= 80 {
                payload["workspace_files"] = files.into();
            }
        }
        Ok(json_with_count(payload, count))
    }

    fn auto_discover_context(&self, prompt: &str) -> Vec<String> {
        let (mut specs, mut kws, mut seen) = (Vec::new(), Vec::new(), HashSet::new());
        for raw in prompt.split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';'
                )
        }) {
            let tok = raw.trim_matches(|c: char| matches!(c, '.' | ':' | '*' | '<' | '>'));
            if tok.len() < 4 || tok.len() > 160 || !seen.insert(tok.to_owned()) {
                continue;
            }
            if tok.contains(['/', '\\', '.'])
                && parse_context_file_spec(tok).ok().is_some_and(|s| {
                    self.resolve_read_path(s.path)
                        .is_ok_and(|r| r.path.is_file())
                })
            {
                specs.push(tok.to_owned());
                continue;
            }
            if kws.len() < 6
                && tok.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && tok.chars().any(|c| c.is_ascii_alphabetic())
                && (tok.contains('_')
                    || tok.chars().any(|c| c.is_ascii_uppercase())
                    || tok.len() >= 7)
            {
                kws.push(tok.to_owned());
            }
        }
        if specs.len() >= 6 || kws.is_empty() {
            specs.truncate(6);
            return specs;
        }
        let mut scored: Vec<(usize, String)> = Vec::new();
        for entry in walk(self.root(), &self.sandbox)
            .build()
            .flatten()
            .filter(|e| e.file_type().is_some_and(|k| k.is_file()))
            .take(200)
        {
            let rel = self.relative(entry.path());
            if specs.contains(&rel) || !crate::symbols::supported(entry.path()) {
                continue;
            }
            let Ok(text) = self
                .resolve_read_path(&rel)
                .and_then(|r| read_text(&r.path))
            else {
                continue;
            };
            let (mut score, mut first_hit) = (0usize, None::<usize>);
            for (idx, line) in text.lines().enumerate() {
                for kw in &kws {
                    if line.contains(kw.as_str()) {
                        score += 1;
                        first_hit.get_or_insert(idx + 1);
                    }
                }
            }
            if score > 0 {
                scored.push((
                    score,
                    if text.len() > 8192
                        && let Some(h) = first_hit
                    {
                        format!("{rel}:{}-{}", h.saturating_sub(25).max(1), h + 55)
                    } else {
                        rel
                    },
                ));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        specs.extend(
            scored
                .into_iter()
                .take(6usize.saturating_sub(specs.len()))
                .map(|(_, s)| s),
        );
        specs
    }

    pub async fn report_task_done(
        &self,
        args: ReportTaskDoneArgs,
        cancel: CancellationToken,
    ) -> String {
        if !self.options.enable_delegate {
            return DELEGATE_DISABLED.to_owned();
        }
        self.json_response(
            self.report_task_done_inner(args, cancel).await,
            Some(super::MUTATION_RESPONSE_BYTES),
        )
    }
    pub(super) async fn report_task_done_inner(
        &self,
        args: ReportTaskDoneArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let bus = self
            .task_bus
            .as_ref()
            .ok_or_else(|| problem("delegate task bus is not enabled"))?;
        let task = bus.get_task(&args.task_id)?.task;
        let mut san = serde_json::json!({"summary": args.summary, "changed_files": args.changed_files, "verification": args.verification, "blockers": args.blockers, "questions": args.questions, "risk_points": args.risk_points});
        let mut redacted = self.redactor.redact_value(&mut san);
        let args = ReportTaskDoneArgs {
            task_id: args.task_id,
            status: args.status,
            summary: serde_json::from_value(san["summary"].take())?,
            changed_files: serde_json::from_value(san["changed_files"].take())?,
            verification: serde_json::from_value(san["verification"].take())?,
            blockers: serde_json::from_value(san["blockers"].take())?,
            questions: serde_json::from_value(san["questions"].take())?,
            risk_points: serde_json::from_value(san["risk_points"].take())?,
        };
        if task.template.is_some_and(TaskTemplate::is_read_only) {
            return Err(problem(
                "Use the final response format from get_pending_task for this read-only task.",
            ));
        }
        if args.status == ReportStatus::Completed {
            if task.status == TaskStatus::Completed {
                return Ok(serde_json::json!({"recorded": true, "task_id": task.task_id, "status": task.status}).to_string());
            }
            if task.status.is_terminal() {
                return Err(problem(format!(
                    "task {} is already finalized with status {:?}",
                    task.task_id, task.status
                )));
            }
            if !task.acceptance_commands.is_empty() {
                let _op = tokio::select! { _ = cancel.cancelled() => return Err(problem("execution was cancelled")), op = self.mutation.lock() => op };
                self.check_mutation()?;
                let cwd = task
                    .acceptance_cwd
                    .as_deref()
                    .map(|d| crate::shell::resolve_cwd_with_sandbox(&self.sandbox, Some(d)))
                    .transpose()?;
                let (timeout_ms, started, mut results) = (
                    task.acceptance_timeout_sec
                        .clamp(1, 600)
                        .saturating_mul(1000),
                    Instant::now(),
                    Vec::with_capacity(task.acceptance_commands.len()),
                );
                for cmd in &task.acceptance_commands {
                    check_cancel(&cancel, "execution was cancelled")?;
                    if cmd.contains(PLACEHOLDER_PREFIX) {
                        return Err(problem(
                            "acceptance command contains a redaction placeholder; submit a new task using environment references",
                        ));
                    }
                    let (r, h) = self
                        .run_acceptance_cmd(
                            cmd,
                            cwd.as_deref(),
                            task.acceptance_cwd.as_deref(),
                            timeout_ms,
                            cancel.clone(),
                        )
                        .await;
                    redacted += h;
                    results.push(r);
                }
                check_cancel(&cancel, "execution was cancelled")?;
                let (total_duration_ms, all_passed) = (
                    started.elapsed().as_millis() as u64,
                    results.iter().all(|r| r.passed),
                );
                let symbols = if all_passed {
                    let (s, h) = self
                        .task_symbols(task.base_head.as_deref(), cancel.clone())
                        .await;
                    redacted += h;
                    s
                } else {
                    None
                };
                let fail_info = (!all_passed).then(|| results.iter().filter(|r| !r.passed).map(|r| format!("- command: {}\n  exit_code: {:?}, timed_out: {}\n  output_tail:\n{}", r.command, r.exit_code, r.timed_out, r.output_tail)).collect::<Vec<_>>().join("\n"));
                let input = AcceptanceRecordInput {
                    total_duration_ms,
                    results,
                    summary: args.summary,
                    changed_files: args.changed_files,
                    verification: args.verification,
                    blockers: args.blockers,
                    questions: args.questions,
                    risk_points: args.risk_points,
                    symbol_summary: symbols,
                };
                if all_passed {
                    let rec = bus.record_acceptance_pass_and_complete(&args.task_id, input)?;
                    return Ok(json_with_count(
                        serde_json::json!({"recorded": true, "task_id": rec.task_id, "status": rec.status, "acceptance_passed": true, "acceptance_attempts": rec.acceptance_attempts, "isolation_branch": rec.isolation_branch, "symbol_summary": rec.report.as_ref().and_then(|r| r.symbol_summary.as_ref())}),
                        redacted,
                    ));
                }
                let (rec, exhausted, attempt) =
                    bus.record_acceptance_failure(&args.task_id, input)?;
                let details = fail_info.unwrap_or_default();
                let err = if exhausted {
                    format!(
                        "ACCEPTANCE GATE EXHAUSTED ({attempt}/{}):\n{details}",
                        rec.max_acceptance_retries
                    )
                } else {
                    format!(
                        "ACCEPTANCE GATE FAILED (attempt {attempt}/{}). Task is NOT completed yet (status remains Running). Please fix the failures below and call report_task_done(status=\"completed\") again:\n{details}",
                        rec.max_acceptance_retries
                    )
                };
                return Ok(json_with_count(
                    serde_json::json!({"recorded": false, "task_id": rec.task_id, "status": rec.status, "error": err}),
                    redacted,
                ));
            }
        }
        let symbols = if args.status == ReportStatus::Completed {
            let (s, h) = self.task_symbols(task.base_head.as_deref(), cancel).await;
            redacted += h;
            s
        } else {
            None
        };
        let rec = bus.report_task_done(
            &args.task_id,
            ReportSubmission {
                status: args.status,
                summary: args.summary,
                changed_files: args.changed_files,
                verification: args.verification,
                blockers: args.blockers,
                questions: args.questions,
                risk_points: args.risk_points,
                acceptance_passed: None,
                symbol_summary: symbols,
            },
        )?;
        Ok(json_with_count(
            serde_json::json!({"recorded": true, "task_id": rec.task_id, "status": rec.status, "isolation_branch": rec.isolation_branch, "symbol_summary": rec.report.as_ref().and_then(|r| r.symbol_summary.as_ref())}),
            redacted,
        ))
    }

    async fn run_acceptance_cmd(
        &self,
        cmd: &str,
        cwd: Option<&Path>,
        raw_cwd: Option<&str>,
        timeout_ms: u64,
        cancel: CancellationToken,
    ) -> (AcceptanceCommandResult, usize) {
        let (started, kind, mut hits) = (Instant::now(), text_kind_for_command(cmd), 0);
        let mut res = if let Some(spec) = cmd.strip_prefix("preset:") {
            let mut parts = spec.split_whitespace();
            let (name, args) = (
                parts.next().unwrap_or(""),
                parts.map(str::to_owned).collect::<Vec<_>>(),
            );
            if name.is_empty() {
                failed_acceptance(cmd, started, "empty preset name".into())
            } else {
                match self
                    .executor
                    .execute_with_override(name, &args, cwd, timeout_ms, cancel)
                    .await
                {
                    Ok(r) => {
                        hits += r.redacted;
                        AcceptanceCommandResult {
                            command: cmd.to_owned(),
                            passed: r.passed(),
                            exit_code: r.exit_code,
                            timed_out: r.status == crate::exec::ExecStatus::TimedOut,
                            duration_ms: r.elapsed_ms as u64,
                            output_tail: r.output,
                        }
                    }
                    Err(e) => failed_acceptance(cmd, started, e.to_string()),
                }
            }
        } else {
            match crate::shell::execute_configured(
                &self.sandbox,
                cmd,
                raw_cwd,
                Shell::platform_default(),
                (Some(timeout_ms), crate::shell::MAX_ACCEPTANCE_TIMEOUT_MS),
                cancel,
                self.cargo_target_dir.as_deref(),
            )
            .await
            {
                Ok(mut p) => {
                    hits += self.redactor.filter_process(kind, &mut p);
                    let mut out = p.stdout;
                    if !p.stderr.is_empty() {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        out.push_str(&p.stderr);
                    }
                    AcceptanceCommandResult {
                        command: cmd.to_owned(),
                        passed: !p.timed_out && !p.cancelled && p.exit_code == Some(0),
                        exit_code: p.exit_code,
                        timed_out: p.timed_out,
                        duration_ms: p.duration_ms,
                        output_tail: out,
                    }
                }
                Err(e) => failed_acceptance(cmd, started, e.to_string()),
            }
        };
        let ((sc, c1), (so, c2)) = (
            self.redactor.redact_counted(kind, &res.command),
            self.redactor.redact_counted(kind, &res.output_tail),
        );
        (res.command, res.output_tail) = (sc, tail_utf8(&so, 4096));
        (res, hits + c1 + c2)
    }
    async fn task_symbols(
        &self,
        base: Option<&str>,
        cancel: CancellationToken,
    ) -> (Option<String>, usize) {
        let (safe, redacted) = self.redactor.redact_counted(
            TextKind::Source,
            &crate::git_diff::summarize_task(&self.sandbox, base, cancel).await,
        );
        let safe = crate::guard::truncate_utf8(&safe, 4096, "\n[symbol summary limited]");
        ((!safe.is_empty()).then_some(safe), redacted)
    }
    pub async fn scoped_exec(&self, args: ScopedExecArgs, cancel: CancellationToken) -> String {
        self.bounded_mutation_text(self.scoped_exec_inner(args, cancel).await)
            .text
    }
    pub(super) async fn scoped_exec_inner(
        &self,
        args: ScopedExecArgs,
        cancel: CancellationToken,
    ) -> ToolResult<ToolText> {
        let _op = self.mutation.lock().await;
        self.check_mutation()?;
        let extra = args.args.as_deref().unwrap_or(&[]);
        self.executor.validate(&args.preset, extra)?;
        let (passed, text, redacted) = match self
            .executor
            .execute(&args.preset, extra, args.timeout_ms, cancel)
            .await
        {
            Ok(r) => (r.passed(), r.render(), r.redacted),
            Err(e) => {
                let (t, h) = self
                    .redactor
                    .redact_counted(TextKind::Output, &format!("[execution error] {e}"));
                (false, t, h)
            }
        };
        if args.preset == "cargo_check" {
            self.lock_ledger()?.record_check(passed, &text)?;
        }
        Ok(ToolText { text, redacted })
    }
    pub async fn shell_exec(&self, args: ShellExecArgs, cancel: CancellationToken) -> String {
        if !self.options.allow_shell_exec {
            return "[ERROR] shell_exec is disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true".to_owned();
        }
        self.json_response(self.shell_exec_inner(args, cancel).await, None)
    }
    pub(super) async fn shell_exec_inner(
        &self,
        args: ShellExecArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let _op = tokio::select! { _ = cancel.cancelled() => return Err(problem("execution was cancelled before starting")), op = self.mutation.lock() => op };
        self.check_mutation()?;
        let shell = args.shell.unwrap_or_else(Shell::platform_default);
        let shell_name = match shell {
            Shell::PowerShell => "powershell",
            Shell::Cmd => "cmd",
            Shell::Sh => "sh",
        };
        let mut result = crate::shell::execute_configured(
            &self.sandbox,
            &args.command,
            args.subpath.as_deref(),
            shell,
            (args.timeout_ms, crate::shell::MAX_TIMEOUT_MS),
            cancel,
            self.cargo_target_dir.as_deref(),
        )
        .await;
        let kind = text_kind_for_command(&args.command);
        let (command, mut hits) = self.redactor.redact_counted(kind, &args.command);
        if let Ok(r) = &mut result {
            hits += self.redactor.filter_process(kind, r);
        }
        let record = CommandRecord {
            command,
            subpath: self
                .redactor
                .redact(TextKind::Source, args.subpath.as_deref().unwrap_or(".")),
            shell: shell_name.into(),
            timestamp: String::new(),
            duration_ms: result.as_ref().map_or(0, |r| r.duration_ms),
            exit_code: result.as_ref().ok().and_then(|r| r.exit_code),
            timed_out: result.as_ref().is_ok_and(|r| r.timed_out),
            cancelled: result.as_ref().is_ok_and(|r| r.cancelled),
            error: result
                .as_ref()
                .err()
                .map(|e| self.redactor.redact(kind, &e.to_string())),
        };
        let ledger_error = self.lock_ledger()?.record_command(record).err();
        let mut value = match result {
            Ok(r) => serde_json::to_value(r)?,
            Err(e) => {
                let (err, c) = self.redactor.redact_counted(kind, &e.to_string());
                hits += c;
                serde_json::json!({"error": err})
            }
        };
        if let Some(e) = ledger_error {
            value["ledger_error"] = e.to_string().into();
        }
        Ok(json_with_count(value, hits))
    }
}

fn failed_acceptance(cmd: &str, started: Instant, output_tail: String) -> AcceptanceCommandResult {
    AcceptanceCommandResult {
        command: cmd.to_owned(),
        passed: false,
        exit_code: None,
        timed_out: false,
        duration_ms: started.elapsed().as_millis() as u64,
        output_tail,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContextFileSpec<'a> {
    pub(crate) path: &'a str,
    pub(crate) line_range: Option<(usize, usize)>,
}
pub(crate) fn parse_context_file_spec(raw: &str) -> Result<ContextFileSpec<'_>, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err("empty context file path".into());
    }
    if let Some((path, range)) = t.rsplit_once(':')
        && !path.is_empty()
        && let Some((s, e)) = range.split_once('-')
        && !s.is_empty()
        && !e.is_empty()
        && s.bytes().all(|b| b.is_ascii_digit())
        && e.bytes().all(|b| b.is_ascii_digit())
    {
        let (start, end) = (
            s.parse::<usize>()
                .map_err(|_| format!("invalid start line in {t}"))?,
            e.parse::<usize>()
                .map_err(|_| format!("invalid end line in {t}"))?,
        );
        if start == 0 || end == 0 {
            return Err(format!("line numbers must be >= 1 in {t}"));
        }
        if start > end {
            return Err(format!("inverted line range {start}-{end} in {t}"));
        }
        return Ok(ContextFileSpec {
            path,
            line_range: Some((start, end)),
        });
    }
    Ok(ContextFileSpec {
        path: t,
        line_range: None,
    })
}
pub(crate) fn slice_lines_1based(
    text: &str,
    range: Option<(usize, usize)>,
) -> (String, usize, usize, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total == 0 {
        return (String::new(), 0, 0, 0);
    }
    match range {
        None => (text.to_owned(), 1, total, total),
        Some((s, _)) if s > total => (String::new(), s, total, total),
        Some((s, e)) => {
            let end = e.min(total);
            (lines[(s - 1)..end].join("\n"), s, end, total)
        }
    }
}
pub(crate) fn allocate_context_budgets(sizes: &[usize], total_budget: usize) -> Vec<usize> {
    let n = sizes.len();
    if n == 0 {
        return Vec::new();
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| sizes[i]);
    let (mut budgets, mut rem_budget, mut rem_files) = (vec![0usize; n], total_budget, n);
    for idx in order {
        let alloc = sizes[idx].min(rem_budget / rem_files);
        budgets[idx] = alloc;
        rem_budget = rem_budget.saturating_sub(alloc);
        rem_files -= 1;
    }
    budgets
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use tempfile::tempdir;

    use super::{
        AgentTools, ContextFileSpec, GetPendingTaskArgs, allocate_context_budgets,
        parse_context_file_spec, slice_lines_1based,
    };
    use crate::task_bus::{SubmitTaskRequest, TaskBus};

    #[test]
    fn parse_context_file_spec_handles_ranges_plain_paths_and_invalid_bounds() {
        assert_eq!(
            parse_context_file_spec("src/main/mcp_stdio.rs:270-400").unwrap(),
            ContextFileSpec {
                path: "src/main/mcp_stdio.rs",
                line_range: Some((270, 400))
            }
        );
        assert_eq!(
            parse_context_file_spec("src/main/mcp_stdio.rs").unwrap(),
            ContextFileSpec {
                path: "src/main/mcp_stdio.rs",
                line_range: None
            }
        );
        assert_eq!(
            parse_context_file_spec(r"C:\repo\src\lib.rs").unwrap(),
            ContextFileSpec {
                path: r"C:\repo\src\lib.rs",
                line_range: None
            }
        );
        assert_eq!(
            parse_context_file_spec(r"C:\repo\src\lib.rs:10-25").unwrap(),
            ContextFileSpec {
                path: r"C:\repo\src\lib.rs",
                line_range: Some((10, 25))
            }
        );
        assert!(parse_context_file_spec("src/lib.rs:0-10").is_err());
        assert!(parse_context_file_spec("src/lib.rs:400-270").is_err());
        assert!(parse_context_file_spec("   ").is_err());
    }

    #[test]
    fn slice_lines_and_fair_budget_allocation_preserve_small_files() {
        let sample = (1..=10)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (sliced, start, end, total) = slice_lines_1based(&sample, Some((3, 5)));
        assert_eq!((start, end, total), (3, 5, 10));
        assert_eq!(sliced, "line-3\nline-4\nline-5");

        let (clamped, c_start, c_end, c_total) = slice_lines_1based(&sample, Some((8, 99)));
        assert_eq!((c_start, c_end, c_total), (8, 10, 10));
        assert_eq!(clamped, "line-8\nline-9\nline-10");

        // Fair water-filling: 1 small file (1 KiB) + 2 huge files (40 KiB each) in 32 KiB budget
        let budgets = allocate_context_budgets(&[40_000, 1_024, 40_000], 32 * 1024);
        assert_eq!(budgets[1], 1_024);
        assert!(budgets[0] >= 15_000 && budgets[2] >= 15_000);
        assert!(budgets.iter().sum::<usize>() <= 32 * 1024);
    }

    #[test]
    fn get_pending_task_inlines_sliced_context_files_within_budget() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let big = (1..=200)
            .map(|i| format!("row_{i:03} {}", "a".repeat(200)))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(root.join("big.txt"), &big).unwrap();
        fs::write(root.join("small.txt"), "alpha\nbeta\ngamma\n").unwrap();

        let bus = Arc::new(TaskBus::load(&root).unwrap());
        let core = AgentTools::new(&root, &allowlist)
            .unwrap()
            .with_task_bus(bus.clone());
        let req: SubmitTaskRequest = serde_json::from_value(serde_json::json!({
            "prompt": "Inspect sliced files",
            "context_files": ["big.txt:50-52", "small.txt", "big.txt:20-10"]
        }))
        .unwrap();
        let task = bus.submit_task(req).unwrap();
        let raw = core.get_pending_task(GetPendingTaskArgs {
            task_id: Some(task.task_id),
        });
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let ctx = parsed["context"].as_array().unwrap();
        assert_eq!(ctx.len(), 2);
        assert_eq!(ctx[0]["path"], "big.txt");
        assert_eq!(ctx[0]["start_line"], 50);
        assert_eq!(ctx[0]["end_line"], 52);
        assert_eq!(ctx[0]["total_lines"], 200);
        assert!(ctx[0]["text"].as_str().unwrap().contains("row_050"));
        assert!(!ctx[0]["text"].as_str().unwrap().contains("row_001"));
        assert_eq!(ctx[1]["path"], "small.txt");
        assert_eq!(ctx[1]["start_line"], 1);
        assert_eq!(ctx[1]["end_line"], 3);
        assert!(ctx[1]["text"].as_str().unwrap().contains("beta"));
    }

    #[test]
    fn get_pending_task_auto_discovers_relevant_context_when_omitted() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("src")).unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        fs::write(
            root.join("src/auth.rs"),
            "pub fn verify_oauth_token(tok: &str) -> bool { !tok.is_empty() }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/other.rs"),
            "pub fn unrelated_helper() -> usize { 42 }\n",
        )
        .unwrap();

        let bus = Arc::new(TaskBus::load(&root).unwrap());
        let core = AgentTools::new(&root, &allowlist)
            .unwrap()
            .with_task_bus(bus.clone());
        let req: SubmitTaskRequest = serde_json::from_value(serde_json::json!({
            "prompt": "Fix expiry check inside verify_oauth_token"
        }))
        .unwrap();
        let task = bus.submit_task(req).unwrap();
        let raw = core.get_pending_task(GetPendingTaskArgs {
            task_id: Some(task.task_id),
        });
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let ctx = parsed["context"].as_array().unwrap();
        assert_eq!(ctx.len(), 1);
        assert_eq!(ctx[0]["path"], "src/auth.rs");
        assert!(
            ctx[0]["text"]
                .as_str()
                .unwrap()
                .contains("verify_oauth_token")
        );
    }
}
