# Cutline WorkBuddy Connector

MCP + Skill 形态的 WorkBuddy Connector 本地开发包。通过本地 stdio MCP 服务完成项目打开/检查、导入媒体、看帧、转写、剪辑、预览与工作区内导出。

## 结构

- `connector-meta.json`：Connector 元信息（`source: cutline-mcp`、无鉴权、`type: mcp`）。
- `mcp.json`：唯一 stdio MCP 服务，启动 `./bin/cutline-mcp`（`mcp serve`）。
- `bin/cutline-mcp`：POSIX wrapper，按 `CUTLINE_BIN` → `PATH` → 仓库 `target/debug`/`target/release` 查找二进制；安装态默认使用与桌面端一致的用户数据目录。
- `icon.svg`：Cutline 图标。
- `skills/cutline/SKILL.md`：Connector 内置 Skill（与共享 Skill 同步）。

## 构建与本地验证

```sh
cargo build --locked

# 直接验证 stdio MCP 协议
CUTLINE_BIN="$PWD/target/release/cutline" \
CUTLINE_DATA="$HOME/.local/share/cutline" \
  ./integrations/workbuddy/connector/bin/cutline-mcp mcp serve --verbose
```

官方 WorkBuddy Connector 使用页面（Connector Meta 工具）校验并提交，本目录已按 Connector 规范准备字段。本地调试可在 WorkBuddy 客户端的“新建 Connector → 本地目录”中选择 `integrations/workbuddy/connector`，并确保目标环境可执行 `bin/cutline-mcp` 且 `CUTLINE_BIN`/PATH 指向 Cutline 二进制、`CUTLINE_DATA` 指向共享数据目录（未设置时使用默认用户数据目录）。

打包（根目录必须直接包含 `connector-meta.json`）：

```sh
cd integrations/workbuddy/connector
zip -r ../dist/cutline-workbuddy-connector.zip \
  connector-meta.json mcp.json icon.svg bin skills \
  -x '**/.DS_Store' '**/.env'
```

> 说明：面向 Connector 商店的公开提交需要一个稳定可下载的 launcher（例如已发布的 npm 包）。当前仓库内的 Connector 使用本地 wrapper/二进制路径，适合本地目录调试与自用；尚未发布 npm launcher。

## 无 Shell 工作流

WorkBuddy 默认不假定有 Shell，因此 Cutline 额外提供受限 `project_task` 工具：

- `action: "open"`：首次未绑定目录创建/绑定并同步现有工作区；已绑定项目重开复用现有绑定且不重新扫描工作区新增文件、不把导出文件自动导入；新增素材用显式 `import`。
- `action: "import"`：导入工作区内媒体（相对/绝对路径都必须位于授权工作区，拒绝 `..` 与符号链接逃逸）。
- `action: "view_frames"`：返回文本 + 图片内容块（故事板或指定帧）。
- `action: "transcribe"`：转写采用固定本地策略：当前所有实际入口（MCP/Agent/API/CLI）只使用本机离线引擎（`faster-whisper` / `whisper-cli` / `whisper`），不会因 `OPENAI_API_KEY` 自动回退云端或下载模型，也不会把素材音频、画面帧或转写文本外传；本机引擎或本地模型不可用时返回结构化失败（`local_backend_unavailable` / `local_model_unavailable`；MCP 业务码 `action_failed`）。`TranscribePolicy::explicit_cloud()` 仅存在于代码/策略层的显式 opt-in 类型定义，当前所有入口未启用；未来若显式接入云端，必须由调用方明确开启并取得用户授权、单独评估隐私/跨境/费用并同步更新文档。
- `action: "apply_edit"`：多轨/口播剪辑并生成版本与预览。
- `action: "preview"` / `action: "export"`：检查预览或导出 SRT/FCPXML/MP4 到工作区内相对路径；导出覆盖语义：默认拒绝覆盖已有目标并返回 `output_exists`（旧目标与字节保持不变）；`overwrite=true` 仅允许替换此前由本应用成功导出并记账、文件身份与内容摘要均未变的已知导出；不得把 `overwrite=true` 当作通用覆盖开关去替换任意同扩展名的普通文件、用户原始素材、未绑定新文件、符号链接/硬链接别名、项目数据、只读目标或越界路径；用户替换或修改后的旧导出也不能被静默覆盖，拒绝或失败不留下额外目录、暂存文件或半成品。
- `action: "job_status"` / `action: "job_cancel"`：查询/取消异步任务。

工具清单只有 `project_open`、`project_locate`、`inspect_project`、`export_timeline`、`project_task`、`job_status`、`job_cancel`；不暴露任意 Shell 或宿主文件系统直读。打开/重开语义：首次对未绑定项目调用 project_open / project_task action="open" 会创建或绑定项目并同步现有工作区（可能扫描并导入/规范化已有媒体、生成封面/海报等产物，不是纯只读；空目录只建项目绑定，不创建版本）；对已绑定项目重开复用现有绑定并返回当前状态，不重新扫描工作区新增文件，不把导出文件自动导入为素材；新增素材必须显式调用 project_task action="import"（路径必须位于授权工作区内）。FCPXML 尚未在 Final Cut Pro 真机验证。

## 直接 MCP / Skill 配置（客户端支持本地配置时）

用户级 MCP 配置（社区常见路径 `~/.workbuddy/mcp.json`，具体以本机客户端版本为准）：

```json
{
  "mcpServers": {
    "cutline": {
      "type": "stdio",
      "command": "/abs/path/to/cutline",
      "args": ["mcp", "serve"],
      "env": {
        "CUTLINE_DATA": "/abs/path/to/cutline-data"
      }
    }
  }
}
```

Skill 可复制到 `~/.workbuddy/skills/cutline/SKILL.md` 或项目 `.workbuddy/skills/cutline/SKILL.md`。独立 Skill  marketplace 提交格式见 `../skill-marketplace/cutline/SKILL.md`。
