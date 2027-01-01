use super::{notify, Config, Jira, State, Store, Target};
use crate::service::store::Job;
use ai_workers::{agents::Provider, Issue};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{fs, io, os::unix::fs::PermissionsExt, path::Path, time::Duration};

const CURL: &str = r#"#!/usr/bin/python3 -I
import json, os, sys
from pathlib import Path
from urllib.parse import urlsplit

root = Path(__file__).parent
args = sys.argv[1:]
path = urlsplit(args[args.index('--url') + 1]).path.split('/')
key = path[5]
transition = (json.loads(args[args.index('--data-binary') + 1])['transition']['id']
              if '--data-binary' in args else 'GET')
with (root / 'calls').open('a') as log:
    print(key, transition, file=log)
assert not any('outbox-test-token' in a or 'outbox@example.org' in a for a in args)
assert sys.stdin.read() == 'user = "outbox@example.org:outbox-test-token"\n'
status = root / 'status'
if transition == 'GET':
    current = status.read_text() if status.exists() else '999'
    print(json.dumps({'key': key, 'fields': {'status': {'id': current}}}))
    sys.stdout.write('200')
elif transition == '21' and not (root / 'restarted').exists():
    (root / 'pid.tmp').write_text(str(os.getpid()))
    (root / 'pid.tmp').rename(root / 'failed-pid')
    sys.stdout.write('\n503')
else:
    status.write_text(str(int(transition) + 80))
    sys.stdout.write('\n204')
"#;

fn job(key: &str, jira: bool) -> Result<Job> {
    let mut job = Job::new(
        Issue {
            key: key.into(),
            issue_type: "Task".into(),
            summary: "Outbox test".into(),
            description: String::new(),
            request: "Check status delivery.".into(),
        },
        jira,
    );
    // A reset to Run::default() must be detectable even though no worker runs.
    let mut run = serde_json::to_value(&job.run)?;
    run["ticket_key"] = json!(key);
    run["turn"] = json!(3);
    run["phase"] = json!({"Ended":"Resolved"});
    job.run = serde_json::from_value(run)?;
    Ok(job)
}

fn snapshot(store: &Store) -> Result<Value> {
    store.read(|jobs| Ok(serde_json::to_value(jobs)?))
}

async fn consume_until(
    store: &Store,
    cfg: &Config,
    jira: &Jira,
    done: impl Fn() -> Result<bool>,
) -> Result<()> {
    tokio::select! {
        result = notify(store, cfg, Target::Jira(jira)) => anyhow::bail!("notify exited: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(10), async {
            while !done()? { tokio::time::sleep(Duration::from_millis(5)).await; }
            Ok(())
        }) => result.context("outbox consumer did not reach checkpoint")?,
    }
}

fn failure_processed(pid_file: &Path) -> Result<bool> {
    let pid = match fs::read_to_string(pid_file) {
        Ok(pid) => pid.parse::<u32>()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    // The current-thread consumer reaps curl and handles its 503 in the same poll.
    // SAFETY: signal 0 only checks whether this fixture process still exists.
    Ok(unsafe { libc::kill(pid as libc::pid_t, 0) } == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
}

#[tokio::test]
async fn jira_outbox_retries_in_order_across_consumer_restart() -> Result<()> {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = dir.path();
    let curl = root.join("curl");
    fs::write(&curl, CURL)?;
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o700))?;
    let jira = Jira::for_test(curl);
    let cfg = Config {
        work: root.join("unused-work"),
        project: root.join("unused-project"),
        bd: root.join("unused-bd"),
        provider: Provider::Codex,
        codex: Some(root.join("unused-codex")),
        kiro: None,
        jira_site: Some("https://jira.invalid".into()),
    };
    let store = Store::open(root)?;
    store.edit(|jobs| {
        jobs.push(job("LOCAL-1", false)?);
        jobs.push(job("OPS-7", true)?);
        Ok(())
    })?;
    for state in [State::Queued, State::Running, State::Resolved] {
        store.edit(|jobs| {
            for job in jobs {
                job.transition(state, state.as_str(), false);
            }
            Ok(())
        })?;
    }
    let mut expected = snapshot(&store)?;
    assert_eq!(expected[0]["jira_pending"], json!([]));
    assert_eq!(
        expected[1]["jira_pending"],
        json!(["queued", "running", "resolved"])
    );
    assert_eq!(expected[1]["state"], "resolved");

    consume_until(&store, &cfg, &jira, || {
        failure_processed(&root.join("failed-pid"))
    })
    .await?;
    drop(store);
    let store = Store::open(root)?;
    expected[1]["jira_pending"] = json!(["running", "resolved"]);
    assert_eq!(snapshot(&store)?, expected);

    fs::write(root.join("restarted"), "")?;
    consume_until(&store, &cfg, &jira, || {
        Ok(store.job("OPS-7")?.jira_pending.is_empty())
    })
    .await?;
    expected[1]["jira_pending"] = json!([]);
    assert_eq!(snapshot(&store)?, expected);
    assert_eq!(
        fs::read_to_string(root.join("calls"))?,
        "OPS-7 GET\nOPS-7 20\nOPS-7 GET\nOPS-7 21\nOPS-7 GET\nOPS-7 21\nOPS-7 GET\nOPS-7 25\n"
    );
    Ok(())
}
