# Cutline

一个以对话为主的本机视频剪辑 agent harness。把素材拖进来，在预览里标出一段画面，告诉 AI 怎么剪、怎么配声音、封面突出什么。手动操作和对话共用同一份工程。视频和混音可以回看、对比或导出 MP4，封面单独保存为可编辑的设计并导出 JPG。

## 启动

需要 Rust 1.89+、Node.js 22.12+、FFmpeg / FFprobe 和 [FilmCraft CLI](https://github.com/storytold/filmcraft/releases)。中文封面排版使用 Fontconfig 和 Noto Sans / Serif CJK SC 字体（Ubuntu：`fontconfig`、`fonts-noto-cjk`、`fonts-noto-cjk-extra`）。

默认优先内嵌本机 [Pi](https://github.com/earendil-works/pi)（`pi --mode rpc`），复用 Pi 的多厂商模型配置、完整会话持久化与通用编码工具（`read` / `write` / `edit` / `bash`），并通过内嵌扩展加载 Cutline 剪辑专用工具（`apply_edit`、`look_at_frames`、`import_media` 等）。未安装 Pi 或显式设置 `CUTLINE_RUNTIME=responses` / `CUTLINE_RESPONSES_URL` 时，回退为直连 Responses API（默认 `gpt-5.4-mini`）。

```sh
npm --prefix web ci
npm --prefix web run build
cargo run --locked
```

打开 <http://127.0.0.1:8793>。手动剪辑不需要模型。Pi 模式下直接复用本机 `pi` 已登录的模型与扩展，可在「模型设置」里切换模型与思考强度；直连 Responses 模式下点击输入框左下的「配置模型」填写模型 ID 和 API 密钥。也可以通过 `CUTLINE_RUNTIME`（`pi` / `responses`）、`CUTLINE_PI`、`OPENAI_API_KEY`、`CUTLINE_MODEL`、`CUTLINE_RESPONSES_URL` 覆盖启动配置。

CLI 默认为 `filmcraft-cli` 或 `filmcraft.cli`；不在 `PATH` 时可设置 `FILMCRAFT_CLI` 为它的绝对路径。`FFMPEG`、`FFPROBE`、`CUTLINE_PORT` 和 `CUTLINE_DATA` 也可覆盖，默认数据目录是当前目录的 `data/`。

## 安装到 GNOME 应用网格

桌面窗口使用系统 Python 3、PyGObject、GTK 4、libadwaita 和 WebKitGTK 6.0。Ubuntu 还需要 GStreamer 的 H.264、AAC 和 FLAC 解码器。完成上面的 Web 构建后运行：

```sh
cargo build --release --locked
/usr/bin/python3 scripts/install_linux.py
gtk-launch local.cutline.Cutline
```

安装程序会从 `FILMCRAFT_CLI`、`PATH` 或当前用户的 FilmCraft Flatpak 中找到剪辑引擎。应用安装在 `~/.local/opt/Cutline`，工程默认保存在 `~/.local/share/cutline/projects`。从应用网格搜索 **Cutline** 即可打开；窗口自动启动和关闭本地服务。更新时重新构建并运行安装脚本，重新打开应用即可。

## 工作区

导入视频后，对话和预览并排显示，左侧项目列表收成图标栏。点文件夹或按 `Ctrl+B` 展开列表，可按项目名搜索。点击顶部项目名可改名；拖动侧栏分界线调整宽度，双击恢复默认。文字草稿按项目保存在当前浏览器标签页。外观默认跟随系统，点击左上角 Cutline 图标可切换。

在右侧切换「预览」「素材」「版本」时，每段视频会记住上次暂停的位置。按 `Ctrl+Shift+B` 收起或打开预览。收起后，如果对话区足够宽，回复中的成片会显示为大图；横移鼠标快速查看画面，点一下从该帧播放。

## 直接剪辑

1. 导入视频，在「素材」里打开原片。点缩略图选中整个镜头，或拖出范围。点时间尺定位，左、右方向键逐帧移动，按住 Shift 每次移动 10 帧。
2. 按 `I` 标记第一帧，`O` 标记最后一帧（包含当前帧）。拖动选区两端可单独调整入点和出点；用 `Tab` 聚焦把手后，按左右方向键可微调一帧。可先播放选区，再点「添加选区到时间线」。不选范围时添加整个素材。
3. 在成片上选中一段，点「删除选区」自动合拢前后画面，或点「仅保留选区」。范围可以落在片段中间，也可以跨越多个片段。每次操作生成新版本，原声随画面同步裁剪。

空格播放或暂停，`Esc` 清除选区，`Ctrl+Z` 撤销，`Ctrl+Shift+Z` 重做。点击左下角键盘图标查看快捷键。macOS 使用 `⌘` 代替 `Ctrl`。

## 对话剪两版

1. 导入至少 3 秒的视频，发送「把第一个素材的前 3 秒放两遍，保留原声」。
2. 等第 1 版出现，在右侧时间线点第二段，或从「片段列表」选中它。确认输入框显示第 1 版的片段 2。
3. 发送「把这里的结尾剪短 12 帧」。新版本会定位到改动前，点回复中的播放按钮可从切点前回看。用「对比上一版」在相同时间位置切换，或用顶部「撤销」回上版。点「导出」下载当前显示的剪辑版本（MP4）。

原片和成片选区都可以直接引用到对话中。`apply_edit` 支持追加、裁短、移动和删除片段，也可用 `remove_range` 或 `keep_range` 剪辑整段成片范围。范围操作必须放在批次首位，坐标基于本轮开始时的时间线。

当前支持一条顺序视频轨、联动原声和可重叠的多层声音。项目跟随首个视频的可识别帧率；内部画面范围用整帧，起点包含、终点不包含。每个项目最多 12 个 MP4/MOV，单文件最长 5 分钟、256 MiB，试看最多 32 个视频片段、最长 3 分钟。

## 封面

> 从成片里找一帧极光，用「地球轨道」做标题。做一张横版和一张 3:4 竖版，留出地平线。

模型能查看真实画面，调用 `preview_cover` 比较构图，再用 `create_cover` 保存。打开对话中的封面，或进入「素材 → 封面」，可以切换原片、历史成片和本地图片，拖动胶片条选帧，缩放后拖动画面取景。标题可换行，支持黑体、宋体、三种字色、九宫格定位和四种画幅。清空标题和副标题即为无字图。打开封面面板时，发给模型的消息会附上当前设计参数。

「保存封面」会保留独立的排版参数和底图引用，最新方案也用作项目缩略图。直接导出新设计会同时保存。导入支持 JPG / PNG，每张最多 16 MiB、2000 万像素、最长边 8192 像素，项目最多 48 张底图。

只有明确要求 AI 生图或使用「AI 底图」时才调用 [Images API](https://developers.openai.com/api/docs/guides/image-generation)。生图接口与 Responses 共用密钥和地址前缀，使用同级的 `images/generations`，需要返回 `data[0].b64_json`。默认模型 `gpt-image-2.5-flare`，可在设置中或通过 `CUTLINE_IMAGE_MODEL` 修改。生图请求只传文字描述，返回的底图保存在本机；后续改字、裁切和画幅都在本机完成。

## 声音

> 先看切点和原声，找一段克制的氛围音乐。在极光出现时做一次掠过，回到白昼时给一点低频冲击。比较试混后再应用。

- 「素材 → 声音」支持本地 MP3、M4A、AAC、WAV、OGG、FLAC（每条最多 64 MiB、10 分钟）。也可以在 [Openverse](https://openverse.org/) 搜索，例如 `space ambient music`、`deep whoosh`。默认查 CC0，可勾选含 CC BY。结果先试听前 30 秒，再按需添加；项目声音可以完整试听。在使用了在线素材的当前版混音中，可下载「来源与署名」文本。
- 点项目声音旁的 `+` 加入混音草稿。展开一行设置角色、成片位置、素材起点、时长、增益和淡入淡出，时间按秒填写，支持三位小数。可调原声增益、让配乐自动避让原声；`-96 dB` 表示静音。草稿旁的播放键可试听整版，「应用混音」才会生成新版本。声音面板打开时发送消息，模型也能接手未应用的混音草稿。
- 模型可用 `search_audio` 搜索，`analyze_audio` 分析候选、项目声音、原片、成片或干声，`collect_audio` 收录，或用 `synthesize_audio` 叠加扫频振荡器与滤波噪声（最多 64 层、30 秒）。`audition_mix` 先渲染试混，能复测整版或局部窗口。测量包括 LUFS、真峰值、10 ms 能量窗、可能的起音点及安静区间，不直接识别对白或评价听感。
- `apply_edit` 的 `mix` 是完整混音，最多 64 段；`operations: []` 可以只改声音。`at_ms` 为成片起点，`in_ms` 为素材起点，`sync_ms` 为同步点相对该段声音起点的偏移。例如掠过音在 630 ms 达峰，要对准 5 秒切点就设 `at_ms: 4370, sync_ms: 630`。后续剪画面时如果省略 `mix`，音效跟随同步点所在的画面，配乐和环境声保留成片时间坐标。仅改声音时直接复制视频流，每次从未混音的原声重做；`mix: {"cues":[]}` 恢复原声。

## 数据与联网

消息、素材和版本保存在本机。发送消息时，配置的服务会收到对话、当前工程元数据和调用工具得到的结果，包括按需提供的 JPEG 样帧、封面预览和声音测量数据。原片与整段音频不发给模型。在线声音搜索向 Openverse 发送关键词与筛选条件；试听、分析和收录在线候选会按素材 ID 解析并下载对应声音。无需密钥即可手动剪辑、搜索、混音和用本地素材制作封面。

工作区下 `projects/<项目 ID>/revisions/<版本 ID>/` 保存 FilmCraft 工程、检查过的 MP4 及混音所需的原声。声音以 48 kHz 双声道 FLAC 保存在 `sounds/`，图片和封面在 `artwork/`、`covers/`，编辑参数保存在 `project.json`。

## 实现与验收

- `src/pi.rs`、`extensions/cutline.ts`、`extensions/prompt.md`、`extensions/SKILL.md`：内嵌 Pi RPC 会话管理、剪辑工具扩展桥接与素材阅览/转写工作流技能。
- `src/agent.rs`：剪辑工具实现（含 `import_media` 本地文件导入）、直连 Responses 回退与停止。`src/project.rs`：素材时间、成片时间、片段身份和历史版本。
- `src/cover.rs`、`src/cover/layout.rs`：底图缓存、构图、中文排版和导出。`src/audio.rs`、`src/audio/`：素材检索、解码、信号分析、声音合成、同步和混音。
- `src/time.rs`、`src/media.rs`、`src/filmcraft.rs`、`src/process.rs`：从 MIT 许可的 CutBot 改编的时间换算、取帧、引擎调用与验证（来源版本 `a86a7274a6d366ac9a6d423bfdece6c78b781f83`）。运行时直接调用 FilmCraft 和 FFmpeg。
- 底层通用 Agent 引擎内嵌 [Pi](https://github.com/earendil-works/pi)，选区引用参考 [OpenCode](https://github.com/anomalyco/opencode)，素材与轨道时间的划分参考 [OpenTimelineIO](https://github.com/AcademySoftwareFoundation/OpenTimelineIO)。

```sh
cargo check --locked
cargo test --locked
cargo build --locked
python3 scripts/verify.py
python3 scripts/verify_pi.py
```

验收用本机模拟 Responses 事件流和 Images API，运行真实 FilmCraft / FFmpeg。它检查样帧、缩略图与波形、重复素材定位、跨片段删除、无密钥手动剪辑、音画入出点、声音合成、局部试混、视频流一致性、原声恢复、音效跟随裁切、封面预览与保存、导出、撤销、停止和重启恢复。不依赖外网或真实模型密钥。
