---
name: cutline
description: 在本机用 Cutline MCP 工具打开/定位视频剪辑项目、检查时间线、导入工作区媒体、查看故事板/帧、转写、提交可重试多轨剪辑、预览并导出 SRT/FCPXML/MP4。适用于 Codex、DSH、Claude Code、Qoder、WorkBuddy、OpenCode 等宿主；无 Shell 时使用受限 project_task，外部 apply_edit 必须使用固定父版、真实 project_id 与稳定 request_id。
---

# Cutline 本机 MCP 使用说明

本插件通过 stdio MCP 调用同一份 Rust 可执行文件（`cutline mcp serve`），不需要运行中的 Cutline 窗口、Pi 会话或内部令牌。**不要借用或伪造 Pi 会话令牌**：MCP stdio 服务与独立项目命令不读取 `CUTLINE_URL` / `CUTLINE_INTERNAL_TOKEN` / `CUTLINE_PROJECT_ID`；这些只供 Pi Shell 会话内的低频辅助子命令使用。

所有宿主共享同一数据目录（默认平台用户数据目录，或显式 `CUTLINE_DATA` / `--data`），因此换一个 Agent 可以继续同一个项目与版本。数据目录在服务器启动时固定，工具参数不能修改。wrapper 按 `CUTLINE_BIN` → `PATH` 中的 `cutline` → 仓库 `target/debug/cutline` → `target/release/cutline` 查找二进制；安装态插件缓存不会回退到仓库 `target/`，必须设置 `CUTLINE_BIN` 或把 `cutline` 放入 `PATH`。未显式设置 `CUTLINE_DATA` 时，安装态 wrapper 默认使用与桌面端一致的用户数据目录：macOS `~/Library/Application Support/Cutline`、Linux `${XDG_DATA_HOME:-~/.local/share}/cutline`、Windows `%LOCALAPPDATA%\Cutline`；显式 `CUTLINE_DATA` 或 `--data` 优先。

## 工具清单

`tools/list` 只暴露以下 7 个工具，没有任意 Shell、`read`/`write` 或宿主文件系统直读工具。

- `project_open { folder }`
  - 打开/重开语义：首次对未绑定项目调用 project_open / project_task action="open" 会创建或绑定项目并同步现有工作区（可能扫描并导入/规范化已有媒体、生成封面/海报等产物，不是纯只读；空目录只建项目绑定，不创建版本）；对已绑定项目重开复用现有绑定并返回当前状态，不重新扫描工作区新增文件，不把导出文件自动导入为素材；新增素材必须显式调用 project_task action="import"（路径必须位于授权工作区内）。
  - **不是纯只读**：首次创建/绑定并同步工作区时可能写入项目状态和工作区媒体产物，但不创建剪辑版本；已绑定项目重开只复用现有绑定。
  - 返回 `project`（id/name/workspace_dir/version_count/current_revision/created）与 `data_dir`。
- `project_locate { folder }`
  - 只读定位已绑定项目；不扫描、不创建数据目录或项目。未绑定返回 `project_not_found`。
- `inspect_project { folder, compact?, detail?, project_id? }`
  - 只读检查时间线内容（默认 JSON `project_view`；`compact=true` 为短文本；`detail="json"` 强制 JSON）。不写项目、不创建版本、不返回会话令牌。
- `export_timeline { folder, format: "fcpxml" | "srt", version?, project_id?, job? }`
  - 只读返回指定版本导出文本，不落盘。`format="fcpxml"` 只是 FCPXML 1.10 文本，**尚未在 Final Cut Pro 真机导入验证**。
- `project_task { folder, action, input?, job? }`
  - 无 Shell 宿主的受限项目任务入口。动作：
    - `open`：首次未绑定目录创建/绑定并同步现有工作区；已绑定项目重开复用绑定且不重新扫描/导入（详见 `project_open` 重开语义），新增素材用 `import`。
    - `import`：`input={kind:"video"|"sound"|"artwork", path, name?, compact?}`；`path` 必须位于已授权工作区内（相对或绝对路径，符号链接逃逸会被拒绝）。
    - `view_frames`：`input={target?:"source"|"timeline", id?, frames?, start_frame?, end_frame?, count?, cols?, compact?}`；返回文本 + MCP 图片内容块（故事板或指定 1–8 帧）。
    - `transcribe`：`input={target?:"source"|"timeline", id?, language?, force?, words_for?, compact?}`；返回紧凑 `#序号 [f入..出] 台词` 行或结构化转写。
    - `apply_edit`：`input` 为严格剪辑对象（`project_id`、`request_id`、必填 `expected_revision`、`operations`、`keep_segments`、`cut_segments`、`trim_silences`、`auto_captions`、`canvas`、`overlays`、`overlay_ops`、`captions`、`caption_ops`、`mix`、`cue_ops`、`source_gain_db`、`duck_music`、`proof`、`compact`）；协议与重试规则见下节。提交后自动渲染预览并回传变动处核验图。
    - `preview`：`input={version?, project_id?, retry?}`；普通查询只读返回已就绪预览路径与状态；`retry=true` 显式恢复固定版本预览（不重剪、不增版）。
    - `export`：`input={format:"srt"|"fcpxml"|"mp4"|"package", version?, project_id?, path?, overwrite?}`；单文件 `srt`/`fcpxml`/`mp4` 写入工作区内相对路径（默认 `cutline-exports/cutline-v{N}.{ext}`），默认拒绝覆盖已有目标并返回 `output_exists`；`overwrite=true` 仅允许替换此前由本应用成功导出并记账、文件身份与内容摘要均未变的已知导出（详见下方“导出覆盖语义”）；`mp4` 只复制固定版本已有可播预览，不渲染、不重剪。`format="package"` 为固定版本成包交付（schema `cutline.export.package.v1`，默认目录 `cutline-exports/cutline-v{N}-package`，详见下方“成包交付”）：输出 FCPXML 1.10 文件层、UTF-8 SRT、manifest、媒体副本、兼容性/重连/发布报告与实际路径/版本/媒体/警告/步骤；同版本同路径重发复用未修改包（`reused_existing=true`）不新建/不覆盖，改过或任意目录返回 `output_conflict`；FCPXML 不是 Premiere 原生工程。
    - `job_status` / `job_cancel`：`input={job_id}`。
  - `job=true` 仅支持 `import`、`transcribe`、`apply_edit`、`export`，立即返回任务号，用 `job_status` 轮询、`job_cancel` 取消。
  - 不接收任意命令、任意字段、`..` 逃逸或数据目录内写入。当前没有独立的顶层 `import_media` 工具；已绑定项目（含重开）新增素材必须显式调用 `project_task action="import"`，仅首次对未绑定项目 open 会同步现有工作区。
- `job_status { job_id }`
  - 查询当前 MCP 会话内 `export_timeline` 或 `project_task` 任务：`queued` / `running` / `completed` / `failed` / `cancelled`，含时间戳、结果或结构化错误。
- `job_cancel { job_id }`
  - 取消排队/运行中的任务；重复取消幂等并保留原 `finished_at`；已完成/失败任务不会被改写。

## 安全重试编辑协议（apply_edit）

- **固定父版**：`expected_revision` 必填。空时间线只能显式传 JSON `null`；已有时间线必须传固定版本号（如 `"v1"`）或固定版本 UUID（别名会归一到原 UUID）。省略、空字符串、空白、字符串 `"null"`/`"none"`/`"empty"`、`"current"`/`"latest"` 及大小写/空白变体都在创建 turn、任务或写入前以 JSON-RPC `-32602` 拒绝。`compact=true` 不会再把省略的父版自动补成 current。
- **稳定请求号**：每个编辑意图生成一次 `request_id`（非空、无首尾空白或控制字符、最长 256 UTF-8 字节），在收到确定结果前保存。网络重试、丢失应答或换传输都要复用同一号；不确定结果时先读取项目并用同号重放，**禁止自动换号**。JSON-RPC id、`job_id`、`turn_id` 不能充当业务请求号。带 `request_id` 时必须同时提供从 `open`/`locate`/`inspect` 返回的真实 `project_id`（UUID）；项目不匹配返回 `project_mismatch`。
- **旧兼容分支**：只传显式固定父版且没有 `request_id` 的旧脚本仍可执行，但只提供父版冲突保护，没有跨撤销去重/重放保证；新示例一律带 `project_id` + `request_id`。
- **成功/重放凭据**：成功信封保留 `project`、`result`、`summary` 与图片块，并新增顶层 `commit`（`request_id`、`committed`、`revision_id`、`revision_number`、`replayed`、`preview_state`，失败时含 `preview_error`）。同号同内容（对象键序、`compact`/`proof` 展示差异不影响内容身份）返回原提交：`commit.replayed=true`、`commit.revision_id` 为原 UUID，不新建 turn/版本/预览。若当前游标已到 v3 或已撤销回 v1，`project.current_revision` 显示当前游标，而 `commit.revision_id` 仍是历史 v2，二者必须分别显示，**不要切回 v2 或再增一版**。
- **冲突与拒绝**：同号异内容或异父版返回 `request_conflict`；新号对过期父版返回 `parent_conflict`；未知版本 `revision_not_found`；规则错误 `invalid_edit`；持 Store 锁 `store_locked`/`workspace_busy`。业务错误用 `isError=true` + 结构化 `error.code`，不依赖中文 message；拒绝后版本、账本、turn、源文件和游标必须保持不变。
- **提交后预览失败**：版本与 `commit` 已持久化时返回 `isError=true`、`error.code="preview_failed"`、顶层 `commit.committed=true`、`preview_state="failed"` 与 `preview_error`，同时保留 `project`/`result`/`summary`。不要把整条编辑换号重发；用同号重放取回原提交，用 `preview` 的 `retry=true` 只修复预览。
- **读取仍可用 current**：上述严格固定父版只限 `apply_edit`。`preview`/`export`/`export_timeline` 的 `version` 以及时间线 `view_frames`/`transcribe` 的 `id` 仍接受 `current`/`latest` 与版本别名用于读取或导出；需要固定身份时仍建议用 UUID/版本号。`inspect_project` 不需要版本参数。
- **异步任务**：`job=true` 仅支持 `import`/`transcribe`/`apply_edit`/`export`，入队即固定所选/默认 `current` 版本或素材 UUID，排队期间新建版本不改变目标；`job_status` / `job_cancel` 查询/取消，未知 `job_id` 返回结构化 `job_not_found`。终态为 `completed`/`failed`/`cancelled`，终态与 `finished_at` 不可改写，重复取消幂等并保持 `finished_at`。`job=true` 的成功或重放完成任务在结果里带同一 `commit`；提交后预览失败为 `state="completed"`、`result.ok=false`、`result.error.code="preview_failed"`、`result.commit`（`committed=true`、`preview_state="failed"` 等），必须读取 `result.ok/result.error.code/result.commit`，不能只看 job `state`，并可对同一 UUID `preview retry=true` 恢复、不增版。`failed` 携带 `error.code/message` 且 `result=null`；`cancelled` 仅在确认未提交/未发布时给出且 `result/error=null`；图片结果只省略图片并保留小型 `commit/result`、`images_omitted` 与 `retrieval`。
- **取消边界**：排队或未提交准备阶段（如导入/转写/编辑准备）取消返回 `cancelled`，零后端写入、零版本、零导出（不创建新版本/账本/产物）；运行中一旦确认已提交或已发布，取消不得谎报 `cancelled`，任务以真实 `commit` 凭据或固定版本产物结束为 `completed`；提交后预览阶段取消仍返回 `completed + result.ok=false + result.error.code="preview_failed" + result.commit`（`preview_state="failed"`，可同 UUID `preview retry=true` 恢复、不增版）。无法在有限时间内确认提交/发布结果时保持 `running` 并返回 `cancel_requested=true`、`cancel_confirmation="pending_verification"`，此时先读取项目状态并用同一 `request_id` 重放，禁止自动换号；终态任务重复取消不改写状态或 `finished_at`。

## 预览五态、图片省略与导出

- **普通查询只读**：`project_task action="preview"` 不带 `retry` 只读返回 `result.version/video_path/size_bytes/frames/rate/preview_status`，不触发渲染、回收或清单写入。预览服务只信任持久化状态 `playable`（旧项目无 `previews` 记录但存在可信普通文件时按兼容逻辑推导 `playable`）且预览是固定 revision 目录内普通非符号链接文件。
- **显式恢复**：`preview input.retry=true` 对固定提交 UUID 经 B02 worker 处理 `saved`（含提交后/预览前崩溃、旧项目无记录）、`failed` 与缺失预览：在同一 UUID 新代次生成，`preview_changed=true`，不新建版本、不移动游标、不改 `commit`。已可播且普通文件存在时只读返回 `preview_report.outcome="observed"`、`preview_changed=false`；已存活预览任务返回 `outcome="active"`，不抢占；符号链接/目录/特殊/目录外或父目录链接按 `preview_missing`/`untrusted_preview_path` 拒绝且不调用 worker、不改清单。
- **旧文件不可冒充可播**：若持久化状态为 `failed`/`saved`/`pending`/`generating`，即使磁盘还留有旧 `preview.mp4`，`preview` 查询、时间线 `view_frames`/`transcribe`、MP4 导出与证明图重放都返回结构化 `preview_failed`/`preview_unavailable`（`details.preview_state`、`preview_error`、`reason`、`retry`），不读取、不导出、不转写旧文件。符号链接（绝对/相对/悬空）、目录、FIFO/特殊文件、目录外目标或父目录符号链接按 `preview_missing`/`untrusted_preview_path` 拒绝；权限/IO 错误按 `preview_permission_error`/`preview_io_error` fail-closed。可信预览在交给 FFmpeg/取帧/导出/转写前以非跟随打开 + 对象身份校验复制到私有临时文件并在结束后清理以降低 TOCTOU；硬链接仍按普通文件处理，属于本地 revision 目录写权限信任边界（不宣称对本地并发篡改绝对免疫）。
- **证明帧图片省略与取回**：`apply_edit` 的 `proof="changed"|"overview"` 首次与同号重放都从固定 `commit.revision_id` 的已有可播预览只读提取 `image/jpeg`；预览未可播/缺失/不可信/提取失败时返回 `images_omitted=true`、`images_omitted_reason`、`images_omitted_count` 和可执行 `retrieval`（`project_task action="preview" input={version:"<固定UUID>",retry:true}`，或固定 UUID + `frames` 的 `view_frames`），不增版、不重渲染。结果/协议上限导致图片过大时只省略图片，保留小 `commit/result` 信封与 `images_omitted_reason="output_too_large"|"job_result_images_omitted"` + `retrieval`；纯文本超限仍返回 `result_too_large`。
- **导出**：`project_task action="export"` 的 SRT/FCPXML 是纯工程文本，不触发预览 worker，即使目标版本预览为 `failed` 也可导出；FCPXML 1.10 文本尚未在 Final Cut Pro 真机导入验证，也不是 Premiere 原生工程。`format="mp4"` **只复制固定目标版本已有的可播普通预览**（同样经过 Playable + 可信普通文件门禁与私有暂存），不重新渲染、不重新编码、不重剪；目标版本 `failed/saved/pending/generating`、缺失、符号链接或不可信路径都拒绝且不写目标文件，建议显式传入固定 `version`/UUID。`format="package"` 为固定版本成包交付（纯工程文件与媒体副本，不调用预览 worker/FFmpeg，不新增版本；详见“成包交付”）。单文件导出覆盖语义：默认拒绝覆盖已有目标并返回 `output_exists`（旧目标与字节保持不变）；`overwrite=true` 仅允许替换此前由本应用成功导出并记账、文件身份与内容摘要均未变的已知导出；不得把 `overwrite=true` 当作通用覆盖开关去替换任意同扩展名的普通文件、用户原始素材、未绑定新文件、符号链接/硬链接别名、项目数据、只读目标或越界路径；用户替换或修改后的旧导出也不能被静默覆盖，拒绝或失败不留下额外目录、暂存文件或半成品。路径必须为授权工作区内相对路径且不能逃逸或写入数据目录。
- **转写隐私与跨服务边界**：转写采用固定本地策略：当前所有实际入口（MCP/Agent/API/CLI）只使用本机离线引擎（`faster-whisper` / `whisper-cli` / `whisper`），不会因 `OPENAI_API_KEY` 自动回退云端或下载模型，也不会把素材音频、画面帧或转写文本外传；本机引擎或本地模型不可用时返回结构化失败（`local_backend_unavailable` / `local_model_unavailable`；MCP 业务码 `action_failed`）。`TranscribePolicy::explicit_cloud()` 仅存在于代码/策略层的显式 opt-in 类型定义，当前所有入口未启用；未来若显式接入云端，必须由调用方明确开启并取得用户授权、单独评估隐私/跨境/费用并同步更新文档。MCP stdio 不依赖运行中的 Cutline 服务或 Pi，不读取 Pi 内部令牌/URL/项目环境变量，也不提供任意 Shell 或宿主文件系统直读。

## 工作流程

1. 把用户指定的素材目录转成**绝对路径**作为 `folder`（服务器工作目录可能不是用户目录，相对路径按服务器 cwd 解析）。
2. 已有项目优先 `project_locate`；首次对未绑定目录可用 `project_open` / `project_task action="open"` 创建/绑定并同步现有工作区（记录返回的真实 `project_id` 与 `current_revision`）；已绑定项目重开复用现有绑定，不重新扫描工作区新增文件、不把导出文件自动导入；新增素材必须显式调用 `project_task action="import"`。
3. 先 `inspect_project`（常用 `compact=true` 节省上下文）了解素材 `a1`、版本 `v1`、片段 `c1`、字幕 `cap1`、声音 `s1` 与当前状态；导入媒体用 `project_task action="import"`。
4. 口播剪辑：`project_task action="transcribe"` 获取台词行；一次 `apply_edit` 传入 `keep_segments` / `cut_segments` / `trim_silences` 与 `auto_captions`；需要核验画面时用 `view_frames`。
5. 提交外部编辑：空时间线显式 `expected_revision:null`，已有时间线使用刚读取的固定版本号/UUID，并带 `project_id` 与一次生成并保存的 `request_id`。优先增量 `caption_ops` / `overlay_ops` / `cue_ops`，避免重传整份列表。**禁止 `expected_revision:"current"`、省略父版或依赖 `compact` 补 current**。
6. 长时间导入/转写/剪辑/导出传入 `job=true`，轮询 `job_status` 直到终态；同时检查 `result.ok/error.code/commit`。不确定是否已提交时用相同 `request_id` 重放，不要换号重剪；预览失败用 `preview` 的 `retry=true` 修复固定版本，不要重新 apply_edit。
7. 交付：`project_task action="export"` 写 SRT / FCPXML / MP4 到工作区内并返回实际路径，或用 `format="package"` 交付固定版本工程包（FCPXML 文件层 + UTF-8 SRT + 媒体副本 + manifest/compatibility/reconnect 报告，返回实际路径/版本/媒体/警告/目标软件步骤）；FCPXML 不是 Premiere 原生工程，需在最终剪辑软件中验证后才可声称导入成功；MP4 只复制固定版本已有可播预览，不重新渲染；搬目录后按包内报告先校验再 relink，未重连前不得标为便携成功。

## 成包交付（`project_task action="export"`，`format="package"`）

**能力说明**　`export input={format:"package", version?, project_id?, path?, overwrite?}` 以固定版本（显式版本号/UUID；`job=true` 入队时把默认/`current` 固定为 revision UUID）调用 D01 固定版本交付包：一次写出 `exports/handoff.fcpxml`（FCPXML 1.10，仅文件层、未在 Final Cut Pro 真机导入/修改/重开验证）、`exports/handoff.srt`（UTF-8）、`manifest.json`、`media/`/`sounds/` 媒体副本、`compatibility/version.json`、`compatibility/compatibility-report.json/.txt`、`compatibility/reconnect-report.json/.txt`、`compatibility/publish-report.json/.txt`。纯工程交付不调用预览 worker 或 FFmpeg 整片编码，不新增/移动版本，不改 `project.json`/当前游标；目标版本预览为 `failed`/`saved`/无预览也可交付。**FCPXML 不是 Premiere 原生工程（不生成 `.prproj`/XMEML）**；Premiere Pro 仅可手动导入独立 SRT 并需另建时间线；剪映/CapCut 未支持。MP4 不是成包内容：单文件 `export format="mp4"` 只复制固定版本已有可播普通预览（`source.kind="preview_copy"`，不重新渲染、不重新编码、不新增版本）。

**schema（`cutline.export.package.v1`）**

```json
{
  "schema": "cutline.export.package.v1",
  "action": "project_task",
  "task_action": "export",
  "input": {
    "format": "package",
    "version": "v1 (fixed version or UUID; job=true pins at enqueue)",
    "project_id": "<optional real project UUID>",
    "path": "<optional workspace-relative directory; default cutline-exports/cutline-v{N}-package>",
    "overwrite": false
  },
  "result": {
    "format": "package",
    "path": "<actual absolute package path>",
    "relative_path": "cutline-exports/cutline-v1-package",
    "version": {"id": "<fixed revision UUID>", "number": 1},
    "bytes": 0,
    "manifest_sha256": "<manifest SHA-256>",
    "published": true,
    "reused_existing": false,
    "replaced_existing": false,
    "package": {
      "schema": "cutline.export.package.v1",
      "paths": {
        "manifest": "manifest.json",
        "fcpxml": "exports/handoff.fcpxml",
        "srt": "exports/handoff.srt",
        "version_info": "compatibility/version.json",
        "compatibility_report": "compatibility/compatibility-report.json",
        "reconnect_report": "compatibility/reconnect-report.json",
        "publish_report": "compatibility/publish-report.json"
      },
      "media": [{"relative_path": "media/...", "path": "<actual packaged media path>", "logical_name": "...", "size_bytes": 0, "sha256": "..."}],
      "warnings": ["<D01 compatibility/reconnect/DTD/marker warnings>"],
      "steps": ["<steps to run in the target editing application>"],
      "targets": [{"target": "final_cut_pro", "manual": ["..."], "unsupported": ["..."]}],
      "compatibility": {"file_layer_only": true, "real_final_cut_pro_verified": false}
    }
  }
}
```

**路径、覆盖与重发**　`path` 必须是授权工作区内相对路径，拒绝 `..`、绝对路径、符号链接组件、数据目录和越界；缺失父目录在全部校验/取消检查通过后安全创建，失败清理本次创建的空目录。目标已存在时：同一项目同一固定版本且包完整未修改（校验全通过）重发返回成功，`reused_existing=true`、`published=false`，不新建目录、不覆盖已有文件；目标为不同版本且 `overwrite=true` 时按 D01 仅替换同项目完整旧包（备份交换，失败回滚保留旧交付）；目标含用户修改/精修、额外文件、缺失/篡改或不是本应用发布包时一律 `output_conflict` 且旧文件逐字节不变，`overwrite=true` 也不例外。默认未设 `overwrite` 的冲突返回 `output_conflict`（旧目标保持）。成包错误码沿用 D01：`revision_not_found`、`source_missing`、`invalid_manifest`、`invalid_target`、`invalid_export`、`output_conflict`、`disk_full`、`target_busy`、`permission_denied`、`verification_failed`、`io_error` 等；发布失败不会留下半成品或覆盖旧交付。异步/取消沿用 `job=true` 固定版本与既有取消合同：排队或发布前取消 `cancelled` 且零目录/零导出；已发布任务返回实际产物并终态 `completed`，不谎报取消；丢失响应按同版本/路径重发复用现有包或查询项目，不重复新建。

**目标软件步骤与搬目录**　返回 `package.steps`/`package.targets` 给出目标软件步骤：Final Cut Pro 导入 `exports/handoff.fcpxml`，媒体已复制在包内 `media/`/`sounds/`；FCPXML 字幕是可编辑 Basic Title 标题而非 FCP 原生字幕，另附独立 UTF-8 SRT；Premiere Pro 只能手动导入 SRT 并重建时间线，FCPXML 不能当作 Pr 原生工程；剪映/CapCut 未支持。FCPXML 的 `media-rep` 为同机绝对 `file://` URI 指向包内媒体；**搬目录后未重连前不得标为便携成功**：先校验（`validate_delivery_package_references`），仅当文件布局/报告自洽而仅绝对 URI 过期时运行 `relink_delivery_package_fcpxml` 重写引用并重算全部报告哈希（失败不改旧包），再校验 `portable_after_relocation=true`；记录真实旧引用路径、新包根实际引用和重连步骤于 `compatibility/reconnect-report.*`/`relink-report.*`。修改/缺失/未登记额外文件会被拒绝 relink，需恢复文件或重新成包。

### 成包示例

<!-- d02-example: package_fixed_v1 -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "export",
  "input": {
    "format": "package",
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "version": "v1",
    "path": "cutline-exports/handoff-v1"
  }
}
```

同一固定版本/路径重发（不新建、不覆盖；若包完整未修改返回 `reused_existing=true`）：

<!-- d02-example: package_resend_same_version -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "export",
  "input": {
    "format": "package",
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "version": "v1",
    "path": "cutline-exports/handoff-v1"
  }
}
```

## 五组示例（`project_task` 参数；示例 JSON 由测试实际送入解析器）

以下 `folder`、`project_id` 与 UUID 为示例占位值，实际调用请替换为 `open`/`inspect` 返回的真实绝对路径与 UUID。请求与响应均为合法 JSON；五组场景可由实际 MCP stdio 复跑。

### 1. 空项目首次显式 `null` 建 v1

`open` 返回空项目（`version_count:0`、`current_revision:null`）与真实 `project_id` 后，先导入 `a1`，再用显式 JSON `null` 与稳定请求号建第一版：

<!-- b06-example: empty_v1 -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "expected_revision": null,
    "request_id": "doc-b06-v1",
    "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}],
    "proof": "none",
    "compact": true
  }
}
```

预期信封关键字段（总帧 50，预览可播）：

```json
{
  "ok": true,
  "action": "apply_edit",
  "project": {
    "version_count": 1,
    "current_revision": {"id": "11111111-1111-4111-8111-111111111111", "number": 1}
  },
  "commit": {
    "request_id": "doc-b06-v1",
    "committed": true,
    "revision_id": "11111111-1111-4111-8111-111111111111",
    "revision_number": 1,
    "replayed": false,
    "preview_state": "playable"
  }
}
```

### 2. 基于 v1 固定父版 + `request_id` + `project_id` 删除

基于固定 `v1` 删除源帧 `[10,15)`，得到 v2（45 帧）：

<!-- b06-example: v1_delete -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "expected_revision": "v1",
    "request_id": "doc-b06-cut-002",
    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
    "proof": "none",
    "compact": true
  }
}
```

预期 `commit.revision_number=2`、`commit.replayed=false`、`commit.preview_state="playable"`，`project.version_count=2`，v2 为 45 帧。

### 3. 同号同内容重试返回原 UUID / `replayed=true`

丢失应答后原样重发上一组请求（只换 JSON-RPC `id`，业务参数不变）：

<!-- b06-example: replay_same_request -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "expected_revision": "v1",
    "request_id": "doc-b06-cut-002",
    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
    "proof": "none",
    "compact": true
  }
}
```

预期返回同一 v2 UUID 与 `commit.replayed=true`，版本数仍为 2，不新建 turn/版本/预览。若当前游标已到 v3 或撤销回 v1，`commit.revision_id` 仍为该历史 v2 UUID，而 `project.current_revision` 分别显示当前 v3/v1。

```json
{
  "ok": true,
  "action": "apply_edit",
  "project": {
    "version_count": 2,
    "current_revision": {"id": "22222222-2222-4222-8222-222222222222", "number": 2}
  },
  "commit": {
    "request_id": "doc-b06-cut-002",
    "committed": true,
    "revision_id": "22222222-2222-4222-8222-222222222222",
    "revision_number": 2,
    "replayed": true,
    "preview_state": "playable"
  }
}
```

### 4. 过期父版 / 同号异内容冲突

新请求号仍基于过期的 `v1`（当前已是 v2）：

<!-- b06-example: stale_parent_conflict -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "expected_revision": "v1",
    "request_id": "doc-b06-cut-004",
    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
    "proof": "none",
    "compact": true
  }
}
```

预期 `isError=true`、`error.code="parent_conflict"`。同一 `request_id` 改成不同内容（删除终点 16 而非 15）则返回 `request_conflict`：

<!-- b06-example: same_id_changed_content_conflict -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "expected_revision": "v1",
    "request_id": "doc-b06-cut-002",
    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 16}],
    "proof": "none",
    "compact": true
  }
}
```

两种拒绝都必须保持版本数、当前游标、turn 与 `project.json` 不变。

```json
{
  "ok": false,
  "error": {"code": "parent_conflict", "message": "..."}
}
```

### 5. 已提交但预览失败：用 `preview retry=true` 修复预览，不重剪

在 v1 已存在时提交固定父版删除（请求号 `doc-b06-preview-005`），版本会提交但预览生成失败：

<!-- b06-example: preview_fail_commit -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "expected_revision": "v1",
    "request_id": "doc-b06-preview-005",
    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
    "proof": "none",
    "compact": true
  }
}
```

失败信封保留已提交凭据（`commit.committed=true`、`preview_state="failed"`、`project.version_count=2`）：

```json
{
  "ok": false,
  "action": "apply_edit",
  "error": {
    "code": "preview_failed",
    "message": "...",
    "retryable": true,
    "details": {
      "committed": true,
      "revision_id": "33333333-3333-4333-8333-333333333333",
      "revision_number": 2,
      "request_id": "doc-b06-preview-005",
      "replayed": false,
      "preview_state": "failed",
      "preview_error": {"code": "render_failed", "message": "..."}
    }
  },
  "project": {
    "version_count": 2,
    "current_revision": {"id": "33333333-3333-4333-8333-333333333333", "number": 2}
  },
  "commit": {
    "request_id": "doc-b06-preview-005",
    "committed": true,
    "revision_id": "33333333-3333-4333-8333-333333333333",
    "revision_number": 2,
    "replayed": false,
    "preview_state": "failed",
    "preview_error": {"code": "render_failed", "message": "..."}
  }
}
```

随后修复导致预览失败的原因，并显式重试同一固定版本（同 UUID，不重剪、不增版）：

<!-- b06-example: preview_retry -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "preview",
  "input": {
    "version": "v2",
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "retry": true
  }
}
```

预期 `ok=true`、`result.version.number=2`、`result.preview_status.state="playable"`、`result.preview_changed=true`、`result.state_before="failed"`，版本数仍为 2；再同号重放编辑请求应得到 `commit.replayed=true`、`preview_state="playable"` 且仍是同一 v2 UUID。

```json
{
  "ok": true,
  "action": "preview",
  "result": {
    "version": {"id": "33333333-3333-4333-8333-333333333333", "number": 2},
    "frames": 45,
    "preview_status": {"state": "playable"},
    "preview_report": {"state": "playable", "outcome": "retried", "generation": 2},
    "preview_changed": true,
    "state_before": "failed",
    "video_path": "/abs/path/to/data/projects/<project_id>/revisions/<revision_id>/preview.mp4",
    "size_bytes": 12345
  }
}
```

## 旧写法迁移（以下请求会被明确拒绝，不要复制）

- `expected_revision` 省略或依赖 `compact:true` 自动补 current → `-32602`。
- `expected_revision:"current"` / `"latest"` / `"null"` / `"none"` / `"empty"` / 空串 / 空白及大小写变体 → `-32602`；只有空时间线用 JSON `null`。
- 带 `request_id` 却省略 `project_id`、或 `project_id`/`request_id` 形态非法 → `-32602`；未知字段或混合 `cutline.speech.v1` 字段 → `-32602`。
- 省略 `request_id` 的旧固定父版请求仍可执行，但没有同号重放/跨撤销去重保证；迁移到新写法需生成稳定 `request_id` 并带上真实 `project_id`。

<!-- b06-rejected-example: old_current -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "expected_revision": "current",
    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
    "proof": "none",
    "compact": true
  }
}
```

<!-- b06-rejected-example: omitted_parent -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "request_id": "doc-b06-old-omit",
    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
    "proof": "none",
    "compact": true
  }
}
```

<!-- b06-rejected-example: pseudo_null_string -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "request_id": "doc-b06-old-pseudo",
    "expected_revision": "null",
    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
    "proof": "none",
    "compact": true
  }
}
```

<!-- b06-rejected-example: request_id_without_project_id -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "expected_revision": "v1",
    "request_id": "doc-b06-old-no-project",
    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
    "proof": "none",
    "compact": true
  }
}
```

## 口播按词剪辑、停顿恢复与审片（K5，无需用户手填帧号）

顶层工具仍严格为七个；Pi 的四个核心工具边界不变。口播能力全部通过 `project_task` 的受限动作提供，不新增顶层工具、不接收任意命令/宿主路径，也不借用 Pi 令牌。桌面/本机服务持有同一 data 目录唯一 Store 时，MCP 的口播读写动作同样经可信 owner 通道转发到服务已有 Store/Workspace，路由不递归；独立模式无服务时沿用本地 Store。重放以业务 `request_id` 和 T07 账本为准，关闭进程/重启/丢响应后同号重试返回同一提交，不增版。

- **先转写源素材，再建初始明确版本，再读真实快照**：空项目先 `project_task action="open"`、复制/导入素材、`action="transcribe"` 取得源素材的可信本地转写（保留词级时间；缺词级时间会明确降级保留整句，不伪造词时间），再用 `apply_edit` 以 `expected_revision:null`（或后续固定版本号/UUID）建立初始明确版本。然后把固定版本交给 `speech_index_build`。没有时间线会返回 `revision_not_found` + `details.reason="no_timeline"`；无音轨源返回 `asset_without_audio` / 转写 `action_failed` + `details.reason="source_audio_missing"`；缺可信转写/缓存损坏/索引过期/锁定都返回结构化 code + `details.reason` / `speech_code` / `speech_error_code`，失败零提交。
- `speech_index_build`：有副作用（写索引/文稿侧车，不创建版本、不移动 current）；输入 `{project_id?, expected_revision, index_snapshot?, language?, compact?}`，`expected_revision` 必须是固定版本号/UUID（仅空时间线可用 JSON `null` 得到 `no_timeline` 解释）；省略 `index_snapshot` 时由固定版本生成稳定标识。未先转写的素材会提示先本地转写；无音轨、无主轨、过期缓存/源变化返回结构化错误。
- `speech_index`：只读分页读取真实索引，输入 `{index_snapshot, offset?, limit?, clip_id?, compact?}`（默认 `limit=10`，上限 50）；返回短 ID 的 `clip_id/sentence_id/word_id`、源/时间线范围、`safe_to_edit`/降级原因、缺口 `gaps`、`joins`、`restore_candidates` 与 `freshness`（`fresh/state/code/reason`）。`compact=true` 返回有界短文本；按需读取词句，不要一次拉整片或把帧号交给用户。
- `speech_analyze`：有副作用（写自然分析侧车，不写版本/提交）；输入 `{project_id?, expected_revision, index_snapshot, mode?: "natural"|"tight"|"preserve_original", audio_windows?, recording_demo_ranges?, protected_ranges?, speaker_profiles?, pause_contexts?, policy?, auto_audio?, compact?}`。省略 `audio_windows` 且 `auto_audio` 为真（默认）时，服务端从可信源转写与本地音频静音能量分析构造完整重叠窗口证据（仅本机声学事件，不是模型置信度或真人听感）；省略 `speaker_profiles` 时使用保守默认说话人节奏基线。返回采用候选摘要、证据缺口与计数；候选或缺口列表被截断时用 `speech_candidates` 分页读取完整项。`tight/preserve_original` 只做纯规划、不产生可执行候选。
- `speech_candidates`：只读分页读取已持久化分析中的采用候选，输入 `{project_id?, index_snapshot, analysis_id?, kind?: "word"|"pause"|"all", offset?, limit?, compact?}`（上限 100）。
- **口播写入按 schema 分流**：`project_task action="apply_edit"` 的 `input.schema="cutline.speech.v1"` 会交给既有严格 `cutline.speech.v1` 应用层，只允许 `schema/project_id/expected_revision/index_snapshot/request_id/edits` 以及可选展示项 `proof`/`compact`；`edits` 仅支持索引短 ID 引用：`{"op":"remove_words","clip":"c1","first":"w4","last_inclusive":"w5"}`、`{"op":"restore_pause","join":"pj1","amount":"one_breath"}`（`cover_speech` 仍按应用层限制）；`expected_revision` 必须固定（可用固定别名或 UUID，但引用索引时按服务端返回的版本/索引快照），与 `index_snapshot` 必须匹配。**禁止同一请求混入手动帧操作/时间字段**（`operations`、`start_frame`、`remove_range` 等）或未知字段；协议层返回 `-32602`。同号同内容重放返回同一 `commit`（`replayed=true`）；删除已发布/恢复接缝记录缺失时同号重放会修复并标 `seams_repaired=true`，不增版。默认 `proof` 对纯口播为 `none`；仅在显式请求 `proof:"changed"|"overview"` 或 `view_frames` 时按需取图，纯文字宿主只读 `content[type=text]` 即可。
- **候选停顿缩短**：`project_task action="apply_pause_candidate"` 只接受五字段 `{project_id, expected_revision, index_snapshot, request_id, candidate_id}`（拒绝任何手填时间/帧/额外字段）；服务端复验候选指纹、C03 锁/人工改字、局部音频证据、完整无词缺口与 cue/字幕/叠画投影后，经 T07 单次提交，返回 `commit` 与 `pause_seam`。同号同候选/固定别名重放取回原提交；同号异候选冲突；锁定/过期/指针错误零写。候选 `candidate_id` 来自 `speech_analyze` / `speech_candidates`。
- **恢复指定停顿**：在子版本上重新 `speech_index_build`（会重建真实快照并加入经过验证的纯停顿可恢复 join，`breath_available=true`；含删词缺口 `breath_available=false` 永不可当换气恢复），用 `speech_index` 读取 `joins`/`restore_candidates` 后，以严格 `apply_edit` `restore_pause one_breath` 只恢复指定 join。删除台词不会带回；恢复只恢复该缺口，后续字幕/叠画/音效随真实时间线时长移动。索引过期、未知 join、无呼吸 join、锁冲突零提交。
- `speech_review`：固定版本只读风险报告（不增版、不自动认可），输入 `{version, project_id?, seam_id?, offset?, limit?, prior_review?, prior_review_fingerprint?, audio?, compact?}`；`version` 必须固定版本号/UUID（拒绝 `current/latest`）；默认 top3，分页/按 ID/稳定排序；`automatic_detection`、`automatic_fixes`、`manual_judgment`、`missing_inputs`、`evidence_gaps`、`text_evidence` 分列，未确认时始终 `confirmed_by_human=false`、`auto_approved=false`；旧确认需与返回 `content_fingerprint` 显式绑定，保护/锁/人工改字/索引/自然分析/版本内容变化后失效。`compact=true` 返回 `text_evidence` 与指纹/确认状态短文本。
- `speech_audition`：只读/按需缓存 A/B 试听，输入 `{version, project_id?, seam_id, context_ms?(100..=30000), side?:"a"|"b", compact?}`；返回 `cutline.seam_audition.v1` manifest、`audio_references`（含本机相对 `audio_url` 与工作区相对 `workspace_relative_audio`，不含绝对路径/令牌/音频字节）与 `verified_audio` 摘要（指定 side 时经缓存校验）。`approval` 字段始终 false；首次未命中可能生成固定版本预览与缓存但不增版/不改 current。无音频返回 `audition_no_audio`，缺媒体返回 `audition_media_missing`。
- `speech_preview_retry`：固定版本预览重试（经 B02 worker，不新增版本/不改父版），输入 `{version, project_id?, compact?}`，返回 `cutline.preview_retry.v1`（`state/outcome/preview_changed/new_version=false/version_count`）。旧 `preview input.retry=true` 形状保持兼容。
- 口播异步任务：`job=true` 支持 `speech_index_build`、`speech_analyze`、`apply_pause_candidate` 以及 `apply_edit`（含 speech schema）；提交后在 `result` 中读取同一 `commit`/信封，按 `result.ok/error.code/commit` 判定，同号重放取回原提交，取消/断线/重启语义沿用既有跨入口取消与重放协议。
- 错误解析：业务失败用 `isError=true` + `error.code`（如 `invalid_request`/`invalid_snapshot`/`invalid_timing`/`unknown_snapshot`/`stale_snapshot`/`stale_revision`/`parent_conflict`/`request_conflict`/`locked_region`/`corrupt_record`/`audition_no_audio`/`preview_failed`/`owner_busy`），稳定细节在 `error.details.reason`、`speech_code`、`speech_error_code`、`protection_code/object/lock_id/repairable` 等；不要解析中文 message 或用文案猜成功。

<!-- c06-example: speech_index_build -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "speech_index_build",
  "input": {
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "expected_revision": "v1",
    "snapshot_id": "idx-v1",
    "language": "zh",
    "compact": true
  }
}
```

<!-- c06-example: speech_remove_words -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "schema": "cutline.speech.v1",
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "expected_revision": "725a1d79-5e9b-4316-bbd3-d3de9cded999",
    "index_snapshot": "idx-v1",
    "request_id": "doc-c06-remove-001",
    "edits": [
      {"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w3"}
    ],
    "compact": true,
    "proof": "none"
  }
}
```

<!-- c06-example: speech_apply_pause_candidate -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_pause_candidate",
  "input": {
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "expected_revision": "v2",
    "index_snapshot": "idx-v2",
    "request_id": "doc-c06-pause-001",
    "candidate_id": "pc-0123456789abcdef"
  }
}
```

<!-- c06-example: speech_restore_pause -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "apply_edit",
  "input": {
    "schema": "cutline.speech.v1",
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "expected_revision": "v3",
    "index_snapshot": "idx-v3",
    "request_id": "doc-c06-restore-001",
    "edits": [
      {"op": "restore_pause", "join": "pj1", "amount": "one_breath"}
    ]
  }
}
```

<!-- c06-example: speech_review -->
```json
{
  "folder": "/abs/path/to/interview",
  "action": "speech_review",
  "input": {
    "version": "v3",
    "project_id": "5f05eb6e-cdfb-4e25-9cb5-6efadcc24df2",
    "limit": 3,
    "compact": true
  }
}
```

## 授权、错误与边界

- `folder` 必须存在且是目录，不能是根目录，不能位于 Cutline 数据目录内；未授权/不存在目录返回 `unauthorized_directory`。空白 `folder` 返回 `invalid_arguments`。
- 工具业务错误用 MCP `isError: true` 返回 `{"ok":false,"error":{"code":"...","message":"..."}}`（失败/重放凭据等额外字段在同级顶层或 `error.details`）。常见 code：`invalid_arguments`、`unauthorized_directory`、`unauthorized_path`、`project_not_found`、`project_mismatch`、`revision_not_found`、`parent_conflict`、`request_conflict`、`invalid_edit`、`edit_dependency_changed`、`corrupt_ledger`、`preview_unavailable`、`preview_failed`、`output_exists`、`cancelled`、`workspace_busy`、`action_failed`、`job_not_found`、`job_limit_exceeded`、`result_too_large`、`store_locked`、`store_open`、`storage`、`internal`。
- 未知工具、缺参数、多余字段、非法枚举、未知 `project_task` action、未知或混合协议字段、浮动父版由协议层返回 JSON-RPC `-32602`；未知方法 `-32601`。可选字段请省略而不要传显式 `null`（多数可选字段拒绝 `null`；`apply_edit.expected_revision` 特例允许 JSON `null` 仅表示空时间线）。
- 通知消息（没有 `id`）不产生响应；JSON 解析失败返回 `-32700 id:null`。批量数组仅在协商 `2025-03-26`/`2024-11-05` 后接受。
- 资源边界（默认）：输入单行 2 MiB、输出 32 MiB、单任务结果 8 MiB、每会话最多 64 个任务。任务表满先淘汰最旧终态任务；全活跃时返回 `job_limit_exceeded`。
- 默认 `stderr` 静默；`--verbose` 诊断只写 `stderr`，`stdout` 每行只含协议 JSON。
- 已知边界：输出限额按紧凑 JSON value 字节数计；panic 被捕获返回结构化错误，但默认 panic hook 仍可能写 stderr；真实 Final Cut Pro / Premiere / 剪映原生导入不在自动验证范围内；协议/清单测试不等于真实宿主模型任务或真机验收。
