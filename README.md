<div align="center">

<img src="desktop/linux/Cutline.svg" width="88" height="88" alt="Cutline Logo" />

# Cutline

**边看边聊，剪出自己的版本。**

拖入素材，用自己的话说想法。点开对话里的片段回看，选中画面或台词继续改。每次剪辑保留旧版，随时可以回到时间线手动调整。

[![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Node.js 22.12+](https://img.shields.io/badge/Node.js-22.12%2B-339933?logo=node.js&logoColor=white)](https://nodejs.org/)
[![Platforms](https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux-0078D4)](#跨平台桌面端tauri-v2)
[![CI](https://github.com/k0zino/Cutline/actions/workflows/ci.yml/badge.svg)](https://github.com/k0zino/Cutline/actions/workflows/ci.yml)
[![Powered by Pi](https://img.shields.io/badge/Agent-Pi%20RPC%20%2B%20Extension-18181a)](https://github.com/earendil-works/pi)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

[为什么比通用编码 Agent 更好用](#为什么比直接用-codex--cli-剪视频更好用) · [架构设计](#架构设计) · [核心能力](#核心能力) · [工具清单](#agent-工具设计pi-极简哲学) · [快速开始](#快速开始) · [跨平台桌面端](#跨平台桌面端tauri-v2)

</div>

## [Vibe Cut · 边看边聊](docs/VIBE_CUT.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/vibe-cut-dark.png">
  <img src="docs/images/vibe-cut.png" alt="Cutline 剪辑工作台：左侧对话里有可回看的镜头和版本缩略图，右侧预览落日画面，下方显示字幕和三个片段">
</picture>

*《山海之间》示例：三段测试素材来自[示例插画](docs/images/reel.svg)。本机模拟模型提供对话和剪辑指令，Cutline 实际渲染了这条 11 秒的时间线。*

在项目名下直接写想法，或拖入视频。也可以按 `Ctrl + O`（Mac 用 `⌘ + O`）选择素材。桌面端导入视频后，右侧自动展开播放器和时间线，左侧保留草稿。点素材缩略图试看，点旁边的 `+` 引用整段。点输入框右下角的模型名或「配置模型」可打开模型设置。

首页：[浅色](docs/images/new-project.png) · [深色](docs/images/new-project-dark.png)　剪辑工作台：[浅色](docs/images/vibe-cut.png) · [深色](docs/images/vibe-cut-dark.png)　[连接提供商](docs/images/model-accounts.png)

**ChatGPT 双向接入**　可以[在 Cutline 内使用 ChatGPT 套餐](#在-cutline-里登录)，也可以[在 ChatGPT 桌面版中调用 Cutline 插件](integrations/chatgpt/)。两个入口可以一起用。

1. **先聊方向。** 试着问「这段有点平，给我几个开场，先别剪」。输入框下方的「指令示例」只会把例句加入草稿，可以随意改写。
2. **指给 Cutline 看。** 点击回复中带时间码的片段即可回看。也可以拖选时间线、用 `I` / `O` 标记范围，或点「台词」里的句子。切换面板时播放器仍在。
3. **把几段放在一起说。** 选区会跟随拖动。点「固定」或「引用到对话」保留它，再选下一段。一条消息最多引用 8 段，例如「用第 2 段开场，接第 1 段，保留原声」。同一标签页内按项目暂存未发送的文字与引用。
4. **检查改动。** 点击对话里的版本缩略图从改动附近播放，展开「变更摘要」查看细节。历史版本可引用讨论；要从旧版接着剪，请先选「以此版继续」。
5. **导出选中的版本。** 右上角「导出」显示版本号。MP4 需要可播放的预览，FCPXML 和已有字幕的 SRT 可独立导出。桌面端会提示导出结果，系统返回保存路径时会一并显示。

**切换项目。** 从侧栏按缩略图找项目，或点项目名、按 `Ctrl + K`（Mac 用 `⌘ + K`）打开搜索。输入项目名或工作区文件夹名，用 `↑` / `↓` 选择，回车打开。按 `Ctrl + B` 完全隐藏或展开项目侧栏。默认在预览时自动收起，手动切换后记住选择。展开侧栏，点左上角「Cutline」可恢复自动模式或更换主题。

对话需要配置模型。Cutline 会向所选模型服务发送对话、项目摘要和工具结果，可能包含文件名、路径、画面、台词或 Pi 读取的文件内容。请只使用允许分享的素材。手动剪辑和本机转写可独立使用。

---

## 为什么比直接用 Codex / CLI 剪视频更好用？

让通用编码 Agent（Codex / Claude Code）裸写 FFmpeg 命令剪视频，常见四个死穴：
1. **每次修改都是毁灭性重来**：想删中间 2 秒、改一句字幕、换个配乐，就得重新拼一遍百行 `filter_complex`，音频不同步、黑帧、时间戳漂移频发，无法撤销对比；
2. **模型“瞎剪”**：看不到整条视频的全局节奏，听不到口播台词，剪完也不自动回看切点，只能凭猜；
3. **真实素材一导入就炸**：手机竖屏旋转元数据、OBS 变帧率 MKV、非零 `start_pts`、多音轨文件经常让硬编码命令直接崩溃；
4. **没有可视化精修台**：人工想微调几帧入出点、在播放头一刀切开、边看多轨边对话，或导出工程给达芬奇精修，裸 CLI 全都做不到。

**Cutline 保留 Pi 式的轻量开放内核，但在剪辑最痛的地方提供了正交、可组合的专用原语**：

| 维度 | 裸 Codex / CLI | Cutline Harness |
|---|---|---|
| **时间线与撤销** | 一次性命令，改一处重写整条滤镜链 | 不可变多轨时间线 IR（版本树、对比上一版、分叉、撤销/重做） |
| **素材兼容性** | 遇到竖屏旋转 / VFR / MKV 频繁翻车 | **自动规范化导入**（旋转烘焙、CFR 帧锁、归零 PTS；干净 MP4 零重编码秒进） |
| **视觉与听觉感知** | 手写脚本抽帧、手写命令转写 | 原生 `view_frames`（带帧号故事板与关键帧合二为一）+ `transcribe_audio`（帧精确紧凑台词索引）+ **剪完只对变动处回传核验图** |
| **多轨与包装** | 极难手写复杂多轨/字幕/转场同步 | **真多轨**（最多 32 条画面轨，每轨视频独立支持声音、变速、缩放与自动避撞排轨）+ **主轨剪切自动跟随**（上层轨道、字幕、音效同步平移/裁切）+ **低 Token 批量剪辑**（传台词序号即可自动留句、去气口、铺双语短字幕） |
| **极简低 Token 架构** | 每轮重复贴长 JSON 与百行命令 | **仅 4 个常驻核心工具** + 短代号（`a1`/`c1`/`ov1`/`cap1`）+ 增量单条补丁（`caption_ops`/`overlay_ops`）+ 低频功能（封面/声音搜索合成/导出）下沉至本地 `cutline` 命令行 + 每轮 Token 用量直显 |
| **自由扩展能力** | Shell | 内嵌 Pi 支持文件读取，执行命令和写入文件须在对话中逐次确认 |
| **专业交接** | 只有最终 MP4 | 一键导出 **MP4**（只复制固定版本已有可播预览） + **SRT 字幕** + **FCPXML 1.10 文件层**（含多轨道、字幕样式与音轨；Final Cut Pro 真机导入与第三方宿主续剪未验证，不生成 Premiere 原生 `.prproj`/XMEML），并可由 MCP 交付固定版本工程包 |

---

## 架构设计

```mermaid
flowchart LR
  UI["Web UI / Tauri v2 跨平台桌面端<br/>多轨时间线 · 台词面板 · 声音/封面台"] <-->|"HTTP + SSE 实时流"| API["Cutline Rust 服务<br/>Axum · 本地 127.0.0.1"]
  API <-->|"JSONL 双向 RPC"| Pi["Pi 子进程（每项目独立会话）<br/>pi --mode rpc"]
  Pi --> General["读取文件<br/>执行命令、写入和编辑需逐次确认"]
  Pi --> Ext["Cutline 极简扩展<br/>4 个核心工具 + cutline CLI + Skill"]
  General --> Work["项目 work/ 自由生态<br/>python · tts · 降噪 · 自定义特效"]
  Ext -->|"内部校验回调"| API
  API --> Engine["多轨 IR → 自研 FFmpeg 多轨渲染引擎<br/>自动切点核验 · 干声混音 · FCPXML 1.10"]
```

- **零外部剪辑软件依赖**：内置纯 Rust + FFmpeg 原生多轨渲染引擎，**只需本机有 `ffmpeg` / `ffprobe` 即可开箱渲染**（旧版 `filmcraft-cli` 降级为可选后端，设置 `CUTLINE_ENGINE=filmcraft` 可切换）。
- **零 `libass` / `libfreetype` 依赖**：中文与英文动态字幕、关键词高亮、底部描边胶囊由内置 `ab_glyph` 直接渲染为精确透明 RGBA 图层叠画，macOS / Windows / Linux 三端视觉完全一致。
- **全平台原生体验**：核心服务与 **Tauri v2** 桌面端原生支持 **macOS / Windows / Linux**，单进程内嵌，支持桌面原生窗口与浏览器（`--open`）双模式。
- **模型连接**：Linux 可在[模型设置](#在-cutline-里登录)中登录 ChatGPT、使用本机 Codex 登录态或连接 Pi 的其他提供商。未安装 Pi 时仍可使用本机 Codex 或直连 Responses API。

---

## 核心能力

### 1. 自动规范化导入 + 帧级多轨时间线
- **真实素材开箱即用**：支持导入最高 **2 GiB / 60 分钟** 的 `MP4 / MOV / MKV / WebM`；手机竖屏旋转视频、OBS 变帧率录屏、非零起始 PTS、多音轨文件在导入时自动无感规范化为标准 CFR MP4，合规素材走零重编码直通路径。
- **真多轨时间线**（单工程最多 64 素材、256 主轨片段、128 上层轨道项、32 条并行画面轨）：
  - **主画面轨**：任意位置区间批量抠除（`remove_ranges`，帧号永不漂移）、按台词句号一键留句（`keep_segments`）或自动切静音气口（`trim_silences`）、画幅重构图（`native` / `16:9` / `9:16` / `1:1` / `3:4` / `4:3`）、缩放取景、变速不变调（`0.25x–4.0x`）、8ms 硬切防爆音微淡化与音画同步交叉转场。
  - **无限上层画面轨（`track: 1..32`）**：不再受限于死板的单条叠画轨；任意数量的 B-roll 视频、画中画、上下左右分屏、透明贴纸可自由多层叠加（冲突自动排轨），且每条上层视频均独立支持原声混音（`gain_db`）、变速与缩放焦点；**剪短或重排主轨时，上层轨道、字幕与打点音效全部自动跟随同步**。
  - **多行字幕轨与一键排卡**：支持 `subtitle` / `title` / `callout` 样式、关键词高亮，支持 `auto_captions` 按词级时间戳自动断短句铺满时间线，也支持 `caption_ops` 只改其中一条字幕而不必重传整份列表。
- **可视化人工精修台**：时间线下方自动按无碰撞轨道展开 **画面 2..N / 字幕轨 / 多音轨**，顶栏支持一键导出 **MP4**、**SRT** 与 **FCPXML 1.10**，对话区实时展示每轮 **Token 与缓存消耗**。

### 2. AI 原生感知闭环（看得全、听得懂、剪完自查）
- **故事板扫片（`view_frames` 省略 `frames`）**：一次拉出覆盖指定时间段的多宫格缩略图，每格标注 `f{帧号} MM:SS.s`。
- **帧精确语音转写（`transcribe_audio` + 「台词」面板）**：
  - 自动探测本机离线引擎（优先 Python `faster-whisper` → `whisper-cli` → `whisper`）。转写步骤本身不会把素材音频、画面帧或转写文本外传。本机引擎或模型不可用时返回结构化失败（`local_backend_unavailable` / `local_model_unavailable`），不会因 `OPENAI_API_KEY` 自动回退云端或下载模型；
  - 输出与工程帧时钟严格对齐的句级/词级时间戳，并按素材落盘缓存；
  - 界面内置 **「台词」** 面板：支持关键词搜索台词、点击即跳转播放并选中精确区间、引用给 AI 删口癖/错句，以及 **「一键生成字幕轨」**（自动按当前时间线片段映射生成完整同步字幕）。
- **剪完自动视觉核验**：每次 `apply_edit` 渲染完成后，引擎自动校验输出流并回传**切点/叠画/字幕关键帧核验拼图**给模型，让 AI 自己一眼检查字幕是否裁边、转场是否黑帧、画中画位置是否遮挡主体。

### 3. 声音设计与无损干声重混
- **多来源声音库**：本地导入（MP3/M4A/AAC/WAV/OGG/FLAC）、Openverse 在线检索（支持分页加载更多、CC0/CC BY 过滤与署名导出）、程序化合成（`synthesize_audio`）、以及 `bash` 外部生成后 `import_media` 导入。
- **信号分析与局部试混**：`analyze_audio` 测量 LUFS、真峰值、起音点与安静区间；`audition_mix` 不发布版本直接试混复测。
- **无损干声保护**：所有混音基于 `original.m4a` 干声重做，支持原声增益（无原声时自动隐藏）、配乐自动避让原声（Sidechain Ducking）、音效 `sync_ms` 同步点编辑与自动跟随剪辑切点；纯调音时视频流零重编码直接复用。

### 4. 可编辑中文封面工作室
- 支持原片帧、成片帧、本地图片或按需调用 Images API 生成无字底图，支持缩放、拖拽取景、双行中文排版、自动跨平台系统 CJK 字体加载与 `16:9` / `3:4` / `1:1` / `9:16` 四种画幅，非破坏式保存随时可改字。

---

## 外部 Agent 宿主集成

除内置 Pi 外，同一份 `cutline` 可执行文件通过 `cutline mcp serve`（stdio MCP + 共享 Skill）接入多个外部宿主；全部集成位于 [integrations/](integrations/)，共享同一套工具与同一份 Skill（六套本地适配副本与共享源逐字节一致，WorkBuddy 商店独立 Skill 保留专属 frontmatter 但同步新协议）：

| 宿主 | 目录 | 接入形态 |
|---|---|---|
| ChatGPT 桌面版 / Codex | [ChatGPT 使用说明](integrations/chatgpt/) · [本机插件](integrations/codex/) | 本地 marketplace + MCP + Skill |
| Google Antigravity / agy | [integrations/agy/](integrations/agy/) | 本机 stdio MCP + 共享 Skill |
| DeepSeek Harness (DSH) | [integrations/dsh/](integrations/dsh/) | Profile YAML patch + Skill |
| Claude Code | [integrations/claude-code/](integrations/claude-code/) | 本地 marketplace + 插件 + Skill |
| Qoder IDE / CLI | [integrations/qoder/](integrations/qoder/) | IDE 插件 ZIP + CLI MCP 配置 + Skill |
| WorkBuddy | [integrations/workbuddy/](integrations/workbuddy/) | Connector（MCP + Skill）+ 独立 Skill 格式 |
| OpenCode | [integrations/opencode/](integrations/opencode/) | `opencode.jsonc` 配置 + Skill + wrapper |

MCP 只暴露 7 个受控工具：`project_open`、`project_locate`、`inspect_project`、`export_timeline`、`project_task`、`job_status`、`job_cancel`。无 Shell 宿主用受限的 `project_task` 完成打开/导入/看帧/转写/剪辑/预览/工作区内导出与任务取消；不提供任意 Shell 或宿主文件系统直读。wrapper 默认使用与桌面端一致的用户数据目录，安装态插件缓存不会回退仓库 `target`，需通过 `CUTLINE_BIN` 或 `PATH` 找到可执行文件；多个宿主共享同一项目与版本时确保 `CUTLINE_DATA` / `--data` 指向同一目录。详情、五组可核验示例与迁移说明见 [integrations/README.md](integrations/README.md) 和 [共享 Skill](integrations/shared/skills/cutline/SKILL.md)。

- **打开/重开语义**：首次对未绑定项目调用 `project_open` / `project_task action="open"` 会创建或绑定项目并同步现有工作区（可能扫描并导入/规范化已有媒体、生成封面/海报等产物，不是纯只读；空目录只建项目绑定，不创建版本）；对已绑定项目重开复用现有绑定并返回当前状态，不重新扫描工作区新增文件，不把导出文件自动导入为素材；新增素材必须显式调用 `project_task action="import"`（路径必须位于授权工作区内）。
- **导出覆盖语义**：默认拒绝覆盖已有目标并返回 `output_exists`（旧目标与字节保持不变）；`overwrite=true` 仅允许替换此前由本应用成功导出并记账、文件身份与内容摘要均未变的已知导出；不得把 `overwrite=true` 当作通用覆盖开关去替换任意同扩展名的普通文件、用户原始素材、未绑定新文件、符号链接/硬链接别名、项目数据、只读目标或越界路径；用户替换或修改后的旧导出也不能被静默覆盖，拒绝或失败不留下额外目录、暂存文件或半成品。
- **固定版本成包交付**：`project_task action="export"` 支持 `format="package"`（schema `cutline.export.package.v1`，共享 Skill 的“成包交付”章节含完整输入/输出 schema 与可送入解析器的示例），按显式固定版本（`job=true` 入队时固定含 `current` 的 revision UUID，之后当前版本后移不改变目标）输出 `exports/handoff.fcpxml`、`exports/handoff.srt`、`manifest.json`、`media/`/`sounds/` 媒体副本与 `compatibility/version.json`、`compatibility/compatibility-report.json`、`compatibility/reconnect-report.json`、`compatibility/publish-report.json` 报告到授权工作区内相对目录（默认 `cutline-exports/cutline-v{N}-package`，沿用 B04 路径规则与越界/符号链接/数据目录拒绝）；响应报告实际路径、格式、版本、媒体、警告、目标软件步骤与兼容性状态。同项目同固定版本且完整未修改的包重发返回成功 `reused_existing=true`/`published=false`，不新建目录、不覆盖既有文件；既有包被修改/精修、含额外文件/缺失/篡改或不是本应用发布包时一律 `output_conflict` 且旧文件不变（`overwrite=true` 也不例外）；不同版本仅显式 `overwrite=true` 且为同项目完整旧包时按 D01 备份交换替换，失败回滚保留旧交付。成包为纯工程交付，不调用预览 worker/FFmpeg、不新增版本、不改 `project.json`，目标版本无预览也可交付；FCPXML 仅文件层、未在 Final Cut Pro 真机导入验证，**不是 Premiere 原生工程/.prproj**（Pr 仅可手动导入 SRT 并另建时间线，剪映/CapCut 未支持）；单文件 `format="mp4"` 只复制固定版本已有可播预览（`preview_copy`），不重新渲染、不重新编码；包内 FCPXML 媒体引用为同机绝对 `file://`，搬目录后先校验、未 relink 不得标为便携成功，重连步骤与真实旧/新引用见包内 `compatibility/reconnect-report.*`/`relink-report.*`。
- **安全重试编辑**：外部 `project_task(action="apply_edit")` 必须显式给固定 `expected_revision`（只有空时间线用 JSON `null`；固定版本号/UUID），并带稳定 `request_id` 与真实 `project_id`；旧写法 `expected_revision:"current"`、省略父版或依赖 `compact` 自动补 current 均以 `-32602` 拒绝。成功/同号重放/提交后预览失败均返回顶层 `commit`（`request_id`、`committed`、`revision_id`、`revision_number`、`replayed`、`preview_state`）并保留 `project`/`result`/`summary` 与图片块；同号同内容重放返回原 UUID 且 `replayed=true`，不新建版本/turn，`commit.revision_id` 与当前游标分别读取。读取侧仍可用 `current`。
- **预览、导出与边界**：普通 `preview` 查询只读；`preview input.retry=true` 对固定提交 UUID 恢复 `saved`/`failed`/缺失预览，不重剪、不增版；仅持久化 `Playable` 且固定 revision 目录内普通非符号链接预览文件可供查询/取帧/转写/MP4 导出/证明图，`failed/saved/pending/generating` 旧文件与符号链接/目录等按结构化错误拒绝，图片过大或不可用时返回 `images_omitted` + `retrieval`。SRT/FCPXML 为纯工程导出（不触发预览 worker）；MP4 只复制固定版本已有可播预览，不重渲染；FCPXML 1.10 尚未在 Final Cut Pro 真机导入验证。转写采用固定本地策略：当前所有实际入口（MCP/Agent/API/CLI）只使用本机离线引擎（`faster-whisper` / `whisper-cli` / `whisper`），不会因 `OPENAI_API_KEY` 自动回退云端或下载模型，也不会把素材音频、画面帧或转写文本外传；本机引擎或本地模型不可用时返回结构化失败（`local_backend_unavailable` / `local_model_unavailable`；MCP 业务码 `action_failed`）。`TranscribePolicy::explicit_cloud()` 仅存在于代码/策略层的显式 opt-in 类型定义，当前所有入口未启用；未来若显式接入云端，必须由调用方明确开启并取得用户授权、单独评估隐私/跨境/费用并同步更新文档。MCP 不借用 Pi 令牌或内部会话环境变量。`job=true` 仅支持 `import`/`transcribe`/`apply_edit`/`export`，入队即固定所选/默认 `current` 版本或素材 UUID，排队期间新建版本不改变目标；未知 `job_id` 返回结构化 `job_not_found`。排队或未提交准备阶段取消返回 `cancelled`（零后端写入、零版本、零导出）；运行中确认已提交/已发布时以 `completed` 返回真实 `commit` 凭据或固定版本产物，不谎报 `cancelled`；无法有限确认时保持 `running + cancel_requested=true + cancel_confirmation="pending_verification"`，先读取项目并用同一 `request_id` 重放，禁止自动换号。提交后预览取消/失败为 `completed + result.ok=false + result.error.code="preview_failed" + result.commit`（`committed=true`、`preview_state="failed"` 等），可对同一 UUID `preview retry=true` 恢复、不增版；终态与 `finished_at` 不可改写，重复取消幂等并保持 `finished_at`；`failed` 无 `result`，`cancelled` 仅确认未提交/未发布时给出且 `result/error=null`；图片结果仅省略图片并保留 `images_omitted` + `retrieval`。协议/清单/包装测试不等于真实客户端模型任务或真机验收。

---

## Agent 工具设计（Pi 极简哲学）

为将每轮对话的常驻上下文开销压到最低，Cutline 只向模型常驻暴露 **4 个高频核心剪辑工具**（全部支持 `a1`/`c1`/`ov1`/`cap1`/`s1` 短代号与紧凑文本返回），把封面、声音检索/合成、信号测量与导出全部下沉为按需调用的本地 `cutline` 子命令：

| 类别 | 入口 | 作用 |
|---|---|---|
| **常驻核心（4 个）** | `inspect_project` | 读取紧凑工程摘要（素材、多轨结构、缓存转写句数） |
| | `view_frames` | 统一视觉工具：不传 `frames` 生成带帧号故事板接触表；传 `frames` 查看单帧细节 |
| | `transcribe_audio` | 本机离线语音转写（当前固定本地策略，不会自动回退云端或下载模型），默认返回极省 Token 的 `#序号 [f入..出] 台词` 列表，按需查词级帧号 |
| | `apply_edit` | 多轨剪辑核心：支持按台词序号留删句、切气口、自动铺字幕、主轨与 32 轨画面/字幕/音轨增量补丁，并只对变动处回传核验拼图与排版警告 |
| **通用工具（Pi 内置）** | `bash` / `powershell` / `read` / `write` / `edit` | `read` 可直接读取；其余四项每次执行前需确认 |
| **按需 CLI（零常驻开销）** | `cutline import <video\|sound\|artwork> <path>` | 将 `work/` 生成的媒体导入当前工程 |
| | `cutline audio <analyze\|search\|collect\|synth\|audition>` | LUFS/起音测量、Openverse 免版税音乐检索收录、程序化音效合成与试混 |
| | `cutline cover <preview\|create\|bg>` | 中文封面构图预览、非破坏保存与 AI 底图生成 |
| | `cutline export <srt\|fcpxml>` | 导出 `.srt` 字幕或标准 FCPXML 1.10 多轨工程 |

---

### 本机操作确认

内嵌 Pi 的四个剪辑工具可以直接使用。每次执行 Shell 命令（包括通过 Shell 调用 `cutline`）、写入或编辑文件时，先检查对话卡片里的参数和运行目录，再选「拒绝」或「仅允许这次」。确认只对当前项目、当前轮次的这一次调用有效。等待超过 5 分钟、停止对话或 Pi 断开后，待处理请求失效。已经执行的命令可能留下文件。

这项确认不提供系统沙箱。读取文件无需确认，获准的命令使用当前用户的权限。内嵌 Pi 禁止自动加载其他扩展，依赖第三方扩展注册的模型可能不可见。若 Cutline 扩展未就绪，对话会在发送前停止。直连 Responses 仅提供四个剪辑工具。

## 快速开始

### 环境依赖

| 组件 | 要求 | 说明 |
|---|---|---|
| Rust | `1.89+` | 编译后端服务（Edition 2024） |
| Node.js | `22.19+` | 构建前端与运行 Pi 1.12.0 |
| **FFmpeg / FFprobe** | 任意现代版本 | **唯一必需的媒体引擎**（规范化、多轨渲染、取帧、混音与校验） |
| [Pi](https://github.com/earendil-works/pi)（推荐） | 已验证 `1.12.0` 的 RPC 接口 | 需要支持扩展工具和操作确认；未安装时可直连 Responses API |
| `faster-whisper`（可选） | `pip install faster-whisper` | 开启本机全离线高精度语音转写（未安装或缺少本地模型时返回结构化失败，不会自动回退云端或下载模型） |
| 中文字体 | 系统自带或 Noto CJK | macOS/Windows 开箱使用系统字体；Linux 安装 `fontconfig` + `fonts-noto-cjk` |

### 本地构建与启动

```sh
# 1. 构建前端资源
npm --prefix web ci
npm --prefix web run build

# 2. 启动桌面端（原生依赖见下方 Tauri 说明）
cargo run --manifest-path src-tauri/Cargo.toml --locked

# 或启动浏览器版（默认 http://127.0.0.1:8793）
cargo run --locked -- --open
```

- **离线剪辑 / 多轨操作 / 混音 / 封面 / FCPXML 导出**：无需配置任何模型或 API 密钥即可完整使用。
- **对话剪辑**：点输入框右下角的「配置模型」或模型名。已有模型时，点「管理连接」可再添加提供商。
- **前端热开发**：后端运行在 `8793` 时，可另开终端执行 `npm --prefix web run dev`。

### 在 Cutline 里登录

Linux 的浏览器授权与提供商密钥管理依赖本机 Pi。自行安装 AppImage 或 DEB 后，如尚未安装 Pi，可运行 `npm install -g @earendil-works/pi-coding-agent@1.12.0`，确保图形桌面能找到 `pi`，再启动 Cutline。也可设置 `CUTLINE_PI` 指向它。手剪、导出和外部插件均无需 Pi。

| 设置入口 | 账号和用量 |
|---|---|
| 使用 ChatGPT 登录 | 由 Pi 打开 OpenAI 授权页，使用账号可用的 ChatGPT 套餐。登录后选择模型和思考强度，点「保存」。 |
| 使用本机 ChatGPT | 复用 `codex login` 已连的 ChatGPT。Cutline 通过 Codex app-server 请求模型目录，每轮使用独立会话，仅开放查看项目、看帧、转写和剪辑四个工具。需要支持 `isolatedDynamicTools` 的 Codex（测试版本 0.180.0）。 |
| Google AI Ultra | 由 [Pi 官方运行时](https://ai.dev/connect)授权和执行，确认同意页为 Pi。Google 当前试点至 2027-01-09，限个人 Ultra 订户或付费家庭管理员，使用独立试点额度。Google 可能记录和审阅请求，请勿发送敏感素材。 |
| Anthropic、OpenRouter | 由 Pi 打开系统浏览器授权。账号资格和计费以服务方为准。 |
| 用 API 密钥连接其他提供商 | 支持 OpenAI、Gemini、DeepSeek、OpenCode Go、Kimi、MiniMax 等 15 个入口。按相应提供商规则结算。选择 OpenAI API 密钥前需先退出同一 Pi 配置的 ChatGPT 授权。封面生图使用单独的 Images API 设置。 |

Cutline 不导入 Codex 的令牌。Pi 登录和密钥会保存在 Pi 的配置目录（默认 `~/.pi/agent`，可用 `PI_CODING_AGENT_DIR` 隔离）。「退出」会移除对应的 Pi 凭据，共用该目录的 Pi 也受影响；环境变量与 `models.json` 中的配置需在原处管理。「恢复启动配置」清除 Cutline 的模型选择，保留账号。显示模型目录不能保证该账号有调用额度。

重启时 Cutline 会核对已保存的模型与 OpenAI 登录方式。如果原模型不可用，或 ChatGPT 登录变成了 API 密钥，需要重新选择并保存。显式指定 `CUTLINE_MODEL`、`CUTLINE_RESPONSES_URL` 或 `CUTLINE_RUNTIME` 时以启动参数为准。

### 常用环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `CUTLINE_RUNTIME` | 自动探测 | 强制指定运行时：`pi` 或 `responses` |
| `CUTLINE_PI` | `PATH` / `~/.pi/agent/bin/pi` | 指定 `pi` 可执行文件路径 |
| `CUTLINE_CODEX` | `PATH` / `~/.local/bin/codex` | 指定本机 Codex 可执行文件路径 |
| `CUTLINE_ENGINE` | `ffmpeg`（内置多轨） | 设为 `filmcraft` 可切换回外部 FilmCraft 后端（仅基础 V1/A1） |
| `CUTLINE_WHISPER_MODEL` | `small` | 本地 `faster-whisper` / `whisper-cli` 模型名或 `.bin` 权重路径 |
| `CUTLINE_PORT` | `8793` | 本机监听端口（桌面模式下自动分配随机端口） |
| `CUTLINE_DATA` | 浏览器版 `./data`，桌面版见下方平台目录 | 工程与素材数据目录 |
| `CUTLINE_MODEL` | Pi 默认 / `gpt-5.4-mini` | 覆盖启动默认模型（Pi 模式支持 `provider/model`） |
| `CUTLINE_RESPONSES_URL` | `https://api.openai.com/v1/responses` | 直连 Responses API URL（用于直连模式与生图；当前转写固定本地策略，不用于自动云端转写） |
| `OPENAI_API_KEY` | 无 | 直连模式 / AI 封面生图密钥；当前所有转写入口采用固定本地策略，不会因该密钥自动回退云端或下载模型（云端转写 opt-in 未接入） |
| `CUTLINE_IMAGE_MODEL` | `gpt-image-2.5-flare` | 封面 AI 底图生成模型 |
| `FFMPEG` / `FFPROBE` | `ffmpeg` / `ffprobe` | 自定义 FFmpeg / FFprobe 路径 |
| `CUTLINE_FONT_SANS` / `SERIF` / `MEDIUM` | 自动探测 | 自定义字幕与封面字体路径（`.ttc` 可附 `#索引`） |

---

## 跨平台桌面端（Tauri v2）

Cutline 在 [src-tauri/](src-tauri/) 提供统一的 **Tauri v2** 桌面应用，将 Rust 服务内嵌在单进程中，自动调用系统原生 WebView 与标准数据目录：

- **macOS**：`~/Library/Application Support/Cutline`（`.dmg` / `.app`）
- **Windows**：`%LOCALAPPDATA%\Cutline`（`.msi` / `.exe`）
- **Linux**：`~/.local/share/cutline`（`.deb` / `.AppImage`）

```sh
npm --prefix web ci
npm --prefix web run build
npx --yes @tauri-apps/cli@^2 build
```

> [!TIP]
> Linux 构建 Tauri 需先安装 `libwebkit2gtk-4.1-dev`、`libappindicator3-dev`、`librsvg2-dev`、`patchelf`、`libssl-dev`、`libxdo-dev`；也可直接从 [GitHub Actions](https://github.com/k0zino/Cutline/actions/workflows/ci.yml) 下载 Linux 核心、AppImage 和 DEB。功能扩展阶段自动构建只跑 Linux，发布前可在手动运行时勾选 `all_platforms`。

Linux 桌面播放器通过 WebKitGTK 使用 GStreamer。**AppImage** 随包提供播放插件；**`.deb` 和开发版** 使用系统插件。自行构建 AppImage 时也要先装齐插件，打包程序会从构建机收集它们：

- Debian / Ubuntu：`gstreamer1.0-plugins-base`、`gstreamer1.0-plugins-good`、`gstreamer1.0-plugins-bad`、`gstreamer1.0-libav`
- Arch Linux：`gst-plugins-base`、`gst-plugins-good`、`gst-plugins-bad`、`gst-libav`

若 `.deb` 或开发版能导入 MP4 却无法播放，安装上述插件后重启 Cutline。素材探测、转码和渲染仍需 `ffprobe`、`ffmpeg`。见[桌面复验](docs/VERIFY.md#vibe-cut-桌面复验)。

---

## 键盘快捷键

| 操作 | 快捷键（macOS 使用 `⌘` 代替 `Ctrl`） |
|---|---|
| 播放 / 暂停 | `Space` |
| 上一帧 / 下一帧（按住 `Shift` 跳 10 帧） | `←` / `→` |
| 标记入点 / 出点（包含当前帧） | `I` / `O` |
| 清除选区 | `Esc` |
| 撤销 / 重做版本 | `Ctrl + Z` / `Ctrl + Shift + Z` |
| 搜索并切换项目 | `Ctrl + K` |
| 切换项目侧栏 / 预览侧栏 | `Ctrl + B` / `Ctrl + Shift + B` |
| 查看快捷键面板 | `Ctrl + /` |

---

## 项目结构

```text
Cutline/
├── src/
│   ├── lib.rs             # 可复用服务启动库（CLI 与 Tauri 桌面端共用）
│   ├── main.rs            # 服务与本地按需子命令入口（--open / --desktop / import / audio / cover / export）
│   ├── cli.rs             # 低频工具本地 CLI 桥接（零常驻上下文开销）
│   ├── platform.rs        # Linux / macOS / Windows 路径、可执行文件与系统字体适配
│   ├── api.rs             # Axum HTTP API、SSE 事件流、台词转写、FCPXML 与内部工具桥接
│   ├── pi.rs              # Pi RPC 进程管理、JSONL 协议解析、模型切换与中止控制
│   ├── agent.rs           # 四个剪辑工具、CLI 内部处理器、切点核验与直连 Responses
│   ├── project.rs         # 多轨时间线 IR（Clip/Overlay/Caption/Canvas/Split/SetClip）
│   ├── render.rs          # 自研跨平台 FFmpeg 多轨渲染引擎（分块大工程）与 FCPXML 1.10 导出
│   ├── transcribe.rs      # 本机多后端语音转写（faster-whisper / whisper-cli / whisper；当前固定本地策略，不自动云端/下载模型）与缓存
│   ├── media.rs           # 探测与自动规范化导入、故事板拼接、快取帧与输出校验
│   ├── cover.rs & cover/  # 跨平台中文字体排版（封面 + 透明 RGBA 字幕 + 故事板帧号标签）
│   ├── audio.rs & audio/  # Openverse 检索、LUFS/起音分析、程序化合成、干声无损重混
│   ├── filmcraft.rs       # 可选 FilmCraft 后端（CUTLINE_ENGINE=filmcraft）
│   ├── store.rs           # 本地持久化、文件锁、通知广播与损坏工作区容错
│   └── time.rs / process.rs
├── src-tauri/             # Tauri v2 跨平台桌面端
├── extensions/            # 共享创作提示（conversation.md）、Pi 扩展（cutline.ts）与剪辑工作流
├── integrations/          # Codex / DSH / Claude Code / Qoder / WorkBuddy / OpenCode 宿主插件与共享 Skill
├── web/                   # React 19 + TypeScript + Vite 前端（多轨时间线、台词、声音、封面）
├── .github/workflows/     # 默认 Linux 自动测试、多轨验收与 Tauri 打包
└── scripts/
    ├── verify_studio.py   # 零 FilmCraft 多轨工作室全链路验收（旋转/MKV规范化/故事板/ASR/9:16/V2/字幕/FCPXML）
    ├── verify_pi.py       # 嵌入式 Pi RPC + bash + import_media + 自动核验图 + SSE + abort 验收
    └── verify.py          # 可选 FilmCraft 后端兼容回归验收
```

---

## 测试与验收

```sh
npm --prefix web run build
cargo check --locked
cargo test --locked -- --test-threads=1
cargo build --locked

# 1. 原生多轨工作室与字幕验收（转写使用本地模拟进程）
python3 scripts/verify_studio.py
python3 scripts/verify_captions.py

# 2. 模拟 Pi RPC；若有 Pi，再用实际 Pi 和本机模拟模型测试操作确认
python3 scripts/verify_pi.py
python3 scripts/verify_accounts.py  # Linux：账号与本机 Codex 模拟服务

# 3. 可选 FilmCraft 后端回归验收（需安装 filmcraft-cli）
python3 scripts/verify.py
```

桌面复验步骤与各脚本的覆盖范围见[开发验证说明](docs/VERIFY.md)。

---

## License

[MIT](LICENSE)
