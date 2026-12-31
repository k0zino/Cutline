# Cutline · Codex 本机插件

本目录提供可本地发现的 Codex marketplace 和插件，复用仓库同一个 `cutline` 可执行文件的 `cutline mcp serve`，并通过共享 Skill 指导 Codex 完成剪辑、预览与导出。[ChatGPT 桌面版的安装、示例和实测范围](../chatgpt/)。

## 结构

- `.agents/plugins/marketplace.json`：marketplace `cutline-local`，本地插件路径 `./plugins/cutline`。
- `plugins/cutline/.codex-plugin/plugin.json`：插件元数据、Skill 与 MCP 声明（`capabilities` 含 `Read`/`Write`，因为首次对未绑定项目 `project_open` 会创建/绑定并同步现有工作区、可能导入/规范化已有媒体，`project_task` 也会显式导入、写项目、预览与导出文件；已绑定项目重开复用绑定且不重新扫描/自动导入）。
- `plugins/cutline/.mcp.json`：启动 `./bin/cutline-mcp`，参数 `mcp serve`，转发 `CUTLINE_DATA` / `CUTLINE_BIN` / `PATH` 等环境变量。
- `plugins/cutline/bin/cutline-mcp`：POSIX wrapper，按 `CUTLINE_BIN` → `PATH` → 仓库 `target/debug/cutline` → `target/release/cutline` 查找二进制；不写死用户路径。
- `plugins/cutline/skills/cutline/SKILL.md`：与 `integrations/shared/skills/cutline/SKILL.md` 同步的共享 Skill。

## 本地构建与启动

```sh
cargo build --locked
# 可选：显式指定共享数据目录（否则安装态 wrapper 默认与桌面端一致的用户数据目录）
CUTLINE_DATA=/abs/path/to/cutline-data ./integrations/codex/plugins/cutline/bin/cutline-mcp mcp serve --verbose
```

`project_open` 的打开/重开语义：首次对未绑定项目调用 project_open / project_task action="open" 会创建或绑定项目并同步现有工作区（可能扫描并导入/规范化已有媒体、生成封面/海报等产物，不是纯只读；空目录只建项目绑定，不创建版本）；对已绑定项目重开复用现有绑定并返回当前状态，不重新扫描工作区新增文件，不把导出文件自动导入为素材；新增素材必须显式调用 project_task action="import"（路径必须位于授权工作区内）。`project_locate`、`inspect_project`、`export_timeline` 对时间线内容只读（Store 打开仍有 `.lock`/running turn 恢复副作用），导出只返回文本不落盘。

`project_task` 是给无 Shell 场景的受限工作流：`open` / `import` / `view_frames` / `transcribe` / `apply_edit` / `preview` / `export`（另可转发 `job_status` / `job_cancel`）；导入与导出路径必须留在授权工作区内，不提供任意 Shell 或宿主文件系统直读。FCPXML 未经 Final Cut Pro 真机导入验证。

## 安装到 Codex 后的 wrapper 指引

`codex plugin add cutline@cutline-local` 会把插件复制到

```text
$CODEX_HOME/plugins/cache/cutline-local/cutline/<version>/
```

安装态缓存目录里的 wrapper 找不到本仓库 `target/`，因此必须满足至少一条：

- `CUTLINE_BIN=/abs/path/to/cutline`，或确保 `PATH` 中含名为 `cutline` 的可执行文件。
- 数据目录：**推荐显式设置 `CUTLINE_DATA=/abs/path/to/cutline-data`**，让 Codex、Claude Code、DSH、Qoder、WorkBuddy、OpenCode 共用同一项目数据；未设置时 wrapper 默认使用平台用户数据目录（macOS `~/Library/Application Support/Cutline`、Linux `${XDG_DATA_HOME:-~/.local/share}/cutline`、Windows `%LOCALAPPDATA%\Cutline`），不再落到插件缓存 cwd。

```sh
# 方式 A：显式指定 Cutline 可执行文件与共享数据目录
export CUTLINE_BIN=/abs/path/to/cutline
export CUTLINE_DATA=/abs/path/to/cutline-data

# 方式 B：确保 PATH 中包含名为 cutline 的可执行文件（CUTLINE_DATA 可省略）
export PATH="/abs/path/to/cutline/bin:$PATH"
```

`CUTLINE_BIN` 不可执行或找不到任何二进制时 wrapper 以状态 127 退出并在 stderr 说明原因。仓库内开发时（未安装到缓存）wrapper 会按 `target/debug/cutline`/`target/release/cutline` 回退，并把工作目录切到仓库根目录、沿用 `./data`。

## 隔离测试 Codex CLI（不接触真实 ~/.codex）

```sh
tmp_home=$(mktemp -d)
CODEX_HOME="$tmp_home" codex plugin marketplace add "$PWD/integrations/codex" --json
CODEX_HOME="$tmp_home" codex plugin marketplace list
CODEX_HOME="$tmp_home" codex plugin list --available --json
CODEX_HOME="$tmp_home" codex plugin add cutline@cutline-local --json
CODEX_HOME="$tmp_home" codex plugin list
CODEX_HOME="$tmp_home" codex mcp list --json
```

以上只验证本机配置解析/发现与安装态 wrapper 启动；不包含登录、模型推理或真实 Codex 任务执行。真实 Codex 会话还需在用户/隔离 Codex 环境中启用插件并运行真实任务。

## 协议与资源边界

- 无 `id` 的通知永不回复；JSON 解析失败 `-32700 id:null`；带 `id` 的非法请求 `-32600`/`-32602`。
- JSON-RPC 批量数组仅在协商 `2025-03-26`/`2024-11-05` 时接受；`2025-06-18`/未初始化/未知版本拒绝数组。
- 默认限制：输入行 2 MiB、输出 JSON value 32 MiB、任务结果 8 MiB、每会话 64 个任务；超限均有结构化错误/失败状态，任务表满优先淘汰最旧终态任务，全活跃时返回 `job_limit_exceeded`。输出限额按紧凑 JSON value 字节计（不含行尾换行）。
- 已知边界：panic 被捕获并返回结构化错误，但 Rust 默认 panic hook 仍可能向 stderr 打印 panic 文本（stdout 仍纯协议）；`tokio::spawn` 独立任务不继承 `process` 的 task-local 诊断作用域（MCP 任务层已显式重入 quiet/verbose 作用域）；当前没有 batch 元素数、in-flight 请求数或 stdout 队列的总量上限，后续加固需补充容量边界。
- 转写与跨服务边界：转写采用固定本地策略：当前所有实际入口（MCP/Agent/API/CLI）只使用本机离线引擎（`faster-whisper` / `whisper-cli` / `whisper`），不会因 `OPENAI_API_KEY` 自动回退云端或下载模型，也不会把素材音频、画面帧或转写文本外传；本机引擎或本地模型不可用时返回结构化失败（`local_backend_unavailable` / `local_model_unavailable`；MCP 业务码 `action_failed`）。`TranscribePolicy::explicit_cloud()` 仅存在于代码/策略层的显式 opt-in 类型定义，当前所有入口未启用；未来若显式接入云端，必须由调用方明确开启并取得用户授权、单独评估隐私/跨境/费用并同步更新文档。
- 导出覆盖语义：默认拒绝覆盖已有目标并返回 `output_exists`（旧目标与字节保持不变）；`overwrite=true` 仅允许替换此前由本应用成功导出并记账、文件身份与内容摘要均未变的已知导出；不得把 `overwrite=true` 当作通用覆盖开关去替换任意同扩展名的普通文件、用户原始素材、未绑定新文件、符号链接/硬链接别名、项目数据、只读目标或越界路径；用户替换或修改后的旧导出也不能被静默覆盖，拒绝或失败不留下额外目录、暂存文件或半成品。
