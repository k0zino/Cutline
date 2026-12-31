# Cutline · Google Antigravity / agy

agy 1.6.4 通过用户级 stdio MCP 与 Skill 接入 Cutline，直接复用 `shared/bin/cutline-mcp` 与 `shared/skills/cutline/SKILL.md`，不另建插件或复制 Skill 副本。

## 连接与使用

```sh
cargo build --release --locked

# 1) 写入 ~/.gemini/config/mcp_config.json（stdio MCP）
agy mcp add \
  -e CUTLINE_BIN="$PWD/target/release/cutline" \
  cutline -- "$PWD/integrations/shared/bin/cutline-mcp" mcp serve

# 2) 让 agy 发现共享 Skill（符号链接，不复制正文）
mkdir -p ~/.gemini/config/skills
ln -sT "$PWD/integrations/shared/skills/cutline" \
  ~/.gemini/config/skills/cutline

# 3) 核对配置
agy mcp list
```

- 已安装 `cutline` 时，把 `CUTLINE_BIN` 指向其绝对路径（或让 `PATH` 中的 `cutline` 可用后省略该参数）。wrapper 未显式设置 `CUTLINE_DATA` 时默认使用与桌面端一致的用户数据目录；跨宿主续剪时用 `-e CUTLINE_DATA=/abs/path/to/cutline-data` 让各宿主指向同一数据目录。
- 新会话中直接说“用 Cutline 打开 `/abs/path/to/interview`，剪成两分钟中文口播并导出 FCPXML 和 SRT”，或使用 `/cutline` Skill；通过 `project_open`、`inspect_project`、`project_task` 等 7 个工具完成无 Shell 工作流。保持 agy 默认权限确认，不需要也不应使用 `--dangerously-skip-permissions`。
- 转写固定使用本机离线引擎，不因 `OPENAI_API_KEY` 回退云端；导出默认拒绝覆盖已有目标（`output_exists`），`overwrite=true` 仅替换此前由本应用导出且未变的已知导出。其余协议以共享 Skill 为准。

## 撤除

```sh
agy mcp remove cutline
test "$(readlink ~/.gemini/config/skills/cutline)" = "$PWD/integrations/shared/skills/cutline" && unlink ~/.gemini/config/skills/cutline
```

撤除只解绑 MCP 与 Skill，不删除 Cutline 项目数据或已导出文件。

## 实测边界（agy 1.6.4，Linux）

- 已在全新隔离 HOME/XDG、无密钥无账号下实测：`agy mcp add/list/remove` 正确写入/清理 `~/.gemini/config/mcp_config.json`；共享 wrapper 启动的服务暴露 7 个工具；agy ACP 本地启动实际拉取并缓存 7 个工具 schema 到 `~/.gemini/antigravity-cli/mcp/cutline/`（未发送模型请求）。
- 同一共享 wrapper + `target/release/cutline mcp serve` 在隔离合成 1 秒样片上走通 `project_open`（空目录不建版本）→ 工作区内 `import` → `view_frames`（图片块）→ `apply_edit`（固定父版 + 稳定 `request_id`，同号重放）→ `preview` → 导出 SRT/FCPXML，并确认越界路径返回 `unauthorized_path`。
- **限制**：agy 1.6.4 对单个 `SKILL.md` 仅加载正文前 24000 字节（`agy plugin validate` 对共享 Skill 报 warning；共享文件约 46 KB，核心工具/安全重试/导出规则在已加载范围内，后半的成包示例与口播细节不会进入 Skill 正文；完整工具说明仍随 MCP `instructions`/工具 schema 下发）。
- **未测**：无真实登录账号，`agy acp` 的 `session/new` 返回 `Authentication required`，因此真实模型会话、Skill 实际触发、交互式 TUI/App、权限确认与目录授权均未验证；FCPXML 未在 Final Cut Pro 真机导入验证。远程会话无法访问本机 stdio 服务。
