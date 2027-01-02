//! Black-box scheduler tests. Only the three external executables are fakes.
#![cfg(unix)]

#[path = "fixtures/install.rs"]
mod fixture_bin;

use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use tempfile::{NamedTempFile, TempDir};

const A: &str = "OPS-1";
const B: &str = "OPS-2"; // Scripted to ask after making one edit.
const C: &str = "OPS-3";
const D: &str = "OPS-90";
const E: &str = "OPS-11"; // Sorts before D, but submitted after D.
const STATES: &[&str] = &[
    "registering",
    "queued",
    "running",
    "needs_input",
    "resolved",
    "failed",
    "review",
];

fn poll(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(40));
    }
}

// File-backed output means even a chatty or wedged child cannot block the test on pipe I/O.
struct Process {
    child: Child,
    stdout: NamedTempFile,
    stderr: NamedTempFile,
}

impl Process {
    fn spawn(mut cmd: Command, dir: &Path) -> Self {
        let [stdout, stderr] = std::array::from_fn(|_| NamedTempFile::new_in(dir).unwrap());
        let child = cmd
            .stdout(stdout.reopen().unwrap())
            .stderr(stderr.reopen().unwrap())
            .spawn()
            .unwrap();
        Self {
            child,
            stdout,
            stderr,
        }
    }

    fn streams(&self) -> (String, String) {
        let out = fs::read_to_string(self.stdout.path()).unwrap();
        let err = fs::read_to_string(self.stderr.path()).unwrap();
        assert!(
            !out.contains("private-") && !err.contains("private-"),
            "public output disclosed fixture data"
        );
        (out, err)
    }

    fn finish(mut self) -> (ExitStatus, String, String) {
        assert!(
            poll(|| self.child.try_wait().unwrap().is_some()),
            "CLI did not exit"
        );
        let status = self.child.wait().unwrap();
        let (out, err) = self.streams();
        (status, out, err)
    }

    fn crash(mut self) {
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "daemon exited unexpectedly"
        );
        self.child.kill().unwrap(); // SIGKILL: no opportunity for graceful persistence.
        self.child.wait().unwrap();
        self.streams();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        Self::with_beads_store(true)
    }

    fn new_uninitialized() -> Self {
        Self::with_beads_store(false)
    }

    fn with_beads_store(initialized: bool) -> Self {
        let f = Self(tempfile::tempdir().unwrap());
        for dir in ["state", "work", "project", "home"] {
            fs::create_dir_all(f.path(dir)).unwrap();
        }
        if initialized {
            fs::create_dir(f.path("project/.beads")).unwrap();
        }
        fs::set_permissions(f.path("state"), fs::Permissions::from_mode(0o700)).unwrap();
        fixture_bin::install(&f.path("bd"));
        fixture_bin::install(&f.path("service-codex"));
        fixture_bin::install(&f.path("service-kiro"));
        f
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.path().join(relative)
    }

    fn command(&self, name: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ai-workers"));
        cmd.current_dir(self.0.path())
            .env_clear()
            .env("PATH", self.0.path())
            .env("HOME", self.path("home"))
            .stdin(Stdio::null())
            .args([name, "--state-dir"])
            .arg(self.path("state"));
        cmd
    }

    fn serve(&self) -> Process {
        let mut cmd = self.command("serve");
        for (flag, dir) in [
            ("--work-root", "work"),
            ("--beads-project", "project"),
            ("--bd", "bd"),
            ("--codex", "service-codex"),
        ] {
            cmd.arg(flag).arg(self.path(dir));
        }
        cmd.args(["--timeout-secs", "90"]);
        Process::spawn(cmd, self.0.path())
    }

    fn serve_with_base(&self, base: &Path) -> Process {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ai-workers"));
        cmd.current_dir(self.0.path())
            .env_clear()
            .env("PATH", self.0.path())
            .env("HOME", self.path("home"))
            .stdin(Stdio::null())
            .args(["serve", "--base-dir"])
            .arg(base)
            .args(["--bd"])
            .arg(self.path("bd"))
            .args(["--codex"])
            .arg(self.path("service-codex"))
            .args(["--timeout-secs", "90"]);
        Process::spawn(cmd, self.0.path())
    }

    fn serve_kiro(&self) -> Process {
        let mut cmd = self.command("serve");
        for (flag, dir) in [
            ("--work-root", "work"),
            ("--beads-project", "project"),
            ("--bd", "bd"),
            ("--kiro", "service-kiro"),
        ] {
            cmd.arg(flag).arg(self.path(dir));
        }
        cmd.args(["--provider", "kiro", "--timeout-secs", "90"]);
        Process::spawn(cmd, self.0.path())
    }

    fn start_kiro(&self) -> Process {
        let mut p = self.serve_kiro();
        assert!(
            poll(|| {
                if let Some(status) = p.child.try_wait().unwrap() {
                    panic!("Kiro serve exited {status}: {:?}", p.streams());
                }
                self.path("state/service.json").is_file()
                    && Process::spawn(self.command("status"), self.0.path())
                        .finish()
                        .0
                        .success()
            }),
            "Kiro serve did not become ready"
        );
        p
    }
    fn start(&self) -> Process {
        let mut p = self.serve();
        assert!(
            poll(|| {
                if let Some(status) = p.child.try_wait().unwrap() {
                    panic!("serve exited {status}: {:?}", p.streams());
                }
                // service.json may already exist when starting a replacement daemon.
                self.path("state/service.json").is_file()
                    && Process::spawn(self.command("status"), self.0.path())
                        .finish()
                        .0
                        .success()
            }),
            "serve did not become ready"
        );
        p
    }

    fn ok(&self, cmd: Command) -> String {
        let (status, out, err) = Process::spawn(cmd, self.0.path()).finish();
        assert!(status.success(), "CLI exited {status}: {err}");
        out
    }

    fn submit(&self, key: &str) {
        let issue = json!({"key": key, "issue_type": "Task", "summary": format!("Offline example {key}"),
                           "description": "private-description", "request": "private-request"});
        let path = self.path(&format!("{key}.json"));
        fs::write(&path, issue.to_string()).unwrap();
        let mut cmd = self.command("submit");
        cmd.arg("--issue").arg(path);
        let receipt: Value = serde_json::from_str(&self.ok(cmd)).unwrap();
        assert_eq!(receipt["key"], key);
        assert_eq!(receipt["bead"], bead(key));
        assert!(STATES.contains(&receipt["state"].as_str().unwrap()));

        // A plausible receipt is not proof of creation. Check the backing store independently.
        assert!(self.bead_status(key).is_string());
    }
    fn chat_queue(&self, input: &str) -> (ExitStatus, String, String) {
        let input_path = self.path("chat-input.txt");
        fs::write(&input_path, input).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ai-workers"));
        cmd.current_dir(self.0.path())
            .env_clear()
            .env("PATH", self.0.path())
            .env("HOME", self.path("home"))
            .args(["chat", "--queue", "--state-dir"])
            .arg(self.path("state"))
            .args(["--base-dir"])
            .arg(self.path("chat-router"))
            .args(["--codex"])
            .arg(self.path("service-codex"))
            .stdin(File::open(input_path).unwrap());
        Process::spawn(cmd, self.0.path()).finish()
    }
    fn bead_status(&self, key: &str) -> Value {
        let mut show = Command::new(self.path("bd"));
        show.current_dir(self.path("project"))
            .env_clear()
            .env("BD_ACTOR", "ai-workers")
            .env("BEADS_DIR", self.path("project/.beads"))
            .args(["show", &bead(key), "--json"]);
        let rows: Vec<Value> = serde_json::from_str(&self.ok(show)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], bead(key));
        rows[0]["status"].clone()
    }
    fn answer(&self, key: &str) {
        let input = self.path("answer.txt");
        fs::write(&input, "private-answer\n").unwrap();
        let mut cmd = self.command("answer");
        cmd.arg(key).stdin(File::open(input).unwrap());
        self.ok(cmd);
    }

    fn status(&self) -> Vec<Value> {
        let rows: Vec<Value> = serde_json::from_str(&self.ok(self.command("status"))).unwrap();
        let mut keys = HashSet::new();
        for row in &rows {
            let key = row["key"].as_str().unwrap();
            assert!(keys.insert(key), "duplicate status for {key}");
            assert_eq!(row["bead"], bead(key));
            assert!(STATES.contains(&row["state"].as_str().unwrap()));
            assert!(row.get("detail").is_some(), "missing status detail: {row}");
            // Check parsed data too, in case the JSON writer escaped a sentinel character.
            assert!(!row.to_string().contains("private-"));
        }
        rows
    }

    fn states(&self, expected: &[(&str, &str)]) {
        let mut last = Vec::new();
        assert!(
            poll(|| {
                self.check_fixture();
                last = self.status();
                expected.iter().all(|(key, state)| {
                    last.iter()
                        .any(|r| r["key"] == *key && r["state"] == *state)
                })
            }),
            "expected {expected:?}, last status {last:?}"
        );
    }

    fn check_fixture(&self) {
        if let Ok(error) = fs::read_to_string(self.path("fixture-error")) {
            panic!("{error}");
        }
    }

    fn entered(&self, key: &str) {
        assert!(
            poll(|| {
                self.check_fixture();
                self.path(&format!("{key}.entered")).exists()
            }),
            "{key} worker did not reach its gate: {:?}",
            self.status()
        );
    }

    fn release(&self, key: &str) {
        fs::write(self.path(&format!("{key}.release")), "").unwrap();
    }

    fn calls(&self, key: &str) -> String {
        fs::read_to_string(self.path(&format!("{key}.calls"))).unwrap_or_else(|e| {
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
            String::new()
        })
    }

    fn check_workspace(&self, key: &str) {
        let assigned = if key == B { "ops" } else { "code" };
        for role in ["control", "code", "ops"] {
            let dir = self.path(&format!("work/{key}/{role}"));
            assert!(dir.is_dir(), "missing {}", dir.display());
            assert_eq!(dir.canonicalize().unwrap(), dir, "redirected workspace");
            let edit = dir.join("example.txt");
            if role == assigned {
                assert_eq!(fs::read_to_string(edit).unwrap(), format!("{key}\n"));
            } else {
                assert!(!edit.exists(), "edit escaped its assigned workspace");
            }
        }
    }
}

fn bead(key: &str) -> String {
    format!("bd-{}", key.to_ascii_lowercase())
}

#[test]
fn serve_creates_service_roots_from_base_dir() {
    let f = Fixture::new();
    let base = f.path("automatic-root");
    let mut daemon = f.serve_with_base(&base);
    assert!(
        poll(|| {
            if let Some(status) = daemon.child.try_wait().unwrap() {
                panic!("serve exited {status}: {:?}", daemon.streams());
            }
            base.join("state/service.json").is_file()
        }),
        "serve did not initialize the base directory"
    );
    for name in ["state", "work", "beads-project"] {
        assert!(base.join(name).is_dir(), "missing {name}");
    }
    assert_eq!(
        fs::metadata(base.join("state"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(base.join("beads-project/.beads").is_dir());
    daemon.crash();
}

#[test]
fn serve_rejects_a_nonempty_uninitialized_beads_project() {
    let f = Fixture::new_uninitialized();
    fs::write(f.path("project/unrelated"), "do not modify").unwrap();
    let (status, _, _) = f.serve().finish();
    assert!(!status.success());
    assert!(!f.path("project/.beads").exists());
    assert!(!f.path("init-count").exists());
}

#[test]
fn serve_initializes_an_empty_beads_project_only_once() {
    let f = Fixture::new_uninitialized();
    let first = f.start();
    assert!(f.path("project/.beads").is_dir());
    assert_eq!(fs::read_to_string(f.path("init-count")).unwrap(), "1");
    first.crash();

    let second = f.start();
    assert_eq!(fs::read_to_string(f.path("init-count")).unwrap(), "1");
    second.crash();
}

#[test]
fn kiro_provider_processes_service_tickets_without_changing_codex_defaults() {
    let f = Fixture::new();
    let daemon = f.start_kiro();
    f.submit(A);
    f.entered(A);
    f.release(A);
    f.states(&[(A, "resolved")]);
    assert_eq!(f.calls(A), "supervisor\ncode\nsupervisor\n");
    f.check_workspace(A);
    daemon.crash();
}

#[test]
fn chat_queue_registers_multiple_tasks_without_waiting_for_workers() {
    let f = Fixture::new();
    let daemon = f.start();
    let (status, out, err) = f.chat_queue("first queued task\nsecond queued task\n/exit\n");
    assert!(status.success(), "chat queue failed: {err}");
    assert!(!out.contains("private-") && !err.contains("private-"));
    let rows = f.status();
    let keys = rows
        .iter()
        .filter_map(|row| row["key"].as_str())
        .filter(|key| key.starts_with("CHAT-"))
        .collect::<Vec<_>>();
    assert_eq!(keys.len(), 2, "chat output: {out}");
    for key in keys {
        assert!(out.contains(key), "missing receipt for {key}: {out}");
        assert!(f.bead_status(key).is_string());
    }
    for name in [
        "chat-router",
        "chat-router/control",
        "chat-router/code",
        "chat-router/ops",
    ] {
        assert_eq!(
            fs::metadata(f.path(name)).unwrap().permissions().mode() & 0o7777,
            0o700
        );
    }
    daemon.crash();
}

#[test]
fn three_workers_overlap_and_each_free_slot_admits_the_oldest_ready_ticket() {
    let f = Fixture::new();
    let daemon = f.start();
    for key in [A, B, C] {
        f.submit(key);
    }
    for key in [A, B, C] {
        f.entered(key);
    }
    f.submit(D);
    f.submit(E);
    f.states(&[
        (A, "running"),
        (B, "running"),
        (C, "running"),
        (D, "queued"),
        (E, "queued"),
    ]);
    assert!(f.calls(D).is_empty() && f.calls(E).is_empty());

    // B parks at a human question. D must start without A/C completing or a human answering B.
    f.release(B);
    f.entered(D);
    f.states(&[
        (A, "running"),
        (B, "needs_input"),
        (C, "running"),
        (D, "running"),
        (E, "queued"),
    ]);
    assert!(f.calls(E).is_empty());
    f.release(D);
    f.entered(E);
    f.states(&[
        (A, "running"),
        (C, "running"),
        (D, "resolved"),
        (E, "running"),
    ]);
    for key in [A, C, E] {
        f.release(key);
    }
    f.states(&[
        (A, "resolved"),
        (B, "needs_input"),
        (C, "resolved"),
        (D, "resolved"),
        (E, "resolved"),
    ]);
    assert!(poll(|| f.bead_status(B) == "blocked"
        && [A, C, D, E].iter().all(|k| f.bead_status(k) == "closed")));
    for key in [A, B, C, D, E] {
        f.check_workspace(key);
    }
    daemon.crash();
}

#[test]
fn restart_preserves_question_and_results_without_replaying_an_interrupted_edit() {
    let f = Fixture::new();
    let first = f.start();
    for key in [A, B, C] {
        f.submit(key);
        f.entered(key);
    }
    f.release(B);
    f.release(C);
    f.states(&[(A, "running"), (B, "needs_input"), (C, "resolved")]);
    let before = [A, B, C].map(|k| f.calls(k));
    f.check_workspace(A); // The worker has already edited, but is still waiting to report.
    first.crash();

    let binding = f.path("state/service.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&binding).unwrap()).unwrap();
    assert!(config.get("mcp").is_none());
    config["mcp"] = json!(f.path("retired-beads-mcp"));
    let legacy = serde_json::to_vec(&config).unwrap();
    fs::write(&binding, &legacy).unwrap();

    let second = f.start();
    let mut recovered = Vec::new();
    assert!(
        poll(|| {
            recovered = f.status();
            recovered
                .iter()
                .any(|r| r["key"] == A && matches!(r["state"].as_str(), Some("review" | "failed")))
        }),
        "interrupted ticket did not stop for review: {recovered:?}"
    );
    assert_eq!(fs::read(&binding).unwrap(), legacy);
    f.states(&[(B, "needs_input"), (C, "resolved")]);
    assert_eq!([A, B, C].map(|k| f.calls(k)), before);

    f.answer(B);
    f.states(&[(B, "resolved"), (C, "resolved")]);
    let resumed: Value =
        serde_json::from_slice(&fs::read(f.path(&format!("{B}.resumed"))).unwrap()).unwrap();
    assert_eq!(resumed["ticket"]["key"], B);
    assert_eq!(
        resumed["history"],
        json!([{"action":"ops","focus":"private-focus","report": {
            "outcome":"completed", "effect":"example_edit", "checks":"passed", "evidence":"private-evidence"
        }}])
    );
    assert_eq!(
        resumed["answers"],
        json!([{"action":"ask_criteria","turn":2,"after_steps":1,"answer":"private-answer"}])
    );
    assert_eq!(f.calls(A), before[0]);
    assert_eq!(f.calls(C), before[2]);
    assert_eq!(
        f.calls(B),
        format!("{}supervisor\nverify\nsupervisor\n", before[1])
    );
    for key in [A, B, C] {
        f.check_workspace(key);
    }
    second.crash();
}

#[test]
fn a_second_daemon_cannot_take_over_a_live_state_directory() {
    let f = Fixture::new();
    let owner = f.start();
    f.submit(A);
    f.entered(A);
    let (status, _, _) = f.serve().finish();
    assert!(
        !status.success(),
        "second serve succeeded while owner was live"
    );
    f.release(A);
    f.states(&[(A, "resolved")]);
    assert_eq!(f.calls(A), "supervisor\ncode\nsupervisor\n");
    owner.crash();
}

#[test]
fn queued_work_survives_restart_without_duplicate_submission_or_execution() {
    let f = Fixture::new();
    let first = f.start();
    for key in [A, B, C, D] {
        f.submit(key);
    }
    for key in [A, B, C] {
        f.entered(key);
    }
    f.states(&[(D, "queued")]);
    let mut duplicate = f.command("submit");
    duplicate.arg("--issue").arg(f.path(&format!("{D}.json")));
    assert!(!Process::spawn(duplicate, f.0.path()).finish().0.success());
    first.crash();
    let second = f.start();
    f.entered(D);
    f.release(D);
    f.states(&[(A, "review"), (B, "review"), (C, "review"), (D, "resolved")]);
    assert_eq!(f.calls(D), "supervisor\ncode\nsupervisor\n");
    assert!(poll(
        || f.bead_status(A) == "blocked" && f.bead_status(D) == "closed"
    ));
    second.crash();
}
