# ai-workers

`ai-workers` 用 Codex CLI 或 Kiro CLI 处理已授权的本地工单。默认后端是 Codex。**主 agent 每轮根据工单、已有 worker 报告和人工回答决定下一步**：委派一项工作、只读复核、向人提问、确认解决，或报告失败。原有单工单命令不依赖 Beads 或 Jira。后台服务用 Beads 管理工单，可选择将 Jira 来源工单的状态回写到 Jira Cloud。

例如，主 agent 可以让 Code 修改文件，发现报告没有检查结果后再安排只读复核，最后判断是否解决；也可以在任何 worker 启动前先询问验收标准。worker 报告 `completed` 只表示分配给它的步骤完成。只有最新有效报告为 `completed` 且 `checks=passed`，且该报告之后没有新的人工回答，主 agent 才能将整张工单标记为 `Resolved`。这是基于 worker 报告的判断，使用改动前仍应审查 diff。

## 安装运行依赖并构建

以下是 Linux / WSL2（Bash）的固定版本安装示例。`ai-workers` 不会下载这些工具，也不按版本号拒绝运行；它依赖的是下表中的命令和输出格式。仓库的自动化测试使用模拟程序，所列版本不是经过实机测试得出的最低版本。

| 外部工具 | 安装示例版本 | 什么时候需要 | 当前实现使用的接口 |
| --- | --- | --- | --- |
| [OpenAI Codex CLI](https://www.npmjs.com/package/@openai/codex/v/0.180.0)（`codex`，默认后端） | `0.180.0` | 使用 `--provider codex` 的单工单和后台服务 | `codex exec`，包括 `--sandbox`、`--ephemeral`、`--ignore-user-config`、`--ignore-rules`、`--output-schema`、`--output-last-message` |
| [Kiro CLI](https://kiro.dev/docs/cli/headless.md)（`kiro-cli`） | 支持 V3 headless 和 `--sandbox` 的当前版本 | 使用 `--provider kiro` 的单工单和后台服务 | `kiro-cli chat --v3 --no-interactive --sandbox`；最终回复必须是程序端验证的 JSON 对象 |
| [Beads CLI](https://github.com/gastownhall/beads/releases/tag/v1.5.1)（`bd`） | `1.5.1` | 仅后台服务 | `create --body-file -`、`ready --limit 0`、`show`、`update --claim` / `--status` 和 `comments add`，均使用 `--json` |

**下载工具。** Codex 使用 npm 安装到当前用户的专用目录，不需要 `sudo npm`。这一步需要系统安装 Node.js（16 或更高）和 npm；服务会清理子进程环境，因此不要只让 `node` 在交互式 shell 的版本管理器里可见。Ubuntu / WSL2 Ubuntu 缺少它们时，可以先运行 `sudo apt update && sudo apt install nodejs npm`。Beads 使用官方发布的 Linux AMD64 压缩包，不需要 npm。

```bash
base="$HOME/ai-workers-runner"
mkdir -p "$base/tools/bin"
npm install --global --prefix "$base/tools" @openai/codex@0.180.0
"$base/tools/bin/codex" --version     # 应包含 0.180.0

# 仅后台服务需要下面几行；单工单模式可以跳过。
(
  cd "$base/tools" || exit 1
  curl -fLO https://github.com/gastownhall/beads/releases/download/v1.5.1/beads_1.5.1_linux_amd64.tar.gz
  tar -xzf beads_1.5.1_linux_amd64.tar.gz
  install -m 755 bd bin/bd
)
"$base/tools/bin/bd" version               # 应包含 1.5.1
```

**使用 Kiro CLI。** 使用官方安装脚本安装 `kiro-cli`，确认所安装版本支持 V3 headless 和 `--sandbox`，然后以运行 `ai-workers` 的同一系统用户执行 `kiro-cli login`。Kiro 会复用该用户的登录状态（例如 `~/.local/share/kiro-cli`），不需要 `KIRO_API_KEY`。Linux runner 还必须安装 `bwrap`。Kiro 调用会继承该用户的环境和 Kiro 配置，因此仅应在受信任、低权限的 runner 用户下运行：

```bash
curl -fsSL https://cli.kiro.dev/install | bash
kiro-cli login
kiro-cli --version
```

**构建 `ai-workers`。** 在本仓库根目录执行，需要 Rust stable、Cargo 和系统 C 链接器。仅构建不需要 `codex`、`kiro-cli`、`bd` 或 API Key。

```bash
cargo build --release --locked
./target/release/ai-workers --help
```

**配置模型凭据。** 在实际启动 `serve` 或单工单命令的终端中，Codex 后端设置 `CODEX_API_KEY` 或 `OPENAI_API_KEY`。Kiro 后端使用运行用户已通过 `kiro-cli login` 保存的登录状态，不读取或传递 `KIRO_API_KEY`。如果没有通过运行环境注入 Codex 密钥，可以在 Bash 中隐藏输入：

```bash
read -rsp 'OpenAI API Key: ' CODEX_API_KEY; printf '\n'; export CODEX_API_KEY
```

Codex 每轮调用使用临时 `CODEX_HOME`，不要依赖个人登录缓存，也不要把 Codex 密钥写入工单、仓库或启动命令。Kiro 会继承运行用户的环境和登录状态。

## 连续接单：后台服务

`submit` 只等工单登记完成，返回 `key`、Beads ID 和状态，不等模型运行。`serve` 从 Beads 的就绪工单中按本地入队顺序领取，**最多并行三张工单**。同一张工单每次只运行一个主 agent 决策或一个 worker；worker 返回报告后才触发下一次决策。只读复核仍占原名额。正在处理 A、B、C 时可以提交 D；只要 B 结单、失败或等待人工，D 就可以开始，不必等 A、C 或 Jira。

### 首次初始化本地 Beads 项目

用普通用户在隔离的 runner 上运行。只需指定一个绝对路径的服务根目录：

```bash
base="$HOME/ai-workers-runner"
```

首次 `serve --base-dir "$base"` 会创建权限为 `0700` 的 `$base/state`、`$base/work` 和 `$base/beads-project`。它们分别保存服务状态、每张工单的工作区和专用 Beads 项目，三者不会互相嵌套。不要把已有业务项目指定为 `--base-dir`。

首次运行 `serve` 时，如果 `beads-project` 是空目录，`ai-workers` 会在项目锁保护下调用 `bd init --non-interactive --skip-agents --skip-hooks --no-adopt` 创建本地 `.beads/` 存储，并先执行一次 `ready` 确认该存储可用。初始化不写入 agent 指令或 Git hooks，也不采用 Git 远程的 Dolt 历史。重启时检测到本地、无 redirect 的 `.beads/` 后不会再次初始化，因此操作是幂等的。

如果项目目录非空却没有 `.beads/`，服务会拒绝启动，避免误改已有业务项目。已有项目必须有自己的 `.beads/`，不能使用 redirect、跨项目路由或不可信 hooks。升级旧服务时，只需从启动命令中移除 `--beads-mcp` 及其路径；内置 Rust 代理直接调用 `bd`，运行服务不需要外部 MCP 程序或 Python。

### 聊天模式

默认聊天模式不需要先运行 `serve`，也不需要 `submit`。在交互终端中，它提供 `ai-workers>` 提示符和仅限当前进程的上下键历史；输入以 `\` 结尾可续到下一行。`/help` 显示命令，`/status` 显示当前 provider、模式和工作区，`/clear` 清屏，`/exit` 或 `/quit` 结束会话。主 agent 会直接回答简单问题；需要在已授权本地工作区完成的代码、测试、离线配置或运行手册任务，会路由给对应的 Code 或 Ops 子 agent。执行时会显示“正在分析”“正在委派”或“正在登记”的阶段提示，完成后显示程序生成的摘要。标准输入或输出不是 TTY 时，聊天保留原有逐行输入、纯文本输出模式，便于管道和脚本调用。发送 EOF 也会结束会话。

聊天工作区与服务队列分开。指定一个绝对路径的根目录后，`ai-workers` 会自动创建权限为 `0700` 的 `control`、`code` 和 `ops` 子目录；Code 只能写 `code`，Ops 只能写 `ops`，主 agent 只读 `control`：

```bash
chat="$HOME/ai-workers-chat"

./target/release/ai-workers chat \
  --base-dir "$chat" \
  --provider kiro --kiro "$(command -v kiro-cli)"
```

在默认聊天模式中，例如依次输入“解释这个离线检查的用途”和“更新已授权的本地示例”。前者由主 agent 回答，后者会交给子 agent。聊天不会自动提交、合并或部署改动；使用前仍应检查 `$chat/code` 或 `$chat/ops` 中的 diff。

### 启动、提交与查看状态

在仓库根目录、已经设置 Codex API Key 或完成 Kiro 登录的终端中启动：

```bash
base="$HOME/ai-workers-runner"
./target/release/ai-workers serve \
  --base-dir "$base" \
  --bd "$base/tools/bin/bd" --codex "$base/tools/bin/codex"
```

使用 Kiro 代替 Codex 时，显式选择 provider，并提供 Kiro 可执行文件：

```bash
./target/release/ai-workers serve \
  --base-dir "$base" \
  --bd "$(command -v bd)" \
  --provider kiro --kiro "$(command -v kiro-cli)"
```

Kiro 进程复用启动服务的系统用户的 `kiro-cli login` 状态和 Kiro 配置，因此服务必须由已登录的低权限 runner 用户启动。`ai-workers` 不会为 Kiro 配置 Beads MCP，因此服务中的 `show()` / `comment_progress()` 辅助工具目前只提供给 Codex 主 agent。

`serve` 默认在前台持续运行。希望关闭终端后继续接单，可先在仓库根目录执行 `tmux new -s ai-workers`，在新会话中设置 API Key 并运行上面的 `serve` 命令。按 `Ctrl+B`，松开后按 `D` 即可离开；用 `tmux attach -t ai-workers` 返回，按 `Ctrl+C` 停止服务。`tmux` 不会在系统重启或 `wsl --shutdown` 后自动启动服务。

打开第二个终端，进入同一仓库根目录：

```bash
state="$HOME/ai-workers-runner/state"
./target/release/ai-workers status --state-dir "$state"
# 提交示例会实际调用模型；同一个 key 只提交一次。
./target/release/ai-workers submit --state-dir "$state" --issue examples/local-ops.json
./target/release/ai-workers status --state-dir "$state"
# 仅当 LOCAL-1 处于 needs_input 时运行；直接输入一行非敏感回答并按回车。
./target/release/ai-workers answer --state-dir "$state" LOCAL-1
```

### 聊天队列模式

`chat --queue` 依赖上面已启动并初始化的 `serve`。它会继续直接回答简单问题，但把识别出的任务登记为新的 Beads 工单并立即显示自动生成的 `CHAT-...` key；它不会等待子 agent 完成，所以可以连续输入多个需求。服务调度器按原有并发限制领取任务，使用 `status --state-dir "$base/state"` 查看进度。

```bash
chat="$HOME/ai-workers-chat"

./target/release/ai-workers chat \
  --queue --state-dir "$base/state" \
  --base-dir "$chat" \
  --provider kiro --kiro "$(command -v kiro-cli)"
```

队列登记只等待 Beads 创建确认，不等待模型执行。聊天进程退出后，已确认登记的任务仍由 `serve` 处理；若显示“无法确认任务已登记”，请使用输出的 key 通过 `status` 核对后再决定是否重试。实际任务工作区是 `$base/work/<CHAT-key>/{control,code,ops}`；聊天队列不会回写 Jira。

- **工单与工作区：** `key` 最长 128 字节，以英文字母或数字开头，其余可用字母、数字、`-._`。每张工单使用 `$base/work/<key>/{control,code,ops}`。默认创建空目录；如要改现有代码，请在提交前将已授权的工作副本放入对应 `code` 目录。不会自动复制、合并或部署改动。工作根目录、Beads 项目和私有状态目录不能相互包含，不要由多个团队共享这个 runner。
- **Beads 权限：** 登记和领取由程序调用 `bd`。Codex 后端只有主 agent 有当前工单的 MCP 工具：`show()` 查看简要信息，`comment_progress()` 写一条固定进展说明。两者都不能指定其他项目、工单或任意文本。`ai-workers` 不会为 Kiro 配置 Beads MCP；Kiro 会继承运行用户已有的配置，运行前应确认其中没有不受信任的 MCP。Code、Ops 和只读复核均没有由本程序配置的 Beads MCP。最终状态由 Rust 校验并写入，不接受模型直接关单。
- **状态和恢复：** `status` 返回 JSON 数组；`needs_input` 的 `detail` 是待回答的问题，`answer` 会保留之前的报告、轮次和预算，再从队尾恢复。`review` 需要人工检查，不能用 `answer` 盲目重试。重启会保留排队任务；当时正在执行的工单转为 `review`，不会重复执行可能改过文件的步骤。登记结果不明时，请按原 `key`（Beads 的 external reference）核对。硬终止后，重启前应由 runner 清理遗留进程。
- **本地存储：** 状态目录必须归运行用户所有、权限为 `0700`。`jobs.json` 包含完整工单、回答、报告和待同步记录，不要提交到 Git、放在 worker 工作区或写入共享日志。使用支持文件锁和原子重命名的本地文件系统。本服务面向单机、小规模可信队列，由同一调度器独占工作根目录和 Beads 项目。

### 可选：回写 Jira Cloud

默认不访问 Jira。管理员在启动 `serve` 时提供 `JIRA_BASE_URL`（HTTPS 站点根地址）、`JIRA_EMAIL`、`JIRA_API_TOKEN` 和 `JIRA_STATE_MAP`。后者是 JSON 对象，包含 `queued`、`running`、`needs_input`、`review`、`failed`、`resolved` 六个键，每个值形如 `{"status_id":"10001","transition_id":"31"}`。请使用该项目工作流的实际 ID，确保机器人能沿配置的转换到达对应状态。凭据通过受保护的服务环境注入，不放入工单、Beads 或启动命令。

仅对已获授权的 Jira 工单使用 `submit --jira --issue ...`；此时工单 `key` 必须就是绑定站点的 Jira issue key。服务不监听 Jira，也不按工单文本猜测来源。独立同步任务使用系统 `/usr/bin/curl` 回写，失败保留待同步记录；重试先读取目标状态，不会重新执行 worker。`status` 中的 `jira_pending` / `bead_pending` 是尚待确认的更新数，非零并不代表任务仍在执行。

## 使用问答（单工单模式）

### 1. 主 agent 需要人确认时怎么办？

终端运行时加 `--interactive --issue FILE`。主 agent 可以选择询问工作范围（`ask_scope`）、非敏感样例（`ask_fixture`）、验收标准（`ask_criteria`）或请人检查部分改动（`ask_review`）。问题显示在标准错误；回答一行后，主 agent 在**同一张工单**中继续。请勿提供凭据、日志或其他秘密；回答会作为工单上下文发送给模型。回答不能扩大权限。

- **交互模式**：标准输入留给人的回答，不能同时从标准输入读取工单。每行最多 1024 字节。空白、EOF 或无效回答会结束本次运行并返回 `NeedsInput`（退出码 `3`）。这不是 Codex TUI，也不是暂停一个运行中的 shell 等待提权。
- **非交互模式**（默认）：遇到问题就返回 `NeedsInput` 和问题文本，不等待输入、不自动重跑。历史只在本次进程中保留，不支持退出后恢复。重新提交前应检查工作区的部分改动。
- **循环上限**：每张工单最多 8 轮主 agent 决策、4 次 worker 调用（含复核）。第一次委派后锁定 Code 或 Ops 工作区；worker 报告 `blocked` 后，需要新的人工回答才能再委派。预算不足时转人工；无效报告或子进程失败时停止，不盲目重试。

Rust 调用方可以使用 [`Agents::process_with_input(&issue, ask)`](src/agents/supervisor.rs)。回调签名为 `FnMut(&HumanQuestion) -> Option<String>`；`action` 是稳定的问题类型，`prompt` 是给人看的固定文本。`Some(answer)` 记录回答，`None` 表示无人回答。`process(&issue)` 等价于使用 `|_| None`。例如，在第 3 轮、已有 1 份有效 worker 报告时收到的回答：

```json
{"turn":3,"after_steps":1,"action":"ask_criteria","answer":"只需生成离线配置文件，不要应用配置。"}
```

记录按顺序追加到 `answers`。人工答复本身不占决策轮次；第 4 轮会同时看到这条回答和之前的报告。

### 2. Agent CLI 可以执行哪些操作？需要提前设置吗？

Codex 保持原有行为：不需要在个人 Codex 配置里逐条批准命令。适配器每次启动 Codex 都指定[沙箱、工具和审批策略](src/agents.rs)，并传入 `--ignore-user-config` 和 `--ignore-rules`。`approval_policy="never"` 表示执行中不请求额外权限；沙箱限制仍然有效。

Kiro 使用 V3 headless、当前用户的 `kiro-cli login` 状态、`--workspace-trust=untrusted` 和 `--sandbox`。它会继承运行用户的环境及 Kiro 配置，包括 `~/.local/share/kiro-cli` 中的登录状态，因此该用户和配置必须受信任。Kiro worker 仅由本程序预授权当前角色需要的内置工具：Ops 只能读写文件，Code 可额外搜索和运行命令，复核只读。Kiro 的 `--trust-tools` 权限按工具而非路径授予；因此仍必须在隔离的低权限 runner 上运行，并限制工作区之外可访问的文件。

| 角色 | 工作区和工具 | 项目允许的任务 |
| --- | --- | --- |
| 主 agent | `control` 只读；关闭 shell 和 unified exec | 单工单模式不调用工具，判断证据并选择下一步 |
| Code | `code` 工作区可写；可用 shell | 修改本地代码、测试或文档，运行可信的离线检查 |
| Ops | `ops` 工作区可写；关闭 shell 和 unified exec | 只编辑离线配置示例或运维手册，不操作线上系统 |
| 复核 (`verify`) | 同一 worker 工作区，改用只读沙箱；不增加工具权限 | 对照验收标准检查现有结果，不修改文件 |

上线前仍要限制**谁有权操作哪个工作区**，并在隔离的低权限 runner 上运行固定版本的 CLI。Codex 适配器关闭工具联网；Kiro 的 shell 命令由 `--sandbox` 和运行用户受信任的 Kiro 配置限制网络。项目指令还禁止执行工单里提供的命令、安装软件、部署和提权。指令不是系统权限控制，例如 Ops 的可写工具本身不会按文件类型拦截修改。

### 3. 可以通过 Agent CLI 运行 ai-workers 吗？

**终端入口是 `ai-workers`，默认按需调用非交互式的 `codex exec`；加 `--provider kiro` 后调用 Kiro V3 headless。** 按[安装运行依赖并构建](#安装运行依赖并构建)安装所选 CLI、构建程序，并设置 Codex API Key 或完成 Kiro 登录；单工单模式不需要 `bd`、Beads 项目或后台服务。

**首次交互运行**（Bash）：在隔离的低权限 runner 上创建三个空目录，用[示例工单](examples/local-ops.json) 请求创建离线配置。若主 agent 询问验收条件，可以回答“`local.example.toml` 只包含 `enabled = false`，不应用配置”。

```bash
work=$(mktemp -d) && mkdir "$work/control" "$work/code" "$work/ops" && \
  ./target/release/ai-workers --codex "$HOME/ai-workers-runner/tools/bin/codex" \
    --interactive --issue examples/local-ops.json \
    --control-dir "$work/control" --code-dir "$work/code" --ops-dir "$work/ops"
```

终端会打印本次结果。若报告已解决，请检查 `$work/ops/local.example.toml`。自己的 `ticket.json` 可参考示例：`key`、`issue_type`、`summary`、`description`、`request` 均为字符串。三个目录须已存在、互不重叠；只使用已授权、不含凭据的工作副本。也可以非交互地从标准输入读工单：

```bash
./target/release/ai-workers --codex "$HOME/ai-workers-runner/tools/bin/codex" \
  --code-dir "$work/code" --ops-dir "$work/ops" --control-dir "$work/control" < ticket.json
```

使用 Kiro 时，将 provider 和二进制路径一并指定：

```bash
./target/release/ai-workers --provider kiro --kiro "$(command -v kiro-cli)" \
  --code-dir "$work/code" --ops-dir "$work/ops" --control-dir "$work/control" < ticket.json
```

`--provider` 默认是 `codex`。`--codex` 和 `--kiro` 分别指定对应 CLI 的路径，默认从 `PATH` 查找 `codex` 和 `kiro-cli`；`--timeout-secs` 默认每次 Agent CLI 调用 300 秒。Kiro 调用需要已完成的 `kiro-cli login` 和可用的本地 sandbox（Linux 为 `bwrap`），不使用 `KIRO_API_KEY`。两种 provider 都会在程序端验证回复 JSON。工单 JSON 最大 256 KiB。退出码：`0` 已解决，`3` 需要人工介入，`1` 输入、初始化或执行失败，`2` 命令行参数错误。`cargo test --locked` 使用假 Codex 和假 Kiro CLI 测试多轮决策和终端问答，不需要 API Key。

### 4. Agent CLI 执行时有默认提示词吗？

有。Codex 使用[模型对应的基础指令](https://openai.com/index/unrolling-the-codex-agent-loop/)。Kiro 使用其 V3 默认 agent 指令。两种 provider 都会通过标准输入传入[角色指令和报告规则](src/agents/supervisor.rs)、[共同的安全边界](src/agents.rs)以及 JSON 格式的任务数据。Codex 由 CLI 的 output schema 约束回复；Kiro 提示模型只返回与该 schema 匹配的 JSON，随后由 Rust 以同一严格解码器验证。每轮携带工单、已验证结构的 worker 报告与人工回答；worker 还会收到这一步的具体目标。外部可见的运行结果不包含原始报告证据或回答。

<small>关于 Codex CLI 基础指令的说明：Content was rephrased for compliance with licensing restrictions.</small>
