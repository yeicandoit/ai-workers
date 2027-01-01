//! Cargo builds this multi-call executable for integration tests. Its installed name
//! selects which external program a particular test directory is standing in for.
mod beads_codex;
mod proxy_bd;
mod service_bd;
mod service_codex;

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::{
    env, fs,
    io::{self, Write},
    path::Path,
};

fn append_line(path: &Path, line: &str) -> Result<()> {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(format!("{line}\n").as_bytes())?;
    Ok(())
}

fn arg_value(flag: &str) -> Result<String> {
    env::args()
        .skip_while(|arg| arg != flag)
        .nth(1)
        .with_context(|| format!("missing {flag}"))
}

fn codex_prompt() -> Result<Value> {
    let input = io::read_to_string(io::stdin().lock())?;
    let (_, data) = input
        .split_once("\nJSON data:\n")
        .context("missing prompt payload")?;
    Ok(serde_json::from_str(data)?)
}

fn write_reply(reply: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(reply)?;
    if let Some(path) = env::args()
        .skip_while(|arg| arg != "--output-last-message")
        .nth(1)
    {
        // The Codex adapter owns the original result descriptor.
        fs::write(path, bytes)?;
    } else {
        // Kiro headless writes its final reply to stdout.
        io::stdout().lock().write_all(&bytes)?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let exe = env::current_exe()?;
    let root = exe.parent().context("missing fixture directory")?;
    let result = match exe.file_name().and_then(|name| name.to_str()) {
        Some("beads-codex") => beads_codex::run(root),
        Some("service-codex") | Some("service-kiro") => service_codex::run(root),
        Some("exact bd") => return proxy_bd::run(root),
        Some("bd") => return service_bd::run(root),
        _ => bail!("unknown fixture name"),
    };
    if let Err(error) = &result {
        append_line(&root.join("fixture-error"), &format!("{error:#}"))?;
    }
    result
}
