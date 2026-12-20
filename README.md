<div align="center">

<img src="desktop/linux/Cutline.svg" width="88" height="88" alt="Cutline Logo" />

# Cutline

**AI-Native、非破坏式多轨视频剪辑 Harness**

把 [Pi](https://github.com/earendil-works/pi) 的极简开放哲学（完整终端与代码能力）与面向视频剪辑设计的感知闭环、帧级多轨渲染引擎和可视化人工精修台结合在一起。

[![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Node.js 22.12+](https://img.shields.io/badge/Node.js-22.12%2B-339933?logo=node.js&logoColor=white)](https://nodejs.org/)
[![Platforms](https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux-0078D4)](#跨平台桌面端tauri-v2)
[![CI](https://github.com/k0zino/Cutline/actions/workflows/ci.yml/badge.svg)](https://github.com/k0zino/Cutline/actions/workflows/ci.yml)
[![Powered by Pi](https://img.shields.io/badge/Agent-Pi%20RPC%20%2B%20Extension-18181a)](https://github.com/earendil-works/pi)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

[为什么比通用编码 Agent 更好用](#为什么比直接用-codex--cli-剪视频更好用) · [架构设计](#架构设计) · [核心能力](#核心能力) · [工具清单](#agent-工具清单) · [快速开始](#快速开始) · [跨平台桌面端](#跨平台桌面端tauri-v2)

</div>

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
| **自由扩展能力** | 全开放 Shell | **同样全开放**（内嵌 Pi 保留 `bash` / `powershell` / `read` / `write` / `edit` + `cutline import`） |
| **专业交接** | 只有最终 MP4 | 一键导出 **MP4** + **SRT 字幕** + **标准 FCPXML 1.10**（含多轨道、字幕样式与音轨，直接拖进 DaVinci Resolve / Final Cut Pro / Premiere） |

---

## 架构设计

```mermaid
flowchart LR
  UI["Web UI / Tauri v2 跨平台桌面端<br/>多轨时间线 · 台词面板 · 声音/封面台"] <-->|"HTTP + SSE 实时流"| API["Cutline Rust 服务<br/>Axum · 本地 127.0.0.1"]
  API <-->|"JSONL 双向 RPC"| Pi["Pi 子进程（每项目独立会话）<br/>pi --mode rpc"]
  Pi --> General["开放通用工具<br/>bash / powershell · read · write · edit"]
  Pi --> Ext["Cutline 极简扩展<br/>4 个核心工具 + cutline CLI + Skill"]
  General --> Work["项目 work/ 自由生态<br/>python · tts · 降噪 · 自定义特效"]
  Ext -->|"内部校验回调"| API
  API --> Engine["多轨 IR → 自研 FFmpeg 多轨渲染引擎<br/>自动切点核验 · 干声混音 · FCPXML 1.10"]
```

- **零外部剪辑软件依赖**：内置纯 Rust + FFmpeg 原生多轨渲染引擎，**只需本机有 `ffmpeg` / `ffprobe` 即可开箱渲染**（旧版 `filmcraft-cli` 降级为可选后端，设置 `CUTLINE_ENGINE=filmcraft` 可切换）。
- **零 `libass` / `libfreetype` 依赖**：中文与英文动态字幕、关键词高亮、底部描边胶囊由内置 `ab_glyph` 直接渲染为精确透明 RGBA 图层叠画，macOS / Windows / Linux 三端视觉完全一致。
- **全平台原生体验**：核心服务与 **Tauri v2** 桌面端原生支持 **macOS / Windows / Linux**，单进程内嵌，支持桌面原生窗口与浏览器（`--open`）双模式。
- **双运行时**：默认自动探测本机 `pi`（复用 15+ 家模型厂商、思考强度与登录态）；未安装 Pi 或指定 `CUTLINE_RUNTIME=responses` 时平滑回退直连 OpenAI Responses API。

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
- **故事板扫片（`view_storyboard`）**：一次拉出覆盖任意时间段的多宫格缩略图，并在每格烧录精确 `f{帧号} MM:SS.s` 标签，单张图看清整段素材节奏，省下数倍 Token。
- **帧精确语音转写（`transcribe_audio` + 「台词」面板）**：
  - 自动探测本机离线引擎（优先 Python `faster-whisper` → `whisper-cli` → `whisper`），未安装时平滑回退云端 `/v1/audio/transcriptions`；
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

## Agent 工具设计（Pi 极简哲学）

为将每轮对话的常驻上下文开销压到最低，Cutline 只向模型常驻暴露 **4 个高频核心剪辑工具**（全部支持 `a1`/`c1`/`ov1`/`cap1`/`s1` 短代号与紧凑文本返回），把封面、声音检索/合成、信号测量与导出全部下沉为按需调用的本地 `cutline` 子命令：

| 类别 | 入口 | 作用 |
|---|---|---|
| **常驻核心（4 个）** | `inspect_project` | 读取紧凑工程摘要（素材、多轨结构、缓存转写句数） |
| | `view_frames` | 统一视觉工具：不传 `frames` 生成带帧号故事板接触表；传 `frames` 查看单帧细节 |
| | `transcribe_audio` | 离线/云端语音转写，默认返回极省 Token 的 `#序号 [f入..出] 台词` 列表，按需查词级帧号 |
| | `apply_edit` | 多轨剪辑核心：支持按台词序号留删句、切气口、自动铺字幕、主轨与 32 轨画面/字幕/音轨增量补丁，并只对变动处回传核验拼图与排版警告 |
| **开放通用（Pi 内置）** | `bash` / `powershell` / `read` / `write` / `edit` | 跨平台终端执行与代码/文件操作 |
| **按需 CLI（零常驻开销）** | `cutline import <video\|sound\|artwork> <path>` | 将 `work/` 生成的媒体导入当前工程 |
| | `cutline audio <analyze\|search\|collect\|synth\|audition>` | LUFS/起音测量、Openverse 免版税音乐检索收录、程序化音效合成与试混 |
| | `cutline cover <preview\|create\|bg>` | 中文封面构图预览、非破坏保存与 AI 底图生成 |
| | `cutline export <srt\|fcpxml>` | 导出 `.srt` 字幕或标准 FCPXML 1.10 多轨工程 |

---

## 快速开始

### 环境依赖

| 组件 | 要求 | 说明 |
|---|---|---|
| Rust | `1.89+` | 编译后端服务（Edition 2024） |
| Node.js | `22.12+` | 构建前端与运行内嵌 Pi |
| **FFmpeg / FFprobe** | 任意现代版本 | **唯一必需的媒体引擎**（规范化、多轨渲染、取帧、混音与校验） |
| [Pi](https://github.com/earendil-works/pi)（推荐） | `1.5+` | 默认 Agent 运行时（未安装时可回退 Responses API） |
| `faster-whisper`（可选） | `pip install faster-whisper` | 开启全离线高精度语音转写（未安装时自动回退 `whisper-cli` / 云端 API） |
| 中文字体 | 系统自带或 Noto CJK | macOS/Windows 开箱使用系统字体；Linux 安装 `fontconfig` + `fonts-noto-cjk` |

### 本地构建与启动

```sh
# 1. 构建前端资源
npm --prefix web ci
npm --prefix web run build

# 2. 启动本机服务（--open 自动打开浏览器，默认 http://127.0.0.1:8793）
cargo run --locked -- --open
```

- **离线剪辑 / 多轨操作 / 混音 / 封面 / FCPXML 导出**：无需配置任何模型或 API 密钥即可完整使用。
- **Pi 对话模式**：本机已登录 `pi` 时启动即就绪；左下角「模型设置」可一键切换厂商、模型与思考强度。
- **前端热开发**：后端运行在 `8793` 时，可另开终端执行 `npm --prefix web run dev`。

### 常用环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `CUTLINE_RUNTIME` | 自动探测 | 强制指定运行时：`pi` 或 `responses` |
| `CUTLINE_PI` | `PATH` / `~/.pi/agent/bin/pi` | 指定 `pi` 可执行文件路径 |
| `CUTLINE_ENGINE` | `ffmpeg`（内置多轨） | 设为 `filmcraft` 可切换回外部 FilmCraft 后端（仅基础 V1/A1） |
| `CUTLINE_WHISPER_MODEL` | `small` | 本地 `faster-whisper` / `whisper-cli` 模型名或 `.bin` 权重路径 |
| `CUTLINE_PORT` | `8793` | 本机监听端口（桌面模式下自动分配随机端口） |
| `CUTLINE_DATA` | `./data` | 工程与素材数据目录 |
| `CUTLINE_MODEL` | Pi 默认 / `gpt-5.4-mini` | 覆盖启动默认模型（Pi 模式支持 `provider/model`） |
| `CUTLINE_RESPONSES_URL` | `https://api.openai.com/v1/responses` | 直连 Responses API URL（兼作生图与云端语音转写前缀） |
| `OPENAI_API_KEY` | 无 | 直连模式 / AI 封面生图 / 云端语音转写密钥 |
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
> Linux 构建 Tauri 需先安装 `libwebkit2gtk-4.1-dev`、`libappindicator3-dev`、`librsvg2-dev`、`patchelf`、`libssl-dev`、`libxdo-dev`；也可直接从 [GitHub Actions](https://github.com/k0zino/Cutline/actions/workflows/ci.yml) 下载三端构建产物。

---

## 键盘快捷键

| 操作 | 快捷键（macOS 使用 `⌘` 代替 `Ctrl`） |
|---|---|
| 播放 / 暂停 | `Space` |
| 上一帧 / 下一帧（按住 `Shift` 跳 10 帧） | `←` / `→` |
| 标记入点 / 出点（包含当前帧） | `I` / `O` |
| 清除选区 | `Esc` |
| 撤销 / 重做版本 | `Ctrl + Z` / `Ctrl + Shift + Z` |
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
│   ├── agent.rs           # 14 个剪辑原语、自动切点核验与直连 Responses 回退
│   ├── project.rs         # 多轨时间线 IR（Clip/Overlay/Caption/Canvas/Split/SetClip）
│   ├── render.rs          # 自研跨平台 FFmpeg 多轨渲染引擎（分块大工程）与 FCPXML 1.10 导出
│   ├── transcribe.rs      # 多后端语音转写（faster-whisper / whisper-cli / whisper / 云端）与缓存
│   ├── media.rs           # 探测与自动规范化导入、故事板拼接、快取帧与输出校验
│   ├── cover.rs & cover/  # 跨平台中文字体排版（封面 + 透明 RGBA 字幕 + 故事板帧号标签）
│   ├── audio.rs & audio/  # Openverse 检索、LUFS/起音分析、程序化合成、干声无损重混
│   ├── filmcraft.rs       # 可选 FilmCraft 后端（CUTLINE_ENGINE=filmcraft）
│   ├── store.rs           # 本地持久化、文件锁、通知广播与损坏工作区容错
│   └── time.rs / process.rs
├── src-tauri/             # Tauri v2 跨平台桌面端
├── extensions/            # 内嵌 Pi 扩展（cutline.ts）、规则（prompt.md）与剪辑工作流（SKILL.md）
├── web/                   # React 19 + TypeScript + Vite 前端（多轨时间线、台词、声音、封面）
├── .github/workflows/     # GitHub Actions 三端自动测试、多轨 E2E 验收与 Tauri 打包
└── scripts/
    ├── verify_studio.py   # 零 FilmCraft 多轨工作室全链路验收（旋转/MKV规范化/故事板/ASR/9:16/V2/字幕/FCPXML）
    ├── verify_pi.py       # 嵌入式 Pi RPC + bash + import_media + 自动核验图 + SSE + abort 验收
    └── verify.py          # 可选 FilmCraft 后端兼容回归验收
```

---

## 测试与验收

```sh
cargo check --locked
cargo test --locked
cargo build --locked

# 1. 零 FilmCraft 多轨工作室全链路验收
python3 scripts/verify_studio.py

# 2. 嵌入式 Pi RPC + 开放 bash + import_media + 自动核验图验收
python3 scripts/verify_pi.py

# 3. 可选 FilmCraft 后端回归验收（需安装 filmcraft-cli）
python3 scripts/verify.py
```

---

## License

[MIT](LICENSE)
