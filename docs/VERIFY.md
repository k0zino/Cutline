# Cutline · 开发验证说明

与[新对话入口](START_HERE.md)配合使用。以下命令均从仓库根目录运行。仓库依据为 [CI](../.github/workflows/ci.yml)、[前端脚本](../web/package.json)、[Rust 包配置](../Cargo.toml)。这是验证指南，本页没有声称当前工作区已经通过这些检查。

功能扩展阶段在 Linux 上验证。推送、PR 和默认手动运行只生成 Ubuntu 核心、DEB 和 AppImage。下方 macOS、Windows 步骤留作发布前的检查；手动工作流勾选 `all_platforms` 才会恢复三平台构建。

## 选择最小验证集

| 标记 | 何时使用 | 要做的检查 |
| --- | --- | --- |
| D | 只改文档或对照表 | 核对本地链接、ID、算术、JSON 和路径。检查新文件是否出现在 Git 状态里 |
| W | Web 交互、样式和类型 | 前端构建，加一次实际页面操作。记录窗口尺寸、交互步骤和结果 |
| R | Rust 接口、业务逻辑和持久化 | 先检查前端静态资源，再做锁定依赖的编译检查、目标测试和全量 Rust 测试 |
| S | 媒体、版本、字幕和 Pi 链路 | 重新构建本次二进制后，选择下方相关集成脚本。记录跳过项和失败位置 |
| H | 外部 Agent、应用或系统兼容 | 本机实际打开，记录环境、操作、结果。自动验证只证明它覆盖的那一层 |
| Q | 口播、性能或成本 | 记录样片、输入版本、指令、环境、对照结果、重复次数和异常值。按路线图第 06、07 节解释结果 |

### W 和 R 的正确顺序

[API 模块](../src/api.rs) 通过 `include_str!` 和 `include_bytes!` 编译进 `web/dist` 资源。全新环境按 CI 使用 Node.js 22 和满足 Cargo.toml 要求的 Rust。已有可用依赖时直接构建前端，缺依赖或锁文件变化时先在合适的开发环境执行 `npm --prefix web ci`。该命令会重建前端依赖目录。纯文档无需构建。T01-A 是 Rust 集成测试，复用已有前端产物，缺失时先构建。

```sh
npm --prefix web run build
node --test --test-isolation=none web/tests/*.test.ts
cargo check --locked
cargo test --locked -- --test-threads=1
cargo build --manifest-path src-tauri/Cargo.toml --locked
```

前端测试命令使用支持直接运行 TypeScript 的 Node.js 版本（如 Node 24）。在 Node 22.12 上需加 `--experimental-strip-types`。Rust 目标测试可先用 `cargo test --locked -- --list` 查真实名称，选中后运行并确认执行数量大于零。只改 Rust 且静态资源已齐全、前端无变化时可复用已有构建。不要为了通过测试生成假的前端空文件。

**Windows 原生复验**：在 NTFS 工作区准备 Python 3（命令 `python`）、FFmpeg、FFprobe 和中文字体，完成前端构建后运行 `cargo test --locked --no-fail-fast`。检查并发导出时旧文件是否完整、工作区锁是否独占、工程搬移后带中文和空格的 `file:///C:/…` 引用能否重连。`LockFileEx` 会阻止其他句柄读取锁定区域，持有者信息从 `.cutline/workspace.lease.owner` 读取。导出目录内空的 `.cutline-publish.lock` 用于进程间协调，保留该文件。Git 检出时，`integrations/` 下的 `SKILL.md` 和 `bin/cutline-mcp` 应保留 LF 换行，可用 `git ls-files --eol` 核对。

### S 的可用入口

下面是 macOS 或 Linux 在已安装 FFmpeg、FFprobe 等依赖时的示例。先看相应脚本的环境要求。Rust 测试成功并不保证磁盘上的服务程序已经更新。

```sh
cargo build --release --locked
CUTLINE_BIN=target/release/cutline python3 scripts/verify_studio.py
CUTLINE_BIN=target/release/cutline python3 scripts/verify_pi.py
CUTLINE_BIN=target/release/cutline python3 scripts/verify_accounts.py  # Linux
CUTLINE_BIN=target/release/cutline python3 scripts/verify_captions.py
```

- [Studio](../scripts/verify_studio.py) 涵盖工作室与多轨、规范化、转写缓存、部分 XML 结构。使用模拟的本地 Whisper 进程，实际识别质量与 Final Cut Pro 导入需分别实测。
- [账号](../scripts/verify_accounts.py) 在临时 HOME 下测试登录互斥与取消、密钥处理、模型选择恢复、退出、ChatGPT 登录切换为 API 密钥后阻止自动发送，以及模拟 Codex 的隔离检查、工具限制、停止、看帧和剪辑。找到 Pi 时另用临时假密钥验证真实本机目录与退出。浏览器授权由账号持有人完成；测试日志不要保留授权链接、账号、密钥或回调。验证本机 Codex 时还需看模型是否能完成一轮请求，目录可见仅证明发现成功。
- [Pi](../scripts/verify_pi.py) 的模拟 RPC 覆盖确认、拒绝、停止、进程断开、握手缺失、SSE、剪辑和重放。发现 Pi（可设 `CUTLINE_PI` 为绝对路径）时，还会启动实际 Pi，用隔离目录和本机模拟模型测试扩展拦截、拒绝写入、允许一次和拒绝重复确认。未找到 Pi 时后者跳过。脚本无需外部模型或用户密钥。
- [FilmCraft](../scripts/verify.py) 可选，需安装 `filmcraft-cli`。直连 Responses 只声明四个剪辑工具；音频、封面等 CLI 处理器由模拟 Pi 通过内部接口验证。
- [字幕](../scripts/verify_captions.py) 复用 Studio 的二进制定位逻辑。涵盖字幕、重复渲染与扫描等问题。它是本地附加脚本，先确认工作区文件存在。
- 当前 CI 的上述原生集成步骤在 Linux 运行。Windows 应先跑 W 与 R，按客户端实际准备情况做 H。不要把 macOS 跑通写成 Windows 已通过。

### Vibe Cut 桌面复验

前端资源会嵌入 Rust 程序。改动界面后先执行 `npm --prefix web run build`，再执行 `cargo build --manifest-path src-tauri/Cargo.toml --locked`。用独立数据目录启动 `src-tauri/target/debug/cutline-desktop`，检查 1440×910 和 820×590 两种尺寸。Linux 播放依赖见 [README](../README.md#跨平台桌面端tauri-v2)。

**Linux AppImage**：用 `npx --yes @tauri-apps/cli@^2 build --bundles appimage` 打包。按照 [CI 的 MP4 检查](../.github/workflows/ci.yml)在空目录解包，设置 `APPDIR` 为 `squashfs-root` 的绝对路径，分两步验证：

1. 在子 Shell 中加载包内 `apprun-hooks/linuxdeploy-plugin-gstreamer.sh`，用全新的 `GST_REGISTRY` 和 `gst-launch-1.0` 解码 H.264 测试片。需安装 `gstreamer1.0-tools`。`fakesink` 只能检查解码，听感需在有扬声器的设备上单独验证。
2. 启动解包后的 `AppRun project open`，再用 `AppRun inspect --detail json` 核对新导入素材的帧数。系统 FFmpeg 和 Python 子进程应使用本机的库。即使工作区绑定成功、已有预览能播放，仍需检查新素材确实被读取。

最后直接启动 AppImage，按下方步骤在 WebKit 中从新项目开始验证导入、剪辑、播放和导出。尽量在系统库版本与构建机不同的发行版上复验一次。

**项目与外观**（Mac 用 `⌘` 代替 `Ctrl`）：

- 首次进入空项目时，主题应跟随系统。切换深浅色，核对首页、播放器、菜单和对话框。用 `Ctrl + B` 隐藏侧栏，确认左侧不再占宽，可以展开或新建剪辑。分别在隐藏和展开后重启应用，确认服务换端口后仍能恢复。检查数据目录内的 `appearance.json` 只含 `theme` 和 `sidebar`。
- 从「Cutline」菜单开启「预览时自动收起侧栏」。按 `Ctrl + Shift + B` 开关预览，侧栏应自动收起、恢复。预览开启时缩至 820×590，展开侧栏应出现浮动抽屉。按 `Esc` 关闭，放大后应保持原偏好。
- 空项目名在输入框上方，进入剪辑工作台后移到顶栏。点项目名或按 `Ctrl + K`，按项目名和工作区文件夹名搜索，检查空结果、长项目名、方向键、回车和 `Esc`。切换前后核对草稿与固定引用。检查项目名旁的重命名按钮。侧栏和搜索结果应显示同一张封面或首段视频缩略图，缺图时显示场记板图标。

**剪辑与导出**：

1. 在新项目居中输入框下点「指令示例」，选一条例句、修改草稿，确认没有发送。按 `Ctrl + O` 取消选取后，再用「导入素材」多选视频，检查草稿仍在、右侧出现播放器和时间线；点左侧缩略图播放，点旁边的 `+` 引用整段，确认添加引用不打断当前播放。
2. 从系统文件管理器拖入中文文件名的 MP4。经过侧栏、空白区和输入框时，「松开以导入素材」应始终可见；拖出窗口后提示消失、没有导入。再混合拖入视频、音频、图片和不支持的文件，检查有效素材各导入一次、无效文件单独报错、首帧和帧数正确、草稿保留。单独验证 HTML `FileList` 无法覆盖原生拖放。
3. 播放中切换播放器下方的时间线、台词、素材、版本、审片，检查画面和播放头连续。窄窗口中展开片段列表，第一行应可见。试播一条台词和一个有明确结束帧的建议。回看后原草稿仍在，固定建议后引用应按顺序增加。
4. 引用两段素材与字幕，刷新、切项目后切回，核对草稿、编号和发出的引用；历史版只讨论，切到该版后再改。检查短片段回看、手剪分割和版本比较。
5. 使用 Pi 时，真实命令或写入前必须出现确认卡。拒绝应无文件变动；刷新页面能恢复同一请求；停止后旧确认不能生效。真实模型的选片和指令遵从、真实 ASR、物理音频输出及其他剪辑软件续剪均单列。
6. 在导出菜单核对版本号，分别点选 MP4、SRT 和 FCPXML，实际打开文件。比较 MP4 和该版预览的字节，核对中文字幕和 XML。用缺少预览的测试版本确认仅 MP4 停用。
7. 在隔离的 Linux 下载目录测试同名文件、只读目录，以及恢复写入权限后在同一窗口重试。核对旧文件、实际保存位置和每次提示。macOS 的 Tauri 完成事件可能不含路径，另行核对下载目录。

**应用图标**：[favicon.svg](../web/public/favicon.svg) 是侧栏和浏览器标签共用的场记板标志，已含浅色圆角底板。修改后，在有 PyGObject、librsvg、PyCairo 和 Pillow 的环境中执行 `python3 scripts/generate_icons.py`，会为桌面图标加上边缘和留白，更新 Linux、WorkBuddy 的 SVG 和 Tauri 的 PNG、ICO、ICNS。核对四角透明，深浅背景下的橙色斜切口和两条白色暂停键在 16、32 像素时仍可辨认。普通构建直接使用仓库中的图标。

### H 与 Q 应保存的证据

建议将脱敏记录写入 `docs/evidence/Txx-步骤.md`，也可在进度表记录较短的结果。视频、私有日志、真实项目数据、令牌和原始转写留在隔离测试位置，避免将大文件和敏感数据带入仓库。

| 字段 | 实际需要填写的内容 |
| --- | --- |
| 环境与输入 | 系统、宿主、目标应用、模型和版本，样片标识、操作、预期帧和观察方法 |
| 文件层 | 输出路径代号、媒体引用完整性、时长、轨道和兼容性警告 |
| 客户端层 | 能否打开、逐段拖动、改字、调音乐、保存重开、短导出。注明手动步骤和未覆盖项 |
| 结果 | 通过、失败、未运行或部分通过。列出首个可复现失败、相关版本与下一次复验方式 |
| 成本 | 相同指令的墙钟时间、用量来源、输入输出、调用次数、重试、人工修正。缺数据写未知 |

### 收尾检查

```sh
git diff --check
git diff --cached --check
git status --short --untracked-files=all
```

新文件不会自动进入 `git diff`。逐个检查本轮新增内容。已有改动造成的失败单列，禁止为了让检查变绿而清理其他人的工作。
