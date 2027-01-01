use std::{collections::BTreeMap, env, fs::File, io, path::Path};

use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::NamedTempFile;

#[derive(Parser)]
#[command(name = "bd", disable_help_subcommand = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Create {
        #[arg(long)]
        title: String,
        #[arg(long = "type", value_parser = ["task"])]
        kind: String,
        #[arg(long)]
        external_ref: String,
        #[arg(long, value_parser = ["-"])]
        body_file: String,
    },
    Ready {
        #[arg(long, value_parser = ["0"])]
        limit: String,
    },
    Show {
        id: String,
    },
    Update {
        id: String,
        #[arg(long, required_unless_present = "status", conflicts_with = "status")]
        claim: bool,
        #[arg(long, value_parser = ["open", "in_progress", "blocked", "closed"])]
        status: Option<String>,
        #[arg(long)]
        assignee: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct Bead {
    id: String,
    status: String,
    assignee: String,
}

impl Bead {
    fn ready(&self) -> bool {
        self.status == "open" && self.assignee.is_empty()
    }
}

pub(super) fn run(_root: &Path) -> Result<()> {
    let store = env::current_dir()?.join(".beads");
    ensure!(
        store.is_dir()
            && env::var_os("BEADS_DIR").as_deref().map(Path::new) == Some(store.as_path()),
        "invalid BEADS_DIR"
    );
    let actor = env::var("BD_ACTOR")?;
    ensure!(actor == "ai-workers", "unexpected BD_ACTOR");
    // Remove exactly one --json, which the caller may place anywhere in argv.
    let mut args: Vec<_> = env::args_os().collect();
    let index = args[1..]
        .iter()
        .position(|a| a == "--json")
        .context("bd requires --json")?;
    args.remove(index + 1);
    let cli = Cli::try_parse_from(args)?;

    // Lock a separate inode: persisting the temporary file replaces the data inode.
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(store.join("fixture.lock"))?;
    lock.lock()?;
    let path = store.join("fixture.json");
    let mut beads: BTreeMap<String, Bead> = match File::open(&path) {
        Ok(file) => serde_json::from_reader(file)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e.into()),
    };
    let mut changed = false;
    let result = match cli.command {
        Command::Create {
            title,
            external_ref,
            ..
        } => {
            ensure!(
                title == format!("Offline example {external_ref}"),
                "unexpected title"
            );
            ensure!(
                io::read_to_string(io::stdin().lock())?
                    == "private-description\n\nRequest:\nprivate-request",
                "unexpected body"
            );
            let id = format!("bd-{}", external_ref.to_lowercase());
            ensure!(!beads.contains_key(&id), "duplicate bead");
            let result = json!({"id": id, "status": "open"});
            beads.insert(
                id.clone(),
                Bead {
                    id,
                    status: "open".into(),
                    assignee: String::new(),
                },
            );
            changed = true;
            result
        }
        Command::Ready { .. } => json!(beads.values().filter(|b| b.ready()).collect::<Vec<_>>()),
        Command::Show { id } => json!(beads.get(&id).as_slice()),
        Command::Update {
            id,
            claim,
            status,
            assignee,
        } => {
            if claim {
                let bead = beads
                    .get_mut(&id)
                    .filter(|b| b.ready())
                    .context("bead is not claimable")?;
                bead.status = "in_progress".into();
                bead.assignee = actor;
                changed = true;
            } else {
                let status = status.context("missing --status")?;
                ensure!(
                    assignee.is_none() || (status == "open" && assignee.as_deref() == Some("")),
                    "unexpected assignee"
                );
                if let Some(bead) = beads.get_mut(&id) {
                    if status == "open" {
                        bead.assignee.clear();
                    }
                    bead.status = status;
                    changed = true;
                }
            }
            json!(beads.get(&id).as_slice())
        }
    };
    if changed {
        let mut tmp = NamedTempFile::new_in(&store)?;
        serde_json::to_writer(tmp.as_file_mut(), &beads)?;
        tmp.persist(path)?;
    }
    drop(lock);
    println!("{result}");
    Ok(())
}
