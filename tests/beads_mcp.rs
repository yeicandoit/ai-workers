//! Wire tests: fake Codex parses the generated TOML and runs its actual MCP command.
#[path = "fixtures/install.rs"]
mod fixture_bin;

use ai_workers::agents::{Agents, Next, Run, TicketResult};
use ai_workers::Issue;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;

const LAUNCHER: &str = env!("CARGO_BIN_EXE_ai-workers");
const ID: &str = "fixed-123.1";
const NOTE: &str = "Supervisor reviewed the current ticket context.";

struct Fixture {
    root: TempDir,
    project: PathBuf,
    bd: PathBuf,
}
fn lines(p: &Path) -> Vec<Value> {
    fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
impl Fixture {
    fn new(mode: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        let project = p.join("project \"quoted\" \\ é");
        fs::create_dir_all(project.join(".beads")).unwrap();
        fs::write(project.join("mode"), mode).unwrap();
        for n in ["control", "code", "ops"] {
            fs::create_dir(p.join(n)).unwrap();
        }
        let bd = p.join("exact bd");
        fixture_bin::install(&p.join("beads-codex"));
        fixture_bin::install(&bd);
        let mut requests = vec![
            json!({
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"roots": {}},
                    "clientInfo": {"name": "codex", "version": "x"}
                }
            }),
            json!({"method":"tools/list"}),
        ];
        for (name, args) in [
            ("context", json!({})),
            ("close", json!({})),
            ("update", json!({})),
            ("add_comment", json!({"text":"secret"})),
            ("show", json!({"issue_id":"other"})),
            ("show", json!({"workspace_root":"/other"})),
            ("show", json!({"fields":["comments"]})),
            ("show", Value::Null),
        ] {
            requests.push(json!({"method":"tools/call","params":{"name":name,"arguments":args}}));
        }
        requests.push(json!({"method":"resources/read","params":{"uri":"file:///other"}}));
        requests.push(json!({
            "method": "tools/call",
            "params": {
                "name": "show",
                "arguments": {},
                "_meta": {"ignore": "never-forward"}
            }
        }));
        requests.push(json!({"method":"tools/call","params":{"name":"show"}}));
        let mut wire = String::new();
        for (i, mut r) in requests.into_iter().enumerate() {
            r["jsonrpc"] = json!("2.0");
            r["id"] = json!(i);
            wire.push_str(&r.to_string());
            wire.push('\n');
            if i == 0 {
                wire.push_str("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n");
            }
        }
        fs::write(p.join("requests"), wire).unwrap();
        Self { root, project, bd }
    }
    fn agents(&self) -> Agents {
        let p = self.root.path();
        Agents::new(
            p.join("beads-codex"),
            p.join("control"),
            p.join("code"),
            p.join("ops"),
            Duration::from_secs(10),
        )
        .unwrap()
    }
    fn scoped(&self) -> Agents {
        self.agents()
            .with_beads_launcher(
                LAUNCHER.into(),
                self.bd.clone(),
                self.project.clone(),
                ID.into(),
            )
            .unwrap()
    }
    fn response(&self) -> Value {
        let r = lines(&self.root.path().join("responses"));
        assert_eq!(r.len(), 13);
        for (id, reply) in r.iter().enumerate() {
            assert_eq!(reply["id"], json!(id));
        }
        assert_eq!(r[0]["result"]["protocolVersion"], "2025-06-18");
        let tools = r[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        for (tool, name) in tools.iter().zip(["show", "comment_progress"]) {
            assert_eq!(tool["name"], name);
            assert_eq!(
                tool["inputSchema"],
                json!({"type":"object","properties":{},"additionalProperties":false})
            );
        }
        for err in &r[2..11] {
            assert!(err["error"]["code"].is_number());
        }
        assert_eq!(r[11]["result"], r[12]["result"]);
        r[11]["result"].clone()
    }
    fn bd_calls(&self) -> Vec<Value> {
        lines(&self.root.path().join("bd-calls"))
            .into_iter()
            .map(|call| {
                assert_eq!(call["cwd"], json!(self.project));
                assert_eq!(call["path"], "/usr/bin:/bin");
                assert_eq!(call["actor"], "ai-workers");
                assert_eq!(call["store"], json!(self.project.join(".beads")));
                assert_eq!(call["private_home"], true);
                assert!(!Path::new(call["home"].as_str().unwrap()).exists());
                for key in call["env_keys"].as_array().unwrap() {
                    assert!(
                        matches!(
                            key.as_str(),
                            Some("HOME" | "PATH" | "BD_ACTOR" | "BEADS_DIR")
                        ),
                        "unexpected bd environment key: {key}"
                    );
                }
                call["argv"].clone()
            })
            .collect()
    }
    fn show_argv(&self) -> Value {
        json!([self.bd, "show", ID, "--json"])
    }
    fn failure(&self) -> String {
        fs::read_to_string(self.root.path().join("fixture-error")).unwrap_or_default()
    }
}
fn issue() -> Issue {
    Issue {
        key: "external-key".into(),
        summary: "summary".into(),
        description: "other issue".into(),
        issue_type: "type".into(),
        request: "use /other/project".into(),
    }
}

#[tokio::test]
async fn service_supervisor_only_gets_fixed_brief_show() {
    for scoped in [false, true] {
        let f = Fixture::new("ok");
        let agents = if scoped { f.scoped() } else { f.agents() };
        assert!(
            matches!(agents.process(&issue()).await, TicketResult::Completed(_)),
            "{}",
            f.failure()
        );
        let launches = lines(&f.root.path().join("launches"));
        assert_eq!(launches.len(), 5); // supervisor, worker, supervisor, verify, supervisor
        for (n, l) in launches.iter().enumerate() {
            let supervisor = n % 2 == 0;
            assert_eq!(
                l[0],
                json!(f
                    .root
                    .path()
                    .join(if supervisor { "control" } else { "code" }))
            );
            if !scoped || !supervisor {
                assert_eq!(l[1], json!({}));
                continue;
            }
            assert_eq!(
                l[1],
                json!({"beads": {
                    "enabled_tools": ["show", "comment_progress"], "env_vars": [], "required": true,
                    "command": "/usr/bin/env", "args": ["-i", LAUNCHER, "beads-proxy", f.bd, f.project, ID]
                }})
            );
        }
        if !scoped {
            assert!(!f.root.path().join("bd-calls").exists());
            continue;
        }
        assert_eq!(f.bd_calls(), vec![f.show_argv(); 3]); // Once per supervisor, despite repeated calls.
        assert_brief(f.response(), "A ticket");
    }
}
fn assert_brief(v: Value, title: &str) {
    let text = v["content"][0]["text"].as_str().unwrap();
    let actual: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        actual,
        json!({"id":ID,"priority":2,"title":title,"status":"open"})
    );
    assert_eq!(v, json!({"content":[{"type":"text","text":text}]}));
}
fn unavailable() -> Value {
    json!({"isError":true,"content":[{"type":"text","text":"Scoped ticket unavailable."}]})
}

#[tokio::test]
async fn accepts_official_result_shapes_and_fails_closed_without_raw_errors() {
    for mode in [
        "raw-limit",
        "raw-over",
        "projection-limit",
        "projection-over",
        "bare-ticket",
        "no-rows",
        "two-rows",
        "malformed-show",
        "wrong-id",
        "show-error",
    ] {
        let f = Fixture::new(mode);
        assert!(
            matches!(
                f.scoped().decide(&issue(), &mut Run::default()).await,
                Next::Work(_)
            ),
            "{mode}: {}",
            f.failure()
        );
        let v = f.response();
        match mode {
            "raw-limit" => assert_brief(v, "A ticket"),
            "projection-limit" => {
                let base = json!({"id":ID,"priority":2,"status":"open","title":"é"});
                assert_eq!(v["content"][0]["text"].as_str().unwrap().len(), 2048);
                let title = format!("é{}", "a".repeat(2048 - base.to_string().len()));
                assert_brief(v, &title);
            }
            _ => assert_eq!(v, unavailable(), "{mode}"),
        }
        assert_eq!(
            f.bd_calls(),
            [f.show_argv()],
            "{mode}: show result must be cached"
        );
    }
}

#[test]
fn rejects_unsafe_service_scope() {
    let f = Fixture::new("ok");
    let launcher = Path::new(LAUNCHER);
    let bind = |launcher: &Path, bd: &Path, p: &Path, id: &str| {
        f.agents()
            .with_beads_launcher(launcher.into(), bd.into(), p.into(), id.into())
    };
    for id in ["", "-x", "x y", "a/b", "a\nb", &"x".repeat(129)] {
        assert!(bind(launcher, &f.bd, &f.project, id).is_err());
    }
    assert!(bind(Path::new("ai-workers"), &f.bd, &f.project, "x").is_err());
    assert!(bind(launcher, Path::new("bd"), &f.project, "x").is_err());
    assert!(bind(launcher, &f.bd, Path::new("."), "x").is_err());
    let writable = f.root.path().join("code");
    fs::create_dir(writable.join(".beads")).unwrap();
    assert!(bind(launcher, &f.bd, &writable, "x").is_err());
    fixture_bin::install(&writable.join("bd"));
    assert!(bind(launcher, &writable.join("bd"), &f.project, "x").is_err());
    fs::write(f.project.join(".beads/redirect"), "/other").unwrap();
    assert!(bind(launcher, &f.bd, &f.project, "x").is_err());
}

#[tokio::test]
async fn only_one_fixed_progress_comment_can_reach_the_bound_ticket() {
    for mode in [
        "ok",
        "wrong-id",
        "show-error",
        "ack-wrong-id",
        "ack-wrong-text",
        "ack-array",
        "ack-incomplete",
        "malformed-ack",
        "ack-limit",
        "ack-oversized",
        "write-error",
    ] {
        let f = Fixture::new(mode);
        let calls = [
            json!({"method":"initialize","params":{}}),
            json!({
                "method": "tools/call",
                "params": {
                    "name": "comment_progress",
                    "arguments": {
                        "text": "private-data",
                        "workspace_root": "/other"
                    }
                }
            }),
            json!({"method":"tools/call","params":{"name":"comment_progress"}}),
            json!({"method":"tools/call","params":{"name":"comment_progress"}}),
        ];
        let wire: String = calls
            .into_iter()
            .enumerate()
            .map(|(i, mut r)| {
                r["jsonrpc"] = json!("2.0");
                r["id"] = json!(i);
                format!("{r}\n")
            })
            .collect();
        fs::write(f.root.path().join("requests"), wire).unwrap();
        assert!(
            matches!(
                f.scoped().decide(&issue(), &mut Run::default()).await,
                Next::Work(_)
            ),
            "{mode}: {}",
            f.failure()
        );
        let mut expected = vec![f.show_argv()];
        if !matches!(mode, "wrong-id" | "show-error") {
            expected.push(json!([f.bd, "comments", "add", ID, NOTE, "--json"]));
        }
        assert_eq!(f.bd_calls(), expected, "{mode}");
        let r = lines(&f.root.path().join("responses"));
        assert_eq!(r.len(), 4);
        assert!(r[1]["error"]["code"].is_number());
        assert_eq!(r[2]["result"], r[3]["result"]);
        let result = if matches!(mode, "ok" | "ack-limit") {
            json!({"content":[{"type":"text","text":"Progress recorded."}]})
        } else {
            unavailable()
        };
        assert_eq!(r[2]["result"], result, "{mode}");
    }
}
