use super::{
    CrossReviewConfig, DelegateError, DelegateOptions, ReviewVerdict, apply_cross_review_outcome,
    build_cross_review_prompt, build_review_fix_prompt, parse_review_verdict,
    should_run_cross_review,
};
use crate::{guard::truncate_utf8, runtime_state::ManagedTaskRequest, task_bus::TaskTemplate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};
use tokio::task::JoinSet;

const COMPACT_READONLY_MAX_BYTES: usize = 6144;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubtaskSpec {
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub allow_write: Vec<String>,
    #[serde(default)]
    pub forbid_write: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub cross_review: Option<bool>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OrchestrateRequest {
    pub opts: DelegateOptions,
    #[serde(default)]
    pub cross_review: CrossReviewConfig,
    #[serde(default)]
    pub subtasks: Vec<SubtaskSpec>,
    #[serde(default = "default_one")]
    pub max_parallel: usize,
}
fn default_one() -> usize {
    1
}

pub fn plan_subtask_waves(specs: &[SubtaskSpec]) -> Result<Vec<Vec<usize>>, String> {
    if specs.is_empty() {
        return Err("subtasks array must not be empty".into());
    }
    if specs.len() > 16 {
        return Err("subtasks array exceeds maximum of 16 items".into());
    }
    let mut id_to_idx = HashMap::with_capacity(specs.len());
    for (idx, s) in specs.iter().enumerate() {
        if s.prompt.trim().is_empty() {
            return Err(format!("subtasks[{idx}] missing non-empty prompt"));
        }
        if id_to_idx.insert(s.id.as_str(), idx).is_some() {
            return Err(format!("duplicate subtask id: {}", s.id));
        }
    }
    for s in specs {
        for d in &s.depends_on {
            if !id_to_idx.contains_key(d.as_str()) {
                return Err(format!("subtask '{}' depends on unknown id '{d}'", s.id));
            }
        }
    }
    let (mut rem, mut resolved, mut waves) = (
        (0..specs.len()).collect::<Vec<_>>(),
        vec![false; specs.len()],
        Vec::new(),
    );
    while !rem.is_empty() {
        let wave: Vec<usize> = rem
            .iter()
            .copied()
            .filter(|&i| {
                specs[i]
                    .depends_on
                    .iter()
                    .all(|d| resolved[id_to_idx[d.as_str()]])
            })
            .collect();
        if wave.is_empty() {
            return Err("cyclic dependency detected in subtasks".into());
        }
        for &i in &wave {
            resolved[i] = true;
        }
        rem.retain(|i| !resolved[*i]);
        waves.push(wave);
    }
    Ok(waves)
}

pub fn summarize_batch_results(entries: Vec<Value>) -> Value {
    let (total, mut completed, mut failed, mut skipped) = (entries.len(), 0usize, 0usize, 0usize);
    for e in &entries {
        match e.get("status").and_then(Value::as_str) {
            Some("completed") => completed += 1,
            Some("skipped") => skipped += 1,
            _ => failed += 1,
        }
    }
    let status = if failed == 0 && skipped == 0 {
        "completed"
    } else if completed > 0 {
        "partial"
    } else {
        "failed"
    };
    json!({ "batch": true, "status": status, "total": total, "completed": completed, "failed": failed, "skipped": skipped, "results": entries })
}

pub fn compact_batch_item(id: &str, res: Result<Value, DelegateError>) -> Value {
    match res {
        Ok(val) => {
            let mut item = json!({
                "id": id, "task_id": val.get("task_id").cloned().unwrap_or(Value::Null),
                "status": val.get("status").cloned().unwrap_or_else(|| json!("unknown")),
                "exit_code": val.get("exit_code").cloned().unwrap_or(json!(0)),
                "summary": val.get("summary").and_then(Value::as_str).map(|s| truncate_utf8(s, 384, "…")).unwrap_or_default(),
            });
            if let Some(files) = val
                .get("changed_files")
                .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            {
                item["changed_files"] = files.clone();
            }
            if let Some(cr) = val.get("cross_review") {
                item["cross_review"] = cr.clone();
            }
            item
        }
        Err(err) => {
            json!({ "id": id, "status": "failed", "exit_code": err.kind.exit_code(), "reason": err.kind.reason(), "summary": truncate_utf8(&err.message, 384, "…") })
        }
    }
}

pub fn build_fix_options(
    build_opts: &DelegateOptions,
    build_val: &Value,
    verdict: &ReviewVerdict,
    round: u32,
) -> DelegateOptions {
    let was_isolated = build_opts.managed.as_ref().is_some_and(|m| m.isolate);
    let was_merged = build_val.get("merged").and_then(Value::as_bool) == Some(true);
    let mut opts = build_opts.clone();
    (
        opts.prompt,
        opts.detach,
        opts.auto_bootstrap,
        opts.lease_owner,
        opts.use_pool,
    ) = (
        build_review_fix_prompt(verdict, round),
        false,
        false,
        None,
        false,
    );
    if was_isolated && !was_merged {
        let mut managed = build_opts
            .managed
            .clone()
            .unwrap_or_else(|| ManagedTaskRequest {
                isolate: true,
                ..Default::default()
            });
        managed.isolate = true;
        if let Some(sha) = build_val
            .get("commit_sha")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            managed.base_ref = Some(sha.to_owned());
        }
        (opts.managed, opts.template, opts.continue_chat) = (
            Some(managed),
            build_opts.template.or(Some(TaskTemplate::Build)),
            false,
        );
    } else {
        (opts.template, opts.continue_chat, opts.managed) = (None, true, None);
    }
    opts
}

pub async fn run_cross_review_loop<F, Fut>(
    build_opts: &DelegateOptions,
    build_val: &mut Value,
    cfg: CrossReviewConfig,
    run_one: F,
) where
    F: Fn(DelegateOptions) -> Fut,
    Fut: std::future::Future<Output = Result<Value, DelegateError>>,
{
    if !should_run_cross_review(build_opts.template, build_val, cfg) {
        return;
    }
    let mut rounds = 0u32;
    loop {
        let mut excluded = build_opts.excluded_conv_urls.clone();
        if let Some(u) = build_val
            .get("chat_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            && !excluded.iter().any(|e| e == u)
        {
            excluded.push(u.to_owned());
        }
        let unmerged = build_val
            .get("isolation_branch")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            && build_val.get("merged").and_then(Value::as_bool) != Some(true);
        let review_opts = DelegateOptions {
            max_acceptance_retries: 1,
            template: Some(TaskTemplate::Review),
            mention: build_opts.mention.clone(),
            ui_mode: build_opts.ui_mode.clone(),
            web_model_candidates: build_opts.web_model_candidates.clone(),
            thinking_tier: build_opts.thinking_tier.clone(),
            auto_approve_safe_tools: build_opts.auto_approve_safe_tools,
            use_pool: build_opts.use_pool,
            pool_dir: build_opts.pool_dir.clone(),
            excluded_conv_urls: excluded,
            timeout_sec: build_opts.timeout_sec.min(300),
            approval_timeout_sec: build_opts.approval_timeout_sec,
            allow_text_sentinel: true,
            selectors_path: build_opts.selectors_path.clone(),
            workspace: build_opts.workspace.clone(),
            max_stdout_bytes: COMPACT_READONLY_MAX_BYTES,
            persist_session: false,
            lease_owner: unmerged
                .then(|| {
                    build_val
                        .get("task_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .flatten(),
            ..DelegateOptions::base(
                build_cross_review_prompt(&build_opts.prompt, build_val),
                build_opts.port,
                build_opts.cdp_port,
            )
        };
        let review_val = match run_one(review_opts).await {
            Ok(v) => v,
            Err(e) => {
                apply_cross_review_outcome(
                    build_val,
                    &ReviewVerdict {
                        approved: false,
                        blockers: vec![format!("cross-review failed: {}", e.message)],
                        summary: e.message,
                    },
                    None,
                    rounds,
                    cfg.fail_on_blocker,
                );
                break;
            }
        };
        let (verdict, review_id) = (
            parse_review_verdict(&review_val),
            review_val
                .get("task_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
        );
        if verdict.approved || rounds >= cfg.max_fix_rounds {
            apply_cross_review_outcome(
                build_val,
                &verdict,
                review_id.as_deref(),
                rounds,
                cfg.fail_on_blocker,
            );
            break;
        }
        rounds = rounds.saturating_add(1);
        match run_one(build_fix_options(build_opts, build_val, &verdict, rounds)).await {
            Ok(fix_val) => {
                let ok = fix_val.get("status").and_then(Value::as_str) == Some("completed")
                    && fix_val.get("acceptance_passed").and_then(Value::as_bool) != Some(false);
                *build_val = fix_val;
                if !ok {
                    apply_cross_review_outcome(
                        build_val,
                        &verdict,
                        review_id.as_deref(),
                        rounds,
                        cfg.fail_on_blocker,
                    );
                    break;
                }
            }
            Err(e) => {
                let mut v = verdict;
                v.blockers
                    .push(format!("auto-fix round {rounds} failed: {}", e.message));
                apply_cross_review_outcome(
                    build_val,
                    &v,
                    review_id.as_deref(),
                    rounds,
                    cfg.fail_on_blocker,
                );
                break;
            }
        }
    }
}

pub fn build_subtask_options(base: &DelegateOptions, spec: &SubtaskSpec) -> DelegateOptions {
    let mut opts = base.clone();
    (opts.prompt, opts.detach, opts.continue_chat, opts.template) = (
        spec.prompt.clone(),
        false,
        false,
        spec.template
            .or(base.template)
            .or(Some(TaskTemplate::Build)),
    );
    if !spec.context_files.is_empty() {
        opts.context_files = spec.context_files.clone();
    }
    if !spec.acceptance.is_empty() {
        opts.acceptance_commands = spec.acceptance.clone();
    }
    if !spec.allow_write.is_empty() {
        opts.allowed_write_globs = spec.allow_write.clone();
    }
    if !spec.forbid_write.is_empty() {
        opts.forbidden_paths = spec.forbid_write.clone();
    }
    if opts.template.is_some_and(TaskTemplate::is_read_only) {
        opts.managed = None;
    }
    opts
}

pub async fn run_subtasks_dag<F, Fut>(req: OrchestrateRequest, run_one: F) -> Result<Value, String>
where
    F: Fn(DelegateOptions, CrossReviewConfig) -> Fut + Send + Sync + Clone + 'static,
    Fut: std::future::Future<Output = Result<Value, DelegateError>> + Send + 'static,
{
    let (waves, req_par) = (
        plan_subtask_waves(&req.subtasks)?,
        req.max_parallel.clamp(1, 4),
    );
    let (mut outcomes, mut succeeded): (Vec<Option<Value>>, HashSet<String>) =
        (vec![None; req.subtasks.len()], HashSet::new());
    for wave in waves {
        let mut runnable = Vec::new();
        for idx in wave {
            let s = &req.subtasks[idx];
            if s.depends_on.iter().any(|d| !succeeded.contains(d)) {
                outcomes[idx] =
                    Some(json!({ "id": s.id, "status": "skipped", "reason": "dependency_failed" }));
            } else {
                runnable.push(idx);
            }
        }
        let all_ro = runnable.iter().all(|&i| {
            req.subtasks[i]
                .template
                .or(req.opts.template)
                .is_some_and(TaskTemplate::is_read_only)
        });
        for chunk in runnable.chunks(if all_ro { req_par } else { 1 }) {
            let mut set = JoinSet::new();
            for &idx in chunk {
                let spec = req.subtasks[idx].clone();
                let (sub_opts, mut cr, runner) = (
                    build_subtask_options(&req.opts, &spec),
                    req.cross_review,
                    run_one.clone(),
                );
                if let Some(f) = spec.cross_review {
                    cr.enabled = f;
                }
                set.spawn(async move { (idx, spec.id, runner(sub_opts, cr).await) });
            }
            while let Some(Ok((idx, id, res))) = set.join_next().await {
                let item = compact_batch_item(&id, res);
                if item.get("status").and_then(Value::as_str) == Some("completed") {
                    succeeded.insert(id);
                }
                outcomes[idx] = Some(item);
            }
        }
    }
    Ok(summarize_batch_results(outcomes.into_iter().enumerate().map(|(i, v)| v.unwrap_or_else(|| json!({"id": req.subtasks[i].id, "status": "failed", "reason": "task_join_error"}))).collect()))
}

pub fn default_pool_dir_override() -> Option<PathBuf> {
    std::env::var_os("GEMLATCH_POOL_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    #[test]
    fn fix_options_preserve_isolation_and_base_commit_when_unmerged() {
        let mut build_opts = DelegateOptions::base("Build X".into(), 18020, 9222);
        build_opts.template = Some(TaskTemplate::Build);
        build_opts.managed = Some(ManagedTaskRequest {
            isolate: true,
            auto_merge: true,
            ..Default::default()
        });
        let build_val = json!({"task_id": "t_1", "status": "completed", "isolation_branch": "gemlatch/t_1", "commit_sha": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef", "merged": false});
        let fix = build_fix_options(
            &build_opts,
            &build_val,
            &ReviewVerdict {
                approved: false,
                blockers: vec!["BLOCKER: bug".into()],
                summary: "bug".into(),
            },
            1,
        );
        let managed = fix.managed.expect("must remain isolated");
        assert!(
            managed.isolate
                && managed.auto_merge
                && managed.base_ref.as_deref() == Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef")
                && !fix.continue_chat
        );
    }
    #[tokio::test]
    async fn dag_runs_readonly_waves_concurrently_and_serializes_write_waves() {
        let (max_w, cur_w) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let sub = |id: &str, p: &str, t: TaskTemplate, deps: &[&str]| SubtaskSpec {
            id: id.into(),
            prompt: p.into(),
            template: Some(t),
            context_files: vec![],
            acceptance: vec![],
            allow_write: vec![],
            forbid_write: vec![],
            depends_on: deps.iter().map(|s| (*s).into()).collect(),
            cross_review: None,
        };
        let req = OrchestrateRequest {
            opts: DelegateOptions::base("root".into(), 18020, 9222),
            cross_review: CrossReviewConfig::default(),
            max_parallel: 3,
            subtasks: vec![
                sub("r1", "recon 1", TaskTemplate::Recon, &[]),
                sub("r2", "recon 2", TaskTemplate::Recon, &[]),
                sub("w1", "build 1", TaskTemplate::Build, &["r1", "r2"]),
                sub("w2", "build 2", TaskTemplate::Build, &["r1"]),
            ],
        };
        let (mw, cw) = (max_w.clone(), cur_w.clone());
        let res = run_subtasks_dag(req, move |opts, _| {
            let (mw, cw) = (mw.clone(), cw.clone());
            async move {
                if !opts.template.is_some_and(TaskTemplate::is_read_only) {
                    let active = cw.fetch_add(1, Ordering::SeqCst) + 1;
                    mw.fetch_max(active, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    cw.fetch_sub(1, Ordering::SeqCst);
                }
                Ok(json!({"task_id": "t_ok", "status": "completed", "exit_code": 0, "summary": opts.prompt}))
            }
        }).await.unwrap();
        assert_eq!(
            (
                &res["status"],
                &res["completed"],
                max_w.load(Ordering::SeqCst)
            ),
            (&json!("completed"), &json!(4), 1)
        );
    }
}
