# Cutline · WorkBuddy

本目录提供：

- `connector/`：WorkBuddy Connector（MCP + Skill）本地开发包，含 `connector-meta.json`、`mcp.json`、`icon.svg`、wrapper 与共享 Skill。
- `skill-marketplace/cutline/SKILL.md`：带 WorkBuddy 独立 Skill 市场所需扩展 frontmatter 的版本（`display_name`、`description_zh`、`description_en`、`version`、`author`、示例等）；内容与共享 Skill 保持一致。

## 快速使用

1. `cargo build --locked`。
2. 准备共享数据目录（默认自动使用系统用户数据目录，也可显式设置 `CUTLINE_DATA`）。
3. 本地调试：在 WorkBuddy 中选择 `connector/` 本地目录；或直接把 `connector/mcp.json` 中的配置写入 WorkBuddy 本地 MCP 配置，指向 `cutline mcp serve`。
4. Skill：复制 `connector/skills/cutline/SKILL.md` 到 WorkBuddy Skill 目录（如 `~/.workbuddy/skills/cutline/SKILL.md`）。

## 限制

- Connector 商店公开提交需要稳定的 npm launcher 包；当前尚未发布，本地包使用 wrapper/本机二进制路径。
- 官方 Connector 规范使用 MCP + Skill（不混用 CLI + Skill）；Cutline 使用 MCP + Skill，且不假定 WorkBuddy 有 Shell。
- 真实 WorkBuddy 客户端安装、目录授权、长任务与导出结果展示需在客户端环境验收；本地协议测试只证明 MCP 层。
- FCPXML 输出尚未在 Final Cut Pro 真机验证。
- 转写与跨服务边界：转写采用固定本地策略：当前所有实际入口（MCP/Agent/API/CLI）只使用本机离线引擎（`faster-whisper` / `whisper-cli` / `whisper`），不会因 `OPENAI_API_KEY` 自动回退云端或下载模型，也不会把素材音频、画面帧或转写文本外传；本机引擎或本地模型不可用时返回结构化失败（`local_backend_unavailable` / `local_model_unavailable`；MCP 业务码 `action_failed`）。`TranscribePolicy::explicit_cloud()` 仅存在于代码/策略层的显式 opt-in 类型定义，当前所有入口未启用；未来若显式接入云端，必须由调用方明确开启并取得用户授权、单独评估隐私/跨境/费用并同步更新文档。
- 打开/重开语义：首次对未绑定项目调用 project_open / project_task action="open" 会创建或绑定项目并同步现有工作区（可能扫描并导入/规范化已有媒体、生成封面/海报等产物，不是纯只读；空目录只建项目绑定，不创建版本）；对已绑定项目重开复用现有绑定并返回当前状态，不重新扫描工作区新增文件，不把导出文件自动导入为素材；新增素材必须显式调用 project_task action="import"（路径必须位于授权工作区内）。
- 导出覆盖语义：默认拒绝覆盖已有目标并返回 `output_exists`（旧目标与字节保持不变）；`overwrite=true` 仅允许替换此前由本应用成功导出并记账、文件身份与内容摘要均未变的已知导出；不得把 `overwrite=true` 当作通用覆盖开关去替换任意同扩展名的普通文件、用户原始素材、未绑定新文件、符号链接/硬链接别名、项目数据、只读目标或越界路径；用户替换或修改后的旧导出也不能被静默覆盖，拒绝或失败不留下额外目录、暂存文件或半成品。
