//! Direct bd CLI used by the downstream MCP wire tests. One process per command.
use anyhow::{bail, Result};
use serde_json::json;
use std::{
    env, fs,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

pub(super) fn run(root: &Path) -> Result<()> {
    let cwd = env::current_dir()?;
    let argv: Vec<_> = env::args().collect();
    // Record the environment allowlist without persisting unknown (possibly secret) values.
    let keys: Vec<_> = env::vars_os()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    let home = env::var_os("HOME").map(std::path::PathBuf::from);
    let private_home = home.as_deref().is_some_and(|h| {
        h.is_absolute()
            && h.is_dir()
            && h.ancestors().take(2).any(|p| {
                p.metadata()
                    .is_ok_and(|m| m.permissions().mode() & 0o077 == 0)
            })
    });
    super::append_line(&root.join("bd-calls"), &json!({
        "cwd": cwd, "argv": argv, "env_keys": keys, "home": home, "private_home": private_home,
        "path": env::var("PATH").ok(), "actor": env::var("BD_ACTOR").ok(), "store": env::var("BEADS_DIR").ok(),
    }).to_string())?;

    let mode = fs::read_to_string(cwd.join("mode"))?;
    let args: Vec<_> = argv[1..].iter().map(String::as_str).collect();
    let (result, fail) = match args.as_slice() {
        ["show", id, "--json"] => {
            let mut ticket = json!({"id":id,"title":"A ticket","status":"open","priority":2});
            if matches!(mode.as_str(), "projection-limit" | "projection-over") {
                // Only title changes; all bytes outside its contents belong to the projection.
                ticket["title"] = json!("é"); // A byte limit must not count characters.
                let padding =
                    2048 + usize::from(mode == "projection-over") - ticket.to_string().len();
                ticket["title"] = json!(format!("é{}", "a".repeat(padding)));
            }
            ticket["dependencies"] = json!([{"id":"never-forward"}]);
            if mode == "wrong-id" {
                ticket["id"] = json!("other-issue");
            }
            let rows = match mode.as_str() {
                "bare-ticket" => ticket,
                "no-rows" => json!([]),
                "two-rows" => json!([ticket, ticket]),
                _ => json!([ticket]),
            };
            (rows, mode == "show-error")
        }
        ["comments", "add", id, note, "--json"] => {
            let mut ack = json!({"id":"c-42", "issue_id":id, "text":note, "author":"ai-workers"});
            match mode.as_str() {
                "ack-wrong-id" => ack["issue_id"] = json!("other-issue"),
                "ack-wrong-text" => ack["text"] = json!(format!("{note} (edited)")),
                "ack-array" => ack = json!([ack]),
                "ack-incomplete" => ack = json!({"id":42,"author":"ai-workers"}),
                _ => {}
            }
            (ack, mode == "write-error")
        }
        _ => bail!("unexpected bd arguments"),
    };

    let mut bytes = serde_json::to_vec(&result)?;
    match (args[0], mode.as_str()) {
        // A truncated prefix is still valid JSON; count all stdout bytes before parsing.
        ("show", "raw-limit") | ("comments", "ack-limit") => bytes.resize(256 * 1024, b' '),
        ("show", "raw-over") | ("comments", "ack-oversized") => bytes.resize(256 * 1024 + 1, b' '),
        ("show", "malformed-show") | ("comments", "malformed-ack") => {
            bytes.extend_from_slice(b" private trailing diagnostic");
        }
        _ => {}
    }
    io::stdout().lock().write_all(&bytes)?;
    eprintln!("private bd diagnostic");
    if fail {
        bail!("unsuccessful bd exit after valid JSON");
    }
    Ok(())
}
