# 验收手册与复现输入

[总表](README.md) · [接口约定](CONTRACTS.md) · [原验证说明](../VERIFY.md) · [报告模板](REPORT.md)

所有路径相对仓库根目录。命令示例采用 Bash，Windows 用对应环境变量和可执行文件后缀。每条命令记录退出码、执行数、失败数、忽略数和内部 SKIP。下面是操作单，未在本轮重新跑产品全量。卡片中新命名的测试目标由该卡或其上游创建，不能在尚未落地时声称已通过。

## 0　隔离与基线

工具起点以 Cargo.toml、web/package.json 和 CI 为准。使用项目兼容的 Rust、Node、FFmpeg、FFprobe 及中文字体。T01 需要能编码 H.264 的 FFmpeg。对缺依赖、网络、回环绑定或文件系统权限逐项分类。新副本按需安装前端锁定依赖。不要在别人正在使用的目录里执行 npm ci。

```sh
git rev-parse --short HEAD
git status --short --branch --untracked-files=all
git diff --stat
git diff --cached --stat
cargo --version
rustc --version
node --version
npm --version
ffmpeg -version
ffprobe -version
df -h . /tmp
```

在每个独立测试会话内执行，临时构建位置选择空间充足的卷。后续命令复用同一 shell，跨 shell 要恢复相同的环境变量。

```sh
export LAB="$(mktemp -d "${TMPDIR:-/tmp}/cutline-alpha.XXXXXXXX")"
export CARGO_TARGET_DIR="$LAB/target"
export CUTLINE_DATA="$LAB/data"
unset CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_URL CUTLINE_PORT OPENAI_API_KEY
printf '%s\n' "$LAB"
```

本地模式另核对依赖不会下载模型。不要打印密钥或把宿主个人配置复制到测试记录。涉及真实服务只在已获授权的独立环境进行。测试需要的代码目录与测试媒体不要混在一起。

```sh
# 仅全新副本缺依赖时先执行 npm --prefix web ci
npm --prefix web run build
node --test --test-isolation=none web/tests/previewState.test.ts
cargo check --locked --tests
cargo build --locked
export CUTLINE_BIN="$CARGO_TARGET_DIR/debug/cutline"
cargo test --locked --no-fail-fast --test project_task_mcp --test host_integrations --test mcp_stdio
```

前端命令使用支持 TypeScript 的 Node。若旧版 Node 兼容性不足，按当前已验证环境启用其类型剥离能力，或使用项目兼容的新版 Node。必须看到文件内部的测试条目，不只统计一个文件。Rust 通过 include_bytes!/include_str! 读取 web/dist，前端没有变更且已有可信 dist 可复用。独立副本首次构建须生成真实 dist。

### 阶段合并前

```sh
cargo test --locked --no-fail-fast
git diff --check
git diff --cached --check
git status --short --untracked-files=all
```

G2 候选使用一致的 release 二进制。脚本可能需要独立本机服务，先读脚本配置，记录模拟分支、缺环境和真实启动分支。

```sh
cargo build --locked --release
export CUTLINE_BIN="$CARGO_TARGET_DIR/release/cutline"
python3 scripts/verify_studio.py
python3 scripts/verify_captions.py
python3 scripts/verify_pi.py
```

### A03 和 A04 的复现入口

```sh
cargo test --locked --test delivery_reconnect special_characters_long_names_and_moved_roots_encode_uris_unambiguously -- --exact --nocapture
cargo test --locked --test session_lease unsafe_lease_paths_are_rejected_without_touching_existing_files -- --exact --nocapture
cargo test --locked --test session_lease -- --test-threads=1
cargo test --locked --test session_lease
```

A03 记录完整文件名含扩展名的字节数。A04 保留每轮输出并注明单用例、串行、默认并行。测试抛出 PermissionDenied 时核实调用实际被禁止的操作，不能直接归因于产品锁。

## R01　重发同一刀

**目的**　区分父版冲突与真正幂等重放。每个分支各用新的 LAB 子目录，重启同一分支时保留 data。进程首次启动前创建空 media。打开已绑定项目后再将合成视频放入，避免 open 自动扫描抢先导入。

```sh
mkdir -p "$LAB/retry-one/media"
ffmpeg -hide_banner -v error -f lavfi -i testsrc2=size=160x90:rate=25:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 -c:v libx264 -pix_fmt yuv420p \
  -c:a aac -shortest "$LAB/retry-one/source.mp4"
ffprobe -v error -select_streams v:0 -count_frames -show_entries stream=nb_read_frames,r_frame_rate "$LAB/retry-one/source.mp4"
```

按 [project_task_mcp.rs](../../tests/project_task_mcp.rs) 启动 `"$CUTLINE_BIN" mcp serve --data "$LAB/retry-one/data"`。每行一个 JSON-RPC 请求，用不同传输 id，先 initialize，后发送 initialized 通知。以下为工具参数片段，folder 必须换成真实绝对目录，不能把 $LAB 当字面路径交给服务器。

| 步骤 | 输入或操作 | 必查结果 |
|---|---|---|
| 1 | `project_task` 以 action=open 绑定空的 media | 记 project.id，无版本 |
| 2 | 从上级把 source.mp4 复制到该目录的 clip.mp4，再以 import 提交 `{"kind":"video","path":"clip.mp4"}` | 一份视频素材，别名 a1 |
| 3 | action=apply_edit，input 如下第一段 | v1，总帧 50，源区间 [0,50) |
| 4 | 提交第二段删除请求 | 仅基线旧写法使用 current，首次 v2 为 45 帧 |
| 5 | 等待落盘后模拟丢失成功应答，关闭 stdin 并回收子进程，再用原 data 重启。重发相同业务参数，只换 JSON-RPC id | 基线可复现 v3 为 40 帧。新协议必须拒绝浮动父版，不得给出新的成功版本 |
| 6 | 各新建项目，分别改为显式 v1 无号和 K1 的有号版本重跑 | 无号对照第二次冲突，有号返回同一个 v2，45 帧且只有两个版本 |

```json
{
  "expected_revision": null,
  "operations": [{"op":"append","asset_id":"a1","in_frame":0,"out_frame":50}],
  "proof":"none",
  "compact":true
}
```

```json
{
  "expected_revision":"current",
  "operations":[{"op":"remove_range","start_frame":10,"end_frame":15}],
  "proof":"none",
  "compact":true
}
```

**独立判据**　v2 保留源 [0,10) 和 [15,50)，合计 45 帧。若重复误剪，会变成 [0,10) 和 [20,50)，合计 40 帧。查询 preview 的 frames 之外，再读取关闭进程后的项目清单检查父版、片段源范围、UUID 和实际版本数。核对进程退出码、stdout 仅协议、默认 stderr。测试总时限独立于单条请求超时。

## R02　事务矩阵

每行独立重置初始项目。把 R01 中 v1→v2 的第一次删除记为请求 P。

| 编号 | 变化 | 验收 |
|---|---|---|
| R02.1 | P 原样重发，随后重启再发 | 两次取回同一 v2。总共一次有效提交，预览无需重做 |
| R02.2 | P 的 JSON 对象键换序或更换 compact | 原版重放。不得改变导出内容或新建 turn |
| R02.3 | P 改删除终点、父版或交换不同操作的数组顺序 | 同号异内容拒绝，版本和游标不变 |
| R02.4 | 新号 Q 与 P 都基于 v1，同时到达 | 只成功一次。失败方收到冲突或可解释忙碌，刷新重算后才可再提交 |
| R02.5 | P 成功，撤销使游标回到 v1，再发 P | 原 v2 仍在，当前游标仍在 v1，历史不增长 |
| R02.6 | P 成功后用 Q 基于 v2 再剪相同区间 | 这是新意图，允许 v3 为 40 帧。此时重放 P 返回 v2，当前仍为 v3 |
| R02.7 | 缺父版、current、latest、伪空字符串、错项目、非法请求号 | 协议或业务错误明确，无新版本、无后台写入 |
| R02.8 | 提交成功，索引或接缝记录尚未收尾时退出 | 重启恢复原 UUID，允许修复缺失记录，损坏记录单独报错并保留 |
| R02.9 | 一个已知请求号分别用于普通与语义剪辑 | 不得返回另一个动作的成功结果或新增重复提交 |

## R03　预览与版本分离

- 固定 v1 保存但无媒体，能读、能取 SRT。只导工程时记录整片编码次数为 0。
- 故意使第一次生成失败，核对提交凭据、failed 与错误原因。重新生成同一 UUID 后实际解码视频及音频。记录前后 version_count 和 generation。
- 让旧请求、旧 generation、旧版本结果依不同顺序晚到。v2 页面只允许播放 v2。旧 v1 若合法完成，只更新 v1。
- 重启后核对 pending/generating 悬挂恢复、已完成文件丢失、旧项目缺状态、缓存删除和重试。保留人工生成的其他内容及旧可播版本。

## R04　导入、导出与旧文件保护

只使用测试创建的素材、旧目标和隔离目录。验证结果包含“调用前和结束后的文件树、文件字节、项目清单差异”。失败时允许记录本任务的诊断，不能把业务文件改坏。

| 类别 | 输入 | 预期 |
|---|---|---|
| 正常 | 中文目录、空格、#、%、新子目录及允许的相对路径 | 正确返回路径、固定版本和内容。SRT 有正确文本，FCPXML 可解析，MP4 能解码 |
| 默认冲突 | 重复同一路径，未设 overwrite | 明确 output_exists，旧目标逐字节相同 |
| 明确覆盖 | 允许替换的既有导出，显式 overwrite | 新产物完整。中途失败、磁盘不足注入、只读或占用时保留旧内容 |
| 保护 | 合成源、同一文件的其他名称、项目数据目录、非普通目标、超出范围的父目录 | 操作被拒绝。不得更改源、创建范围外目录或留下半成品 |
| 重开 | 打开同一项目两次，再从另一个客户端打开 | 项目身份稳定，核对素材数是否意外增加，交付与原片身份能区分 |
| 版本 | v1 排队导出后新建 v2 | 输出内容、文件名、版本清单均指向排队时确认的 v1 |

## R05　取消与中断

按 [K3](CONTRACTS.md) 分别在排队、准备中、临界提交前、提交后、预览中、输出发布后安排事件。各做一次显式 job_cancel、重复 job_cancel、取消通知和 EOF 中适用的情况。用完成标志或受控进程替身等待目标阶段，禁止以固定 sleep 猜阶段。读回版本、目录、任务终态、finished_at、子进程和临时文件。另测查询不存在的 job_id、满队列、结果过大与纯文本客户端。每种操作有总超时，超时时回收本测试子进程后再报失败。

## R06　桌面与外部进程交替

1. 独立进程一启动本机服务，进程二启动 MCP，以同一 data 打开同一素材目录。核对一致的项目 ID、v1 和素材数。独立 CLI 也能定位。
2. 桌面基于 v1 改第一条字幕到 v2。MCP 用旧 v1 请求剪辑必须失败。刷新后基于 v2 成功写 v3，桌面事件流显示 v3，手改仍在。
3. 外部进程丢响应并重启，重放同号仍为 v3。再测试服务先退出、端点过期、服务后启动与不同 data。只终止由测试创建的子进程。
4. 对照活动 Pi 回合、未授权内部调用和无可信端点情况。不得更改其他服务状态。Linux、macOS、Windows 结果分开。

## S01　中文口播样本

**开发用小例**　答案先由复核者冻结。下表文字仅作离线语义夹具。另准备已授权人声和手工标注，不能把表格当听感证据。

| 发音或操作 | 预期行为 | 必查证据 |
|---|---|---|
| “我们今天……我们今天讲三个问题” | 删除第一处未完成重录，保留完整表达 | 删除的具体实例、词区间和未受影响第二处 |
| “这个功能真的、真的很重要” | 保留有意强调 | 两次重读均在 |
| “原价三百，不对，是三千元” | 保护纠错与正确金额，不武断改义 | 数字、否定、单位、修正后金额逐项对照 |
| 静音中正在演示打开菜单 | 保留足以看清的操作区间 | 演示保护标记与实际画面 |
| 同源两次使用，要求只删 c4 的一句 | c1 不变。c4 对应实例发生变化 | 源区间、变速、时间投影与字幕对照 |
| 第 601 秒台词和第 17 个停顿 | 完整索引可查，摘要依旧精简 | 不能从头 600 秒或前 16 项摘要推断整片 |
| 转写只有句时间或低可信词 | 不执行无依据的逐词删除 | 缺失原因、保留结果、是否需要复核 |

## S02　恢复一处，其他不动

固定同源连续素材，建立两个可恢复纯停顿和一个含口误的缺口。在其中一处纯停顿缩短后保存版本。恢复第一处时记录原始和实际恢复源区间、投影后的帧数、两侧边界、字幕、叠画、音乐与音效锚点。第二处保持原处理结果，含词缺口不得作为换气恢复。换索引、锁开头、改字幕、恢复已消失接缝分别测一次。每次失败核验版本不增长，输入不变的重试取回同一结果。无音频只报告未确认，不代替真人试听。

## W01　人工审片

使用真实浏览器或桌面窗口。建议至少记录 1440×900 和 960×720 两种尺寸。打开旧工程、空版、成功版和失败版。用鼠标和键盘定位、切 A/B、恢复、锁定、改字、撤销、重试预览。连续切 v1/v2/v1，切换中让外部宿主提交。检查音频停止、焦点、按钮禁用、未发送文字、版本提示、中文换行与轨道对齐。退出重开再次读回。截图仅保留脱敏区域，未操作 DOM 不得写真实交互通过。

## F01　标准工程的文件验收

使用已准备的 LAB。每次构造新的空输出目录。生成和校验依据 [T01-C](../evidence/T01-C.md) 与 [参考时间线](../../tests/fixtures/handoff/v1/expected.json)。`verify_fcpxml.py` 可能以非零退出码表示对照差异或环境缺项，每次保留原报告。

```sh
export CUTLINE_HANDOFF_PROJECT_DIR="$LAB/handoff"
cargo test --locked --test handoff_project builds_to_requested_directory -- --ignored --exact --nocapture
python3 scripts/verify_fcpxml.py --self-test
python3 scripts/verify_fcpxml.py "$LAB/handoff/exports/handoff.fcpxml" \
  --expected tests/fixtures/handoff/v1/expected.json --report "$LAB/fcp-report.txt"
```

本地提供匹配 DTD 时通过 `--dtd` 指定，或设置 `FCPXML_DTD`。分别记结构、引用、URI、Apple DTD、对照、真机。不要关闭 expected 比较掩盖差异。

| 对象 | 标准答案 |
|---|---|
| 序列 | 1920×1080，25 fps，48 kHz 双声道，1875 帧共 75 秒 |
| 主轨源区间 | A [50,550)、B [100,475)、A [650,1150)、B [600,1100) |
| 主轨时间线 | c1 [0,500)、c2 [500,875)、c3 [875,1375)、c4 [1375,1875)，剪点 500、875、1375 |
| 画中画 | B [1125,1275)，时间线 [800,950)，跨 875 连续，静音 |
| 文字 | [100,175)“今天讲三个问题”，[850,925)“打开设置，选择导出”，能继续改字 |
| 独立音频 | M 源 [0,1500)，时间线 [250,1750)，-12 dB，可单独调节 |
| 同步 | 闪白/短音帧 25、1000、1850，对应采样 48000、1920000、3552000 |

## F02　真实 FCP 验收

1. 使用全新测试资源库，关闭 Cutline。记录软件版本、系统、素材位置代号、导入报告与依赖。先核对原样片，任何编辑都在其独立副本进行。
2. 同帧率样片要求总帧和剪点精确一致，首中尾各同步点偏差不超过 1 帧。核对跨 875 帧画中画、字幕、后段音乐与源素材在线。没有 XML marker 和源画面缺闪白是两项不同观察。
3. 将有余量的主片段向外延长 5 帧，移动画中画 10 帧，改第二条中文字幕，单独将音乐从 -12 调到 -18 dB。逐项记原值、新值和是否需要重建。用户任务包缺某对象时单列不适用，T01 仍要全验。
4. 保存、关闭、重开并核对四项修改，导出覆盖交叉剪点的短片。另测搬目录与重连，按实测范围声明。记录可编辑标题、原生字幕与 SRT 导入的区别。

## H01　真实 Codex 委托

在干净测试配置中使用已授权真实素材和模型，记录安装、发现与人工步骤。未启动 Pi 或桌面时发出原指令。示例片长为本次演示目标，遇到需要改变原意才能达成的情况，保留完整表达并说明差异。

> 把这个目录里的十分钟中文口播剪成约三分钟。删掉不完整的重录和明显口误，保留强调、否定、价格纠正以及讲价格前的停顿。加中文字幕，检查每处剪点，给我可播放的预览，并标出最值得我听的三处。

> 只把第二处剪短的换气恢复，其他剪辑保留。锁定开场，改正我指出的那行字幕。让我对比修改前后，再把确认版交付为可继续编辑的 Final Cut Pro 工程和 SRT。

记录版本 ID、原片完整性、工具轮次、首次可审片耗时、重试、缓存命中、人工修正和听感反馈。至少一次冷缓存和一次热缓存，按 [T05 模板](../../tests/fixtures/baseline/v1/README.md) 填写。样本不足 30 不报 P95 达标。未知用量填 null，输入总量含缓存部分时不重复计费。

## H02　真实跨宿主

先 Codex → Claude Code → 桌面 → Codex，再换全新项目反向执行。每次记宿主版本、项目 ID、读到的父版、发出的指令、返回版本、旧版是否可播放、锁定/手改是否保留、转写新增次数。重复接手且输入与参数相同时新增转写应为 0。插件发现和真实模型任务不能互相替代。未在真实 FCP 重开时该入口的 FCP 验收格仍未完成。

## 不可越过的失败

原片或旧工程损坏、重复剪辑、丢失已提交版本、实际内容和返回版本不一致、保护语义误删、确认过的手改被静默覆盖、超范围写入或传出私有内容、不可编辑成果被当作可编辑工程交付，任一出现均阻断相关阶段。单纯缺环境标未测。其余问题说明影响范围、规避方式、责任卡和复验条件，禁止无证据改成通过。
