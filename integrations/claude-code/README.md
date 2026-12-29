# Cutline · Claude Code 插件

本目录提供本地 marketplace 与插件，复用仓库同一份 `cutline` 可执行文件的 `cutline mcp serve`，并通过共享 Skill 指导 Claude Code 完成剪辑、预览与导出。

## 结构

- `.claude-plugin/marketplace.json`：本地 marketplace `cutline-local`。
- `plugins/cutline/.claude-plugin/plugin.json`：插件元数据与可选 `userConfig`。
- `plugins/cutline/.mcp.json`：通过 `${CLAUDE_PLUGIN_ROOT}/bin/cutline-mcp` 启动 stdio MCP。
- `plugins/cutline/bin/cutline-mcp`：POSIX wrapper，按 `CUTLINE_BIN` → `PATH` → 仓库 `target/debug`/`target/release` 查找二进制；未显式设置 `CUTLINE_DATA` 时使用与桌面端一致的用户数据目录，实现与 Codex 等宿主共享项目。
- `plugins/cutline/skills/cutline/SKILL.md`：与 `integrations/shared/skills/cutline/SKILL.md` 同步的共享 Skill。

## 构建与加载

```sh
cargo build --locked
# 一次性加载本地插件（不写用户配置）
claude --plugin-dir ./integrations/claude-code/plugins/cutline

# 或安装本地 marketplace
claude plugin marketplace add ./integrations/claude-code
claude plugin install cutline@cutline-local
claude plugin list
claude mcp list
```

插件安装到缓存后，请确保至少满足其一：

```sh
# A. 显式指定可执行文件与数据目录
export CUTLINE_BIN=/abs/path/to/cutline
export CUTLINE_DATA=/abs/path/to/cutline-data

# B. 把含 cutline 的目录加入 PATH；CUTLINE_DATA 可省略（默认用户数据目录）
export PATH="/abs/path/to/cutline/bin:$PATH"
```

若在 `claude plugin install` 时通过 `--config cutline_bin=... --config cutline_data=...` 填入 `userConfig`，`.mcp.json` 会自动传递这两个变量。详细字段说明见 [Claude Code 插件文档](https://code.claude.com/docs/en/plugins/overview)。

## 工具与边界

- 只暴露 `project_open`、`project_locate`、`inspect_project`、`export_timeline`、`project_task`、`job_status`、`job_cancel` 七个 MCP 工具。
- 无 Shell 场景使用 `project_task` 完成导入、看帧、转写、剪辑、预览与工作区内导出；不提供任意 Shell 或宿主文件系统直读。
- 真实 Claude Code 会话需要用户本机授权工作区目录；打开/重开语义：首次对未绑定项目调用 project_open / project_task action="open" 会创建或绑定项目并同步现有工作区（可能扫描并导入/规范化已有媒体、生成封面/海报等产物，不是纯只读；空目录只建项目绑定，不创建版本）；对已绑定项目重开复用现有绑定并返回当前状态，不重新扫描工作区新增文件，不把导出文件自动导入为素材；新增素材必须显式调用 project_task action="import"（路径必须位于授权工作区内）。
- FCPXML 文本/文件输出不代表已在 Final Cut Pro 真机导入验证。
- 转写与跨服务边界：转写采用固定本地策略：当前所有实际入口（MCP/Agent/API/CLI）只使用本机离线引擎（`faster-whisper` / `whisper-cli` / `whisper`），不会因 `OPENAI_API_KEY` 自动回退云端或下载模型，也不会把素材音频、画面帧或转写文本外传；本机引擎或本地模型不可用时返回结构化失败（`local_backend_unavailable` / `local_model_unavailable`；MCP 业务码 `action_failed`）。`TranscribePolicy::explicit_cloud()` 仅存在于代码/策略层的显式 opt-in 类型定义，当前所有入口未启用；未来若显式接入云端，必须由调用方明确开启并取得用户授权、单独评估隐私/跨境/费用并同步更新文档。
- 导出覆盖语义：默认拒绝覆盖已有目标并返回 `output_exists`（旧目标与字节保持不变）；`overwrite=true` 仅允许替换此前由本应用成功导出并记账、文件身份与内容摘要均未变的已知导出；不得把 `overwrite=true` 当作通用覆盖开关去替换任意同扩展名的普通文件、用户原始素材、未绑定新文件、符号链接/硬链接别名、项目数据、只读目标或越界路径；用户替换或修改后的旧导出也不能被静默覆盖，拒绝或失败不留下额外目录、暂存文件或半成品。
