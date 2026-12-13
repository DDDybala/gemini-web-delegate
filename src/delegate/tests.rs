use tempfile::tempdir;

use super::session::{
    DelegateSession, is_fresh_gemini_app_url, load_session, maybe_update_session_chat_url,
    save_session,
};
use super::*;
use crate::task_bus::TaskStatus;

#[test]
fn specific_gemini_chat_url_detection() {
    assert!(is_specific_gemini_chat_url(
        "https://gemini.google.com/app/9f3eb000901ad530"
    ));
    assert!(is_specific_gemini_chat_url(
        "https://gemini.google.com/u/1/app/9f3eb000901ad530?hl=en"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/app"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/app/"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/app?hl=en"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/u/1/app"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://example.com/app/9f3eb000901ad530"
    ));
    assert!(!is_specific_gemini_chat_url("about:blank"));

    assert!(is_fresh_gemini_app_url("https://gemini.google.com/app"));
    assert!(is_fresh_gemini_app_url("https://gemini.google.com/app/"));
    assert!(is_fresh_gemini_app_url(
        "https://gemini.google.com/app?hl=en"
    ));
    assert!(is_fresh_gemini_app_url("https://gemini.google.com/u/0/app"));
    assert!(is_fresh_gemini_app_url(
        "https://gemini.google.com/u/2/app/?hl=en"
    ));
    assert!(!is_fresh_gemini_app_url(
        "https://gemini.google.com/app/9f3eb000901ad530"
    ));
    assert!(!is_fresh_gemini_app_url(
        "https://gemini.google.com/u/1/app/9f3eb000901ad530"
    ));
    assert!(!is_fresh_gemini_app_url("https://example.com/app"));
    assert!(!is_fresh_gemini_app_url("about:blank"));
}

#[test]
fn session_chat_url_updates_only_for_specific_urls_without_regression() {
    let dir = tempdir().unwrap();
    let mut session = DelegateSession {
        target_id: "TAB_1".into(),
        chat_url: "https://gemini.google.com/app".into(),
        mentioned_app: Some("gemlatch".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Hydrogen".into()),
        updated_at: "t0".into(),
    };
    save_session(dir.path(), &session).unwrap();
    let mut last_saved = String::new();

    // Bare /app never overwrites.
    maybe_update_session_chat_url(
        true,
        Some(dir.path()),
        &mut session,
        &mut last_saved,
        "https://gemini.google.com/app?hl=en",
    );
    assert_eq!(session.chat_url, "https://gemini.google.com/app");
    assert!(last_saved.is_empty());

    // Redirect to specific /app/<id> updates disk and memory.
    let specific = "https://gemini.google.com/app/9f3eb000901ad530";
    maybe_update_session_chat_url(
        true,
        Some(dir.path()),
        &mut session,
        &mut last_saved,
        specific,
    );
    assert_eq!(session.chat_url, specific);
    assert_eq!(last_saved, specific);
    let reloaded = load_session(dir.path()).unwrap();
    assert_eq!(reloaded.chat_url, specific);

    // Subsequent bare /app never regresses saved specific URL.
    maybe_update_session_chat_url(
        true,
        Some(dir.path()),
        &mut session,
        &mut last_saved,
        "https://gemini.google.com/app",
    );
    assert_eq!(session.chat_url, specific);
    assert_eq!(load_session(dir.path()).unwrap().chat_url, specific);

    // persist_session = false updates in-memory only, never overwrites disk.
    let other = "https://gemini.google.com/app/1111111111111111";
    maybe_update_session_chat_url(
        false,
        Some(dir.path()),
        &mut session,
        &mut last_saved,
        other,
    );
    assert_eq!(load_session(dir.path()).unwrap().chat_url, specific);
}

#[test]
fn refined_exit_codes_and_reasons_cover_all_states() {
    assert_eq!(exit_code_for_status(TaskStatus::Completed), 0);
    assert_eq!(exit_code_for_status(TaskStatus::Failed), 2);
    assert_eq!(exit_code_for_status(TaskStatus::NeedsInput), 3);
    assert_eq!(exit_code_for_status(TaskStatus::NeedsHuman), 4);
    assert_eq!(exit_code_for_status(TaskStatus::TimedOut), 5);
    assert_eq!(exit_code_for_status(TaskStatus::Cancelled), 6);
    assert_eq!(exit_code_for_status(TaskStatus::CompletedUnreported), 7);

    assert_eq!(DelegateErrorKind::LocalError.exit_code(), 1);
    assert_eq!(DelegateErrorKind::GatewayUnreachable.exit_code(), 10);
    assert_eq!(DelegateErrorKind::WorkspaceConflict.exit_code(), 11);
    assert_eq!(DelegateErrorKind::CdpUnavailable.exit_code(), 12);
    assert_eq!(DelegateErrorKind::GateMismatch.exit_code(), 13);
}

#[test]
fn parses_candidate_models() {
    let parsed =
        parse_web_model_candidates(&["Hydrogen, Pro".into(), "pro".into(), " , Thinking ".into()]);
    assert_eq!(parsed, vec!["Hydrogen", "Pro", "Thinking"]);
}

#[test]
fn parses_and_clamps_ready_timeout_secs() {
    use super::watchdog::parse_ready_timeout_secs;
    assert_eq!(parse_ready_timeout_secs(None), 60);
    assert_eq!(parse_ready_timeout_secs(Some("")), 60);
    assert_eq!(parse_ready_timeout_secs(Some("invalid")), 60);
    assert_eq!(parse_ready_timeout_secs(Some("0")), 1);
    assert_eq!(parse_ready_timeout_secs(Some("45")), 45);
    assert_eq!(parse_ready_timeout_secs(Some("999")), 300);
}

#[test]
fn cross_review_gating_verdict_parsing_and_outcome_application_work() {
    let cfg = CrossReviewConfig {
        enabled: true,
        fail_on_blocker: true,
        max_fix_rounds: 1,
    };
    let ok_build = json!({
        "task_id": "t_build",
        "status": "completed",
        "acceptance_passed": true,
        "changed_files": ["src/lib.rs"],
    });
    assert!(should_run_cross_review(
        Some(TaskTemplate::Build),
        &ok_build,
        cfg
    ));
    assert!(should_run_cross_review(
        Some(TaskTemplate::ReconBuild),
        &ok_build,
        cfg
    ));
    assert!(!should_run_cross_review(
        Some(TaskTemplate::Review),
        &ok_build,
        cfg
    ));
    assert!(!should_run_cross_review(
        Some(TaskTemplate::Build),
        &ok_build,
        CrossReviewConfig::default()
    ));

    let failed_acc = json!({"status": "completed", "acceptance_passed": false});
    assert!(!should_run_cross_review(
        Some(TaskTemplate::Build),
        &failed_acc,
        cfg
    ));

    let approve_res = json!({
        "status": "completed",
        "summary": "NIT: minor style note\nVERDICT: APPROVE"
    });
    let approved = parse_review_verdict(&approve_res);
    assert!(approved.approved);
    assert!(approved.blockers.is_empty());

    let reject_res = json!({
        "status": "completed",
        "summary": "- BLOCKER: null deref in src/lib.rs:42\n- WARNING: unused import\nVERDICT: CHANGES_REQUESTED"
    });
    let rejected = parse_review_verdict(&reject_res);
    assert!(!rejected.approved);
    assert_eq!(rejected.blockers.len(), 1);
    assert!(rejected.blockers[0].contains("null deref"));

    let fix_prompt = build_review_fix_prompt(&rejected, 1);
    assert!(fix_prompt.contains("round 1"));
    assert!(fix_prompt.contains("null deref"));

    let review_prompt = build_cross_review_prompt("Implement feature X", &ok_build);
    assert!(review_prompt.contains("src/lib.rs"));
    assert!(review_prompt.contains("VERDICT: APPROVE"));

    let mut blocking_out = ok_build.clone();
    apply_cross_review_outcome(&mut blocking_out, &rejected, Some("t_rev"), 1, true);
    assert_eq!(blocking_out["status"], "failed");
    assert_eq!(blocking_out["exit_code"], EXIT_FAILED);
    assert_eq!(blocking_out["exit_reason"], "review_blocker");
    assert_eq!(blocking_out["cross_review"]["verdict"], "changes_requested");
    assert_eq!(blocking_out["cross_review"]["review_task_id"], "t_rev");

    let mut non_blocking_out = ok_build;
    apply_cross_review_outcome(&mut non_blocking_out, &rejected, Some("t_rev"), 1, false);
    assert_eq!(non_blocking_out["status"], "completed");
    assert!(
        !non_blocking_out["risk_points"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}
