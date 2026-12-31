use super::*;
use tempfile::TempDir;

// Records only environment NAMES, never a real credential. Replies and injected
// failures live next to the fake executable, not in an inherited environment.
const FAKE: &str = r#"#!/bin/sh
set -eu
base=${0%/*}
n=$(cat "$base/count")
n=$((n+1))
printf '%s' "$n" > "$base/count"
p="$base/$n"
pwd -P > "$p.cwd"
printf '%s\n' "$@" > "$p.args"
env | sed 's/=.*//' > "$p.env"
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output-schema) cp "$2" "$p.schema"; shift 2;;
        --output-last-message) out=$2; shift 2;;
        --sandbox) mode=$2; shift 2;;
        *) shift;;
    esac
done
if [ -f "$p.stall" ]; then
    (sleep 2; echo survived > "$p.late") &
    echo ready > "$p.started"
    wait
fi
cat > "$p.stdin"
if [ "$mode" = workspace-write ] && [ -f "$p.edit" ]; then
    printf 'fixture edit\n' > worker-edit
fi
printf '%s\n' 'private-process-diagnostic' >&2
printf '%s\n' 'private-stdout' '{"kind":"dev"}'
if [ -f "$p.reply" ]; then cat "$p.reply" > "$out"; fi
if [ -f "$p.fail" ]; then exit 7; fi
"#;

struct Fake { root: TempDir, agents: Agents }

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
        for p in [&control, &code, &ops] { fs::create_dir(p).unwrap(); }
        fs::write(path.join("count"), "0").unwrap();
        let agents = Agents::new(bin, control, code, ops, Duration::from_secs(5)).unwrap();
        Self { root, agents }
    }
    fn put(&self, file: &str, value: &str) { fs::write(self.root.path().join(file), value).unwrap(); }
    fn get(&self, file: &str) -> String { fs::read_to_string(self.root.path().join(file)).unwrap() }
    fn data(&self, n: usize) -> Value {
        let prompt = self.get(&format!("{n}.stdin"));
        serde_json::from_str(prompt.split_once("\nJSON data:\n").unwrap().1).unwrap()
    }
    fn call(&self, n: usize, cwd: &Path, mode: &str, required: &[&str]) {
        assert_eq!(Path::new(self.get(&format!("{n}.cwd")).trim_end()), cwd);
        let args = self.get(&format!("{n}.args"));
        let argv: Vec<_> = args.lines().collect();
        assert_eq!(argv.first(), Some(&"exec"));
        assert_eq!(argv.last(), Some(&"-"));
        assert!(argv.windows(2).any(|a| a == ["--sandbox", mode]));
        for setting in ["approval_policy=\"never\"", "web_search=\"disabled\"",
            "sandbox_workspace_write.network_access=false", "sandbox_workspace_write.writable_roots=[]",
            "sandbox_workspace_write.exclude_slash_tmp=true", "sandbox_workspace_write.exclude_tmpdir_env_var=true",
            "shell_environment_policy.inherit=\"none\""] {
            assert!(argv.windows(2).any(|a| a == ["-c", setting]), "{setting}");
        }
        for flag in ["--ephemeral", "--ignore-rules", "--ignore-user-config"] { assert!(argv.contains(&flag)); }
        assert!(!args.contains("private-ticket"));
        assert!(!argv.iter().any(|a| matches!(*a, "--trust" | "--add-dir" | "--full-auto" | "--yolo" | "--dangerously-bypass-approvals-and-sandbox")));
        for flag in ["--output-schema", "--output-last-message"] {
            let path = Path::new(argv[1 + argv.iter().position(|arg| *arg == flag).unwrap()]);
            for dir in [&self.agents.code, &self.agents.ops, &self.agents.control] { assert!(!path.starts_with(dir)); }
            assert!(!path.exists(), "temporary artifact left behind");
        }
        let schema: Value = serde_json::from_str(&self.get(&format!("{n}.schema"))).unwrap();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], json!(required));
        for k in required { assert!(schema["properties"][*k]["enum"].is_array()); }
        for name in self.get(&format!("{n}.env")).lines() {
            assert!(matches!(name, "HOME" | "CODEX_HOME" | "PATH" | "CODEX_API_KEY" | "PWD" | "SHLVL" | "_"), "unexpected inherited name: {name}");
        }
    }
}

fn issue() -> crate::Issue {
    crate::Issue {
        key: "DEMO-1".into(), issue_type: "Request".into(), summary: "private-ticket".into(),
        description: "quoted \"text\"\n--sandbox\n".into(), request: "literal $(echo harmless)".into(),
    }
}

#[tokio::test]
async fn routes_dev_bug_env_and_runs_worker_then_synthesis() {
    for (kind, effect, role, change) in [("dev", "code_edit", "Code", "Local code edited."),
        ("bug", "test_edit", "Code", "Local tests edited."),
        ("env", "example_edit", "Ops", "Offline example configuration edited.")] {
        let f = Fake::new();
        f.put("1.reply", &json!({"kind":kind}).to_string());
        let report = json!({"outcome":"completed", "effect":effect, "checks":"not_run"});
        f.put("2.reply", &report.to_string());
        f.put("2.edit", "");
        f.put("3.reply", r#"{"next":"review_diff"}"#);
        let ticket = issue();
        let result = f.agents.handle(&ticket).await;
        assert_eq!(result, format!("{role} worker reported completed. {change} Local checks were not run. Review the workspace diff."));
        assert_eq!(f.get("count"), "3");
        let worker = if kind == "env" { &f.agents.ops } else { &f.agents.code };
        f.call(1, &f.agents.control, "read-only", &["kind"]);
        f.call(2, worker, "workspace-write", &["outcome", "effect", "checks"]);
        f.call(3, &f.agents.control, "read-only", &["next"]);
        assert_eq!(fs::read_to_string(worker.join("worker-edit")).unwrap(), "fixture edit\n");
        assert!(!f.agents.control.join("worker-edit").exists());
        assert_eq!(f.get("2.args").contains("features.shell_tool=false"), kind == "env");
        let data = serde_json::to_value(&ticket).unwrap();
        assert_eq!(f.data(1), data);
        assert_eq!(f.data(2), json!({"kind": kind, "ticket": data}));
        assert_eq!(f.data(3), json!({"kind": kind, "report": report}));
    }
}

#[tokio::test]
async fn unclear_and_invalid_triage_never_delegate() {
    for (reply, exit_error, expect) in [
        (r#"{"kind":"unclear"}"#, false, CLARIFY), (r#"{"kind":"dev"}"#, true, TRIAGE_FAILED),
        (r#"{"kind":"env","text":"private-ticket"}"#, false, TRIAGE_FAILED),
        ("non-json diagnostic", false, TRIAGE_FAILED), ("", false, TRIAGE_FAILED),
    ] {
        let f = Fake::new();
        f.put("1.reply", reply);
        if exit_error { f.put("1.fail", ""); }
        assert_eq!(f.agents.handle(&issue()).await, expect);
        assert_eq!(f.get("count"), "1");
    }
}

#[tokio::test]
async fn invalid_worker_reports_and_unsuccessful_exit_never_reach_synthesis() {
    for (reply, exit_error) in [
        (r#"{"outcome":"completed","effect":"docs_edit","checks":"failed"}"#, false),
        (r#"{"outcome":"completed","effect":"no_change","checks":"not_run"}"#, false),
        (r#"{"outcome":"completed","effect":"code_edit","checks":"passed"}"#, false), // wrong for ops
        (r#"{"outcome":"completed","effect":"docs_edit","checks":"passed"}"#, true),
    ] {
        let f = Fake::new();
        f.put("1.reply", r#"{"kind":"env"}"#);
        f.put("2.reply", reply);
        if exit_error { f.put("2.fail", ""); }
        assert_eq!(f.agents.handle(&issue()).await, WORKER_FAILED);
        assert_eq!(f.get("count"), "2");
    }
}

#[tokio::test]
async fn final_cannot_upgrade_or_leak_and_can_fail_without_losing_report() {
    for (status, checks, next, exit_error, expected) in [
        ("blocked", "not_run", r#"{"next":"supply_fixture"}"#, false, "Code worker reported blocked. Documentation edited. Local checks were not run. Provide a non-sensitive local example."),
        ("blocked", "not_run", r#"{"next":"review_diff"}"#, false, "Code worker reported blocked. Documentation edited. Local checks were not run. Clarify the authorized local scope."),
        ("blocked", "not_run", r#"{"outcome":"completed","next":"none"}"#, false, "Code worker reported blocked. Documentation edited. Local checks were not run. Clarify the authorized local scope."),
        ("failed", "failed", r#"{"next":"review_diff"}"#, false, "Code worker reported failed. Documentation edited. Local checks failed. Inspect the workspace for partial changes before retrying."),
        ("completed", "passed", "private-process-diagnostic", false, "Code worker reported completed. Documentation edited. Local checks passed. Review the workspace diff."),
        ("completed", "not_run", r#"{"next":"review_diff"}"#, true, "Code worker reported completed. Documentation edited. Local checks were not run. Run the relevant local checks before accepting the work."),
    ] {
        let f = Fake::new();
        f.put("1.reply", r#"{"kind":"bug"}"#);
        f.put("2.reply", &json!({"outcome":status,"effect":"docs_edit","checks":checks}).to_string());
        f.put("3.reply", next);
        if exit_error { f.put("3.fail", ""); }
        assert_eq!(f.agents.handle(&issue()).await, expected);
        assert_eq!(f.get("count"), "3");
    }
}

#[test]
fn replies_are_bounded_strict_objects() {
    for bad in [r#"["dev"]"#, r#"{"kind":{"dev":null}}"#, r#"{"kind":"dev","kind":"bug"}"#,
        r#"{"kind":"unknown"}"#, "{}", r#"{"kind":"dev"} trailing"#] {
        assert!(decode::<Triage>(bad.as_bytes()).is_err(), "{bad}");
    }
    let mut bytes = br#"{"kind":"dev"}"#.to_vec();
    bytes.resize(MAX_REPLY, b' ');
    assert!(decode::<Triage>(&bytes).is_ok());
    bytes.push(b' ');
    assert!(decode::<Triage>(&bytes).is_err());
}

#[tokio::test]
async fn limits_request_before_spawn_and_handles_missing_launcher() {
    let f = Fake::new();
    let mut ticket = issue();
    ticket.request = "é".repeat(8193);
    assert!(f.agents.handle(&ticket).await.starts_with("Clarification needed:"));
    assert_eq!(f.get("count"), "0");
    fs::rename(&f.agents.bin, f.root.path().join("unavailable")).unwrap();
    assert_eq!(f.agents.handle(&issue()).await, TRIAGE_FAILED);
}

#[test]
fn rejects_nested_or_aliased_workspaces() {
    let f = Fake::new();
    let nested = f.agents.code.join("child");
    fs::create_dir(&nested).unwrap();
    let alias = f.root.path().join("alias");
    std::os::unix::fs::symlink(&f.agents.control, &alias).unwrap();
    for ops in [nested, alias] {
        assert!(Agents::new(f.agents.bin.clone(), f.agents.control.clone(), f.agents.code.clone(), ops, Duration::from_secs(1)).is_err());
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
    let result = tokio::time::timeout(Duration::from_secs(2), f.agents.handle(&ticket)).await.unwrap();
    assert_eq!(result, TRIAGE_FAILED);
    assert!(f.root.path().join("1.started").exists());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!f.root.path().join("1.late").exists(), "grandchild survived timeout");
    assert_eq!(f.get("count"), "1");
}
