# Cutline · DeepSeek Harness (DSH)

DSH（DeepSeek Harness）通过 **stdio MCP + Skill** 接入 Cutline：Web / Desktop / CLI profile 都能加载 `cutline` MCP 服务，工具在 DSH 中显示为 `mcp__cutline__<tool>`。

## 结构

- `cordis.patch.yml`：DSH profile patch 模板，向 `@deepseek-ai/dsh-mcp-client` 插入 `cutline` stdio 服务。
- `bin/cutline-mcp`：POSIX wrapper，按 `CUTLINE_BIN` → `PATH` → 仓库 `target/debug`/`target/release` 查找二进制；安装态默认使用用户数据目录。
- `skills/cutline/SKILL.md`：与共享 Skill 同步，指导 DSH 使用 7 个 MCP 工具与 `project_task`。

## 1. 构建 Cutline

```sh
cargo build --locked
# 记录二进制与共享数据目录的绝对路径，例如：
CUTLINE_BIN="$PWD/target/release/cutline"
CUTLINE_DATA="$HOME/.local/share/cutline"
```

## 2. 配置 MCP

`DSH_HOME` 默认是 `~/.dsh`（macOS/Linux；Windows 为 `%USERPROFILE%\.dsh`）。Web profile 为 `web`，Desktop profile 为 `desktop`，无头/CLI 使用各自 profile 名。

把 `cordis.patch.yml` 复制到目标 profile，并按本机路径替换三个绝对路径占位符（`/abs/path/to/cutline`、`/abs/path/to/cutline-data`、`/abs/path/to/workspace`）：

```sh
mkdir -p "${DSH_HOME:-$HOME/.dsh}/profiles/desktop"
cp integrations/dsh/cordis.patch.yml \
  "${DSH_HOME:-$HOME/.dsh}/profiles/desktop/cordis.patch.yml"
```

也可以不改 profile，直接用 `--patch` 临时加载：

```sh
dsh --profile web --patch ./integrations/dsh/cordis.patch.yml
```

Desktop / Web 的 MCP 管理器也支持使用 `mcp-manager/server` 行（会出现在 Settings 的 MCP 服务列表与状态中）：

```yaml
- insert:
    - id: mcp-server-cutline
      name: '@deepseek-ai/dsh-mcp-manager/server'
      config:
        serverName: cutline
        transport: stdio
        command: /abs/path/to/cutline
        args: [mcp, serve, --data, /abs/path/to/cutline-data]
        cwd: /abs/path/to/workspace
        env: {}
```

> DSH 启动 stdio MCP 时会清理环境中的 `KEY|PASSWORD|SECRET|TOKEN` 与 `DSH_*` 变量；Cutline 的离线编辑/导出不需要密钥。若需要显式指定数据目录，请像模板一样传 `--data` 或在 `env` 中写入 `CUTLINE_DATA`。

离线校验配置合成（不会启动 MCP，也不调用模型）：

```sh
dsh --profile web --patch /abs/path/to/cutline.patch.yml --dump-config
```

`--dump-config` 不接受保留的 `desktop` profile，可先用 `web` profile 验证语法。

## 3. 安装 Skill

DSH 只识别一层 `<root>/<name>/SKILL.md`，可用任一位置：

```sh
# 用户级（所有 profile）
mkdir -p "${DSH_HOME:-$HOME/.dsh}/skills/cutline"
cp integrations/dsh/skills/cutline/SKILL.md \
  "${DSH_HOME:-$HOME/.dsh}/skills/cutline/SKILL.md"

# 或项目级
mkdir -p .dsh/skills/cutline
cp integrations/dsh/skills/cutline/SKILL.md .dsh/skills/cutline/SKILL.md
```

优先级：项目 `.dsh/skills` > 项目 `.agents/skills` > 自定义目录 > `$DSH_HOME/skills` > `~/.agents/skills` > 内置。`SKILL.md` 需要 `name` 与 `description` frontmatter，本仓库文件已满足。

## 4. 在 DSH 中使用

在会话里直接说“把 `/abs/path/to/interview` 剪成两分钟口播并导出 FCPXML”。DSH 会调用 `mcp__cutline__project_open` / `inspect_project` / `project_task` 等工具；无 Shell 时 `project_task` 覆盖导入、看帧、转写、剪辑、预览与工作区导出。

工具与边界：

- 只暴露 `project_open`、`project_locate`、`inspect_project`、`export_timeline`、`project_task`、`job_status`、`job_cancel`。
- `project_task` 只接受固定 action 与严格字段；导入/导出路径必须位于授权工作区内，没有任意 Shell 或宿主文件系统直读。
- 打开/重开语义：首次对未绑定项目调用 project_open / project_task action="open" 会创建或绑定项目并同步现有工作区（可能扫描并导入/规范化已有媒体、生成封面/海报等产物，不是纯只读；空目录只建项目绑定，不创建版本）；对已绑定项目重开复用现有绑定并返回当前状态，不重新扫描工作区新增文件，不把导出文件自动导入为素材；新增素材必须显式调用 project_task action="import"（路径必须位于授权工作区内）。
- FCPXML 输出尚未在 Final Cut Pro 真机验证。
- 转写与跨服务边界：转写采用固定本地策略：当前所有实际入口（MCP/Agent/API/CLI）只使用本机离线引擎（`faster-whisper` / `whisper-cli` / `whisper`），不会因 `OPENAI_API_KEY` 自动回退云端或下载模型，也不会把素材音频、画面帧或转写文本外传；本机引擎或本地模型不可用时返回结构化失败（`local_backend_unavailable` / `local_model_unavailable`；MCP 业务码 `action_failed`）。`TranscribePolicy::explicit_cloud()` 仅存在于代码/策略层的显式 opt-in 类型定义，当前所有入口未启用；未来若显式接入云端，必须由调用方明确开启并取得用户授权、单独评估隐私/跨境/费用并同步更新文档。
- 导出覆盖语义：默认拒绝覆盖已有目标并返回 `output_exists`（旧目标与字节保持不变）；`overwrite=true` 仅允许替换此前由本应用成功导出并记账、文件身份与内容摘要均未变的已知导出；不得把 `overwrite=true` 当作通用覆盖开关去替换任意同扩展名的普通文件、用户原始素材、未绑定新文件、符号链接/硬链接别名、项目数据、只读目标或越界路径；用户替换或修改后的旧导出也不能被静默覆盖，拒绝或失败不留下额外目录、暂存文件或半成品。

DSH 参考：[MCP 客户端](https://github.com/deepseek-ai/deepseek-harness)、`docs/subsystems/mcp.md`、`docs/subsystems/skills.md`。
