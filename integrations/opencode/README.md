# Cutline · OpenCode

OpenCode 通过配置中的 **local MCP server** 与 **Skill** 接入 Cutline。本仓库提供配置模板、共享 Skill 与 POSIX wrapper。

## 结构

- `opencode.jsonc`：全局或项目配置模板（MCP 位于 `mcp.servers.cutline`，本地命令为数组；`skills` 建议写绝对路径或复制到标准目录）。
- `bin/cutline-mcp`：POSIX wrapper，按 `CUTLINE_BIN` → `PATH` → 仓库 `target/debug`/`target/release` 查找二进制；安装态默认使用用户数据目录。
- `skills/cutline/SKILL.md`：与共享 Skill 同步。

## 安装

```sh
cargo build --locked

# 1) 全局写入 MCP（会更新 ~/.config/opencode/opencode.json(c)）
opencode mcp add cutline --global \
  --env CUTLINE_DATA="$HOME/.local/share/cutline" \
  -- "$PWD/target/release/cutline" mcp serve

# 2) 安装 Skill（全局；也可复制到项目的 .opencode/skills/cutline/）
mkdir -p ~/.config/opencode/skills/cutline
cp integrations/opencode/skills/cutline/SKILL.md ~/.config/opencode/skills/cutline/SKILL.md

# 3) 检查与重载
opencode mcp list
opencode reload
```

如果希望直接使用配置模板，复制 `opencode.jsonc` 到 `~/.config/opencode/opencode.jsonc` 或项目根目录 `opencode.jsonc` / `.opencode/opencode.jsonc`，替换其中的绝对路径占位符（`/abs/path/to/cutline`、`/abs/path/to/cutline-data`、Skill 目录）即可。OpenCode 支持 `{env:NAME}` 环境变量替换；配置改动可热重载。

也可以使用 wrapper（适合检测仓库本地二进制或从 PATH 查找）：

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "cutline": {
        "type": "local",
        "command": ["/abs/path/to/cutline/integrations/opencode/bin/cutline-mcp", "mcp", "serve"],
        "disabled": false
      }
    }
  }
}
```

## 在 OpenCode 中使用

直接要求“打开 `/abs/path/to/interview`，剪成两分钟中文口播，导出 FCPXML 和 SRT”。OpenCode 通过 `mcp__cutline__project_open` / `inspect_project` / `project_task` 等工具完成工作；`project_task` 覆盖无 Shell 的导入、看帧、转写、剪辑、预览和工作区导出。

## 边界

- MCP 只暴露 `project_open`、`project_locate`、`inspect_project`、`export_timeline`、`project_task`、`job_status`、`job_cancel`。
- 打开/重开语义：首次对未绑定项目调用 project_open / project_task action="open" 会创建或绑定项目并同步现有工作区（可能扫描并导入/规范化已有媒体、生成封面/海报等产物，不是纯只读；空目录只建项目绑定，不创建版本）；对已绑定项目重开复用现有绑定并返回当前状态，不重新扫描工作区新增文件，不把导出文件自动导入为素材；新增素材必须显式调用 project_task action="import"（路径必须位于授权工作区内）。`project_task` 的导入/导出路径限制在授权工作区内，没有任意 Shell 或宿主文件系统直读。
- FCPXML 输出尚未在 Final Cut Pro 真机导入验证。
- OpenCode 技能目录名 `cutline` 即 Skill ID；前端兼容目录 `~/.claude/skills`、`.agents/skills` 也可被 OpenCode 发现，但请避免同时放置重复版本。
- 转写与跨服务边界：转写采用固定本地策略：当前所有实际入口（MCP/Agent/API/CLI）只使用本机离线引擎（`faster-whisper` / `whisper-cli` / `whisper`），不会因 `OPENAI_API_KEY` 自动回退云端或下载模型，也不会把素材音频、画面帧或转写文本外传；本机引擎或本地模型不可用时返回结构化失败（`local_backend_unavailable` / `local_model_unavailable`；MCP 业务码 `action_failed`）。`TranscribePolicy::explicit_cloud()` 仅存在于代码/策略层的显式 opt-in 类型定义，当前所有入口未启用；未来若显式接入云端，必须由调用方明确开启并取得用户授权、单独评估隐私/跨境/费用并同步更新文档。
- 导出覆盖语义：默认拒绝覆盖已有目标并返回 `output_exists`（旧目标与字节保持不变）；`overwrite=true` 仅允许替换此前由本应用成功导出并记账、文件身份与内容摘要均未变的已知导出；不得把 `overwrite=true` 当作通用覆盖开关去替换任意同扩展名的普通文件、用户原始素材、未绑定新文件、符号链接/硬链接别名、项目数据、只读目标或越界路径；用户替换或修改后的旧导出也不能被静默覆盖，拒绝或失败不留下额外目录、暂存文件或半成品。
