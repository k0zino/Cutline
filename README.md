<div align="center">

<img src="desktop/linux/Cutline.svg" width="88" height="88" alt="Cutline Logo" />

# Cutline

**本地优先、对话驱动的视频剪辑 Agent Harness**

把通用编码 Agent（[Pi](https://github.com/earendil-works/pi)）的开放能力，与帧级精确时间线、FilmCraft 渲染引擎、无损干声混音和中文封面排版结合在一起。

[![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Node.js 22.12+](https://img.shields.io/badge/Node.js-22.12%2B-339933?logo=node.js&logoColor=white)](https://nodejs.org/)
[![Platforms](https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux-0078D4)](#跨平台桌面端tauri-v2)
[![CI](https://github.com/k0zino/Cutline/actions/workflows/ci.yml/badge.svg)](https://github.com/k0zino/Cutline/actions/workflows/ci.yml)
[![Powered by Pi](https://img.shields.io/badge/Agent-Pi%20RPC%20%2B%20Extension-18181a)](https://github.com/earendil-works/pi)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

[快速开始](#快速开始) · [架构设计](#架构设计) · [核心能力](#核心能力) · [工具清单](#agent-工具清单) · [跨平台桌面端](#跨平台桌面端tauri-v2) · [验收测试](#测试与验收)

</div>

---

## 为什么做 Cutline？

单纯用 CLI 编码 Agent 剪视频，缺少可视时间线、帧级预览、版本对比与一键撤销；而封闭的剪辑工具只能调用写死的几个接口，遇到“听懂口播删错句”“给长素材拼故事板扫片”“降噪/配音后再剪辑”就束手无策。

**Cutline 选择把两者合二为一**：

- **通用能力完全放开**：默认内嵌本机 [Pi](https://github.com/earendil-works/pi)（`--mode rpc`），保留 `bash` / `read` / `write` / `edit` 等完整编码与终端能力，每项目独立持久化会话与 `work/` 草稿区。AI 可以自由调用本机 `whisper` 转写对白、用 `ffmpeg` 生成带帧号的故事板网格、用 Python 处理音视频，并通过 `import_media` 把产物直接收进工程。
- **剪辑约束由引擎兜底**：时间线操作、帧级换算、FilmCraft 原生工程组装、H.264/AAC 校验、干声无损重混、封面排版全部通过 Cutline 专用工具与本地 Rust 服务执行，手动操作与 AI 对话始终共享同一份不可变版本树。

---

## 架构设计

```mermaid
flowchart LR
  UI["Web UI / Tauri v2 三端桌面窗口<br/>macOS · Windows · Linux"] <-->|"HTTP + SSE 实时流"| API["Cutline Rust 服务<br/>Axum · 本地 127.0.0.1"]
  API <-->|"JSONL 双向 RPC"| Pi["Pi 子进程（每项目独立会话）<br/>pi --mode rpc"]
  Pi --> General["通用工具<br/>bash / powershell · read · write · edit"]
  Pi --> Ext["Cutline Pi 扩展<br/>12 个剪辑专用工具 + Skill"]
  General --> Work["项目 work/ 与本机生态<br/>whisper · ffmpeg · python ..."]
  Ext -->|"内部校验回调"| API
  API --> Engine["精确帧时钟 → FilmCraft 渲染<br/>FFmpeg 混音/校验 → 版本发布"]
```

- **全平台原生体验**：核心 Rust 服务、Pi 集成、封面中文字体探测和外部引擎查找均原生支持 **macOS / Windows / Linux**；桌面端基于 **Tauri v2** 将 Rust 后端进程内嵌进原生窗口（WKWebView / WebView2 / WebKitGTK），同时支持直接浏览器打开（`--open`）。
- **默认运行时（Pi）**：自动探测本机 `pi`（`CUTLINE_PI` → `PATH` → Homebrew / npm / `~/.pi/agent/bin`），直接复用你在 Pi 中已登录的 15+ 家模型厂商、思考强度设置与扩展生态，界面「模型设置」可一键按厂商切换模型。
- **直连回退（Responses API）**：未安装 Pi，或显式设置 `CUTLINE_RUNTIME=responses` / `CUTLINE_RESPONSES_URL` 时，自动切换为直连 OpenAI Responses API 模式（兼容无外网离线验收）。

---

## 核心能力

### 1. 人机共编的精确时间线
- **帧级精确时钟**：内部采用 `254,016,000,000 ticks/s` 整帧换算（兼容 24/25/30/60/120 及 23.976/29.97/59.94 NTSC 帧率），起点包含、终点不包含。
- **选区引用直达对话**：在原片或任意成片版本上拖选或按 `I` / `O` 标出区间，既可直接点击「添加到时间线」「删除选区」「仅保留选区」，也可一键附带精确 `asset_id` / `revision_id` / `clip_id` 引用发给 AI 精细修改。
- **不可变版本与对比**：每次剪辑或混音均产出经过完整解码校验的独立 MP4 版本；支持同时间位置「对比上一版」、随时「以此版继续」分叉、撤销/重做与一键导出 MP4。
- **缩略图与波形**：自动切分镜头边界、懒生成缩略图条与音频波形缓存；对话区成片卡片支持鼠标横移快速预览帧（Hover Skim）。

### 2. 声音设计与无损干声重混
- **多来源声音库**：
  - 本地导入 MP3 / M4A / AAC / WAV / OGG / FLAC（统一转为 48 kHz 立体声 FLAC）；
  - 内置 [Openverse](https://openverse.org/) 检索（默认 CC0，可选含 CC BY，并自动生成「来源与署名」文本下载）；
  - 程序化声音合成（`synthesize_audio`）：最多 64 层、30 秒扫频振荡器（正弦/三角波）与滤波噪声叠加；
  - `bash` 生成任意音频（TTS、降噪干声等）后通过 `import_media` 导入。
- **信号分析与局部试混**：`analyze_audio` 测量 LUFS、真峰值、10 ms 能量峰值、起音点与安静区间；`audition_mix` 在不发布新版本的前提下试混并复测关键切点窗口。
- **干声保护与切点跟随**：所有混音均基于未处理的原始干声 `original.m4a` 重做，支持原声增益、配乐自动避让原声（Sidechain Ducking）和 `mix: {"cues":[]}` 一键恢复原声；音效支持 `sync_ms` 同步点，后续裁切画面时音效自动跟随对应画面帧移动，纯调音时视频流零重编码直接复制。

### 3. 可编辑中文封面工作室
- **灵活底图来源**：从原片任意帧、历史成片帧、本地图片（JPG/PNG）或按需调用 Images API 生成无字底图，支持缩放与自由拖拽取景。
- **原生中文字体排版**：基于 `ab_glyph` 跨平台自动加载系统 CJK 字体（macOS 优先苹方/冬青黑/宋体，Windows 优先微软雅黑/等线/宋体，Linux 通过 Fontconfig 加载 Noto CJK SC，亦支持 `CUTLINE_FONT_SANS` / `CUTLINE_FONT_SERIF` / `CUTLINE_FONT_MEDIUM` 手动指定），支持双行标题、副标题、九宫格对齐、白/奶油/黑三色字墨、智能局部渐变压暗对比以及 `16:9`、`3:4`、`1:1`、`9:16` 四种画幅。
- **非破坏式保存**：保存的封面独立记录底图引用与排版参数（不压平像素），可随时回溯改字或切换画幅，最新封面自动作为项目缩略图。

---

## Agent 工具清单

在 Pi 模式下，模型同时拥有通用工具与 Cutline 专用扩展工具：

| 类别 | 工具名 | 作用 |
|---|---|---|
| **通用能力（Pi 内置）** | `bash` / `powershell` / `read` / `write` / `edit` | 跨平台终端命令执行与文件读写（如 `whisper` 语音转写、`ffmpeg` 故事板扫片、Python 脚本处理） |
| **工程与素材** | `inspect_project` | 获取时间线、片段 ID、素材/版本/声音及本地真实文件路径 |
| | `look_at_frames` | 按工程帧时钟一次提取最多 8 张精确帧 JPEG 直接传入模型视觉 |
| | `import_media` | 将 `bash` 在 `work/` 中生成的视频、音频或图片校验并导入工程 |
| **剪辑与混音** | `apply_edit` | 批量执行追加、裁首尾、移动、删除、范围裁剪及完整混音，渲染并校验发布新版本 |
| | `analyze_audio` | 测量原片、成片、干声、项目声音或候选音频的 LUFS、真峰值、起音点与安静区间 |
| | `audition_mix` | 在干声上试混并测量整版或局部时间窗，不污染版本历史 |
| **声音获取** | `search_audio` / `collect_audio` | 在 Openverse 搜索并收录 CC0 / CC BY 音乐与音效 |
| | `synthesize_audio` | 叠加多音层振荡器与滤波噪声，程序化合成音效 |
| **封面设计** | `preview_cover` / `create_cover` | 预览构图（返回视觉图）与保存可编辑封面 JPG |
| | `generate_background` | 仅在用户明确要求 AI 生图时调用 Images API 生成无字底图 |

> [!NOTE]
> 在对话面板中可以展开查看每次工具调用（含 `bash` 执行的命令与实时输出尾部），并随时点击停止按钮中止当前推理、Shell 命令或渲染任务。

---

## 快速开始

### 环境依赖

| 组件 | 要求 | 说明 |
|---|---|---|
| Rust | `1.89+` | 编译后端服务（Edition 2024） |
| Node.js | `22.12+` | 构建前端界面与运行内嵌 Pi |
| FFmpeg / FFprobe | 任意现代版本 | 视频探测、取帧、波形、混音与解码校验 |
| [FilmCraft CLI](https://github.com/storytold/filmcraft/releases) | `filmcraft-cli` / `filmcraft.cli` | 帧级时间线组装与 H.264 渲染 |
| [Pi](https://github.com/earendil-works/pi)（推荐） | `1.5+` | 默认 Agent 运行时（可选；未安装时可回退 Responses API） |
| 中文字体 | 系统自带或 Noto CJK | macOS/Windows 开箱使用系统字体；Linux 安装 `fontconfig` + `fonts-noto-cjk` |

### 本地构建与启动

```sh
# 1. 构建前端资源
npm --prefix web ci
npm --prefix web run build

# 2. 启动本机服务（--open 会自动打开系统默认浏览器，默认监听 http://127.0.0.1:8793）
cargo run --locked -- --open
```

在浏览器打开 **<http://127.0.0.1:8793>** 即可开始使用：
- **手动剪辑、混音与本地封面**：无需任何模型或 API 密钥即可完整使用。
- **Pi 对话模式**：若本机已安装并登录 `pi`，启动后自动就绪；点击左下角模型名可切换模型与思考强度。
- **前端热开发**：后端运行在 `8793` 时，可另开终端运行 `npm --prefix web run dev`（已配置 `/api` 代理）。

### 常用环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `CUTLINE_RUNTIME` | 自动探测 | 强制指定运行时：`pi` 或 `responses` |
| `CUTLINE_PI` | `PATH` / `~/.pi/agent/bin/pi` | 指定 `pi` 可执行文件路径 |
| `FILMCRAFT_CLI` | `filmcraft-cli` / `filmcraft.cli` | 指定 FilmCraft CLI 绝对路径 |
| `CUTLINE_PORT` | `8793` | 本机监听端口（桌面模式下自动分配随机端口） |
| `CUTLINE_DATA` | `./data` | 工程与素材数据目录 |
| `CUTLINE_MODEL` | Pi 当前默认 / `gpt-5.4-mini` | 覆盖启动默认模型（Pi 模式支持 `provider/model`） |
| `CUTLINE_RESPONSES_URL` | `https://api.openai.com/v1/responses` | 直连模式完整 Responses API URL（同时作为生图接口前缀） |
| `OPENAI_API_KEY` | 无 | 直连 Responses API / 封面 AI 生图密钥 |
| `CUTLINE_IMAGE_MODEL` | `gpt-image-2.5-flare` | 封面 AI 底图生成模型 |
| `FFMPEG` / `FFPROBE` | `ffmpeg` / `ffprobe` | 自定义 FFmpeg / FFprobe 路径 |
| `CUTLINE_FONT_SANS` / `SERIF` / `MEDIUM` | 自动探测 | 自定义封面字体文件路径（`.ttc` 可附 `#索引`） |

---

## 跨平台桌面端（Tauri v2）

Cutline 在 [src-tauri/](src-tauri/) 提供统一的 **Tauri v2** 桌面应用，将 Rust 后端直接内嵌在单进程内，自动使用各平台系统原生 WebView（macOS WKWebView / Windows WebView2 / Linux WebKitGTK）和标准数据目录：

- **macOS**：`~/Library/Application Support/Cutline`（产出 `.dmg` / `.app`）
- **Windows**：`%LOCALAPPDATA%\Cutline`（产出 `.msi` / `.exe` NSIS 安装包）
- **Linux**：`~/.local/share/cutline`（产出 `.deb` / `.AppImage`）

### 本地打包桌面端

```sh
npm --prefix web ci
npm --prefix web run build
npx --yes @tauri-apps/cli@^2 build
```

> [!TIP]
> Linux 编译 Tauri 桌面端需要先安装 `libwebkit2gtk-4.1-dev`、`libappindicator3-dev`、`librsvg2-dev`、`patchelf`、`libssl-dev`、`libxdo-dev`。也可直接从 [GitHub Actions](https://github.com/k0zino/Cutline/actions/workflows/ci.yml) 下载三端自动构建产物。

<details>
<summary>备选：Linux 轻量 GNOME 桌面壳（GTK 4 + WebKitGTK 6.0）</summary>

如果不想安装 Tauri 构建依赖，Linux / GNOME 用户仍可使用原有的轻量 Python/GTK4 壳：

```sh
npm --prefix web run build
cargo build --release --locked
/usr/bin/python3 scripts/install_linux.py
gtk-launch local.cutline.Cutline
```

</details>

---

## 键盘快捷键

| 操作 | 快捷键（macOS 使用 `⌘` 代替 `Ctrl`） |
|---|---|
| 播放 / 暂停 | `Space` |
| 上一帧 / 下一帧 | `←` / `→` |
| 前后移动 10 帧 | `Shift + ←` / `→` |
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
│   ├── lib.rs             # 可复用服务启动库（供 CLI 与 Tauri 桌面端共用）
│   ├── main.rs            # CLI 启动入口（支持 --open / --desktop）
│   ├── platform.rs        # Linux / macOS / Windows 路径、二进制与字体目录适配
│   ├── api.rs             # Axum 路由、安全中间件、SSE 事件流、内部工具桥接
│   ├── pi.rs              # Pi RPC 进程管理、JSONL 协议解析、模型探测与中止控制
│   ├── agent.rs           # 剪辑工具实现（含 import_media）与直连 Responses 回退
│   ├── project.rs         # 工程状态、时间线编排（plan/cut_range）与版本模型
│   ├── store.rs           # 本地持久化、文件锁、通知广播与损坏项目容错
│   ├── media.rs           # FFprobe 探测、镜头切点、样帧/缩略图与导出校验
│   ├── filmcraft.rs       # FilmCraft 原生工程组装、回读验证与 H.264 导出
│   ├── audio.rs & audio/  # Openverse 检索、LUFS/峰值分析、程序化合成、干声重混
│   ├── cover.rs & cover/  # 底图缓存、构图裁切与跨平台中文字体排版渲染
│   ├── time.rs            # 整帧 / tick 精确时间换算
│   └── process.rs         # 有界子进程执行
├── src-tauri/             # Tauri v2 跨平台桌面端（macOS / Windows / Linux 单进程内嵌后端）
├── extensions/
│   ├── cutline.ts         # 内嵌 Pi 扩展（注册 12 个 Cutline 专用工具）
│   ├── prompt.md          # 追加到 Pi 的剪辑工作区规则与约定
│   └── SKILL.md           # 对白转写剪辑、故事板扫片与素材预处理工作流
├── web/                   # React 19 + TypeScript + Vite 前端（内嵌进 Rust 二进制）
├── desktop/linux/         # 可选的轻量 Linux GNOME (GTK 4 + WebKitGTK 6.0) 桌面壳
├── .github/workflows/     # GitHub Actions 三端自动测试与 Tauri 桌面打包流水线
└── scripts/
    ├── install_linux.py   # GNOME 应用网格安装脚本
    ├── verify.py          # 离线端到端验收（直连 Responses + 真实 FilmCraft/FFmpeg）
    └── verify_pi.py       # Pi RPC 端到端验收（bash + import_media + SSE + abort）
```

每个工程在磁盘上的目录布局：

```text
data/projects/<project-uuid>/
├── project.json           # 工程元数据、剪辑版本、对话记录与封面/声音索引
├── media/                 # 原始视频与海报图
├── sounds/                # 48 kHz 双声道 FLAC 声音素材
├── artwork/ & covers/     # 封面底图与渲染出的 JPG 封面
├── revisions/<rev-uuid>/  # timeline.fcproj、校验过的 preview.mp4、干声 original.m4a
├── work/                  # Pi 的工作目录（转写稿、故事板、脚本与中间文件）
└── pi-sessions/           # Pi 持久化的 JSONL 会话日志
```

---

## 测试与验收

```sh
cargo check --locked
cargo test --locked
cargo build --locked

# 离线全功能验收（本机模拟 Responses + Images API，运行真实 FilmCraft / FFmpeg）
python3 scripts/verify.py

# Pi RPC 集成验收（验证 RPC 桥接、bash 生成音频 + import_media + look_at_frames + apply_edit、SSE、abort、缓存头与损坏容错）
python3 scripts/verify_pi.py
```

---

## 参考与致谢

- 底层通用 Agent 引擎：[Pi](https://github.com/earendil-works/pi)
- 底层剪辑与渲染引擎：[FilmCraft CLI](https://github.com/storytold/filmcraft/releases)
- 时间换算、取帧与引擎验证参考 MIT 许可的 CutBot（来源提交 `a86a7274a6d366ac9a6d423bfdece6c78b781f83`）
- 选区引用交互参考 [OpenCode](https://github.com/anomalyco/opencode)，素材与轨道时间模型参考 [OpenTimelineIO](https://github.com/AcademySoftwareFoundation/OpenTimelineIO)

## License

[MIT](LICENSE)
