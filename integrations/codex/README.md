# Cutline Codex 本机插件（T09-B 脚手架）

本目录提供可本地发现的 Codex marketplace 与插件骨架，复用仓库同一个 `cutline` 可执行文件的 `cutline mcp serve`。

## 结构

- `.agents/plugins/marketplace.json`：marketplace `cutline-local`，本地插件路径 `./plugins/cutline`。
- `plugins/cutline/.codex-plugin/plugin.json`：插件元数据、Skill 与 MCP 声明（`capabilities` 含 `Read`/`Write`，因为 `project_open` 会创建/同步项目并可能导入/规范化媒体；没有独立导入/转写/编辑/预览工具）。
- `plugins/cutline/.mcp.json`：启动 `./bin/cutline-mcp`，参数 `mcp serve`，转发 `CUTLINE_DATA` / `CUTLINE_BIN` / `PATH` 等环境变量。
- `plugins/cutline/bin/cutline-mcp`：shell wrapper，按 `CUTLINE_BIN` → `PATH` → 仓库 `target/debug/cutline` → `target/release/cutline` 查找二进制；不写死用户路径。
- `plugins/cutline/skills/cutline/SKILL.md`：工具说明、工作流程、协议/边界与当前未覆盖的写/媒体链路。

## 本地构建与启动

```sh
cargo build --locked
# 可选：让插件使用指定数据目录（否则服务器按 --data > CUTLINE_DATA > ./data 解析）
CUTLINE_DATA=/abs/path/to/cutline-data ./integrations/codex/plugins/cutline/bin/cutline-mcp mcp serve --verbose
```

`project_open` 会打开/创建项目并同步工作区（可能导入/规范化媒体、生成封面/海报），不是纯只读工具；`project_locate`、`inspect_project`、`export_timeline` 对时间线内容只读（Store 打开仍有 `.lock`/running turn 恢复副作用），导出只返回文本不落盘。没有独立 `import_media`、转写、编辑或预览工具；FCPXML 未经 Final Cut Pro 真机导入验证。

## 安装到 Codex 后的 wrapper 指引（重要）

`codex plugin add cutline@cutline-local` 会把插件复制到

```text
$CODEX_HOME/plugins/cache/cutline-local/cutline/<version>/
```

安装态缓存目录里的 wrapper **不能**回退到本仓库的 `target/debug/cutline`（相对仓库路径已不存在）。真实 Codex 会话（或从缓存目录直接启动 wrapper）**必须**同时设置：

- `CUTLINE_DATA=/abs/path/to/cutline-data`：**必须显式设置**；否则服务器按默认 `./data` 解析，而安装态服务器 cwd 是插件缓存目录（`.../plugins/cache/cutline-local/cutline/<version>`），数据会落在插件缓存 cwd 下。
- `CUTLINE_BIN=/abs/path/to/cutline`，或确保 `PATH` 中含名为 `cutline` 的可执行文件。

```sh
# 方式 A：显式指定 Cutline 可执行文件与数据目录
export CUTLINE_BIN=/abs/path/to/cutline
export CUTLINE_DATA=/abs/path/to/cutline-data

# 方式 B：确保 PATH 中包含名为 cutline 的可执行文件（仍需设置 CUTLINE_DATA）
export PATH="/abs/path/to/cutline/bin:$PATH"
export CUTLINE_DATA=/abs/path/to/cutline-data
```

`CUTLINE_BIN` 不可执行或找不到任何二进制时 wrapper 以状态 127 退出并在 stderr 说明原因。仓库内开发时（未安装到缓存）wrapper 会按 `target/debug/cutline`/`target/release/cutline` 回退，并把工作目录切到仓库根目录。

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

以上只验证本机配置解析/发现与安装态 wrapper 启动；不包含登录、模型推理或真实 Codex 任务执行。真实 Codex 会话还需在用户/隔离 Codex 环境中启用插件、设置 `CUTLINE_BIN`（或 PATH 中的 `cutline`）和**显式设置 `CUTLINE_DATA`**（未设置时默认 `./data` 会落在插件缓存 cwd），并运行真实任务。

## 协议与资源边界

- 无 `id` 的通知永不回复；JSON 解析失败 `-32700 id:null`；带 `id` 的非法请求 `-32600`/`-32602`。
- JSON-RPC 批量数组仅在协商 `2025-03-26`/`2024-11-05` 时接受；`2025-06-18`/未初始化/未知版本拒绝数组。
- 默认限制：输入行 2 MiB、输出 JSON value 32 MiB、任务结果 8 MiB、每会话 64 个任务；超限均有结构化错误/失败状态，任务表满优先淘汰最旧终态任务，全活跃时返回 `job_limit_exceeded`。输出限额按紧凑 JSON value 字节计（不含行尾换行）。
- 已知边界：panic 被捕获并返回结构化错误，但 Rust 默认 panic hook 仍可能向 stderr 打印 panic 文本（stdout 仍纯协议）；`tokio::spawn` 独立任务不继承 `process` 的 task-local 诊断作用域，未来媒体类 job 需重新进入 scope；当前没有 batch 元素数、in-flight 请求数或 stdout 队列的总量上限，后续加固需补充容量边界。
