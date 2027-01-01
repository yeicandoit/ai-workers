use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use ai_workers::agents::{Agents, Provider, TicketResult, MAX_ANSWER_BYTES};
use ai_workers::Issue;
use anyhow::{ensure, Context, Result};
use clap::{error::ErrorKind, CommandFactory, Parser};

mod bd_cli;
mod beads_proxy;
mod service;

#[derive(clap::Subcommand)]
enum Command {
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args = Args::parse();
    if let Some(cmd) = args.command.take() {
        let cmd = match cmd {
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
