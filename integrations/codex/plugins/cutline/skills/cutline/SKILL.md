---
name: cutline
description: 在本机用 Cutline MCP 工具打开/定位工作区项目、只读 inspect、导出 FCPXML/SRT 时间线文本，并查询或取消导出任务。project_open 会创建/同步项目并可能导入媒体素材，不是纯只读；当前没有独立 import_media、转写、编辑或预览工具。不要声称已完成 FCP 真机导入。
---

# Cutline 本机 MCP 使用说明

本插件通过 stdio MCP 调用同一份 Rust 可执行文件（`cutline mcp serve`），不需要运行中的 Cutline 窗口、Pi 会话或内部令牌。数据目录在服务器启动时由 `--data` / 非空 `CUTLINE_DATA` / `./data` 固定，工具参数不能修改数据目录。

## 当前真实可用的工具

调用 `tools/list` 只会看到以下六个工具；没有注册任何独立导入/转写/编辑/预览工具或“空壳成功”工具。

- `project_open { folder }`
  - 打开或创建绑定到授权工作区的项目，并同步工作区：复用已有绑定或创建空项目；会扫描工作区文稿，并可能导入/规范化媒体素材、生成封面/海报等产物。
  - **不是纯只读工具**：会写入项目状态和工作区媒体产物，但不创建剪辑版本/修订版本。
  - 返回 `project`（id/name/workspace_dir/version_count/current_revision/created）与 `data_dir`。
- `project_locate { folder }`
  - 只读定位已绑定的项目；不扫描、不创建数据目录或项目。未绑定返回 `project_not_found`。
- `inspect_project { folder, compact?, detail?, project_id? }`
  - 只读检查时间线内容，输出与独立 CLI 一致（默认 JSON `project_view`；`compact=true` 为短文本；`detail="json"` 强制 JSON）。
  - `project_id` 可选，必须与 `folder` 定位到的项目一致，否则返回 `project_mismatch`。
  - 不写项目、不创建版本、不返回会话令牌；但和 CLI 一样通过 `Store::open_quiet` 打开数据目录，会获取 `.lock` 并可能触发既有的中断 running turn 恢复副作用。
- `export_timeline { folder, format: "fcpxml" | "srt", version?, project_id?, job? }`
  - 只读导出指定修订版本：`version` 默认 `current`。解析时去除首尾空白；`current`/`latest` 大小写不敏感；版本别名 `v1`/`r1`/`rev1`/`version1` 大小写不敏感并接受前导零（如 `v01`、`version01`）；也接受完整修订 UUID。空串 `""` 在 MCP 参数校验阶段（schema `minLength:1`）返回 `-32602`；仅空白字符串（如 `"   "`）通过 schema 后由版本解析返回 `revision_not_found`；未知版本或未知 UUID 同样返回 `revision_not_found`。
  - 返回 JSON 文本信封（含 `project`、`format`、`version`、`content`、`note`），不写文件、不保存新版本。
  - `format="fcpxml"` 只是 FCPXML 1.10 文本导出，**不等于已在 Final Cut Pro 中导入或验证**；`srt` 也只是文本内容，不落盘。
- `job_status { job_id }`
  - 查询当前 MCP 服务器会话内的导出任务：`queued` / `running` / `completed` / `failed` / `cancelled`，含时间戳、`result` 或结构化 `error`。
- `job_cancel { job_id }`
  - 取消当前会话内排队/运行中的任务；重复取消幂等并保留原 `finished_at`；已完成或失败的任务不会被改写。

`export_timeline` 传 `job=true` 时立即返回 `job_id` 与状态，后台执行同一只读导出；用 `job_status` 轮询到 `completed` 后从 `result.content` 取导出文本。`job=true` 时目录/版本等业务校验在后台执行，失败体现在 `job_status` 的 `failed`/`error`。未知或不属于当前会话的任务返回 `job_not_found`。

## 工作流程

1. 把用户指定的工作区目录转成**绝对路径**再作为 `folder`（服务器工作目录可能是插件安装目录，相对路径按服务器工作目录解析）。
2. 用户已打开过项目时优先 `project_locate`；需要建立绑定、创建项目或处理新素材目录时用 `project_open`（提醒自己它会同步/写入工作区产物）。
3. 先 `inspect_project`（必要时 `compact=true` 节省上下文）了解当前版本、素材和字幕，再按用户目标导出。
4. 大导出或需要取消时使用 `export_timeline` 的 `job=true`，按需轮询 `job_status` 或调用 `job_cancel`。只读请求天然幂等：重复调用不会生成重复版本。

## 授权、错误与边界

- `folder` 必须存在且是目录，不能是根目录，不能位于 Cutline 数据目录内；未授权/不存在目录统一返回结构化 `unauthorized_directory`。空白 `folder` 通过 schema 后由应用层返回业务错误 `invalid_arguments`（`trim().is_empty()` 判定）。不要尝试用工具参数覆盖数据目录（schema 拒绝未知字段）。
- 工具业务错误用 MCP `isError: true` 返回结构化 JSON：`{"ok":false,"error":{"code":"...","message":"..."}}`。常见 code：`invalid_arguments`、`unauthorized_directory`、`project_not_found`、`project_mismatch`、`revision_not_found`、`job_not_found`、`job_limit_exceeded`、`result_too_large`、`store_locked`、`store_open`。
- 未知工具、缺参数、多余字段或非法枚举由协议层返回 JSON-RPC `-32602`；未知方法 `-32601`。可选字段 `detail`、`project_id`、`version` 请省略或传合法字符串；显式 `null` 会被拒绝（`-32602`）。
- 通知消息（没有 `id` 的对象，包括非法 params/method）不会产生任何协议响应；JSON 解析失败返回 `-32700 id:null`，带 `id` 的非法请求返回 `-32600`/`-32602`。
- 批量数组（JSON-RPC batch）仅在 `initialize` 协商为 `2025-03-26` 或 `2024-11-05` 时接受；`2025-06-18`、未初始化或未知版本下数组一律返回 `-32600 id:null`，空数组/非法项同样结构化拒绝。
- 传输资源边界（默认）：输入单行 2 MiB、输出单行 32 MiB、单个任务结果 8 MiB、每会话最多 64 个任务；超长输入行返回 `-32600 id:null`，超限输出/工具结果转为结构化错误，任务结果超限标记 `failed`/`result_too_large`，任务表满先淘汰最旧终态任务、全为活跃时返回 `job_limit_exceeded`。
- 只把 `content[0].text` 中的 JSON 当作结果解析；`isError` 为 true 时向用户如实说明失败 code/message。
- 当前**没有**独立的 `import_media`、转写、画面抽帧、编辑提交、预览渲染、封面/音频检索/合成或导出落盘工具；Pr/剪映适配也不可用。`project_open` 只随工作区同步自动导入/规范化素材，不提供按需独立导入或编辑能力。不要声称这些步骤已完成；需要时说明仍依赖后续应用层/媒体/任务链迁移（T07/T08/T29 与媒体能力）。
- 默认 `stderr` 静默（媒体同步子进程诊断被抑制）；`--verbose` 时诊断写到 `stderr`，绝不写入 `stdout`。 `stdout` 每行只包含协议 JSON。
- 已知实现边界：输出限额按紧凑 JSON value 的字节数计（不含行尾换行）；panic 被捕获并返回结构化错误，但 Rust 默认 panic hook 仍可能把 panic 文本写到 `stderr`（`stdout` 仍只含协议 JSON）；`tokio::spawn` 独立任务不继承 `process` 的 task-local 诊断作用域（未来媒体类 job 需自行重新进入 quiet/verbose scope）；当前仅限制单行输入、单行输出、单任务结果和任务表数量，尚未设置 batch 元素数、in-flight 请求数或 stdout 队列的总上限，后续加固时需补充容量边界。
- 真实 Codex 模型调用与 Final Cut Pro 真机导入不在本插件的自动验证范围内。
