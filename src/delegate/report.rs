use super::{
    OutputFormat, exit_code_for_status, exit_reason_for_code,
    session::{TaskEnvelope, WebSessionMeta},
};
use crate::{
    guard::truncate_utf8,
    redact::TextKind,
    sandbox::strip_verbatim_prefix,
    task_bus::{AcceptanceAttempt, TaskStatus, TaskTemplate},
};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    ops::{Deref, DerefMut},
    path::Path,
    time::{Duration, Instant},
};

const MAX_WEB_EXCERPT_BYTES: usize = 400;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FullDelegateReport {
    #[serde(flatten)]
    pub core: DelegateReport,
    #[serde(default)]
    pub acceptance_history: Vec<AcceptanceAttempt>,
    #[serde(default)]
    pub verification: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_summary: Option<String>,
    #[serde(default)]
    pub ledger_summary: String,
}
impl Deref for FullDelegateReport {
    type Target = DelegateReport;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}
impl DerefMut for FullDelegateReport {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct DelegateReport {
    pub task_id: String,
    pub status: TaskStatus,
    pub exit_code: i32,
    pub exit_reason: String,
    pub duration_ms: u64,
    pub mcp_tool_calls: u64,
    pub chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_passed: Option<bool>,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance_summary: Vec<String>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub git_diff_stat: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risk_points: Vec<String>,
    pub questions: Vec<String>,
    pub blockers: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial_output: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_reply_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_required: Option<String>,
    #[serde(default, flatten)]
    pub isolation: Option<crate::runtime_state::IsolationResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_sec: Option<u64>,
}

pub(super) struct ReportContext<'a> {
    pub(super) task_id: &'a str,
    pub(super) started: Instant,
    pub(super) chat_url: Option<String>,
    pub(super) web_meta: &'a WebSessionMeta,
    pub(super) requested_models: &'a [String],
    pub(super) envelope: Option<&'a TaskEnvelope>,
    pub(super) workspace_root: Option<&'a Path>,
    pub(super) report_path_override: Option<&'a Path>,
    pub(super) redactor: &'a crate::redact::Redactor,
}
#[derive(Default, Serialize, Deserialize)]
pub(super) struct ReportAssemblyInput {
    pub(super) summary: String,
    pub(super) changed_files: Vec<String>,
    pub(super) verification: Option<String>,
    pub(super) git_stat: String,
    pub(super) risk_points: Vec<String>,
    pub(super) questions: Vec<String>,
    pub(super) blockers: Vec<String>,
    pub(super) web_reply_excerpt: Option<String>,
    pub(super) action_required: Option<String>,
    pub(super) allow_compact_excerpt: bool,
}
pub(super) struct ReportPersistence {
    pub(super) report: DelegateReport,
    pub(super) saved_to_requested_path: bool,
}
pub(super) fn has_partial_output(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::NeedsHuman | TaskStatus::TimedOut | TaskStatus::CompletedUnreported
    )
}

pub(super) fn build_final_report(
    ctx: &ReportContext<'_>,
    status: TaskStatus,
    web_reply_excerpt: Option<String>,
    action_required: Option<String>,
) -> DelegateReport {
    let rep = ctx.envelope.and_then(|e| e.task.report.as_ref());
    let summary = rep.map(|r| r.summary.clone()).unwrap_or_else(|| match status {
        TaskStatus::CompletedUnreported => "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat.".into(),
        TaskStatus::NeedsInput => "Gemini Web asked a clarifying question; see web_reply_excerpt.".into(),
        TaskStatus::TimedOut => "Delegated task timed out.".into(),
        TaskStatus::Cancelled => "Delegated task was cancelled.".into(),
        _ => format!("Task ended with status {status:?}."),
    });
    assemble_and_persist_reports(
        ctx,
        status,
        ReportAssemblyInput {
            summary,
            changed_files: rep.map_or_else(Vec::new, |r| r.changed_files.clone()),
            verification: rep.and_then(|r| r.verification.clone()),
            git_stat: ctx
                .workspace_root
                .map(compute_git_diff_stat)
                .unwrap_or_default(),
            risk_points: rep.map_or_else(Vec::new, |r| r.risk_points.clone()),
            questions: rep.map_or_else(Vec::new, |r| r.questions.clone()),
            blockers: rep.map_or_else(Vec::new, |r| r.blockers.clone()),
            web_reply_excerpt,
            action_required,
            allow_compact_excerpt: rep.is_none_or(|r| r.summary.trim().is_empty()),
        },
    )
    .report
}
pub(super) fn build_human_report(
    ctx: &ReportContext<'_>,
    reason: &str,
    reply: String,
) -> DelegateReport {
    assemble_and_persist_reports(
        ctx,
        TaskStatus::NeedsHuman,
        ReportAssemblyInput {
            summary: reason.to_owned(),
            git_stat: ctx
                .workspace_root
                .map(compute_git_diff_stat)
                .unwrap_or_default(),
            blockers: vec![reason.to_owned()],
            web_reply_excerpt: Some(reply),
            action_required: Some(reason.to_owned()),
            ..Default::default()
        },
    )
    .report
}

pub(super) fn assemble_and_persist_reports(
    ctx: &ReportContext<'_>,
    status: TaskStatus,
    input: ReportAssemblyInput,
) -> ReportPersistence {
    let mut payload = serde_json::to_value(input).expect("report serializable");
    ctx.redactor.redact_value(&mut payload);
    let input: ReportAssemblyInput = serde_json::from_value(payload).expect("report types");
    let (exit_code, partial_output, safe) = (
        exit_code_for_status(status),
        has_partial_output(status),
        |t: &str| ctx.redactor.redact(TextKind::Source, t),
    );
    let mut acceptance_history = ctx
        .envelope
        .map(|e| e.task.acceptance_history.clone())
        .unwrap_or_default();
    for r in acceptance_history.iter_mut().flat_map(|a| &mut a.results) {
        let k = crate::redact::text_kind_for_command(&r.command);
        (r.command, r.output_tail) = (
            ctx.redactor.redact(k, &r.command),
            ctx.redactor.redact(k, &r.output_tail),
        );
    }
    let acceptance_passed = if status == TaskStatus::CompletedUnreported
        && ctx.envelope.is_some_and(|e| {
            !e.task.acceptance_commands.is_empty()
                && !e.task.template.is_some_and(TaskTemplate::is_read_only)
        }) {
        Some(false)
    } else {
        ctx.envelope
            .and_then(|e| e.task.report.as_ref().and_then(|r| r.acceptance_passed))
            .or_else(|| acceptance_history.last().map(|a| a.passed))
    };
    let acceptance_summary = acceptance_history
        .last()
        .map(|l| {
            l.results
                .iter()
                .map(|r| {
                    format!(
                        "{} => {} ({}, {}ms)",
                        r.command,
                        if r.passed { "PASS" } else { "FAIL" },
                        if r.timed_out {
                            "timeout".into()
                        } else {
                            r.exit_code
                                .map_or_else(|| "exit=none".into(), |c| format!("exit={c}"))
                        },
                        r.duration_ms
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let core = DelegateReport {
        task_id: ctx.task_id.to_owned(),
        status,
        exit_code,
        exit_reason: exit_reason_for_code(exit_code).to_owned(),
        duration_ms: ctx.started.elapsed().as_millis() as u64,
        mcp_tool_calls: ctx
            .envelope
            .map_or(0, |e| e.mcp_heartbeat.total_calls_for_task),
        chat_url: ctx.chat_url.as_deref().map(safe),
        ui_mode: ctx.web_meta.ui_mode.as_deref().map(safe),
        web_model: ctx.web_meta.web_model.as_deref().map(safe),
        requested_models: ctx.requested_models.iter().map(|m| safe(m)).collect(),
        acceptance_passed,
        acceptance_attempts: ctx.envelope.map_or(0, |e| e.task.acceptance_attempts),
        acceptance_summary,
        summary: input.summary,
        changed_files: input.changed_files,
        git_diff_stat: input.git_stat,
        risk_points: input.risk_points,
        questions: input.questions,
        blockers: input.blockers,
        partial_output,
        web_reply_excerpt: input.web_reply_excerpt,
        action_required: input.action_required,
        ..Default::default()
    };
    let mut full = FullDelegateReport {
        core,
        acceptance_history,
        verification: input.verification,
        symbol_summary: ctx
            .envelope
            .and_then(|e| e.task.report.as_ref())
            .and_then(|r| r.symbol_summary.clone()),
        ledger_summary: ctx
            .envelope
            .and_then(|e| e.ledger_summary.as_deref())
            .unwrap_or("")
            .to_owned(),
    };
    let saved_to_requested_path =
        persist_with_recovery(&mut full, ctx.workspace_root, ctx.report_path_override);
    let mut report = full.core;
    let keep = (input.allow_compact_excerpt
        && matches!(
            status,
            TaskStatus::CompletedUnreported | TaskStatus::NeedsInput | TaskStatus::NeedsHuman
        ))
        || (partial_output && report.report_path.is_none());
    report.web_reply_excerpt = keep
        .then_some(report.web_reply_excerpt.as_deref())
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .map(|s| truncate_utf8(s, MAX_WEB_EXCERPT_BYTES, "…"));
    if ctx.requested_models.len() <= 1 {
        report.requested_models.clear();
    }
    ReportPersistence {
        report,
        saved_to_requested_path,
    }
}

pub(super) fn update_persisted_full_report(compact: &mut DelegateReport) {
    let Some(path) = compact.report_path.as_deref().map(Path::new) else {
        return;
    };
    if let Err(err) = update_managed_full_report(path, compact) {
        let b = format!("Could not update report at {}: {err}", path.display());
        eprintln!("gemlatch delegate: {b}");
        compact.blockers.insert(0, b);
    }
}
pub fn update_managed_full_report(path: &Path, compact: &DelegateReport) -> io::Result<()> {
    let mut full: FullDelegateReport =
        match crate::budgets::read_file(path, crate::budgets::REPORT_BYTES) {
            Ok(b) => serde_json::from_slice(&b)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => FullDelegateReport {
                core: compact.clone(),
                ..Default::default()
            },
            Err(e) => return Err(e),
        };
    (
        full.exit_code,
        full.exit_reason,
        full.status,
        full.action_required,
        full.isolation,
        full.retry_after_sec,
    ) = (
        compact.exit_code,
        compact.exit_reason.clone(),
        compact.status,
        compact.action_required.clone(),
        compact.isolation.clone(),
        compact.retry_after_sec,
    );
    write_full_report(&mut full, path)
}
fn persist_with_recovery(
    report: &mut FullDelegateReport,
    ws: Option<&Path>,
    override_path: Option<&Path>,
) -> bool {
    let root = ws.unwrap_or(Path::new("."));
    let default = root
        .join(".mcp-trash")
        .join("reports")
        .join(format!("{}.json", report.task_id));
    let requested = override_path.map_or_else(|| default.clone(), |p| root.join(p));
    let err = match write_full_report(report, &requested) {
        Ok(()) => return true,
        Err(e) => e,
    };
    let b = format!("Could not save report to {}: {err}", requested.display());
    eprintln!("gemlatch delegate: {b}");
    report.blockers.insert(0, b);
    if !report.partial_output {
        return false;
    }
    if requested != default {
        match write_full_report(report, &default) {
            Ok(()) => return false,
            Err(e) => report.blockers.push(format!(
                "Could not save recovery report to {}: {e}",
                default.display()
            )),
        }
    }
    if let Err(e) = (|| -> io::Result<()> {
        let d = tempfile::Builder::new()
            .prefix("gemlatch-recovery-")
            .tempdir()?;
        write_full_report(report, &d.path().join("report.json"))?;
        let _ = d.keep();
        Ok(())
    })() {
        let b = format!("Could not save a temporary recovery report: {e}");
        eprintln!("gemlatch delegate: {b}");
        report.blockers.push(b);
    }
    false
}
fn write_full_report(report: &mut FullDelegateReport, target: &Path) -> io::Result<()> {
    report.report_path = None;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = target.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "report path has no filename")
    })?;
    fs::create_dir_all(parent)?;
    let abs = fs::canonicalize(parent)?.join(name);
    report.report_path = Some(strip_verbatim_prefix(&abs).display().to_string());
    let res = crate::budgets::encode_json(&report, crate::budgets::REPORT_BYTES)
        .and_then(|b| crate::fs_util::write_atomic(&abs, &b));
    if res.is_err() {
        report.report_path = None;
    }
    res
}

pub fn serialize_bounded_json(report: &DelegateReport, max_bytes: usize) -> String {
    let fits = |r: &DelegateReport| {
        serde_json::to_string(r)
            .ok()
            .filter(|s| s.len() <= max_bytes)
    };
    if let Ok(p) = serde_json::to_string_pretty(report)
        && p.len() <= max_bytes
    {
        return p;
    }
    let mut t = report.clone();
    if let Some(c) = fits(&t) {
        return c;
    }
    for cap in [1024usize, 512, 256, 128, 64, 0] {
        t.web_reply_excerpt = (cap > 0)
            .then_some(t.web_reply_excerpt.as_deref())
            .flatten()
            .map(|e| truncate_utf8(e, cap.min(MAX_WEB_EXCERPT_BYTES), "…"));
        t.git_diff_stat = truncate_utf8(&t.git_diff_stat, cap, "…");
        if let Some(i) = &mut t.isolation {
            i.diff_stat = truncate_utf8(&i.diff_stat, cap, "…");
            if let Some(r) = &mut i.preservation_error {
                *r = truncate_utf8(r, cap.max(128), "…");
            }
        }
        t.summary = truncate_utf8(&t.summary, cap.max(128), "…");
        if let Some(a) = &mut t.action_required {
            *a = truncate_utf8(a, cap.max(64), "…");
        }
        if let Some(c) = fits(&t) {
            return c;
        }
    }
    (t.web_reply_excerpt, t.git_diff_stat, t.requested_models) = (None, String::new(), Vec::new());
    t.changed_files.truncate(8);
    for l in [
        &mut t.acceptance_summary,
        &mut t.risk_points,
        &mut t.questions,
        &mut t.blockers,
    ] {
        l.truncate(4);
    }
    t.summary = truncate_utf8(&t.summary, 128, "…");
    if let Some(c) = fits(&t) {
        return c;
    }
    for l in [
        &mut t.changed_files,
        &mut t.acceptance_summary,
        &mut t.risk_points,
        &mut t.questions,
        &mut t.blockers,
    ] {
        l.clear();
    }
    (t.action_required, t.chat_url, t.ui_mode, t.web_model) = (None, None, None, None);
    for cap in [128usize, 64, 32, 0] {
        t.summary = if cap == 0 {
            String::new()
        } else {
            truncate_utf8(&t.summary, cap, "…")
        };
        if let Some(c) = fits(&t) {
            return c;
        }
    }
    if let Some(text) = recovery_fallback(report, max_bytes) {
        return text;
    }
    let min = serde_json::json!({"task_id": report.task_id, "status": report.status, "exit_code": report.exit_code, "exit_reason": report.exit_reason}).to_string();
    if min.len() <= max_bytes {
        min
    } else {
        "{}".into()
    }
}
fn recovery_fallback(report: &DelegateReport, max_bytes: usize) -> Option<String> {
    let iso = report.isolation.as_ref()?;
    let mut rec = serde_json::json!({
        "task_id": report.task_id, "status": report.status, "exit_code": report.exit_code, "exit_reason": report.exit_reason, "report_path": report.report_path,
        "isolation": {"artifact_status": iso.artifact_status, "retained_worktree": iso.retained_worktree, "recovery_path": iso.recovery_path, "delivery_patch_path": iso.delivery_patch_path, "recovery_sha256": iso.recovery_sha256, "delivery_tree": iso.delivery_tree, "merge_command": iso.merge_command, "patch_applicable": iso.patch_applicable, "preservation_error": iso.preservation_error.as_deref().map(|r| truncate_utf8(r, 256, "…"))}
    });
    let fits = |v: &serde_json::Value| {
        let s = v.to_string();
        (s.len() <= max_bytes).then_some(s)
    };
    for f in [
        "preservation_error",
        "delivery_tree",
        "recovery_sha256",
        "merge_command",
        "delivery_patch_path",
    ] {
        if let Some(s) = fits(&rec) {
            return Some(s);
        }
        rec["isolation"].as_object_mut()?.remove(f);
    }
    for top in ["exit_reason", "report_path"] {
        rec.as_object_mut()?.remove(top);
        if let Some(s) = fits(&rec) {
            return Some(s);
        }
    }
    rec["isolation"]
        .as_object_mut()?
        .remove(if iso.retained_worktree.is_some() {
            "recovery_path"
        } else {
            "retained_worktree"
        });
    if let Some(s) = fits(&rec) {
        return Some(s);
    }
    let obj = rec["isolation"].as_object_mut()?;
    obj.remove("recovery_path");
    obj.remove("retained_worktree");
    obj.insert("recovery_details_omitted".into(), serde_json::json!(true));
    fits(&rec)
}

fn push_kv(out: &mut String, k: &str, v: Option<String>) {
    if let Some(v) = v {
        out.push_str(&format!("- **{k}**: {v}\n"));
    }
}
fn push_list(out: &mut String, title: &str, items: &[String]) {
    if !items.is_empty() {
        out.push_str(&format!("\n### {title}\n"));
        for i in items {
            out.push_str(&format!("- {i}\n"));
        }
    }
}
fn append_isolation_markdown(out: &mut String, iso: &crate::runtime_state::IsolationResult) {
    let pfmt = |p: &Path| format!("`{}`", strip_verbatim_prefix(p).display());
    for (k, v) in [
        (
            "Artifact status",
            iso.artifact_status.as_ref().map(|s| format!("`{s}`")),
        ),
        (
            "Retained worktree",
            iso.retained_worktree
                .as_deref()
                .map(|p| format!("{} (do not remove before verified recovery)", pfmt(p))),
        ),
        (
            "Private recovery artifact",
            iso.recovery_path.as_deref().map(pfmt),
        ),
        (
            "Preservation error",
            iso.preservation_error
                .as_deref()
                .map(|r| truncate_utf8(r, 256, "…")),
        ),
        (
            "Private delivery patch",
            iso.delivery_patch_path.as_deref().map(pfmt),
        ),
        (
            "Recovery SHA256",
            iso.recovery_sha256.as_ref().map(|h| format!("`{h}`")),
        ),
        (
            "Delivery tree",
            iso.delivery_tree.as_ref().map(|t| format!("`{t}`")),
        ),
        (
            "Isolation branch",
            Some(format!("`{}`", iso.isolation_branch)),
        ),
        ("Auto-merged", iso.merged.map(|m| format!("`{m}`"))),
        (
            "Auto-merge note",
            iso.merge_error
                .as_deref()
                .map(|e| truncate_utf8(e, 256, "…")),
        ),
        (
            "Merge command",
            iso.merge_command.as_ref().map(|c| format!("`{c}`")),
        ),
        (
            "Inspection patch",
            iso.patch_path.as_deref().map(|p| {
                format!(
                    "{} ({})",
                    pfmt(p),
                    if iso.patch_applicable {
                        "applicable text patch"
                    } else {
                        "inspection only; do not apply"
                    }
                )
            }),
        ),
    ] {
        push_kv(out, k, v);
    }
}
pub(super) fn emit_report(r: &DelegateReport, format: OutputFormat, max_bytes: usize) {
    if format == OutputFormat::Json {
        println!("{}", serialize_bounded_json(r, max_bytes));
        return;
    }
    let mut out = format!(
        "## GemLatch Delegate Report (`{}`)\n- **Status**: `{:?}` (exit={})\n- **Duration**: {} ms\n- **MCP calls**: {}\n",
        r.task_id, r.status, r.exit_code, r.duration_ms, r.mcp_tool_calls
    );
    push_kv(
        &mut out,
        "Full Report",
        r.report_path.as_ref().map(|p| format!("`{p}`")),
    );
    if let Some(iso) = &r.isolation {
        append_isolation_markdown(&mut out, iso);
    }
    for (k, v) in [
        ("Retry after", r.retry_after_sec.map(|s| format!("{s}s"))),
        (
            "Acceptance",
            r.acceptance_passed.map(|p| {
                format!(
                    "{} (attempts: {})",
                    if p { "PASS" } else { "FAIL" },
                    r.acceptance_attempts
                )
            }),
        ),
        ("Chat", r.chat_url.clone()),
        ("UI Mode", r.ui_mode.as_ref().map(|m| format!("`{m}`"))),
        ("Web Model", r.web_model.as_ref().map(|m| format!("`{m}`"))),
    ] {
        push_kv(&mut out, k, v);
    }
    push_list(&mut out, "Acceptance Summary", &r.acceptance_summary);
    out.push_str(&format!("\n### Summary\n{}\n", r.summary));
    push_list(&mut out, "Blockers", &r.blockers);
    if r.report_path.is_none()
        && let Some(reply) = &r.web_reply_excerpt
    {
        out.push_str(&format!("\n### Reply Excerpt\n{reply}\n"));
    }
    push_list(&mut out, "Risk Points", &r.risk_points);
    if !r.git_diff_stat.trim().is_empty() {
        out.push_str(&format!(
            "\n### Git Diff Stat\n```text\n{}\n```\n",
            r.git_diff_stat.trim()
        ));
    }
    if let Some(a) = &r.action_required {
        out.push_str(&format!("\n### Action Required\n{a}\n"));
    }
    println!("{}", truncate_utf8(&out, max_bytes, "\n[truncated]"));
}

pub(super) fn compute_git_diff_stat(root: &Path) -> String {
    run_git_diff_stat_with_limits(root, Duration::from_secs(5), 64 * 1024)
}
fn run_git_diff_stat_with_limits(root: &Path, timeout: Duration, max_bytes: usize) -> String {
    use std::{io::Read, process::Stdio};
    let mut cmd = std::process::Command::new("git");
    crate::process::apply_hidden_windows_flags(&mut cmd)
        .current_dir(strip_verbatim_prefix(root))
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--stat",
            "--",
            ".",
        ])
        .envs([("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0")])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return String::new();
    };
    let cap = max_bytes.saturating_add(1) as u64;
    let reader = child.stdout.take().map(|out| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = out.take(cap).read_to_end(&mut b);
            b
        })
    });
    let dl = Instant::now() + timeout;
    let ok = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.success(),
            Ok(None) if Instant::now() < dl => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = (child.kill(), child.wait());
                break false;
            }
        }
    };
    let bytes = reader.and_then(|h| h.join().ok()).unwrap_or_default();
    if !ok {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    if text.len() > max_bytes {
        truncate_utf8(&text, max_bytes, "\n[truncated]")
    } else {
        text.into_owned()
    }
}

#[cfg(test)]
mod artifact_receipt_tests {
    use super::*;
    use crate::runtime_state::IsolationResult;
    fn retained_report() -> DelegateReport {
        DelegateReport {
            task_id: "t_recovery".into(),
            summary: "large summary".repeat(1000),
            changed_files: vec!["large path".repeat(1000)],
            report_path: Some("/private/reports/full.json".into()),
            isolation: Some(IsolationResult {
                isolation_branch: "branch".repeat(1000),
                artifact_status: Some("worktree_retained".into()),
                retained_worktree: Some("/private/worktrees/task".into()),
                recovery_path: Some("/private/recovery/task.patch".into()),
                preservation_error: Some("failed to verify".repeat(1000)),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    #[test]
    fn bounded_fallback_preserves_recovery_status_and_complete_location() {
        let text = serialize_bounded_json(&retained_report(), 600);
        assert!(text.len() <= 600);
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (
                &v["isolation"]["artifact_status"],
                &v["isolation"]["retained_worktree"],
                &v["isolation"]["recovery_path"]
            ),
            (
                &serde_json::json!("worktree_retained"),
                &serde_json::json!("/private/worktrees/task"),
                &serde_json::json!("/private/recovery/task.patch")
            )
        );
    }
    #[test]
    fn oversized_recovery_path_is_explicitly_omitted_and_never_truncated() {
        let mut r = retained_report();
        r.isolation.as_mut().unwrap().retained_worktree = Some("long".repeat(3000).into());
        r.isolation.as_mut().unwrap().recovery_path = None;
        let text = serialize_bounded_json(&r, 300);
        assert!(text.len() <= 300);
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (
                &v["isolation"]["artifact_status"],
                &v["isolation"]["recovery_details_omitted"]
            ),
            (
                &serde_json::json!("worktree_retained"),
                &serde_json::json!(true)
            )
        );
        assert!(v["isolation"].get("retained_worktree").is_none());
    }
    #[test]
    fn human_receipt_distinguishes_private_recovery_and_inspection_patch() {
        let mut r = retained_report();
        let iso = r.isolation.as_mut().unwrap();
        iso.patch_path = Some("/reports/diagnostic.patch".into());
        let mut text = String::new();
        append_isolation_markdown(&mut text, iso);
        assert!(
            text.starts_with("- **Artifact status**: `worktree_retained`")
                && text.contains("**Retained worktree**: `/private/worktrees/task`")
                && text.contains("**Private recovery artifact**")
                && text.contains("inspection only; do not apply")
        );
    }
    #[test]
    fn compute_git_diff_stat_enforces_byte_limit_on_real_repo() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let mut c = std::process::Command::new("git");
            crate::process::apply_hidden_windows_flags(&mut c)
                .current_dir(dir.path())
                .args(args);
            assert!(c.status().unwrap().success());
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@local"]);
        fs::write(dir.path().join("alpha.txt"), "hello\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        fs::write(dir.path().join("alpha.txt"), "hello\nworld\n").unwrap();
        assert!(
            run_git_diff_stat_with_limits(dir.path(), Duration::from_secs(5), 64 * 1024)
                .contains("alpha.txt")
        );
        assert!(run_git_diff_stat_with_limits(dir.path(), Duration::from_secs(5), 32).len() <= 32);
    }
}
