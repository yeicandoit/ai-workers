use super::{Agents, Issue, Next, Run, TicketResult};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, time::Duration};
use tempfile::TempDir;

fn fixture(replies: &[Value]) -> (TempDir, Agents, Issue) {
    let root = tempfile::tempdir().unwrap();
    let p = root.path();
    let bin = p.join("fake");
    fs::write(&bin, include_str!("../fixtures/fake-codex.sh")).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    let [control, code, ops] = ["control", "code", "ops"].map(|dir| p.join(dir));
    for dir in [&control, &code, &ops] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(p.join("count"), "0").unwrap();
    for (i, reply) in replies.iter().enumerate() {
        fs::write(p.join(format!("{}.reply", i + 1)), reply.to_string()).unwrap();
    }
    let agents = Agents::new(bin, control, code, ops, Duration::from_secs(5)).unwrap();
    let issue = serde_json::from_str(include_str!("../../examples/local-ops.json")).unwrap();
    (root, agents, issue)
}

fn calls(root: &TempDir) -> usize {
    fs::read_to_string(root.path().join("count"))
        .unwrap()
        .parse()
        .unwrap()
}

fn restored(run: &Run) -> Run {
    serde_json::from_slice(&serde_json::to_vec(run).unwrap()).unwrap()
}

#[tokio::test]
async fn resume_after_each_handoff_without_replaying_calls() {
    let edit = json!({"outcome":"completed", "effect":"example_edit", "checks":"not_run", "evidence":"private-edit"});
    let (root, agents, ticket) = fixture(&[
        json!({"action":"ops", "focus":"private-focus"}),
        edit.clone(),
        json!({"action":"ask_criteria", "focus":""}),
        json!({"action":"verify", "focus":"private-verify"}),
        json!({"outcome":"completed", "effect":"already_satisfied", "checks":"passed", "evidence":"private-check"}),
        json!({"action":"resolve", "focus":""}),
    ]);
    let mut run = Run::default();
    assert!(run.answer("no question yet").is_err());
    let Next::Work(assignment) = agents.decide(&ticket, &mut run).await else {
        panic!("expected ops assignment")
    };
    assert_eq!(calls(&root), 1);
    let step = agents.work(assignment).await.unwrap();
    assert_eq!(calls(&root), 2);
    run = restored(&run);
    run.record(step);
    run = restored(&run);
    let Next::Ask(q) = agents.decide(&ticket, &mut run).await else {
        panic!("expected question")
    };
    assert_eq!(q.action, "ask_criteria");
    run = restored(&run);
    for invalid in ["  ", "private\nanswer", &"é".repeat(513)] {
        assert!(run.answer(invalid).is_err());
    }
    let Next::Ask(saved) = agents.decide(&ticket, &mut run).await else {
        panic!("lost saved question")
    };
    assert_eq!((saved.action, saved.prompt), (q.action, q.prompt));
    assert_eq!(calls(&root), 3);
    run.answer("  private-answer  ").unwrap();
    assert!(run.answer("duplicate").is_err());
    run = restored(&run);
    let Next::Work(verify) = agents.decide(&ticket, &mut run).await else {
        panic!("expected verify assignment")
    };
    let prompt = fs::read_to_string(root.path().join("4.stdin")).unwrap();
    let data: Value = serde_json::from_str(prompt.split_once("\nJSON data:\n").unwrap().1).unwrap();
    assert_eq!(data["turn"], 3);
    assert_eq!(data["remaining_workers"], 3);
    assert_eq!(data["remaining_turns_after_this"], 5);
    assert_eq!(data["pinned_role"], "ops");
    assert_eq!(
        data["history"],
        json!([{"action":"ops", "focus":"private-focus", "report":edit}])
    );
    assert_eq!(
        data["answers"],
        json!([{"turn":2, "after_steps":1, "action":"ask_criteria", "answer":"private-answer"}])
    );
    run.record(agents.work(verify).await.unwrap());
    for _ in 0..2 {
        run = restored(&run);
        let Next::End(TicketResult::Completed(text)) = agents.decide(&ticket, &mut run).await
        else {
            panic!("expected resolution")
        };
        assert!(text.contains("Step 2:"));
        assert!(!text.contains("private-"));
        assert_eq!(calls(&root), 6);
    }
}

#[tokio::test]
async fn interrupted_or_invalid_work_never_relaunches_the_worker() {
    let (root, agents, ticket) = fixture(&[
        json!({"action":"ops", "focus":"private-focus"}),
        json!({"outcome":"completed", "effect":"code_edit", "checks":"passed", "evidence":"private-edit"}),
    ]);
    let mut run = Run::default();
    let Next::Work(assignment) = agents.decide(&ticket, &mut run).await else {
        panic!("expected work")
    };
    let mut interrupted = restored(&run);
    let Next::End(TicketResult::Failed(text)) = agents.decide(&ticket, &mut interrupted).await
    else {
        panic!("expected failure")
    };
    assert_eq!(calls(&root), 1);
    assert!(agents.work(assignment).await.is_err());
    assert_eq!(calls(&root), 2);
    assert_eq!(run.worker_failed().into_comment(), text);
    assert!(text.starts_with("Failed: the worker did not return a usable report."));
    assert!(!text.contains("private-"));
}
