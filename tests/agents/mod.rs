use super::supervisor::Decision;
use super::*;
use serde_json::json;
use tempfile::TempDir;

// The fake records environment names only. No real Codex process is launched.
const FAKE: &str = include_str!("../fixtures/fake-codex.sh");
const ACTIONS: &[&str] = &[
    "code",
    "ops",
    "verify",
    "resolve",
    "ask_scope",
    "ask_fixture",
    "ask_criteria",
    "ask_review",
    "fail",
];
const QUESTIONS: &[&str] = &["ask_scope", "ask_fixture", "ask_criteria", "ask_review"];
const FOCUS: &str = "private-focus";
const EVIDENCE: &str = "private-evidence";

struct Fake {
    root: TempDir,
    agents: Agents,
}

impl Fake {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let bin = path.join("mock codex");
        fs::write(&bin, FAKE).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let control = path.join("read only");
        let code = path.join("code work");
        let ops = path.join("ops work");
        for p in [&control, &code, &ops] {
            fs::create_dir(p).unwrap();
        }
        fs::write(path.join("count"), "0").unwrap();
        let agents = Agents::new(bin, control, code, ops, Duration::from_secs(5)).unwrap();
        Self { root, agents }
    }
    fn put(&self, file: &str, value: &str) {
        fs::write(self.root.path().join(file), value).unwrap();
    }
    fn get(&self, file: &str) -> String {
        fs::read_to_string(self.root.path().join(file)).unwrap()
    }
    fn count(&self) -> usize {
        self.get("count").parse().unwrap()
    }
    fn reply(&self, n: usize, value: &Value) {
        self.put(&format!("{n}.reply"), &value.to_string());
    }
    fn decide(&self, n: usize, action: &str, focus: &str) {
        self.reply(n, &json!({"action":action, "focus":focus}));
    }
    fn data(&self, n: usize) -> Value {
        let prompt = self.get(&format!("{n}.stdin"));
        serde_json::from_str(prompt.split_once("\nJSON data:\n").unwrap().1).unwrap()
    }
    fn input(
        &self,
        n: usize,
        ticket: &Value,
        history: &Value,
        answers: &Value,
        focus: Option<&str>,
    ) {
        let data = self.data(n);
        assert_eq!(&data["ticket"], ticket, "ticket at call {n}");
        assert_eq!(&data["history"], history, "validated reports at call {n}");
        assert_eq!(&data["answers"], answers, "answers at call {n}");
        if let Some(focus) = focus {
            assert_eq!(data["focus"], focus, "focus at call {n}");
        }
    }
    fn cleaned(&self, n: usize) {
        let args = self.get(&format!("{n}.args"));
        let argv: Vec<_> = args.lines().collect();
        for flag in ["--output-schema", "--output-last-message"] {
            let path = Path::new(argv[1 + argv.iter().position(|arg| *arg == flag).unwrap()]);
            for dir in [&self.agents.code, &self.agents.ops, &self.agents.control] {
                assert!(!path.starts_with(dir));
            }
            assert!(!path.exists(), "temporary artifact left behind at call {n}");
            assert!(
                !path.parent().unwrap().exists(),
                "private directory left behind at call {n}"
            );
        }
    }
    fn call(&self, n: usize, cwd: &Path, mode: &str, required: &[&str]) -> Value {
        assert_eq!(Path::new(self.get(&format!("{n}.cwd")).trim_end()), cwd);
        let args = self.get(&format!("{n}.args"));
        let argv: Vec<_> = args.lines().collect();
        assert_eq!(argv.first(), Some(&"exec"));
        assert_eq!(argv.last(), Some(&"-"));
        assert!(argv.windows(2).any(|a| a == ["--sandbox", mode]));
        for setting in [
            "approval_policy=\"never\"",
            "web_search=\"disabled\"",
            "sandbox_workspace_write.network_access=false",
            "sandbox_workspace_write.writable_roots=[]",
            "sandbox_workspace_write.exclude_slash_tmp=true",
            "sandbox_workspace_write.exclude_tmpdir_env_var=true",
            "shell_environment_policy.inherit=\"none\"",
        ] {
            assert!(argv.windows(2).any(|a| a == ["-c", setting]), "{setting}");
        }
        if cwd != self.agents.code.as_path() {
            for setting in ["features.shell_tool=false", "features.unified_exec=false"] {
                assert!(
                    argv.windows(2).any(|a| a == ["-c", setting]),
                    "{setting} at call {n}"
                );
            }
        } else if mode == "workspace-write" {
            assert!(!argv.contains(&"features.shell_tool=false"));
        }
        for flag in ["--ephemeral", "--ignore-rules", "--ignore-user-config"] {
            assert!(argv.contains(&flag));
        }
        for marker in ["private-ticket", FOCUS, EVIDENCE, "private-answer"] {
            assert!(!args.contains(marker));
        }
        assert!(!argv.iter().any(|a| matches!(
            *a,
            "--trust"
                | "--add-dir"
                | "--full-auto"
                | "--yolo"
                | "--dangerously-bypass-approvals-and-sandbox"
        )));
        self.cleaned(n);
        for name in self.get(&format!("{n}.env")).lines() {
            assert!(
                matches!(
                    name,
                    "HOME" | "CODEX_HOME" | "PATH" | "CODEX_API_KEY" | "PWD" | "SHLVL" | "_"
                ),
                "unexpected inherited name: {name}"
            );
        }
        let schema: Value = serde_json::from_str(&self.get(&format!("{n}.schema"))).unwrap();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let fields = schema["required"].as_array().unwrap();
        assert_eq!(fields.len(), required.len());
        for &field in required {
            assert!(fields.contains(&json!(field)), "missing required {field}");
            assert_eq!(schema["properties"][field]["type"], "string");
        }
        schema
    }
    fn supervisor(&self, n: usize) {
        let schema = self.call(n, &self.agents.control, "read-only", &["action", "focus"]);
        let actions = schema["properties"]["action"]["enum"].as_array().unwrap();
        assert_eq!(actions.len(), ACTIONS.len());
        for action in ACTIONS {
            assert!(actions.contains(&json!(action)));
        }
    }
    fn worker(&self, n: usize, cwd: &Path, mode: &str) {
        let schema = self.call(n, cwd, mode, &["outcome", "effect", "checks", "evidence"]);
        for field in ["outcome", "effect", "checks"] {
            assert!(schema["properties"][field]["enum"].is_array());
        }
    }
}

fn issue() -> crate::Issue {
    crate::Issue {
        key: "DEMO-1".into(),
        issue_type: "Request".into(),
        summary: "private-ticket".into(),
        description: "quoted \"text\"\n--sandbox\n".into(),
        request: "literal $(echo harmless)".into(),
    }
}

fn report(outcome: &str, effect: &str, checks: &str) -> Value {
    json!({"outcome":outcome, "effect":effect, "checks":checks, "evidence":EVIDENCE})
}
fn record(action: &str, focus: &str, report: &Value) -> Value {
    json!({"action":action, "focus":focus, "report":report})
}
fn public(text: &str) {
    assert!(!text.contains("private-"), "exposed fixture data");
}
fn result_is(result: TicketResult, expected: &str) {
    let (prefix, text) = match result {
        TicketResult::Completed(t) => ("Resolved:", t),
        TicketResult::NeedsInput(t) => ("Clarification needed:", t),
        TicketResult::Failed(t) => ("Failed:", t),
    };
    assert_eq!(prefix, expected, "unexpected result variant");
    public(&text);
    assert!(text.starts_with(prefix), "incorrect public prefix");
}

#[tokio::test]
async fn edit_then_verify_then_resolve_in_the_pinned_workspace() {
    for (action, effect) in [("code", "test_edit"), ("ops", "example_edit")] {
        let f = Fake::new();
        let workspace = if action == "code" {
            &f.agents.code
        } else {
            &f.agents.ops
        };
        let other = if action == "code" {
            &f.agents.ops
        } else {
            &f.agents.code
        };
        let focus = format!("{FOCUS:x<512}");
        let mut edit = report("completed", effect, "not_run");
        edit["evidence"] = json!(format!("{EVIDENCE:x<512}"));
        let checked = report("completed", "already_satisfied", "passed");
        let verification = "private-verify";
        f.decide(1, action, &focus);
        f.reply(2, &edit);
        f.decide(3, "verify", verification);
        f.reply(4, &checked);
        f.decide(5, "resolve", "");
        for n in 1..=5 {
            f.put(&format!("{n}.edit"), "");
        }
        let ticket = issue();
        result_is(f.agents.process(&ticket).await, "Resolved:");
        assert_eq!(f.count(), 5);
        for n in [1, 3, 5] {
            f.supervisor(n);
        }
        f.worker(2, workspace, "workspace-write");
        f.worker(4, workspace, "read-only");
        assert_eq!(
            fs::read_to_string(workspace.join("worker-edit")).unwrap(),
            "fixture edit\n"
        );
        assert!(!other.join("worker-edit").exists());
        assert!(!f.agents.control.join("worker-edit").exists());
        let ticket = serde_json::to_value(ticket).unwrap();
        let first = record(action, &focus, &edit);
        let empty = json!([]);
        f.input(1, &ticket, &empty, &empty, None);
        f.input(2, &ticket, &empty, &empty, Some(&focus));
        f.input(3, &ticket, &json!([first]), &empty, None);
        f.input(4, &ticket, &json!([first]), &empty, Some(verification));
        f.input(
            5,
            &ticket,
            &json!([first, record("verify", verification, &checked)]),
            &empty,
            None,
        );
    }
}

#[tokio::test]
async fn reply_after_blocked_report_resumes_same_run_with_ordered_history_and_answers() {
    let f = Fake::new();
    let blocked = report("blocked", "no_change", "not_run");
    let done = report("completed", "docs_edit", "passed");
    f.decide(1, "ask_scope", "");
    f.decide(2, "code", FOCUS);
    f.reply(3, &blocked);
    f.decide(4, "ask_fixture", "");
    f.decide(5, "code", "private-retry");
    f.reply(6, &done);
    f.decide(7, "resolve", "");
    let mut questions = Vec::new();
    let ticket = issue();
    let result = f
        .agents
        .process_with_input(&ticket, |q| {
            let action: &'static str = q.action;
            let prompt: &'static str = q.prompt;
            public(prompt);
            assert!(!prompt.trim().is_empty());
            questions.push(action);
            Some(format!("private-answer-{action}"))
        })
        .await;
    result_is(result, "Resolved:");
    assert_eq!(questions, ["ask_scope", "ask_fixture"]);
    assert_eq!(f.count(), 7);
    let ticket = serde_json::to_value(ticket).unwrap();
    let scope = json!({"turn":1, "after_steps":0, "action":"ask_scope", "answer":"private-answer-ask_scope"});
    let fixture = json!({"turn":3, "after_steps":1, "action":"ask_fixture", "answer":"private-answer-ask_fixture"});
    let first = record("code", FOCUS, &blocked);
    let answers = json!([scope, fixture]);
    let empty = json!([]);
    f.input(1, &ticket, &empty, &empty, None);
    f.input(2, &ticket, &empty, &json!([scope]), None);
    f.input(3, &ticket, &empty, &json!([scope]), Some(FOCUS));
    f.input(4, &ticket, &json!([first]), &json!([scope]), None);
    f.input(5, &ticket, &json!([first]), &answers, None);
    f.input(6, &ticket, &json!([first]), &answers, Some("private-retry"));
    f.input(
        7,
        &ticket,
        &json!([first, record("code", "private-retry", &done)]),
        &answers,
        None,
    );
}

#[tokio::test]
async fn unanswered_questions_pause_without_delegating() {
    for &action in QUESTIONS {
        let f = Fake::new();
        f.decide(1, action, "");
        let mut asked = false;
        let result = f
            .agents
            .process_with_input(&issue(), |q| {
                assert!(!asked);
                asked = true;
                assert_eq!(q.action, action);
                assert!(!q.prompt.trim().is_empty());
                public(q.prompt);
                None
            })
            .await;
        assert!(asked);
        result_is(result, "Clarification needed:");
        assert_eq!(f.count(), 1);
    }
    let f = Fake::new();
    f.decide(1, "ask_scope", "");
    result_is(f.agents.process(&issue()).await, "Clarification needed:");
    assert_eq!(f.count(), 1);
}

#[tokio::test]
async fn invalid_or_unsuccessful_supervisor_decisions_stop_before_delegation() {
    let long = "x".repeat(513);
    for (action, focus) in [
        ("unknown", ""),
        ("code", ""),
        ("ops", long.as_str()),
        ("resolve", FOCUS),
        ("ask_scope", FOCUS),
        ("fail", FOCUS),
        ("verify", FOCUS),
        ("fail", ""),
    ] {
        let f = Fake::new();
        f.decide(1, action, focus);
        result_is(f.agents.process(&issue()).await, "Failed:");
        assert_eq!(f.count(), 1, "{action}");
    }
    for (reply, exit_error) in [
        ("private-diagnostic", false),
        ("", false),
        (r#"{"action":"code","focus":"private-focus"}"#, true),
    ] {
        let f = Fake::new();
        f.put("1.reply", reply);
        if exit_error {
            f.put("1.fail", "");
        }
        result_is(f.agents.process(&issue()).await, "Failed:");
        assert_eq!(f.count(), 1);
        f.cleaned(1);
    }
}

#[tokio::test]
async fn invalid_worker_reports_and_unsuccessful_exit_stop_the_loop() {
    let good = report("completed", "docs_edit", "passed");
    let mut missing = good.clone();
    missing.as_object_mut().unwrap().remove("evidence");
    let mut empty = good.clone();
    empty["evidence"] = json!("");
    let mut oversized = good.clone();
    oversized["evidence"] = json!("x".repeat(513));
    let mut extra = good.clone();
    extra["private-field"] = json!("private-value");
    for (reply, exit_error) in [
        (missing, false),
        (empty, false),
        (oversized, false),
        (extra, false),
        (report("completed", "docs_edit", "failed"), false),
        (report("completed", "no_change", "not_run"), false),
        (report("completed", "code_edit", "passed"), false),
        (good, true),
    ] {
        let f = Fake::new();
        f.decide(1, "ops", FOCUS);
        f.reply(2, &reply);
        if exit_error {
            f.put("2.fail", "");
        }
        f.decide(3, "resolve", "");
        result_is(f.agents.process(&issue()).await, "Failed:");
        assert_eq!(f.count(), 2, "invalid worker report reached supervisor");
        f.cleaned(2);
    }
}

#[tokio::test]
async fn resolution_requires_the_latest_report_to_be_completed_and_passed() {
    let f = Fake::new();
    f.decide(1, "resolve", "");
    result_is(f.agents.process(&issue()).await, "Failed:");
    assert_eq!(f.count(), 1);
    for latest in [
        report("completed", "docs_edit", "not_run"),
        report("blocked", "no_change", "not_run"),
    ] {
        let f = Fake::new();
        f.decide(1, "code", FOCUS);
        f.reply(2, &report("completed", "code_edit", "passed"));
        f.decide(3, "code", "private-follow-up");
        f.reply(4, &latest);
        f.decide(5, "resolve", "");
        result_is(f.agents.process(&issue()).await, "Failed:");
        assert_eq!(f.count(), 5);
    }
}

#[tokio::test]
async fn invalid_focus_stops_an_otherwise_permitted_decision() {
    let long = "x".repeat(513);
    for (action, focus) in [
        ("verify", ""),
        ("verify", long.as_str()),
        ("resolve", FOCUS),
    ] {
        let f = Fake::new();
        f.decide(1, "code", FOCUS);
        f.reply(2, &report("completed", "code_edit", "passed"));
        f.decide(3, action, focus);
        result_is(f.agents.process(&issue()).await, "Failed:");
        assert_eq!(f.count(), 3);
    }
}

#[tokio::test]
async fn switching_the_pinned_role_never_starts_a_second_worker() {
    for (action, switch) in [("code", "ops"), ("ops", "code")] {
        let f = Fake::new();
        f.decide(1, action, FOCUS);
        f.reply(2, &report("completed", "docs_edit", "not_run"));
        f.decide(3, switch, "private-switch");
        result_is(f.agents.process(&issue()).await, "Failed:");
        assert_eq!(f.count(), 3);
    }
}

#[tokio::test]
async fn an_earlier_answer_does_not_authorize_a_retry_after_a_new_block() {
    let f = Fake::new();
    f.decide(1, "ask_scope", "");
    f.decide(2, "code", FOCUS);
    f.reply(3, &report("blocked", "no_change", "not_run"));
    f.decide(4, "code", "private-retry");
    result_is(
        f.agents
            .process_with_input(&issue(), |_| Some("private-answer".into()))
            .await,
        "Failed:",
    );
    assert_eq!(f.count(), 4);
}

#[tokio::test]
async fn verification_counts_toward_the_four_worker_limit() {
    let f = Fake::new();
    f.decide(1, "code", FOCUS);
    f.reply(2, &report("completed", "code_edit", "not_run"));
    for n in [3, 5, 7, 9] {
        f.decide(n, "verify", &format!("private-verify-{n}"));
        f.reply(n + 1, &report("completed", "already_satisfied", "passed"));
    }
    result_is(f.agents.process(&issue()).await, "Clarification needed:");
    // A final decision may discover the exhausted budget, but must not launch worker five.
    assert!((8..=9).contains(&f.count()));
    f.worker(2, &f.agents.code, "workspace-write");
    for n in [4, 6, 8] {
        f.worker(n, &f.agents.code, "read-only");
    }
}

#[tokio::test]
async fn eight_answered_supervisor_turns_do_not_start_a_ninth_session() {
    let f = Fake::new();
    for n in 1..=8 {
        f.decide(n, QUESTIONS[(n - 1) % QUESTIONS.len()], "");
    }
    f.decide(9, "fail", "");
    let mut answers = Vec::new();
    let result = f
        .agents
        .process_with_input(&issue(), |q| {
            let n = answers.len() + 1;
            let answer = format!("private-answer-{n}");
            assert_eq!(q.action, QUESTIONS[(n - 1) % QUESTIONS.len()]);
            answers.push(json!({"turn":n, "after_steps":0, "action":q.action, "answer":answer}));
            Some(answer)
        })
        .await;
    result_is(result, "Clarification needed:");
    assert_eq!(f.count(), 8);
    assert!(answers.len() >= 7);
    for n in 1..=8 {
        f.supervisor(n);
        assert_eq!(f.data(n)["answers"], json!(&answers[..n - 1]));
    }
}

#[test]
fn replies_are_bounded_strict_objects() {
    for bad in [
        r#"["code","focus"]"#,
        r#"{"action":{"code":null},"focus":"work"}"#,
        r#"{"action":"code","focus":"work","action":"ops"}"#,
        r#"{"action":"unknown","focus":""}"#,
        r#"{"action":"code","focus":"work","extra":"ignored"}"#,
        r#"{"action":"fail"}"#,
        r#"{"action":"fail","focus":""} trailing"#,
    ] {
        assert!(decode::<Decision>(bad.as_bytes()).is_err(), "{bad}");
    }
    let mut bytes = br#"{"action":"fail","focus":""}"#.to_vec();
    bytes.resize(MAX_REPLY, b' ');
    assert!(decode::<Decision>(&bytes).is_ok());
    bytes.push(b' ');
    assert!(decode::<Decision>(&bytes).is_err());
}

#[tokio::test]
async fn limits_request_before_spawn_and_handles_missing_launcher() {
    let f = Fake::new();
    let mut ticket = issue();
    ticket.request = "é".repeat(8193);
    result_is(f.agents.process(&ticket).await, "Clarification needed:");
    assert_eq!(f.count(), 0);
    fs::rename(&f.agents.bin, f.root.path().join("unavailable")).unwrap();
    result_is(f.agents.process(&issue()).await, "Failed:");
    assert_eq!(f.count(), 0);
}

#[test]
fn rejects_nested_or_aliased_workspaces() {
    let f = Fake::new();
    let nested = f.agents.code.join("child");
    fs::create_dir(&nested).unwrap();
    let alias = f.root.path().join("alias");
    std::os::unix::fs::symlink(&f.agents.control, &alias).unwrap();
    for ops in [nested, alias] {
        assert!(Agents::new(
            f.agents.bin.clone(),
            f.agents.control.clone(),
            f.agents.code.clone(),
            ops,
            Duration::from_secs(1)
        )
        .is_err());
    }
}

#[tokio::test]
async fn timeout_kills_the_process_group_even_if_stdin_is_not_consumed() {
    let mut f = Fake::new();
    f.agents.timeout = Duration::from_millis(750);
    f.put("1.stall", "");
    let mut ticket = issue();
    ticket.request = "\n".repeat(16_384);
    ticket.description = ticket.request.clone();
    let result = tokio::time::timeout(Duration::from_secs(2), f.agents.process(&ticket))
        .await
        .unwrap();
    result_is(result, "Failed:");
    assert!(f.root.path().join("1.started").exists());
    f.cleaned(1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !f.root.path().join("1.late").exists(),
        "grandchild survived timeout"
    );
    assert_eq!(f.count(), 1);
}

#[tokio::test]
async fn cancelling_during_a_worker_call_cleans_up_its_subprocesses() {
    let f = Fake::new();
    f.decide(1, "code", FOCUS);
    f.put("2.stall", "");
    let ticket = issue();
    let mut run = Box::pin(f.agents.process(&ticket));
    let started = f.root.path().join("2.started");
    tokio::select! {
        _ = &mut run => panic!("worker returned before cancellation"),
        _ = tokio::time::timeout(Duration::from_secs(3), async {
            while !started.exists() { tokio::time::sleep(Duration::from_millis(10)).await; }
        }) => assert!(started.exists(), "stalled worker never started"),
    }
    drop(run);
    f.cleaned(2);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert!(
        !f.root.path().join("2.late").exists(),
        "grandchild survived cancellation"
    );
    assert_eq!(f.count(), 2);
}

#[tokio::test]
async fn a_new_acceptance_criterion_invalidates_earlier_passing_evidence() {
    let f = Fake::new();
    f.decide(1, "code", FOCUS);
    f.reply(2, &report("completed", "test_edit", "passed"));
    f.decide(3, "ask_criteria", "");
    f.decide(4, "resolve", "");
    let result = f
        .agents
        .process_with_input(&issue(), |_| Some("private-new-criterion".into()))
        .await;
    result_is(result, "Failed:");
    assert_eq!(f.count(), 4);
}
