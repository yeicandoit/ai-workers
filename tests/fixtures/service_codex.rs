use std::{
    env, fs,
    path::Path,
    process, thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

use super::{append_line, arg_value, codex_prompt, write_reply};

fn parent_pid() -> libc::pid_t {
    // SAFETY: getppid takes no arguments and has no preconditions.
    unsafe { libc::getppid() }
}

pub(super) fn run(root: &Path) -> Result<()> {
    let parent = parent_pid();
    let data = codex_prompt()?;
    if data["message"].is_string() {
        ensure!(
            env::current_dir()? == root.join("chat-router/control"),
            "unexpected chat router workspace"
        );
        ensure!(data["history"].is_array(), "missing chat history");
        return write_reply(&json!({
            "action": "code",
            "focus": "Apply the authorized local chat request.",
            "reply": "任务将加入队列。"
        }));
    }
    let key = data["ticket"]["key"]
        .as_str()
        .context("missing ticket key")?;
    ensure!(
        Path::new(key).file_name() == Some(key.as_ref()),
        "invalid ticket key"
    );
    let role = if key == "OPS-2" { "ops" } else { "code" };
    let action = match &data["action"] {
        Value::Null => None,
        value => Some(value.as_str().context("invalid action")?),
    };
    let cwd = env::current_dir()?;
    let workspace = if action.is_some() { role } else { "control" };
    ensure!(
        cwd == root.join("work").join(key).join(workspace),
        "unexpected workspace"
    );
    let sandbox = if matches!(action, Some("code" | "ops")) {
        "workspace-write"
    } else {
        "read-only"
    };
    let is_kiro = env::current_exe()?
        .file_name()
        .and_then(|name| name.to_str())
        == Some("service-kiro");
    if is_kiro {
        let args: Vec<_> = env::args().collect();
        ensure!(
            args.iter().any(|arg| arg == "--sandbox"),
            "missing Kiro sandbox"
        );
        ensure!(
            args.iter().any(|arg| arg == "--workspace-trust=untrusted"),
            "workspace config was trusted"
        );
    } else {
        ensure!(arg_value("--sandbox")? == sandbox, "unexpected sandbox");
    }
    append_line(
        &root.join(format!("{key}.calls")),
        action.unwrap_or("supervisor"),
    )?;

    let reply = match action {
        None => {
            let history = data["history"].as_array().context("missing history")?;
            let answers = data["answers"].as_array().context("missing answers")?;
            let next = if history.is_empty() {
                role
            } else if key == "OPS-2" && answers.is_empty() {
                "ask_criteria"
            } else if key == "OPS-2" && history.len() == 1 {
                fs::write(
                    root.join(format!("{key}.resumed")),
                    serde_json::to_vec(&data)?,
                )?;
                "verify"
            } else {
                "resolve"
            };
            let focus = if matches!(next, "code" | "ops" | "verify") {
                "private-focus"
            } else {
                ""
            };
            json!({"action": next, "focus": focus})
        }
        Some("verify") => {
            ensure!(
                fs::read_to_string(cwd.join("example.txt"))? == format!("{key}\n"),
                "unexpected edit"
            );
            json!({
                "outcome": "completed",
                "effect": "already_satisfied",
                "checks": "passed",
                "evidence": "private-verified"
            })
        }
        Some(action) => {
            ensure!(action == role, "unexpected worker role");
            append_line(&cwd.join("example.txt"), key)?;
            fs::File::options()
                .create(true)
                .append(true)
                .open(root.join(format!("{key}.entered")))?
                .set_modified(SystemTime::now())?;
            let release = root.join(format!("{key}.release"));
            let deadline = Instant::now() + Duration::from_secs(90);
            while !release.try_exists()? {
                if parent_pid() != parent || Instant::now() >= deadline {
                    // Expected interruption: bypass the common main's fixture-error log.
                    process::exit(1);
                }
                thread::sleep(Duration::from_millis(25));
            }
            let effect = if role == "ops" {
                "example_edit"
            } else {
                "code_edit"
            };
            json!({"outcome": "completed", "effect": effect, "checks": "passed", "evidence": "private-evidence"})
        }
    };
    eprintln!("private-worker-diagnostic");
    write_reply(&reply)
}
