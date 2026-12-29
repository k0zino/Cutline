# Cutline · Qoder IDE 插件与 Qoder CLI

本目录同时提供 **Qoder IDE 插件包** 与 **Qoder CLI 配置**，两者都复用仓库同一份 `cutline` 可执行文件的 `cutline mcp serve`，MCP 工具与 Skill 完全一致。

## 结构

- `.qoder-plugin/marketplace.json`：本地 marketplace `cutline-local`。
- `plugins/cutline/.qoder-plugin/plugin.json`：IDE 插件元数据（`name`/`version`/`description`/`author`）。
- `plugins/cutline/.mcp.json`：通过 `${QODER_PLUGIN_ROOT}/bin/cutline-mcp` 启动 stdio MCP。
- `plugins/cutline/bin/cutline-mcp`：POSIX wrapper，按 `CUTLINE_BIN` → `PATH` → 仓库 `target/debug`/`target/release` 查找二进制；默认使用与桌面端一致的用户数据目录（可用 `CUTLINE_DATA` 覆盖）。
- `plugins/cutline/skills/cutline/SKILL.md`：与共享 Skill 同步。

## Qoder CLI

```sh
cargo build --locked

# 方式 A：直接添加 MCP（不依赖插件目录）
qoder mcp add cutline -- /abs/path/to/cutline mcp serve --data /abs/path/to/cutline-data
qoder mcp list

# 方式 B：安装本地插件目录
qoder plugins validate ./integrations/qoder/plugins/cutline
qoder plugins install ./integrations/qoder/plugins/cutline --scope user
qoder plugins list --json

# 方式 C：从本地 marketplace 安装
qoder plugins marketplace add ./integrations/qoder
qoder plugins install cutline@cutline-local
```

CLI 用户级 Skill 也可直接复制到 `~/.qoder/skills/cutline/SKILL.md`（Qoder CN 对应 `~/.qoder-cn/skills/`），项目级放到 `.qoder/skills/cutline/SKILL.md`。修改后可用 `/plugins reload`、`/mcp reload` 重载。

## Qoder IDE

1. 先运行 `cargo build --locked`，或准备一个含 `cutline` 可执行文件的目录。
2. 打包插件 ZIP（根目录必须直接是 `.qoder-plugin/`，不能多套一层文件夹）：

   ```sh
   cd integrations/qoder/plugins/cutline
   zip -r ../../dist/cutline-qoder-plugin.zip .qoder-plugin .mcp.json bin skills \
     -x '**/.DS_Store' '**/.env'
   ```

3. 在 Qoder IDE 的 **Extensions → Plugins → Add Plugin** 导入该 ZIP 并启用。
4. 在插件环境或宿主环境中确保 `CUTLINE_BIN=/abs/path/to/cutline`（或 PATH 中有 `cutline`）。`CUTLINE_DATA` 可省略（默认用户数据目录）；需要与另一个宿主共享项目时确保它们指向同一数据目录。

Qoder 国际版 IDE 用户 MCP 配置通常位于 `~/.qoder/mcp.json`（Qoder CN 为 `~/.qoder-cn/mcp.json`），CLI 为 `~/.qoder/settings.json`；具体以本机 Qoder 版本文档为准：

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

## 边界

- 工具只有 `project_open`、`project_locate`、`inspect_project`、`export_timeline`、`project_task`、`job_status`、`job_cancel`；`project_task` 完成无 Shell 导入/看帧/转写/剪辑/预览/导出。
- 打开/重开语义：首次对未绑定项目调用 project_open / project_task action="open" 会创建或绑定项目并同步现有工作区（可能扫描并导入/规范化已有媒体、生成封面/海报等产物，不是纯只读；空目录只建项目绑定，不创建版本）；对已绑定项目重开复用现有绑定并返回当前状态，不重新扫描工作区新增文件，不把导出文件自动导入为素材；新增素材必须显式调用 project_task action="import"（路径必须位于授权工作区内）。导入/导出路径必须位于授权工作区内。
- FCPXML 输出不代表已在 Final Cut Pro 真机导入验证；Qoder IDE 与 CLI 需分别验收。
- 转写与跨服务边界：转写采用固定本地策略：当前所有实际入口（MCP/Agent/API/CLI）只使用本机离线引擎（`faster-whisper` / `whisper-cli` / `whisper`），不会因 `OPENAI_API_KEY` 自动回退云端或下载模型，也不会把素材音频、画面帧或转写文本外传；本机引擎或本地模型不可用时返回结构化失败（`local_backend_unavailable` / `local_model_unavailable`；MCP 业务码 `action_failed`）。`TranscribePolicy::explicit_cloud()` 仅存在于代码/策略层的显式 opt-in 类型定义，当前所有入口未启用；未来若显式接入云端，必须由调用方明确开启并取得用户授权、单独评估隐私/跨境/费用并同步更新文档。
- 导出覆盖语义：默认拒绝覆盖已有目标并返回 `output_exists`（旧目标与字节保持不变）；`overwrite=true` 仅允许替换此前由本应用成功导出并记账、文件身份与内容摘要均未变的已知导出；不得把 `overwrite=true` 当作通用覆盖开关去替换任意同扩展名的普通文件、用户原始素材、未绑定新文件、符号链接/硬链接别名、项目数据、只读目标或越界路径；用户替换或修改后的旧导出也不能被静默覆盖，拒绝或失败不留下额外目录、暂存文件或半成品。
