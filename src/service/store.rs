//! Local service state. Hold the transaction lock only for in-memory work and the
//! commit; never call a worker or an integration from a transaction closure.
use std::collections::VecDeque;
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{
    ffi::OsStrExt,
    fs::{MetadataExt, PermissionsExt},
};
use std::path::{Component, Path};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use ai_workers::{agents::Run, Issue};
use anyhow::{anyhow, ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    Registering,
    Queued,
    Running,
    NeedsInput,
    Review,
    Failed,
    Resolved,
}

impl State {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Registering => "registering",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::NeedsInput => "needs_input",
            Self::Review => "review",
            Self::Failed => "failed",
            Self::Resolved => "resolved",
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Job {
    pub(super) issue: Issue,
    pub(super) bead: Option<String>,
    pub(super) jira: bool,
    pub(super) state: State,
    #[serde(default)]
    pub(super) claim_confirmed: bool,
    pub(super) detail: String,
    pub(super) run: Run,
    pub(super) bead_pending: VecDeque<State>,
    pub(super) jira_pending: VecDeque<State>,
}

const MAX_DETAIL_BYTES: usize = 1024;

fn summary(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let c = match c {
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        };
        if out.len() + c.len_utf8() > MAX_DETAIL_BYTES {
            break;
        }
        out.push(c);
    }
    out
}

fn public_id(s: &str) -> &str {
    if !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        s
    } else {
        "[invalid ID]"
    }
}

impl Job {
    pub(super) fn new(issue: Issue, jira: bool) -> Self {
        Self {
            issue,
            bead: None,
            jira,
            state: State::Registering,
            claim_confirmed: false,
            detail: "Registering ticket.".into(),
            run: Run::default(),
            bead_pending: VecDeque::new(),
            jira_pending: VecDeque::new(),
        }
    }

    /// `detail` must be application-owned public text, never a raw integration
    /// error, human answer, or worker report. Truncation is not redaction.
    pub(super) fn transition(&mut self, state: State, detail: &str, bead_sync: bool) {
        self.state = state;
        self.detail = summary(detail);
        if bead_sync && self.bead.is_some() {
            self.bead_pending.push_back(state);
        }
        if self.jira {
            self.jira_pending.push_back(state);
        }
    }

    pub(super) fn view(&self) -> Value {
        json!({"key": public_id(&self.issue.key), "bead": self.bead.as_deref().map(public_id),
            "state": self.state.as_str(), "detail": summary(&self.detail),
            "bead_pending": self.bead_pending.len(), "jira_pending": self.jira_pending.len()})
    }
}

pub(super) fn find<'a>(jobs: &'a mut [Job], key: &str) -> Result<&'a mut Job> {
    jobs.iter_mut()
        .find(|j| j.issue.key == key)
        .ok_or_else(|| anyhow!("ticket not found"))
}

fn name(s: &OsStr) -> Result<CString> {
    CString::new(s.as_bytes()).map_err(|_| anyhow!("invalid storage path"))
}

// Resolve a single component relative to an already-open directory. No path
// operation on jobs or locks re-resolves the state directory after validation.
fn open_at(dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: the fd and nul-terminated name live through the call. Supply the
    // creation mode even when O_CREAT isn't used (in which case it is ignored).
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new, owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

// umask may remove owner bits even from a requested mode of 0600. Fix the
// mode only on a descriptor we created exclusively; never repair existing files.
fn create_private(dir: &File, name: &CStr, access: libc::c_int) -> io::Result<File> {
    let file = open_at(dir, name, access | libc::O_CREAT | libc::O_EXCL)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn owner() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

fn check_dir(dir: &File) -> Result<()> {
    let m = dir
        .metadata()
        .map_err(|_| anyhow!("cannot inspect state directory"))?;
    ensure!(
        m.is_dir() && m.uid() == owner() && m.mode() & 0o7777 == 0o700,
        "state directory must be owned by the service user with mode 0700"
    );
    Ok(())
}

fn private_dir(path: &Path) -> Result<File> {
    let err = |_| anyhow!("cannot open state directory");
    let mut dir = File::open(if path.is_absolute() { "/" } else { "." }).map_err(err)?;
    for part in path.components() {
        match part {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(s) => {
                dir = open_at(&dir, &name(s)?, libc::O_DIRECTORY).map_err(err)?
            }
            Component::ParentDir => dir = open_at(&dir, c"..", libc::O_DIRECTORY).map_err(err)?,
            Component::Prefix(_) => anyhow::bail!("invalid storage path"),
        }
    }
    check_dir(&dir)?;
    Ok(dir)
}

fn checked_file(file: File) -> Result<File> {
    let m = file
        .metadata()
        .map_err(|_| anyhow!("cannot inspect state file"))?;
    ensure!(
        m.is_file() && m.uid() == owner() && m.nlink() == 1 && m.mode() & 0o7777 == 0o600,
        "expected a private, owner-only regular file with mode 0600"
    );
    Ok(file)
}

fn private_file(dir: &File, name: &CStr, access: libc::c_int) -> Result<Option<File>> {
    match open_at(dir, name, access) {
        Ok(file) => Ok(Some(checked_file(file)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => anyhow::bail!("cannot open private state file"),
    }
}

fn lock_file(dir: &File, name: &CStr) -> Result<File> {
    if let Some(file) = private_file(dir, name, libc::O_RDWR)? {
        return Ok(file);
    }
    match create_private(dir, name, libc::O_RDWR) {
        Ok(file) => checked_file(file),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            private_file(dir, name, libc::O_RDWR)?.ok_or_else(|| anyhow!("cannot open state lock"))
        }
        Err(_) => anyhow::bail!("cannot create state lock"),
    }
}

fn parent_and_name(path: &Path) -> Result<(File, CString)> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("invalid storage path"))?;
    let leaf = path
        .file_name()
        .ok_or_else(|| anyhow!("invalid storage path"))?;
    Ok((private_dir(parent)?, name(leaf)?))
}

/// Keep the returned descriptor alive for the duration of service ownership.
/// Never remove or replace a lock file: all contenders must lock the same inode.
pub(super) fn exclusive(path: &Path) -> Result<File> {
    let (dir, name) = parent_and_name(path)?;
    let f = lock_file(&dir, &name)?;
    f.try_lock()
        .map_err(|_| anyhow!("cannot acquire service lock"))?;
    Ok(f)
}

// A same-directory temporary file, created and cleaned up relative to the pinned fd.
struct Temp<'a> {
    dir: &'a File,
    name: CString,
    file: File,
    installed: bool,
}
impl<'a> Temp<'a> {
    fn new(dir: &'a File, dest: &CStr) -> Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        loop {
            let name = CString::new(format!(
                ".write-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ))
            .unwrap();
            if name.as_c_str() == dest {
                continue;
            }
            match create_private(dir, &name, libc::O_WRONLY) {
                Ok(file) => {
                    return Ok(Self {
                        dir,
                        name,
                        file,
                        installed: false,
                    })
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => anyhow::bail!("cannot create private temporary file"),
            }
        }
    }
}
impl Drop for Temp<'_> {
    fn drop(&mut self) {
        if self.installed {
            return;
        }
        // SAFETY: the descriptor and name are valid until the end of drop.
        unsafe { libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), 0) };
    }
}

fn replace(dir: &File, dest: &CStr, data: &impl Serialize) -> Result<()> {
    private_file(dir, dest, libc::O_RDONLY)?; // Refuse to replace unsafe existing entries.
    let mut tmp = Temp::new(dir, dest)?;
    let mut writer = BufWriter::new(&tmp.file);
    serde_json::to_writer(&mut writer, data).map_err(|_| anyhow!("cannot write state JSON"))?;
    writer
        .flush()
        .and_then(|()| tmp.file.sync_all())
        .map_err(|_| anyhow!("cannot sync state file"))?;
    // SAFETY: both names and the common directory fd live through the call.
    let rc = unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            tmp.name.as_ptr(),
            dir.as_raw_fd(),
            dest.as_ptr(),
        )
    };
    ensure!(rc == 0, "cannot replace state file");
    tmp.installed = true;
    dir.sync_all()
        .map_err(|_| anyhow!("cannot sync state directory after replace"))
}

pub(super) fn save_json(path: &Path, data: &impl Serialize) -> Result<()> {
    let (dir, dest) = parent_and_name(path)?;
    replace(&dir, &dest, data)
}

pub(super) fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let (dir, name) = parent_and_name(path)?;
    private_file(&dir, &name, libc::O_RDONLY)?
        .map(|file| {
            serde_json::from_reader(BufReader::new(file))
                .map_err(|_| anyhow!("invalid service configuration"))
        })
        .transpose()
}
const DB: &CStr = c"jobs.json";
const LOCK: &CStr = c"jobs.lock";

#[derive(Clone)]
pub(super) struct Store {
    dir: Arc<File>,
}

impl Store {
    pub(super) fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            dir: Arc::new(private_dir(path)?),
        })
    }

    fn snapshot(&self) -> Result<(File, Vec<Job>)> {
        check_dir(&self.dir)?;
        // A fresh open even for clones: locking a shared open-file description
        // would not serialize concurrent transactions within the same process.
        let lock = lock_file(&self.dir, LOCK)?;
        lock.lock()
            .map_err(|_| anyhow!("cannot lock job database"))?;
        let jobs = match private_file(&self.dir, DB, libc::O_RDONLY)? {
            None => Vec::new(),
            Some(f) => serde_json::from_reader(BufReader::new(f))
                .map_err(|_| anyhow!("cannot read job database JSON"))?,
        };
        Ok((lock, jobs))
    }

    pub(super) fn job(&self, key: &str) -> Result<Job> {
        let (_lock, jobs) = self.snapshot()?;
        jobs.into_iter()
            .find(|j| j.issue.key == key)
            .ok_or_else(|| anyhow!("ticket not found"))
    }
    pub(super) fn edit<T>(&self, f: impl FnOnce(&mut Vec<Job>) -> Result<T>) -> Result<T> {
        let (_lock, mut jobs) = self.snapshot()?;
        let result = f(&mut jobs)?;
        replace(&self.dir, DB, &jobs)?;
        Ok(result)
    }

    pub(super) fn read<T>(&self, f: impl FnOnce(&[Job]) -> Result<T>) -> Result<T> {
        let (_lock, jobs) = self.snapshot()?;
        f(&jobs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;
    use tempfile::TempDir;

    fn state_dir() -> Result<TempDir> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    fn job() -> Job {
        Job::new(
            Issue {
                key: "OPS-1".into(),
                issue_type: "Task".into(),
                summary: "private summary".into(),
                description: "private description".into(),
                request: "private request".into(),
            },
            true,
        )
    }

    #[test]
    fn committed_snapshot_survives_reopen_and_failed_edit() -> Result<()> {
        let dir = state_dir()?;
        let store = Store::open(dir.path())?;
        assert!(store.read(|jobs| Ok(jobs.is_empty()))?);
        let view = store.edit(|jobs| {
            jobs.push(job());
            let j = find(jobs, "OPS-1")?;
            assert_eq!(j.state, State::Registering);
            j.transition(State::Queued, "Queued", true); // No bead yet.
            j.bead = Some("bd-1".into());
            j.transition(State::Running, "Working", false);
            j.transition(State::NeedsInput, "Please confirm scope", true);
            let mut run = serde_json::to_value(&j.run)?;
            run["history"] = json!([{"action":"code", "focus":"private focus", "report":{
                "outcome":"completed", "effect":"code_edit", "checks":"passed", "evidence":"private evidence"}}]);
            run["answers"] = json!([{"turn":2,"after_steps":1,"action":"ask_scope","answer":"private answer"}]);
            j.run = serde_json::from_value(run)?;
            Ok(j.view())
        })?;
        assert_eq!(
            view,
            json!({"key":"OPS-1","bead":"bd-1","state":"needs_input","detail":"Please confirm scope",
            "bead_pending":1,"jira_pending":3})
        );
        let file = dir.path().join("jobs.json");
        let before = fs::read(&file)?;
        let aborted: Result<()> = store.clone().edit(|jobs| {
            jobs.clear();
            anyhow::bail!("cancelled")
        });
        assert!(aborted.is_err());
        assert_eq!(fs::read(&file)?, before);
        drop(store);
        Store::open(dir.path())?.read(|jobs| {
            let [j] = jobs else {
                anyhow::bail!("expected one job")
            };
            assert_eq!(j.view(), view);
            assert_eq!(j.bead_pending, [State::NeedsInput]);
            assert_eq!(
                j.jira_pending,
                [State::Queued, State::Running, State::NeedsInput]
            );
            let run = serde_json::to_value(&j.run)?;
            assert_eq!(run["history"][0]["report"]["evidence"], "private evidence");
            assert_eq!(run["answers"][0]["answer"], "private answer");
            Ok(())
        })
    }

    #[test]
    fn public_fields_are_bounded_and_single_line() {
        let mut j = job();
        j.jira = false;
        j.issue.key = "\x1b[2J".into();
        j.bead = Some("B".repeat(129));
        j.transition(
            State::Review,
            &format!("a\n\u{202e}{}", "界".repeat(1024)),
            true,
        );
        assert!(j.jira_pending.is_empty());
        assert!(j.detail.starts_with("a  界") && j.detail.len() <= MAX_DETAIL_BYTES);
        let view = j.view();
        assert_eq!(view["detail"], j.detail);
        assert_eq!(view["key"], "[invalid ID]");
        assert_eq!(view["bead"], "[invalid ID]");
        for s in [
            State::Registering,
            State::Queued,
            State::Running,
            State::NeedsInput,
            State::Review,
            State::Failed,
            State::Resolved,
        ] {
            assert_eq!(serde_json::to_value(s).unwrap(), s.as_str());
        }
    }

    #[test]
    fn processes_share_the_transaction_lock_and_respect_the_daemon_lock() -> Result<()> {
        const CHILD: &str = "AI_WORKERS_STORE_UNIT_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let store = Store::open(Path::new("."))?;
            assert!(exclusive(Path::new("daemon.lock")).is_err());
            for _ in 0..8 {
                store.edit(|jobs| {
                    // The transaction lock must be exclusive through the callback.
                    assert!(File::open("jobs.lock")?.try_lock().is_err());
                    jobs.push(job());
                    Ok(())
                })?;
            }
            return Ok(());
        }
        let dir = state_dir()?;
        let daemon = dir.path().join("daemon.lock");
        let guard = exclusive(&daemon)?;
        let mut children = Vec::new();
        for _ in 0..3 {
            children.push(
                Command::new(std::env::current_exe()?)
                    .current_dir(dir.path())
                    .env(CHILD, "1")
                    .args(["--exact", std::thread::current().name().unwrap()])
                    .spawn()?,
            );
        }
        for mut child in children {
            assert!(child.wait()?.success());
        }
        let n = Store::open(dir.path())?.read(|jobs| {
            assert!(File::open(dir.path().join("jobs.lock"))?
                .try_lock()
                .is_err());
            Ok(jobs.len())
        })?;
        assert_eq!(n, 24);
        drop(guard);
        exclusive(&daemon)?;
        Ok(())
    }

    #[test]
    fn restrictive_umask_preserves_owner_access() -> Result<()> {
        // umask is process-wide: exercise it in a child, not the test runner.
        const CHILD: &str = "AI_WORKERS_STORE_UMASK_CHILD";
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: this isolated child only runs the current test.
            unsafe {
                libc::umask(0o777);
            }
            let store = Store::open(Path::new("."))?;
            store.edit(|jobs| {
                jobs.push(job());
                Ok(())
            })?;
            assert_eq!(store.read(|jobs| Ok(jobs.len()))?, 1);
            exclusive(Path::new("daemon.lock"))?;
            save_json(Path::new("service.json"), &true)?;
            for name in ["jobs.lock", "jobs.json", "daemon.lock", "service.json"] {
                assert_eq!(fs::metadata(name)?.mode() & 0o7777, 0o600);
            }
        } else {
            let dir = state_dir()?;
            let status = Command::new(std::env::current_exe()?)
                .current_dir(dir.path())
                .env(CHILD, "1")
                .args(["--exact", std::thread::current().name().unwrap()])
                .status()?;
            assert!(status.success());
            assert!(dir.path().join("service.json").is_file());
        }
        Ok(())
    }

    #[test]
    fn rejects_unsafe_modes_and_links_without_touching_referent() -> Result<()> {
        let dir = state_dir()?;
        let p = dir.path();
        let store = Store::open(p)?;
        store.edit(|j| {
            j.push(job());
            Ok(())
        })?;
        let db = p.join("jobs.json");
        for f in [&db, &p.join("jobs.lock")] {
            assert_eq!(fs::metadata(f)?.mode() & 0o7777, 0o600);
        }
        fs::set_permissions(p, fs::Permissions::from_mode(0o750))?;
        assert!(Store::open(p).is_err() && store.read(|_| Ok(())).is_err());
        fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&db, fs::Permissions::from_mode(0o644))?;
        assert!(store.edit(|_| Ok(())).is_err());
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600))?;
        let original = p.join("original");
        fs::rename(&db, &original)?;
        let bytes = fs::read(&original)?;
        symlink(&original, &db)?;
        assert!(store.read(|_| Ok(())).is_err());
        assert!(save_json(&db, &false).is_err());
        assert!(exclusive(&db).is_err());
        fs::remove_file(&db)?;
        fs::hard_link(&original, &db)?;
        assert!(store.edit(|_| Ok(())).is_err());
        assert_eq!(fs::read(&original)?, bytes);
        symlink(p, p.join("alias"))?;
        assert!(Store::open(&p.join("alias")).is_err());
        assert!(save_json(&p.join("alias/config"), &false).is_err());
        Ok(())
    }

    #[test]
    fn replaces_atomically_and_sanitizes_storage_errors() -> Result<()> {
        struct Bad;
        impl Serialize for Bad {
            fn serialize<S: serde::Serializer>(
                &self,
                _: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("private serialization error"))
            }
        }
        let dir = state_dir()?;
        let file = dir.path().join("service.json");
        save_json(&file, &1)?;
        let old = File::open(&file)?;
        assert_eq!(
            format!("{:#}", save_json(&file, &Bad).unwrap_err()),
            "cannot write state JSON"
        );
        assert_eq!(fs::read(&file)?, b"1");
        save_json(&file, &2)?;
        assert_eq!(serde_json::from_reader::<_, u8>(old)?, 1);
        assert_eq!(fs::read(file)?, b"2");
        assert_eq!(dir.path().read_dir()?.count(), 1);
        let db = dir.path().join("jobs.json");
        save_json(&db, &"private malformed database")?;
        let store = Store::open(dir.path())?;
        assert_eq!(
            format!("{:#}", store.edit(|_| Ok(())).unwrap_err()),
            "cannot read job database JSON"
        );
        assert_eq!(fs::read(db)?, b"\"private malformed database\"");
        Ok(())
    }
}
