//! Exercise the installed-style command line, not `Agents` directly.
#![cfg(unix)]

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

use serde_json::{json, Value};
use tempfile::TempDir;

const TICKET: &str = include_str!("../examples/local-ops.json");
const FAKE: &str = include_str!("fixtures/fake-codex.sh");
const KIRO: &str = include_str!("fixtures/fake-kiro.sh");

const OPS: &str = r#"{"action":"ops","focus":"Edit the offline example only."}"#;
const VERIFY: &str = r#"{"action":"verify","focus":"Check the offline example."}"#;
const CODE: &str = r#"{"action":"code","focus":"Check the authorized local change."}"#;
const ASK_SCOPE: &str = r#"{"action":"ask_scope","focus":""}"#;
const RESOLVE: &str = r#"{"action":"resolve","focus":""}"#;
const PASSED: &str = r#"{"outcome":"completed","effect":"already_satisfied","checks":"passed","evidence":"private-check-evidence"}"#;

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let f = Self(tempfile::tempdir().unwrap());
        for dir in ["control", "code", "ops"] {
            fs::create_dir(f.0.path().join(dir)).unwrap();
        }
        f.put("codex", FAKE);
        fs::set_permissions(f.0.path().join("codex"), fs::Permissions::from_mode(0o700)).unwrap();
        f.put("count", "0");
        f
    }

    fn put(&self, name: &str, content: &str) {
        fs::write(self.0.path().join(name), content).unwrap();
    }

    fn get(&self, name: &str) -> String {
        fs::read_to_string(self.0.path().join(name)).unwrap()
    }

    fn replies(&self, replies: &[&str]) {
        for (i, reply) in replies.iter().enumerate() {
            self.put(&format!("{}.reply", i + 1), reply);
        }
    }

    fn data(&self, call: usize) -> Value {
        let prompt = self.get(&format!("{call}.stdin"));
        let (_, data) = prompt.split_once("\nJSON data:\n").unwrap();
        serde_json::from_str(data).unwrap()
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        self.put("input", stdin);
        Command::new(env!("CARGO_BIN_EXE_ai-workers"))
            .current_dir(self.0.path())
            .env_clear() // Never inherit a provider key or resolve a real Codex from PATH.
            .env("PATH", self.0.path())
            .args([
                "--control-dir",
                "control",
                "--code-dir",
                "code",
                "--ops-dir",
                "ops",
            ])
            .args(args)
            .stdin(File::open(self.0.path().join("input")).unwrap())
            .output()
            .unwrap()
    }
}

fn streams(output: Output, expected_code: i32) -> (String, String) {
    assert_eq!(output.status.code(), Some(expected_code), "{output:?}");
    let out = String::from_utf8(output.stdout).unwrap();
    let err = String::from_utf8(output.stderr).unwrap();
    // Neither fake diagnostics nor private ticket, answer, or evidence text is public.
    assert!(!out.contains("private-") && !err.contains("private-"));
    (out, err)
}

#[test]
fn issue_file_resolves_after_verification_and_edits_only_the_ops_workspace() {
    let f = Fixture::new();
    f.put("ticket.json", TICKET);
    f.replies(&[
        OPS,
        r#"{"outcome":"completed","effect":"example_edit","checks":"not_run","evidence":"private-edit-evidence"}"#,
        VERIFY,
        PASSED,
        RESOLVE,
    ]);
    f.put("2.edit", "");
    // Make --codex necessary; the default executable no longer exists on the test PATH.
    fs::rename(f.0.path().join("codex"), f.0.path().join("mock codex")).unwrap();
    let (out, err) = streams(
        f.run(&["--issue", "ticket.json", "--codex", "./mock codex"], ""),
        0,
    );
    assert!(out.starts_with("Resolved:"), "{out}");
    assert!(err.is_empty());
    assert_eq!(f.get("count"), "5");
    assert_eq!(f.get("ops/worker-edit"), "fixture edit\n");
    for dir in ["control", "code"] {
        assert!(!f.0.path().join(dir).join("worker-edit").exists());
    }
    let initial = f.data(1);
    assert_eq!(
        initial["ticket"],
        serde_json::from_str::<Value>(TICKET).unwrap()
    );
    assert_eq!(initial["history"], json!([]));
    assert_eq!(initial["answers"], json!([]));
    assert_eq!(f.data(5)["history"].as_array().unwrap().len(), 2);
}

#[test]
fn kiro_provider_uses_a_private_headless_sandboxed_session_and_validates_stdout_json() {
    let f = Fixture::new();
    f.put("ticket.json", TICKET);
    f.put("kiro", KIRO);
    fs::set_permissions(f.0.path().join("kiro"), fs::Permissions::from_mode(0o700)).unwrap();
    f.replies(&[
        OPS,
        r#"{"outcome":"completed","effect":"example_edit","checks":"not_run","evidence":"private-edit-evidence"}"#,
        VERIFY,
        PASSED,
        RESOLVE,
    ]);
    let (out, err) = streams(
        f.run(
            &[
                "--issue",
                "ticket.json",
                "--provider",
                "kiro",
                "--kiro",
                "./kiro",
            ],
            "",
        ),
        0,
    );
    assert!(out.starts_with("Resolved:"), "{out}");
    assert!(err.is_empty());
    assert_eq!(f.get("count"), "5");

    for n in [1, 3, 5] {
        let args = f.get(&format!("{n}.args"));
        assert!(args.lines().eq([
            "chat",
            "--v3",
            "--no-interactive",
            "--sandbox",
            "--workspace-trust=untrusted",
        ]));
        assert!(!args.contains("--trust-tools="));
    }
    assert!(f
        .get("2.args")
        .contains("--trust-tools=read_file,write_file,str_replace"));
    assert!(f.get("4.args").contains("--trust-tools=read_file"));
    for n in 1..=5 {
        let env = f.get(&format!("{n}.env"));
        assert!(
            env.lines().all(|name| matches!(
                name,
                "HOME" | "KIRO_HOME" | "KIRO_API_KEY" | "PATH" | "PWD" | "SHLVL" | "_"
            )),
            "{env}"
        );
    }
    let prompt = f.get("1.stdin");
    assert!(prompt.contains("Return exactly one JSON object") && prompt.contains("JSON Schema"));
    assert_eq!(
        f.data(1)["ticket"],
        serde_json::from_str::<Value>(TICKET).unwrap()
    );
}

#[test]
fn kiro_provider_rejects_a_non_json_final_reply() {
    let f = Fixture::new();
    f.put("kiro", KIRO);
    fs::set_permissions(f.0.path().join("kiro"), fs::Permissions::from_mode(0o700)).unwrap();
    f.replies(&["this is not a JSON decision"]);
    let (out, err) = streams(
        f.run(&["--provider", "kiro", "--kiro", "./kiro"], TICKET),
        1,
    );
    assert!(out.starts_with("Failed:"), "{out}");
    assert!(err.is_empty());
    assert_eq!(f.get("count"), "1");
}

#[test]
fn stdin_reports_clarification_blocked_and_failure_with_distinct_exit_codes() {
    let cases: &[(&[&str], i32, &str)] = &[
        (&[ASK_SCOPE], 3, "Clarification needed:"),
        (
            &[
                CODE,
                r#"{"outcome":"blocked","effect":"no_change","checks":"not_run","evidence":"private-blocker"}"#,
                r#"{"action":"ask_fixture","focus":""}"#,
            ],
            3,
            "Clarification needed:",
        ),
        (
            &[
                CODE,
                r#"{"outcome":"failed","effect":"no_change","checks":"failed","evidence":"private-failure"}"#,
                r#"{"action":"fail","focus":""}"#,
            ],
            1,
            "Failed:",
        ),
        (&[CODE, "invalid worker report"], 1, "Failed:"),
    ];
    for &(replies, code, prefix) in cases {
        let f = Fixture::new();
        f.replies(replies);
        let (out, err) = streams(f.run(&[], TICKET), code);
        assert!(out.starts_with(prefix), "{out}");
        assert!(err.is_empty());
        assert_eq!(f.get("count"), replies.len().to_string());
    }
}

#[test]
fn interactive_answer_reaches_supervisor_before_any_worker_in_the_same_run() {
    for answer in [
        "private-scope: inspect the local example only".to_owned(),
        "é".repeat(512),
    ] {
        let f = Fixture::new();
        f.put("ticket.json", TICKET);
        f.replies(&[ASK_SCOPE, CODE, PASSED, RESOLVE]);
        let input = format!("{answer}\r\nunused second line\n");
        let (out, err) = streams(
            f.run(&["--interactive", "--issue", "ticket.json"], &input),
            0,
        );
        assert!(out.starts_with("Resolved:"));
        assert!(err
            .strip_prefix("ask_scope: ")
            .is_some_and(|prompt| !prompt.trim().is_empty()));
        assert!(!out.contains(err.trim()));
        assert_eq!(f.get("count"), "4");

        let first_turn = f.data(1)["turn"].as_u64().unwrap();
        let next = f.data(2);
        assert_eq!(next["turn"], first_turn + 1);
        assert_eq!(next["history"], json!([]));
        assert_eq!(
            next["answers"],
            json!([{
                "turn": first_turn, "after_steps": 0, "action": "ask_scope", "answer": answer
            }])
        );
        let workspace = fs::canonicalize(f.0.path().join("code")).unwrap();
        assert_eq!(std::path::Path::new(f.get("3.cwd").trim_end()), workspace);
    }
}

#[test]
fn interactive_blank_eof_or_oversize_stops_without_a_worker() {
    for input in [
        String::new(),
        " \t\r\nunused answer\n".to_owned(),
        format!("{} \n", "é".repeat(512)),
        "x".repeat(8192),
    ] {
        let f = Fixture::new();
        f.put("ticket.json", TICKET);
        f.replies(&[ASK_SCOPE]);
        let (out, err) = streams(
            f.run(&["--interactive", "--issue", "ticket.json"], &input),
            3,
        );
        assert!(out.starts_with("Clarification needed:"));
        assert!(err.starts_with("ask_scope: "));
        assert_eq!(f.get("count"), "1");
    }
}

#[test]
fn interactive_requires_an_explicit_non_stdin_issue() {
    let f = Fixture::new();
    for args in [&["--interactive"][..], &["--interactive", "--issue", "-"]] {
        let (out, err) = streams(f.run(args, TICKET), 2);
        assert!(out.is_empty());
        assert!(err.contains("--interactive") && err.contains("--issue"));
        assert_eq!(f.get("count"), "0");
    }
}

#[test]
fn invalid_ticket_data_is_rejected_without_echoing_it_or_starting_codex() {
    let f = Fixture::new();
    let mut extra: Value = serde_json::from_str(TICKET).unwrap();
    extra["private-field-name"] = json!(true);
    let mut blank: Value = serde_json::from_str(TICKET).unwrap();
    blank["request"] = json!(" \t\n");
    for (input, message) in [
        ("{private-malformed".to_owned(), "JSON"),
        (r#"{"key":"private-incomplete"}"#.to_owned(), "JSON"),
        (extra.to_string(), "JSON"),
        (blank.to_string(), "request 不能为空"),
    ] {
        let (out, err) = streams(f.run(&[], &input), 1);
        assert!(out.is_empty());
        assert!(err.contains(message) && !err.contains("private-"), "{err}");
        assert_eq!(f.get("count"), "0");
    }
}

#[test]
fn raw_json_limit_is_inclusive_and_counts_bytes_before_parsing() {
    let f = Fixture::new();
    f.replies(&[ASK_SCOPE]);
    let mut input = TICKET.to_owned();
    input.push_str(&" ".repeat(256 * 1024 - input.len()));
    let (out, _) = streams(f.run(&["--issue", "-"], &input), 3);
    assert!(out.starts_with("Clarification needed:"));
    assert_eq!(f.get("count"), "1");
    input.push(' ');
    let (out, err) = streams(f.run(&["--issue", "-"], &input), 1);
    assert!(out.is_empty() && err.contains("256 KiB"));
    assert_eq!(
        f.get("count"),
        "1",
        "oversize input started another process"
    );
}

#[test]
fn usage_file_and_initialization_errors_do_not_launch_workers() {
    let f = Fixture::new();
    for (args, code, message) in [
        (["--timeout-secs", "0"], 2, "--timeout-secs"),
        (["--issue", "missing.json"], 1, "无法打开"),
        (["--codex", "./missing"], 1, "无法初始化"),
    ] {
        let (out, err) = streams(f.run(&args, TICKET), code);
        assert!(out.is_empty() && err.contains(message), "{err}");
        assert_eq!(f.get("count"), "0");
    }
}
