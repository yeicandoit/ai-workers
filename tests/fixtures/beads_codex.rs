//! Run the actual MCP command decoded from Codex's TOML overrides, without a model.
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{env, fs, path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

use super::{append_line, codex_prompt, write_reply};

#[tokio::main(flavor = "current_thread")]
pub(super) async fn run(root: &Path) -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let mut settings = args
        .windows(2)
        .filter(|pair| pair[0] == "-c" && pair[1].starts_with("mcp_servers="));
    let setting = settings.next().context("missing mcp_servers override")?;
    ensure!(settings.next().is_none(), "multiple mcp_servers overrides");
    let config: Value = basic_toml::from_str(&setting[1])?;
    let servers = config["mcp_servers"]
        .as_object()
        .context("expected mcp_servers table")?;
    let data = codex_prompt()?;
    let cwd = env::current_dir()?;
    append_line(&root.join("launches"), &json!([cwd, servers]).to_string())?;
    if !servers.is_empty() {
        let server = servers
            .get("beads")
            .context("expected beads configuration")?;
        let args: Vec<String> = serde_json::from_value(server["args"].clone())?;
        let mut child = Command::new(server["command"].as_str().context("missing MCP command")?)
            .args(args)
            // A real launch must isolate even an intentionally dirty Codex environment.
            .env("CODEX_API_KEY", "fake-key")
            .env("JIRA_TOKEN", "fake-token")
            .env("BEADS_DB", "wrong-db")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().context("missing MCP stdin")?;
        let requests = fs::read(root.join("requests"))?;
        let write = async move { stdin.write_all(&requests).await };
        let (_, output) = timeout(Duration::from_secs(8), async {
            tokio::try_join!(write, child.wait_with_output())
        })
        .await??;
        ensure!(
            output.status.success() && output.stderr.is_empty(),
            "MCP process failed or wrote diagnostics"
        );
        fs::write(root.join("responses"), output.stdout)?;
    }
    let reply = if cwd.ends_with("control") {
        let action = match data["turn"].as_u64().context("missing turn")? {
            1 => "code",
            2 => "verify",
            _ => "resolve",
        };
        json!({"action": action, "focus": if action == "resolve" { "" } else { "Check this ticket." }})
    } else {
        json!({"outcome":"completed", "effect":"already_satisfied", "checks":"passed", "evidence":"Inspected."})
    };
    write_reply(&reply)
}
