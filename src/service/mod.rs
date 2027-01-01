//! A single local dispatcher; clients only hold the state lock for short transactions.
mod integrations;
mod scheduler;
mod store;

use ai_workers::{
    agents::{Agents, Provider},
    Issue,
};
use anyhow::{anyhow, ensure, Context, Result};
use clap::{Args, Subcommand};
use integrations::{Beads, Jira};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use store::{exclusive, find, load_json, save_json, Job, State, Store};

#[derive(Subcommand)]
pub(super) enum Command {
    /// 运行本地 Beads 工单调度器（最多同时运行三张工单）
    Serve(Serve),
    /// 登记工单并返回 Beads ID，不等待 worker 执行
    Submit {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long, default_value = "-")]
        issue: PathBuf,
        /// 授权将状态同步到已配置 Jira 站点中的同名 issue key
        #[arg(long)]
        jira: bool,
    },
    /// 读取本地工单状态、人工问题和待同步数量
    Status {
        #[arg(long)]
        state_dir: PathBuf,
    },
    /// 从标准输入读取一行人工回答，将等待中的工单重新排队
    Answer {
        #[arg(long)]
        state_dir: PathBuf,
        key: String,
    },
}

#[derive(Args)]
pub(super) struct Serve {
    /// 已存在、权限 0700 的本地私有目录
    #[arg(long)]
    state_dir: PathBuf,
    /// 已存在的目录；每张工单拥有自己的 control/code/ops 目录
    #[arg(long)]
    work_root: PathBuf,
    /// 已初始化、无重定向的专用 Beads 项目
    #[arg(long)]
    beads_project: PathBuf,
    /// 可信且固定版本的可执行文件路径
    #[arg(long)]
    bd: PathBuf,
    /// Agent CLI provider; Codex remains the default for existing services
    #[arg(long, value_enum, default_value_t = Provider::Codex)]
    provider: Provider,
    /// Required when --provider codex
    #[arg(long)]
    codex: Option<PathBuf>,
    /// Required when --provider kiro
    #[arg(long)]
    kiro: Option<PathBuf>,
    #[arg(long, default_value_t=300, value_parser=clap::value_parser!(u64).range(1..))]
    timeout_secs: u64,
}

// This binding prevents old jobs/outbox events from silently targeting a different project.
// Credentials and workflow tokens are never persisted here.
#[derive(PartialEq, Serialize, Deserialize)]
struct Config {
    work: PathBuf,
    project: PathBuf,
    bd: PathBuf,
    #[serde(default)]
    provider: Provider,
    // Optional fields retain compatibility with state directories written before Kiro support.
    #[serde(default)]
    codex: Option<PathBuf>,
    #[serde(default)]
    kiro: Option<PathBuf>,
    jira_site: Option<String>,
}
impl Config {
    fn bin(&self) -> Result<&PathBuf> {
        match self.provider {
            Provider::Codex => self
                .codex
                .as_ref()
                .context("Codex executable missing from service configuration"),
            Provider::Kiro => self
                .kiro
                .as_ref()
                .context("Kiro executable missing from service configuration"),
        }
    }
    fn beads(&self) -> Beads {
        Beads {
            bin: self.bd.clone(),
            project: self.project.clone(),
        }
    }

    fn agents(&self, issue: &Issue, id: &str, timeout: Duration) -> Result<Agents> {
        integrations::bead_id(&issue.key)?;
        let root = self.work.join(&issue.key);
        fn directory(path: &Path) -> Result<()> {
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                other => other?,
            }
            ensure!(
                path.is_dir() && path.canonicalize()? == path,
                "workspace must not be redirected"
            );
            Ok(())
        }
        directory(&root)?;
        for name in ["control", "code", "ops"] {
            directory(&root.join(name))?;
        }
        Agents::new_with_provider(
            self.provider,
            self.bin()?.clone(),
            root.join("control"),
            root.join("code"),
            root.join("ops"),
            timeout,
        )?
        .with_beads_launcher(
            std::env::current_exe()?,
            self.bd.clone(),
            self.project.clone(),
            id.to_owned(),
        )
    }
}

fn config_path(dir: &Path) -> PathBuf {
    dir.join("service.json")
}
fn registration_lock(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("registration-{key}.lock"))
}
fn bound_config(dir: &Path) -> Result<Config> {
    load_json(&config_path(dir))?.context("请先运行 serve 初始化服务")
}

fn lock_root(path: &Path) -> Result<fs::File> {
    let dir = fs::File::open(path)?;
    dir.try_lock()
        .context("另一个服务已占用此工作目录或 Beads 项目")?;
    Ok(dir)
}
async fn serve(opts: Serve) -> Result<()> {
    let store = Store::open(&opts.state_dir)?;
    let _owner =
        exclusive(&opts.state_dir.join("daemon.lock")).context("服务已运行或无法取得目录锁")?;
    let exe = |p: &Path| -> Result<PathBuf> {
        let p = p.canonicalize().context("找不到配置的可执行文件")?;
        ensure!(
            p.is_file() && p.metadata()?.permissions().mode() & 0o111 != 0,
            "invalid executable"
        );
        Ok(p)
    };
    let jira = Jira::from_env()?;
    let provider_bin = match opts.provider {
        Provider::Codex => opts
            .codex
            .as_deref()
            .context("--provider codex requires --codex")?,
        Provider::Kiro => opts
            .kiro
            .as_deref()
            .context("--provider kiro requires --kiro")?,
    };
    let cfg = Config {
        work: opts.work_root.canonicalize()?,
        project: opts.beads_project.canonicalize()?,
        bd: exe(&opts.bd)?,
        provider: opts.provider,
        codex: (opts.provider == Provider::Codex)
            .then(|| exe(provider_bin))
            .transpose()?,
        kiro: (opts.provider == Provider::Kiro)
            .then(|| exe(provider_bin))
            .transpose()?,
        jira_site: std::env::var("JIRA_BASE_URL")
            .ok()
            .map(|url| url.trim_end_matches('/').to_owned()),
    };
    let state = opts.state_dir.canonicalize()?;
    let dirs = [&state, &cfg.work, &cfg.project];
    for (i, p) in dirs.iter().enumerate() {
        ensure!(
            p.is_dir()
                && dirs[..i]
                    .iter()
                    .all(|q| !p.starts_with(q) && !q.starts_with(p)),
            "state, work and Beads directories must be disjoint"
        );
    }
    ensure!(
        [&cfg.bd, cfg.bin()?]
            .iter()
            .all(|p| !p.starts_with(&cfg.work)),
        "executables must be outside workspaces"
    );
    let db = cfg.project.join(".beads");
    ensure!(
        db.is_dir()
            && db.canonicalize()? == db
            && matches!(db.join("redirect").symlink_metadata(), Err(e) if e.kind()==io::ErrorKind::NotFound),
        "Beads project must own its initialized store"
    );
    // Two state directories must not create separate three-slot pools on the
    // same project or writable tree. Advisory locks create no project files.
    let _work_owner = lock_root(&cfg.work)?;
    let _project_owner = lock_root(&cfg.project)?;
    if let Some(bound) = load_json::<Config>(&config_path(&state))? {
        ensure!(
            bound == cfg,
            "服务目录已绑定其他目标或工具，请检查原服务配置"
        );
    } else {
        ensure!(
            store.read(|jobs| Ok(jobs.is_empty()))?,
            "cannot rebind existing jobs"
        );
        save_json(&config_path(&state), &cfg)?;
    }
    store.edit(|jobs| {
        for j in jobs {
            if j.state == State::Running {
                // Only mirror review when an exact claim was confirmed before the crash.
                j.transition(
                    State::Review,
                    "Execution interrupted. Inspect claim and workspace; not replayed.",
                    j.claim_confirmed,
                );
            } else if j.state == State::Registering
                && exclusive(&registration_lock(&state, &j.issue.key)).is_ok()
            {
                j.transition(
                    State::Review,
                    "Registration interrupted. Check Beads external reference before resubmitting.",
                    false,
                );
            }
        }
        Ok(())
    })?;
    // Drop the scheduler on a normal service stop so owned child groups are
    // cancelled. A hard kill still needs process containment by the runner.
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        result = scheduler::serve(store, Arc::new(cfg), jira, Duration::from_secs(opts.timeout_secs)) => result,
        _ = term.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
    }
}

async fn submit(dir: PathBuf, issue: Issue, jira: bool) -> Result<()> {
    let store = Store::open(&dir)?;
    let cfg = bound_config(&dir)?;
    Beads::validate(&issue)?;
    ensure!(
        !jira || (cfg.jira_site.is_some() && integrations::jira_key(&issue.key)),
        "--jira requires a configured site and valid Jira issue key"
    );
    let key = issue.key.clone();
    let _registration = exclusive(&registration_lock(&dir, &key))?;
    store.edit(|jobs| {
        ensure!(
            !jobs.iter().any(|j| j.issue.key == key),
            "工单 key 已存在，请用 status 查看；未重复提交"
        );
        jobs.push(Job::new(issue.clone(), jira));
        Ok(())
    })?;
    // Reserve the unique key before making this non-idempotent external call.
    let result = cfg.beads().create(&issue).await;
    let ok = result.is_ok();
    let view = store.edit(|jobs| {
        let j = find(jobs, &key)?;
        match result {
            Ok(id) => {
                j.bead = Some(id);
                j.transition(State::Queued, "Queued.", false);
            }
            Err(_) => j.transition(
                State::Review,
                "Beads registration not confirmed. Check external reference before resubmitting.",
                false,
            ),
        }
        Ok(j.view())
    })?;
    println!("{view}");
    ensure!(ok, "Beads registration not confirmed");
    Ok(())
}

pub(super) async fn run(cmd: Command) -> Result<()> {
    match cmd {
        Command::Serve(opts) => serve(opts).await,
        Command::Submit {
            state_dir,
            issue,
            jira,
        } => submit(state_dir, super::read_issue(&issue)?, jira).await,
        Command::Status { state_dir } => {
            let rows = Store::open(&state_dir)?
                .read(|jobs| Ok(jobs.iter().map(Job::view).collect::<Vec<_>>()))?;
            println!("{}", serde_json::to_string(&rows)?);
            Ok(())
        }
        Command::Answer { state_dir, key } => {
            let answer = super::read_answer(io::stdin().lock())
                .ok_or_else(|| anyhow!("需要一行有效的非敏感回答"))?;
            let view = Store::open(&state_dir)?.edit(|jobs| {
                let i = jobs
                    .iter()
                    .position(|j| j.issue.key == key)
                    .context("ticket not found")?;
                ensure!(
                    jobs[i].state == State::NeedsInput,
                    "ticket is not awaiting an answer"
                );
                let mut j = jobs.remove(i);
                j.run.answer(&answer)?;
                j.transition(
                    State::Queued,
                    "Answer recorded; queued for the next decision.",
                    true,
                );
                let view = j.view();
                jobs.push(j);
                Ok(view)
            })?;
            println!("{view}");
            Ok(())
        }
    }
}
