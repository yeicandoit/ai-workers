//! Service-side only. Callers authorize the project/ticket and serialize syncs per ticket.
//! Beads needs a trusted absolute `bd` and initialized local project, with no cross-project
//! routing, redirects, or untrusted hooks/config. Keep both outside writable agent roots.
//! Pin a CLI supporting bare `--json` (create: object; show/update/ready: arrays),
//! `create --title --type --external-ref --body-file -`, `update --claim`/`--status`,
//! and `ready --limit 0` (all rows). The service claims as `ai-workers`.
//!
//! Jira is off if ALL of JIRA_BASE_URL, JIRA_EMAIL, JIRA_API_TOKEN and JIRA_STATE_MAP
//! are unset. Otherwise require all four. Use an admin-configured HTTPS site origin
//! (e.g. `https://example.atlassian.net`), a least-privilege Cloud bot email and its
//! site-compatible API token. JIRA_STATE_MAP is a JSON object with queued, running,
//! needs_input, review, failed and resolved keys. Each value has this shape:
//! `{"status_id":"10001","transition_id":"31"}`. Supply actual workflow IDs, not names.
//! The configured transition must lead directly to that status without extra fields.
//! Uses /usr/bin/curl, the system CA store, no proxy/redirects and Cloud REST v3.
//! Do not pass Jira credentials to workers or put them in the Beads project.

use std::collections::{HashMap, HashSet};
use std::env;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use ai_workers::Issue;
use anyhow::{anyhow, ensure, Result};
use serde::{de::DeserializeOwned, Deserialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REPLY: usize = 1024 * 1024;
const MAX_READY: usize = 16 * MAX_REPLY;

// Kill the group on cancellation, oversize output or deadline, including helpers
// that still hold a pipe. Do not reap the group leader until its pipes are drained.
struct ProcessGroup(Child);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0.id() {
            // SAFETY: process_group(0) gave this still-unreaped child its own group.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

fn restricted(bin: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd.as_std_mut().process_group(0);
    cmd
}

async fn run(mut cmd: Command, input: &[u8], max: usize, timeout: Duration) -> Result<Vec<u8>> {
    let mut child = ProcessGroup(
        cmd.spawn()
            .map_err(|_| anyhow!("cannot start integration CLI"))?,
    );
    let mut stdin = child.0.stdin.take().expect("piped stdin");
    let stdout = child.0.stdout.take().expect("piped stdout");
    let io = async {
        let write = async move {
            stdin
                .write_all(input)
                .await
                .map_err(|_| anyhow!("integration input failed"))
        };
        let read = async move {
            let mut bytes = Vec::new();
            stdout
                .take(max as u64 + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| anyhow!("integration output failed"))?;
            ensure!(bytes.len() <= max, "integration response too large");
            Ok(bytes)
        };
        let ((), bytes) = tokio::try_join!(write, read)?;
        let status = child
            .0
            .wait()
            .await
            .map_err(|_| anyhow!("integration wait failed"))?;
        ensure!(status.success(), "integration CLI failed");
        Ok(bytes)
    };
    tokio::time::timeout(timeout, io)
        .await
        .map_err(|_| anyhow!("integration deadline exceeded"))?
}

fn json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|_| anyhow!("invalid integration JSON"))
}

pub(super) use crate::bd_cli::bead_id;

pub(super) struct Beads {
    pub(super) bin: PathBuf,
    pub(super) project: PathBuf,
}

#[derive(Deserialize)]
struct Id {
    id: String,
}
#[derive(Deserialize)]
struct Record {
    id: String,
    status: String,
}

fn record(bytes: &[u8], id: &str) -> Result<Record> {
    let [row]: [Record; 1] = json(bytes)?;
    ensure!(row.id == id, "unexpected Beads record");
    Ok(row)
}

impl Beads {
    pub(super) async fn initialize(&self) -> Result<()> {
        let (mut cmd, _home) = crate::bd_cli::init_command(&self.bin, &self.project)?;
        cmd.as_std_mut().process_group(0);
        run(cmd, &[], MAX_REPLY, CALL_TIMEOUT).await?;
        Ok(())
    }

    async fn bd(&self, args: &[&str], input: &[u8], max: usize) -> Result<Vec<u8>> {
        let (mut cmd, _home) = crate::bd_cli::command(&self.bin, &self.project, args)?;
        cmd.as_std_mut().process_group(0);
        run(cmd, input, max, CALL_TIMEOUT).await
    }

    pub(super) fn validate(issue: &Issue) -> Result<()> {
        let title = issue.summary.trim();
        ensure!(
            !title.is_empty()
                && !title.starts_with('-')
                && issue.summary.len() <= 500
                && !issue.summary.chars().any(char::is_control),
            "invalid Beads title"
        );
        bead_id(&issue.key)?;
        ensure!(
            issue.description.len() <= 16_384
                && issue.request.len() <= 16_384
                && issue.issue_type.len() <= 128
                && !issue.request.trim().is_empty()
                && [&issue.request, &issue.description]
                    .iter()
                    .all(|s| !s.contains('\0')),
            "invalid Beads description"
        );
        Ok(())
    }
    pub(super) async fn create(&self, issue: &Issue) -> Result<String> {
        Self::validate(issue)?;
        let title = issue.summary.trim();
        let body = format!("{}\n\nRequest:\n{}", issue.description, issue.request);
        let bytes = self
            .bd(
                &[
                    "create",
                    "--type",
                    "task",
                    "--title",
                    title,
                    "--external-ref",
                    &issue.key,
                    "--body-file",
                    "-",
                ],
                body.as_bytes(),
                MAX_REPLY,
            )
            .await?;
        let row: Id = json(&bytes)?;
        bead_id(&row.id)?;
        Ok(row.id)
    }

    async fn show(&self, id: &str) -> Result<Record> {
        bead_id(id)?;
        record(&self.bd(&["show", id], &[], MAX_REPLY).await?, id)
    }

    pub(super) async fn claim(&self, id: &str) -> Result<()> {
        self.show(id).await?; // bd accepts abbreviations; only mutate an exact match.
        let row = record(
            &self.bd(&["update", id, "--claim"], &[], MAX_REPLY).await?,
            id,
        )?;
        ensure!(row.status == "in_progress", "Beads did not confirm claim");
        Ok(())
    }

    pub(super) async fn state(&self, id: &str, state: &str) -> Result<()> {
        let target = match state {
            "queued" => "open",
            "running" => "in_progress",
            "needs_input" | "review" | "failed" => "blocked", // gated work must not become ready
            "resolved" => "closed",
            _ => anyhow::bail!("unknown service state"),
        };
        if self.show(id).await?.status != target {
            let mut args = vec!["update", id, "--status", target];
            if state == "queued" {
                args.extend(["--assignee", ""]);
            }
            let row = record(&self.bd(&args, &[], MAX_REPLY).await?, id)?;
            ensure!(row.status == target, "Beads did not confirm status");
        }
        Ok(())
    }

    pub(super) async fn ready(&self) -> Result<HashSet<String>> {
        let rows: Vec<Id> = json(&self.bd(&["ready", "--limit", "0"], &[], MAX_READY).await?)?;
        rows.into_iter()
            .map(|row| {
                bead_id(&row.id)?;
                Ok(row.id)
            })
            .collect()
    }
}

const STATES: [&str; 6] = [
    "queued",
    "running",
    "needs_input",
    "review",
    "failed",
    "resolved",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    status_id: String,
    transition_id: String,
}

pub(super) struct Jira {
    curl: PathBuf,
    base: String,
    // A single curl config directive for stdin. Never derive Debug or log this struct.
    auth: String,
    targets: HashMap<String, Target>,
}

fn valid_number(s: &str) -> bool {
    (1..=20).contains(&s.len()) && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit())
}

pub(super) fn jira_key(key: &str) -> bool {
    key.len() <= 128
        && key.split_once('-').is_some_and(|(project, n)| {
            project.starts_with(|c: char| c.is_ascii_uppercase())
                && project
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                && valid_number(n)
        })
}

impl Jira {
    #[cfg(test)]
    pub(super) fn for_test(curl: PathBuf) -> Self {
        Self {
            curl,
            base: "https://jira.invalid".into(),
            auth: "user = \"outbox@example.org:outbox-test-token\"\n".into(),
            targets: STATES
                .iter()
                .enumerate()
                .map(|(i, state)| {
                    (
                        state.to_string(),
                        Target {
                            status_id: (100 + i).to_string(),
                            transition_id: (20 + i).to_string(),
                        },
                    )
                })
                .collect(),
        }
    }

    pub(super) fn from_env() -> Result<Option<Self>> {
        Self::configured(|name| match env::var(name) {
            Ok(s) => Ok(Some(s)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(anyhow!("invalid Jira configuration encoding")),
        })
    }

    fn configured(get: impl Fn(&str) -> Result<Option<String>>) -> Result<Option<Self>> {
        let config = [
            get("JIRA_BASE_URL")?,
            get("JIRA_EMAIL")?,
            get("JIRA_API_TOKEN")?,
            get("JIRA_STATE_MAP")?,
        ];
        if config.iter().all(Option::is_none) {
            return Ok(None);
        }
        let [Some(base), Some(email), Some(token), Some(map)] = config else {
            anyhow::bail!("incomplete Jira configuration");
        };
        // Deliberately accept only an HTTPS DNS origin, not arbitrary curl URL syntax.
        let base = base.strip_suffix('/').unwrap_or(&base);
        let host = base.strip_prefix("https://").unwrap_or("");
        ensure!(
            host.len() <= 253
                && host.split('.').all(|label| (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')),
            "invalid Jira site origin"
        );
        let safe = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_graphic() && !b"\"\\".contains(&b))
        };
        ensure!(
            email.len() <= 254
                && email.contains('@')
                && !email.contains(':')
                && safe(&email)
                && token.len() <= 4096
                && safe(&token),
            "invalid Jira credentials"
        );
        ensure!(map.len() <= 8192, "invalid Jira state map");
        let targets: HashMap<String, Target> = json(map.as_bytes())?;
        ensure!(
            targets.len() == STATES.len()
                && STATES
                    .iter()
                    .all(|s| targets.get(*s).is_some_and(
                        |t| valid_number(&t.status_id) && valid_number(&t.transition_id)
                    )),
            "invalid Jira state map"
        );
        Ok(Some(Self {
            curl: "/usr/bin/curl".into(),
            base: base.to_owned(),
            auth: format!("user = \"{email}:{token}\"\n"),
            targets,
        }))
    }

    async fn request(&self, url: &str, transition: Option<&str>) -> Result<Vec<u8>> {
        let mut cmd = restricted(&self.curl, Path::new("/"));
        // -q must be FIRST to disable curlrc. Never follow redirects or retry a POST.
        cmd.args([
            "-q",
            "--silent",
            "--globoff",
            "--proto",
            "=https",
            "--noproxy",
            "*",
            "--basic",
            "--config",
            "-",
            "--connect-timeout",
            "5",
            "--max-time",
            "15",
            "--header",
            "Accept: application/json",
            "--write-out",
            "\n%{http_code}",
        ]);
        let expected = if let Some(id) = transition {
            cmd.args([
                "--request",
                "POST",
                "--header",
                "Content-Type: application/json",
                "--data-binary",
            ])
            .arg(serde_json::json!({"transition": {"id": id}}).to_string());
            b"204"
        } else {
            b"200"
        };
        cmd.arg("--url").arg(url);
        let mut bytes = run(cmd, self.auth.as_bytes(), MAX_REPLY, CALL_TIMEOUT).await?;
        let split = bytes
            .iter()
            .rposition(|&b| b == b'\n')
            .ok_or_else(|| anyhow!("invalid Jira HTTP response"))?;
        let code = &bytes[split + 1..];
        ensure!(
            code.len() == 3 && code.iter().all(u8::is_ascii_digit),
            "invalid Jira HTTP status"
        );
        ensure!(
            code == expected,
            "unexpected Jira HTTP status {}",
            String::from_utf8_lossy(code)
        );
        bytes.truncate(split);
        Ok(bytes)
    }

    pub(super) async fn sync(&self, key: &str, state: &str) -> Result<()> {
        #[derive(Deserialize)]
        struct Status {
            id: String,
        }
        #[derive(Deserialize)]
        struct Fields {
            status: Status,
        }
        #[derive(Deserialize)]
        struct Current {
            key: String,
            fields: Fields,
        }
        ensure!(jira_key(key), "invalid Jira issue key");
        let target = self
            .targets
            .get(state)
            .ok_or_else(|| anyhow!("unknown service state"))?;
        let issue_url = format!("{}/rest/api/3/issue/{key}", self.base);
        let current: Current = json(
            &self
                .request(&format!("{issue_url}?fields=status"), None)
                .await?,
        )?;
        ensure!(
            current.key == key && valid_number(&current.fields.status.id),
            "unexpected Jira issue"
        );
        if current.fields.status.id != target.status_id {
            self.request(
                &format!("{issue_url}/transitions"),
                Some(&target.transition_id),
            )
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};
    use tempfile::{tempdir, TempDir};

    fn fake(dir: &Path, name: &str, script: &str) -> PathBuf {
        let bin = dir.join(name);
        fs::write(&bin, script).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        bin
    }

    fn issue() -> Issue {
        Issue {
            key: "OPS-7".into(),
            issue_type: "Task".into(),
            summary: "修复 $(touch BAD)".into(),
            description: "Offline only".into(),
            request: "Check one fixture.".into(),
        }
    }

    fn beads() -> (TempDir, Beads) {
        let d = tempdir().unwrap();
        let project = d.path().join("project");
        fs::create_dir_all(project.join(".beads")).unwrap();
        let bin = fake(
            d.path(),
            "bd",
            r#"#!/usr/bin/python3 -I
import json, os, sys
from pathlib import Path
a = sys.argv[1:]
assert Path.cwd() == Path(__file__).parent / 'project'
assert Path(os.environ['BEADS_DIR']) == Path.cwd() / '.beads'
assert Path(os.environ['HOME']).stat().st_mode & 0o777 == 0o700
assert set(os.environ) <= {'BEADS_DIR','BD_ACTOR','HOME','PATH','LC_CTYPE'}
assert a.pop() == '--json'
status = Path('status')
row = {'id':'bd-7', 'status': status.read_text() if status.exists() else 'open'}
with open('calls','a') as f: print(a[0], file=f)
if a[0] == 'create':
    assert a == ['create','--type','task','--title','修复 $(touch BAD)','--external-ref','OPS-7','--body-file','-']
    assert sys.stdin.read() == 'Offline only\n\nRequest:\nCheck one fixture.'
    result = row
elif a[0] == 'ready':
    assert a == ['ready','--limit','0']
    result = [{'id': 'bd-' + str(i)} for i in range(32)]
elif a[0] == 'show':
    result = [row]
elif a[0] == 'update':
    assert a[1] == row['id']
    if a[2:] == ['--claim']:
        assert os.environ['BD_ACTOR'] == 'ai-workers'
        row['status'] = 'in_progress'
    else:
        assert a[2] == '--status'
        row['status'] = a[3]
    status.write_text(row['status'])
    result = [row]
else: raise ValueError()
print(Path('reply').read_text() if Path('reply').exists() else json.dumps(result))
"#,
        );
        (d, Beads { bin, project })
    }

    #[tokio::test]
    async fn beads_creates_claims_and_lists_beyond_default_page() {
        let (_d, bd) = beads();
        assert_eq!(bd.create(&issue()).await.unwrap(), "bd-7");
        assert!(!bd.project.join("BAD").exists());
        bd.claim("bd-7").await.unwrap();
        assert_eq!(
            fs::read_to_string(bd.project.join("status")).unwrap(),
            "in_progress"
        );
        assert_eq!(
            bd.ready().await.unwrap(),
            (0..32).map(|i| format!("bd-{i}")).collect()
        );
    }

    #[tokio::test]
    async fn beads_maps_every_state_without_repeated_writes() {
        let (_d, bd) = beads();
        for (state, status) in [
            ("running", "in_progress"),
            ("queued", "open"),
            ("failed", "blocked"),
            ("resolved", "closed"),
            ("review", "blocked"),
            ("needs_input", "blocked"),
        ] {
            bd.state("bd-7", state).await.unwrap();
            bd.state("bd-7", state).await.unwrap();
            assert_eq!(
                fs::read_to_string(bd.project.join("status")).unwrap(),
                status
            );
        }
        let calls = fs::read_to_string(bd.project.join("calls")).unwrap();
        assert_eq!(calls.lines().filter(|&c| c == "update").count(), 5);
    }

    #[tokio::test]
    async fn beads_rejects_unsafe_inputs_and_unconfirmed_results() {
        let (_d, bd) = beads();
        for title in ["", " \t ", "--help", "foo\nbar", &"a".repeat(501)] {
            let mut ticket = issue();
            ticket.summary = title.into();
            assert!(bd.create(&ticket).await.is_err());
        }
        assert!(bd.claim("--help").await.is_err());
        assert!(bd.state("bd-7", "unknown").await.is_err());
        assert!(!bd.project.join("calls").exists());
        assert!(bd.claim("bd").await.is_err()); // bd show resolved an abbreviation
        assert!(!bd.project.join("status").exists());
        fs::write(bd.project.join("reply"), r#"{"id":"/other/project"}"#).unwrap();
        assert!(bd.create(&issue()).await.is_err());
        fs::write(bd.project.join("reply"), r#"[{"id":"bd-7"},{"id":"-bad"}]"#).unwrap();
        assert!(bd.ready().await.is_err());
        fs::write(bd.project.join(".beads/redirect"), "../other").unwrap();
        assert_eq!(
            bd.ready().await.unwrap_err().to_string(),
            "Beads project must own its store"
        );
        // Some bd versions return a successful exit but no record on an update conflict.
        assert!(record(b"[]", "bd-7").is_err());
        assert!(record(b"", "bd-7").is_err());
    }

    const TOKEN: &str = "fixture-secret-123";
    fn config() -> HashMap<&'static str, String> {
        let map: serde_json::Map<_, _> = STATES
            .iter()
            .enumerate()
            .map(|(i, s)| {
                (
                    s.to_string(),
                    serde_json::json!({
                        "status_id": (100 + i).to_string(),
                        "transition_id": (20 + i).to_string()
                    }),
                )
            })
            .collect();
        HashMap::from([
            ("JIRA_BASE_URL", "https://tenant.example/".into()),
            ("JIRA_EMAIL", "bot@example.org".into()),
            ("JIRA_API_TOKEN", TOKEN.into()),
            ("JIRA_STATE_MAP", serde_json::Value::Object(map).to_string()),
        ])
    }
    fn load(cfg: &HashMap<&str, String>) -> Result<Option<Jira>> {
        Jira::configured(|name| Ok(cfg.get(name).cloned()))
    }

    #[test]
    fn jira_is_optional_but_rejects_partial_or_unsafe_configuration() {
        assert!(load(&HashMap::new()).unwrap().is_none());
        for missing in config().keys() {
            let mut cfg = config();
            cfg.remove(missing);
            assert!(load(&cfg).is_err());
        }
        for (name, value) in [
            ("JIRA_BASE_URL", "http://tenant.example"),
            ("JIRA_BASE_URL", "https://tenant@other"),
            ("JIRA_BASE_URL", "https://tenant/elsewhere"),
            ("JIRA_EMAIL", "bob:override@example.org"),
            ("JIRA_API_TOKEN", "p\"\nurl=elsewhere"),
            ("JIRA_STATE_MAP", "{}"),
            ("JIRA_STATE_MAP", "fixture-secret-123"),
        ] {
            let mut cfg = config();
            cfg.insert(name, value.into());
            assert!(!load(&cfg).err().unwrap().to_string().contains(TOKEN));
        }
        let mut cfg = config();
        cfg.insert(
            "JIRA_STATE_MAP",
            cfg["JIRA_STATE_MAP"].replace("\"100\"", "\"-x\""),
        );
        assert!(load(&cfg).is_err());
    }

    fn jira() -> (TempDir, Jira) {
        let mut jira = load(&config()).unwrap().unwrap();
        let d = tempdir().unwrap();
        jira.curl = fake(
            d.path(),
            "curl",
            r#"#!/usr/bin/python3 -I
import json, os, sys
from pathlib import Path
root = Path(__file__).parent
a = sys.argv[1:]; url = a[a.index('--url')+1]
assert a[0] == '-q' and a[a.index('--config')+1] == '-'
assert a[a.index('--proto')+1] == '=https' and '--location' not in a
assert set(os.environ) <= {'PATH','LC_CTYPE'}
assert not any('fixture-secret' in x or 'bot@example.org' in x for x in a)
assert sys.stdin.read() == 'user = "bot@example.org:fixture-secret-123"\n'
assert a[a.index('--write-out')+1] == '\n%{http_code}'
status = root / 'status'
with (root/'calls').open('a') as f: print(url, file=f)
if url == 'https://tenant.example/rest/api/3/issue/OPS-7?fields=status':
    if (root/'reply').exists(): sys.stdout.write((root/'reply').read_text()); sys.exit()
    data = {'key':'OPS-7','fields':{'status':{'id':status.read_text() if status.exists() else '999'}}}
    sys.stdout.write(json.dumps(data)+'\n200')
elif url == 'https://tenant.example/rest/api/3/issue/OPS-7/transitions':
    assert a[a.index('--request')+1] == 'POST' and 'Content-Type: application/json' in a
    transition = json.loads(a[a.index('--data-binary')+1])['transition']['id']
    status.write_text(str(int(transition)+80))
    if (root/'lose-ack').exists():
        print('fixture-secret-123', file=sys.stderr); sys.exit(52)
    sys.stdout.write('\n204')
else: raise ValueError()
"#,
        );
        (d, jira)
    }

    #[tokio::test]
    async fn jira_sync_uses_configured_transitions_and_skips_satisfied_targets() {
        let (d, jira) = jira();
        for (i, state) in STATES.iter().enumerate() {
            jira.sync("OPS-7", state).await.unwrap();
            jira.sync("OPS-7", state).await.unwrap();
            assert_eq!(
                fs::read_to_string(d.path().join("status")).unwrap(),
                (100 + i).to_string()
            );
        }
        let calls = fs::read_to_string(d.path().join("calls")).unwrap();
        assert_eq!(
            calls
                .lines()
                .filter(|l| l.ends_with("/transitions"))
                .count(),
            6
        );
        assert_eq!(calls.lines().count(), 18);
    }

    #[tokio::test]
    async fn jira_retry_after_lost_ack_does_not_replay_post() {
        let (d, jira) = jira();
        fs::write(d.path().join("lose-ack"), "").unwrap();
        assert_eq!(
            jira.sync("OPS-7", "running").await.unwrap_err().to_string(),
            "integration CLI failed"
        );
        jira.sync("OPS-7", "running").await.unwrap();
        let calls = fs::read_to_string(d.path().join("calls")).unwrap();
        assert_eq!(
            calls
                .lines()
                .filter(|l| l.ends_with("/transitions"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn jira_fails_closed_on_bad_keys_redirects_and_error_bodies() {
        let (d, jira) = jira();
        for key in ["", "OPS-7/../1", "OPS-7?", "--help"] {
            assert!(jira.sync(key, "queued").await.is_err());
        }
        assert!(jira.sync("OPS-7", "unknown").await.is_err());
        assert!(!d.path().join("calls").exists());
        for response in [
            "fixture-secret-123\n302",
            "fixture-secret-123\n401",
            "fixture-secret-123\n200",
            "{\"key\":\"OPS-8\",\"fields\":{\"status\":{\"id\":\"999\"}}}\n200",
        ] {
            fs::write(d.path().join("reply"), response).unwrap();
            assert!(!jira
                .sync("OPS-7", "queued")
                .await
                .unwrap_err()
                .to_string()
                .contains(TOKEN));
        }
        assert!(!d.path().join("status").exists());
    }

    #[tokio::test]
    async fn subprocess_deadline_and_response_budget_are_hard_errors() {
        let d = tempdir().unwrap();
        let bin = fake(d.path(), "sleep", "#!/bin/sh\nsleep 10 & wait\n");
        assert_eq!(
            run(
                restricted(&bin, d.path()),
                b"",
                4,
                Duration::from_millis(60)
            )
            .await
            .unwrap_err()
            .to_string(),
            "integration deadline exceeded"
        );
        let bin = fake(
            d.path(),
            "noise",
            "#!/bin/sh\nprintf 'sensitive extra output'\n",
        );
        assert_eq!(
            run(restricted(&bin, d.path()), b"", 4, CALL_TIMEOUT)
                .await
                .unwrap_err()
                .to_string(),
            "integration response too large"
        );
    }
}
