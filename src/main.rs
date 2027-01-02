use std::fs::{self, File};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ai_workers::agents::{
    Agents, ChatDecision, ChatTurn, Provider, TicketResult, MAX_ANSWER_BYTES,
};
use ai_workers::Issue;
use anyhow::{ensure, Context, Result};
use clap::{error::ErrorKind, Args as ClapArgs, CommandFactory, Parser};
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;

mod bd_cli;
mod beads_proxy;
mod service;

#[derive(ClapArgs)]
struct Chat {
    /// 聊天工作区根目录；自动创建 control、code 和 ops 三个私有子目录
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with_all = ["control_dir", "code_dir", "ops_dir"]
    )]
    base_dir: Option<PathBuf>,
    /// 主 agent 使用的已存在只读目录
    #[arg(long, required_unless_present = "base_dir", value_name = "DIR")]
    control_dir: Option<PathBuf>,
    /// Code 子 agent 可以修改的已存在代码工作副本
    #[arg(long, required_unless_present = "base_dir", value_name = "DIR")]
    code_dir: Option<PathBuf>,
    /// Ops 子 agent 可以修改的已存在离线配置或运维文档工作副本
    #[arg(long, required_unless_present = "base_dir", value_name = "DIR")]
    ops_dir: Option<PathBuf>,
    /// Agent CLI provider
    #[arg(long, value_enum, default_value_t = Provider::Codex)]
    provider: Provider,
    /// 可信 Codex CLI 的路径，默认从 PATH 查找 codex
    #[arg(long, default_value = "codex", value_name = "BIN")]
    codex: PathBuf,
    /// 可信 Kiro CLI 的路径，默认从 PATH 查找 kiro-cli
    #[arg(long, default_value = "kiro-cli", value_name = "BIN")]
    kiro: PathBuf,
    /// 每次 Agent CLI 调用的超时秒数
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_secs: u64,
    /// 将识别出的任务登记到已运行服务的 Beads 队列，而非在聊天进程中执行
    #[arg(long, requires = "state_dir")]
    queue: bool,
    /// 已由 serve 初始化的服务状态目录；仅与 --queue 一起使用
    #[arg(long, requires = "queue", value_name = "DIR")]
    state_dir: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// 交互聊天；主 agent 直接回答简单问题，或将本地任务交给子 agent
    Chat(Chat),
    #[command(flatten)]
    Service(service::Command),
    #[command(hide = true)]
    BeadsProxy(beads_proxy::Scope),
}

#[derive(Parser)]
#[command(
    subcommand_negates_reqs = true,
    args_conflicts_with_subcommands = true,
    version,
    about = "运行主 agent 处理已授权的本地工单，可在同一次运行中回答问题"
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// 工单 JSON 文件；默认从标准输入读取
    #[arg(long, default_value = "-", value_name = "FILE")]
    issue: PathBuf,

    /// 从标准输入逐行回答澄清问题（必须指定 --issue FILE；每行最多 1024 字节，空行或 EOF 暂停）
    #[arg(long)]
    interactive: bool,

    /// 主 agent 使用的只读目录
    #[arg(long, required = true, value_name = "DIR")]
    control_dir: Option<PathBuf>,

    /// 允许修改的代码工作副本
    #[arg(long, required = true, value_name = "DIR")]
    code_dir: Option<PathBuf>,

    /// 允许修改的离线配置或运维文档工作副本
    #[arg(long, required = true, value_name = "DIR")]
    ops_dir: Option<PathBuf>,

    /// Agent CLI provider; Codex remains the default for backward compatibility
    #[arg(long, value_enum, default_value_t = Provider::Codex)]
    provider: Provider,

    /// 可信 Codex CLI 的路径，默认从 PATH 查找 codex
    #[arg(long, default_value = "codex", value_name = "BIN")]
    codex: PathBuf,

    /// 可信 Kiro CLI 的路径，默认从 PATH 查找 kiro-cli
    #[arg(long, default_value = "kiro-cli", value_name = "BIN")]
    kiro: PathBuf,

    /// 每次 Agent CLI 调用的超时秒数
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_secs: u64,
}

fn read_issue(path: &Path) -> Result<Issue> {
    const MAX_INPUT: u64 = 256 * 1024;
    let source: Box<dyn Read> = if path == Path::new("-") {
        Box::new(io::stdin().lock())
    } else {
        Box::new(File::open(path).context("无法打开 --issue 指定的工单文件")?)
    };
    let mut bytes = Vec::new();
    source
        .take(MAX_INPUT + 1)
        .read_to_end(&mut bytes)
        .context("无法读取工单")?;
    ensure!(
        bytes.len() as u64 <= MAX_INPUT,
        "工单 JSON 不能超过 256 KiB"
    );
    let issue: Issue = serde_json::from_slice(&bytes).map_err(|error| {
        // Serde errors can quote ticket material. Report the location, never the data.
        anyhow::anyhow!(
            "工单 JSON 格式或字段无效（行 {}，列 {}）；需要 key、issue_type、summary、description、request 五个字符串字段",
            error.line(), error.column()
        )
    })?;
    ensure!(!issue.request.trim().is_empty(), "工单 request 不能为空");
    Ok(issue)
}

fn read_answer(input: impl BufRead) -> Option<String> {
    // Allow room for CRLF. With no terminator, hitting the read limit is oversize.
    let mut line = Vec::new();
    input
        .take((MAX_ANSWER_BYTES + 2) as u64)
        .read_until(b'\n', &mut line)
        .ok()?;
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    if line.len() > MAX_ANSWER_BYTES {
        return None;
    }
    let answer = std::str::from_utf8(&line).ok()?.trim();
    (!answer.is_empty()).then(|| answer.to_owned())
}

async fn run(args: Args) -> Result<TicketResult> {
    let issue = read_issue(&args.issue)?;
    let bin = match args.provider {
        Provider::Codex => args.codex,
        Provider::Kiro => args.kiro,
    };
    let agents = Agents::new_with_provider(
        args.provider,
        bin,
        args.control_dir.context("missing --control-dir")?,
        args.code_dir.context("missing --code-dir")?,
        args.ops_dir.context("missing --ops-dir")?,
        Duration::from_secs(args.timeout_secs),
    )
    .context("无法初始化 worker，请检查 Codex 可执行文件和三个独立的工作目录")?;
    Ok(if args.interactive {
        agents
            .process_with_input(&issue, |q| {
                writeln!(io::stderr().lock(), "{}: {}", q.action, q.prompt).ok()?;
                read_answer(io::stdin().lock())
            })
            .await
    } else {
        agents.process(&issue).await
    })
}

struct ChatRoots {
    control: PathBuf,
    code: PathBuf,
    ops: PathBuf,
}
fn create_private_chat_directory(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "chat base directory must be absolute");
    let created = match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error.into()),
    };
    if created {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    let metadata = path.symlink_metadata()?;
    // SAFETY: geteuid takes no arguments and cannot fail.
    let owner = unsafe { libc::geteuid() };
    ensure!(
        metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && metadata.uid() == owner
            && metadata.mode() & 0o7777 == 0o700
            && path.canonicalize()? == path,
        "chat directory must be private and must not be redirected"
    );
    Ok(())
}
fn chat_roots(opts: &Chat) -> Result<ChatRoots> {
    if let Some(base) = &opts.base_dir {
        create_private_chat_directory(base)?;
        let control = base.join("control");
        let code = base.join("code");
        let ops = base.join("ops");
        for path in [&control, &code, &ops] {
            create_private_chat_directory(path)?;
        }
        Ok(ChatRoots { control, code, ops })
    } else {
        Ok(ChatRoots {
            control: opts.control_dir.clone().context("missing --control-dir")?,
            code: opts.code_dir.clone().context("missing --code-dir")?,
            ops: opts.ops_dir.clone().context("missing --ops-dir")?,
        })
    }
}
static CHAT_TASK_SEQUENCE: AtomicU64 = AtomicU64::new(0);
fn queued_chat_issue(message: &str, focus: &str) -> Result<Issue> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_nanos();
    let sequence = CHAT_TASK_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let key = format!("CHAT-{}-{}-{}", std::process::id(), timestamp, sequence);
    Ok(Issue {
        summary: format!("Queued chat task {key}"),
        key,
        issue_type: "Task".into(),
        description: "Task submitted through the local chat queue.".into(),
        request: format!("User request:\n{message}\n\nChat lead focus:\n{focus}"),
    })
}
struct ChatStatus {
    provider: Provider,
    queue: bool,
    state_dir: Option<PathBuf>,
    control: PathBuf,
    code: PathBuf,
    ops: PathBuf,
}

impl ChatStatus {
    fn print(&self) {
        let provider = match self.provider {
            Provider::Codex => "codex",
            Provider::Kiro => "kiro",
        };
        println!("聊天状态：");
        println!("  provider: {provider}");
        println!("  mode: {}", if self.queue { "queue" } else { "local" });
        if let Some(state_dir) = &self.state_dir {
            println!("  state: {}", state_dir.display());
        }
        println!("  control: {}", self.control.display());
        println!("  code: {}", self.code.display());
        println!("  ops: {}", self.ops.display());
    }
}

fn print_chat_help() {
    println!("可用命令：");
    println!("  /help           显示此帮助");
    println!("  /status         显示当前 provider、模式和工作区");
    println!("  /clear          清空当前终端显示");
    println!("  /exit, /quit    结束聊天");
    println!("输入以 \\ 结尾可继续到下一行。历史记录只保留在当前进程内。");
}

async fn process_chat_message(
    agents: &Agents,
    message: &str,
    history: &mut Vec<ChatTurn>,
    queue_state: Option<&PathBuf>,
    interactive: bool,
) -> Result<()> {
    if interactive {
        println!("正在分析请求…");
    }
    let decision = agents.chat(message, history).await?;
    let (assistant, output) = match decision {
        ChatDecision::Answer(reply) => (reply.clone(), reply),
        ChatDecision::Delegate { reply, assignment } => {
            if let Some(state_dir) = queue_state {
                if interactive {
                    println!("正在登记任务到队列…");
                }
                let issue = queued_chat_issue(message, assignment.focus())?;
                let key = issue.key.clone();
                match service::enqueue_chat(state_dir.clone(), issue).await {
                    Ok(()) => {
                        let assistant = format!("任务已加入队列：{key}");
                        let output = format!("{reply}\n{assistant}");
                        (assistant, output)
                    }
                    Err(_) => {
                        let assistant = format!(
                            "无法确认任务已登记：{key}。请使用 status 检查该 key 后再决定是否重试。"
                        );
                        let output = format!("{reply}\n{assistant}");
                        (assistant, output)
                    }
                }
            } else {
                if interactive {
                    println!("正在委派本地子 agent…");
                }
                match agents.chat_work(assignment).await {
                    Ok(result) => {
                        let assistant = result.summary;
                        let output = format!("{reply}\n子 agent：{assistant}");
                        (assistant, output)
                    }
                    Err(_) => {
                        let assistant =
                            "子 agent 未能完成这项本地任务；请检查工作区中的部分改动。".to_owned();
                        let output = format!("{reply}\n{assistant}");
                        (assistant, output)
                    }
                }
            }
        }
    };
    if interactive {
        println!("\nai-workers\n{output}\n");
    } else {
        println!("{output}");
    }
    history.push(ChatTurn {
        user: message.to_owned(),
        assistant,
    });
    if history.len() > 8 {
        history.remove(0);
    }
    Ok(())
}

async fn run_chat_pipe(agents: &Agents, queue_state: Option<&PathBuf>) -> Result<()> {
    let mut history = Vec::new();
    for line in io::stdin().lock().lines() {
        let message = line.context("无法读取聊天输入")?;
        let message = message.trim();
        if message.is_empty() {
            continue;
        }
        if matches!(message, "/exit" | "/quit") {
            break;
        }
        process_chat_message(agents, message, &mut history, queue_state, false).await?;
    }
    Ok(())
}

async fn run_chat_terminal(
    agents: &Agents,
    queue_state: Option<&PathBuf>,
    status: &ChatStatus,
) -> Result<()> {
    let mut editor = DefaultEditor::new().context("无法初始化终端输入")?;
    let mut history = Vec::new();
    println!("ai-workers chat");
    println!("输入 /help 查看命令。输入 /exit 结束会话。\n");

    'session: loop {
        let mut lines = Vec::new();
        loop {
            let prompt = if lines.is_empty() {
                "ai-workers> "
            } else {
                "...> "
            };
            match editor.readline(prompt) {
                Ok(line) => {
                    let continued = line.ends_with('\\');
                    let line = if continued {
                        line.strip_suffix('\\').unwrap_or(&line).trim_end()
                    } else {
                        line.as_str()
                    };
                    lines.push(line.to_owned());
                    if !continued {
                        break;
                    }
                }
                Err(ReadlineError::Interrupted) => {
                    println!("^C");
                    continue 'session;
                }
                Err(ReadlineError::Eof) => {
                    println!();
                    break 'session;
                }
                Err(error) => return Err(error).context("无法读取终端输入"),
            }
        }

        let message = lines.join(" ");
        let message = message.trim();
        if message.is_empty() {
            continue;
        }
        match message {
            "/exit" | "/quit" => break,
            "/help" => {
                print_chat_help();
                continue;
            }
            "/status" => {
                status.print();
                continue;
            }
            "/clear" => {
                print!("\x1b[2J\x1b[H");
                io::stdout().flush().context("无法刷新终端输出")?;
                continue;
            }
            command if command.starts_with('/') => {
                println!("未知命令：{command}。输入 /help 查看可用命令。");
                continue;
            }
            _ => {}
        }
        editor
            .add_history_entry(message)
            .context("无法记录会话历史")?;
        process_chat_message(agents, message, &mut history, queue_state, true).await?;
    }
    Ok(())
}

async fn run_chat(opts: Chat) -> Result<()> {
    let queue_state = opts
        .queue
        .then(|| {
            opts.state_dir
                .clone()
                .context("--queue requires --state-dir")
        })
        .transpose()?;
    let roots = chat_roots(&opts)?;
    let status = ChatStatus {
        provider: opts.provider,
        queue: opts.queue,
        state_dir: queue_state.clone(),
        control: roots.control.clone(),
        code: roots.code.clone(),
        ops: roots.ops.clone(),
    };
    let bin = match opts.provider {
        Provider::Codex => opts.codex,
        Provider::Kiro => opts.kiro,
    };
    let agents = Agents::new_with_provider(
        opts.provider,
        bin,
        roots.control,
        roots.code,
        roots.ops,
        Duration::from_secs(opts.timeout_secs),
    )
    .context("无法初始化聊天 agent，请检查 CLI 可执行文件和三个独立的工作目录")?;
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        run_chat_terminal(&agents, queue_state.as_ref(), &status).await
    } else {
        run_chat_pipe(&agents, queue_state.as_ref()).await
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args = Args::parse();
    if let Some(cmd) = args.command.take() {
        let cmd = match cmd {
            Command::Chat(opts) => {
                return match run_chat(opts).await {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        eprintln!("ai-workers: {e:#}");
                        ExitCode::FAILURE
                    }
                };
            }
            Command::BeadsProxy(scope) => {
                // Neither pipe should disclose client or bd diagnostics.
                return if beads_proxy::serve(scope).await.is_ok() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                };
            }
            Command::Service(cmd) => cmd,
        };
        return match service::run(cmd).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("ai-workers: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    if args.interactive && args.issue == Path::new("-") {
        Args::command()
            .error(
                ErrorKind::ArgumentConflict,
                "--interactive 需要 --issue FILE，不能从标准输入读取工单",
            )
            .exit();
    }
    match run(args).await {
        Ok(result) => {
            let code = match &result {
                TicketResult::Completed(_) => ExitCode::SUCCESS,
                TicketResult::NeedsInput(_) => ExitCode::from(3),
                TicketResult::Failed(_) => ExitCode::FAILURE,
            };
            println!("{}", result.into_comment());
            code
        }
        Err(error) => {
            eprintln!("ai-workers: {error:#}");
            ExitCode::FAILURE
        }
    }
}
