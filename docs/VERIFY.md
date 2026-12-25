# Cutline · 开发验证说明

与[新对话入口](START_HERE.md)配合使用。以下命令均从仓库根目录运行。仓库依据为 [CI](../.github/workflows/ci.yml)、[前端脚本](../web/package.json)、[Rust 包配置](../Cargo.toml)。这是验证指南，本页没有声称当前工作区已经通过这些检查。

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
cargo check --locked
cargo test --locked
```

Rust 目标测试可先用 `cargo test --locked -- --list` 查真实名称，选中后运行并确认执行数量大于零。只改 Rust 且静态资源已齐全、前端无变化时可复用已有构建。不要为了通过测试生成假的前端空文件。

### S 的可用入口

下面是 macOS 或 Linux 在已安装 FFmpeg、FFprobe 等依赖时的示例。先看相应脚本的环境要求。Rust 测试成功并不保证磁盘上的服务程序已经更新。

```sh
cargo build --release --locked
CUTLINE_BIN=target/release/cutline python3 scripts/verify_studio.py
CUTLINE_BIN=target/release/cutline python3 scripts/verify_pi.py
CUTLINE_BIN=target/release/cutline python3 scripts/verify_captions.py
```

- [Studio](../scripts/verify_studio.py) 涵盖工作室与多轨、规范化、部分 XML 结构。XML 能解析不能证明 Final Cut Pro 导入成功。
- [Pi](../scripts/verify_pi.py) 含模拟 RPC 和真实启动分支。本机没有 Pi 时真实启动可能跳过，单独报告。模拟通过不代表外部插件支持。
- [字幕](../scripts/verify_captions.py) 复用 Studio 的二进制定位逻辑。涵盖字幕、重复渲染与扫描等问题。它是本地附加脚本，先确认工作区文件存在。
- 当前 CI 的上述原生集成步骤在 Linux 运行。Windows 应先跑 W 与 R，按客户端实际准备情况做 H。不要把 macOS 跑通写成 Windows 已通过。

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
