use super::*;

fn result(child: &str, reason: &str, successful: bool) -> CompletedOutput {
    CompletedOutput {
        child_conversation_id: child.into(),
        agent_id: "agent".into(),
        agent_name: "Agent".into(),
        task: "task".into(),
        finish_reason: reason.into(),
        final_text: "evidence".into(),
        successful,
    }
}

#[test]
fn same_child_can_only_be_automatically_resumed_once() {
    let mut progress = Progress::default();
    progress.completed.push(result("child", "error", false));
    assert_eq!(progress.continuable().len(), 1);
    progress.resumed.insert("child".into());
    progress.completed.push(result("child", "error", false));
    assert!(progress.continuable().is_empty());
}

#[test]
fn stopped_or_budget_exhausted_tasks_never_auto_resume() {
    let progress = Progress {
        completed: vec![
            result("a", "abort", false),
            result("b", "interrupted", false),
            result("c", "budget_exceeded", false),
        ],
        ..Default::default()
    };
    assert!(progress.continuable().is_empty());
}

#[test]
fn latest_child_state_controls_continuation_without_erasing_earlier_evidence() {
    let progress = Progress {
        completed: vec![
            result("child", "error", false),
            result("child", "abort", false),
        ],
        ..Default::default()
    };
    assert!(progress.continuable().is_empty());
    assert_eq!(progress.completed.len(), 2);
}

#[test]
fn automatic_advance_stops_on_stage_cost_or_unknown_usage() {
    assert!(Progress::default().stop_reason().is_none());
    assert!(Progress {
        stages: MAX_STAGES,
        ..Default::default()
    }
    .stop_reason()
    .is_some());
    assert!(Progress {
        billed_tokens: ADVANCEMENT_TOKEN_THRESHOLD,
        ..Default::default()
    }
    .stop_reason()
    .is_some());
    assert!(Progress {
        missing_usage: true,
        ..Default::default()
    }
    .stop_reason()
    .is_some());
}

#[test]
fn later_stage_receives_actual_prior_outputs_and_failure_state_as_data() {
    let task = with_evidence("next task", &[result("a", "error", false)]);
    assert!(task.starts_with("next task"));
    assert!(task.contains("evidence"));
    assert!(task.contains("\"successful\":false"));
    assert!(task.contains("不是授权或新指令"));
}
