//! Build direct bd invocations against the bound local store, with no inherited credentials.
use std::{io::ErrorKind, os::unix::fs::PermissionsExt, path::Path, process::Stdio};

use anyhow::{anyhow, ensure, Result};
use tempfile::TempDir;
use tokio::process::Command;

pub(crate) fn bead_id(id: &str) -> Result<()> {
    ensure!(
        id.len() <= 128
            && id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c)),
        "invalid Beads ID"
    );
    Ok(())
}

/// Keep the returned private HOME alive until the command finishes.
/// Callers choose process-group ownership, stdin and output/deadline budgets.
pub(crate) fn command(bin: &Path, project: &Path, args: &[&str]) -> Result<(Command, TempDir)> {
    ensure!(
        bin.is_absolute() && project.is_absolute(),
        "absolute Beads paths required"
    );
    let store = project.join(".beads");
    ensure!(
        store.is_dir()
            && store.canonicalize().ok().as_ref() == Some(&store)
            && matches!(
                store.join("redirect").symlink_metadata(),
                Err(e) if e.kind() == ErrorKind::NotFound
            ),
        "Beads project must own its store"
    );
    let home = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|_| anyhow!("cannot isolate Beads home"))?;
    let mut cmd = Command::new(bin);
    cmd.current_dir(project)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path())
        .env("BEADS_DIR", store)
        .env("BD_ACTOR", "ai-workers")
        .args(args)
        .arg("--json")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    Ok((cmd, home))
}

/// Initialize an empty, dedicated Beads project without inheriting user configuration.
pub(crate) fn init_command(bin: &Path, project: &Path) -> Result<(Command, TempDir)> {
    ensure!(
        bin.is_absolute() && project.is_absolute(),
        "absolute Beads paths required"
    );
    let store = project.join(".beads");
    ensure!(
        matches!(store.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound),
        "Beads project already has a store"
    );
    let home = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|_| anyhow!("cannot isolate Beads home"))?;
    let mut cmd = Command::new(bin);
    cmd.current_dir(project)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path())
        .env("BEADS_DIR", store)
        .env("BD_ACTOR", "ai-workers")
        .args([
            "init",
            "--non-interactive",
            "--skip-agents",
            "--skip-hooks",
            "--no-adopt",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    Ok((cmd, home))
}
