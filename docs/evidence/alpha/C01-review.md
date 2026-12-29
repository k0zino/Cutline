# C01　独立复核　第 1 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未修改任何产品、测试或验收标准；未提交、未发布）。候选为 C01 第 1 轮作者报告 `docs/evidence/alpha/C01.md` 及其隔离副本 `/home/k0/Code/.cutline-alpha-work/C01-review`；复核基线 HEAD 为 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。候选三文件与作者报告逐字节一致：
  - `src/transcribe.rs`（mode 0755，1397 行）SHA-256 `6ca74e743cba6221aeaecdbf363e11066630ef971ae5ca0315449615aa4da64a`
  - `src/transcribe/cache.rs`（mode 0644，1073 行）SHA-256 `036ce1a5424bbee76568f4cb91e50992e67626b8674a804993c93720cef770ae`
  - `tests/transcribe_cache.rs`（mode 0644，1193 行）SHA-256 `f289d81fcbe6ac8e92b80a5ecd2a72d0580b2176f6fdd172fca09d8d0825314c`
  - 工具链 `cargo 1.100.1` / `rustc 1.100.1`，Linux x86_64 uid 1000；隔离构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C01-review`、`CARGO_BUILD_JOBS=3`。独立探针副本在 `/tmp/opencode/c01-review-probe`（未写入主工作区或候选副本）。
- 结论　**返工**。核心的冷/热/force/换源失效、纯本地策略不调用云端或下载、结构化错误、取消终止替身并保留旧缓存、原子写入与旧缓存兼容均已在 Linux 本机复核通过；但可信缓存校验存在可复现的语义越界漏检，faster-whisper 本地模型目录变化不会改变缓存键，且缓存记录持久化宿主绝对路径。上述问题修复并复验前，不能把 `load_verified_transcript` 当作 C02/K5 的已验收可信闸门交接下游。

## 独立推导的预期、与原卡的差异

1. 正常请求预期（从 `cards/C01.md`、`CONTRACTS.md` K3/K5、`VERIFY.md` 独立推导）：同一素材内容 SHA-256+大小、规范化有效源与 source→asset 映射、约分帧率、总帧与时长、引擎、模型版本、语言与显式参数构成缓存键；冷读只调用一次本地后端并写入完整记录，随后同身份热读与仅改字幕不新增识别/抽音频调用；`force`、同名替换内容、配置/模型/语言/参数/帧率/总帧截断、损坏/截断/未完成/旧无身份缓存与显式失效都会 miss 或拒绝；无词级时间必须保持 `words` 为空，不能由段文本均分造词；原稿缓存与字幕改写分离。
2. 失败请求预期与必须保持不变的状态：只允许本地时，无引擎/无本地模型应返回含稳定 `code` 的结构化错误（`local_backend_unavailable`/`local_model_unavailable`），不执行安装、不下载模型、不外发云端；本次取消应终止正在运行的可控后端子进程、返回 `cancelled`、不写缓存且不改动旧可信缓存字节；未完成分析、损坏/校验失败、重复/非法越界时间字段与旧无身份缓存不得被可信入口接受。
3. 旧入口与旧项目兼容预期：`Transcript`/`TranscriptSegment`/`TranscriptWord` 字段与 JSON 外部形状不变；`load_cached` 仍可读旧项目裸 `Transcript` JSON，也能读新完整 envelope；`transcribe` 签名保留，既有 `audio_windows`/`speech_application` 断言不放宽、不删除；直接读缓存/调用转写的既有位置只盘点，不在 C01 范围内强行改写。
4. 与原卡的差异：作者的正常/失败/兼容主路径与上述推导一致；但作者报告第 20、24 行声称“越界词界/段界/时长分别 corrupt”“非法词界/段界/时长 corrupt”，实际只校验了帧跨度、零长段/词跨度与 `duration_ms` 字段，对毫秒字段与父段/总时长/帧的语义一致性未校验；作者报告也未把 `cache.rs` 持久化绝对宿主路径列为限制，且 faster-whisper 本地模型目录变化未纳入模型版本身份。

## 核对过的变更与未跟踪文件

- 本卡差异仅 `M src/transcribe.rs`（+1206/-209 相对本卡基线）、新增 `src/transcribe/cache.rs`、新增 `tests/transcribe_cache.rs`，与作者报告和可独立应用补丁 `/home/k0/Code/.cutline-alpha-artifacts/C01/transcribe-cache.patch`（SHA-256 `07e00aa0ab5b4a5361f3662728d8841b268ae924c76b4c9c0c27e816d2d29422`）一致；未改 `src/agent.rs`、`src/api.rs`。
- 既有测试未篡改：隔离副本 `tests/audio_windows.rs` SHA-256 `bdc7b3b3c69b851b886665f14fe9ad7b42c9782118f75d3a976b8052bbf8c217`、`tests/speech_application.rs` SHA-256 `464ea50705e320061b6c047c66c3bc25d453644b1be66398c86b1241a448d19f`，与作者报告基线及主工作区逐字节一致；未发现删改旧断言、关闭测试并行或用过滤掩盖失败。`git diff --check` 退出码 0。
- `Transcript` 外部形状保持：`schema_version`/`identity` 未加入 `Transcript` 本身，空 `words` 仍由 `skip_serializing_if` 省略；仅新增 `PartialEq`/`Eq` 与只读辅助方法；`load_cached` 与 `transcribe` 调用方签名兼容。`src/subtitles.rs`、`src/api.rs`、`src/agent.rs` 未改，仍按旧显示/转写签名调用，报告已列出直接读缓存调用点交 C02/C05 接入。
- 未跟踪文件核对：隔离副本中 `docs/alpha/*`、`docs/evidence/*`、`integrations/*`、`packaging/*`、`tests/host_integrations.rs`、`tests/project_task_mcp.rs`、`src/cli.rs`、`src/mcp/*` 等为基线已有差异，不属 C01；主工作区与复核副本在 `src/session/lease.rs`、`tests/delivery_reconnect.rs` 的差异来自已合主线/其他卡的基线变化，不是 C01 修改。复核只写本报告，未改主工作区其他文件。
- 已核对的实现要点：`cache.rs` 使用流式 SHA-256、`BTreeMap` 排序映射、UUID 小写化、`normalize_*` 白名单/控制符拒绝、同目录 `tempfile::NamedTempFile::write_all` + `sync_all` + `persist`（Unix 父目录同步）与完整校验和；`transcribe_request` 在入口、身份解析后、抽音频后、后端后、写缓存前检查取消；`run_command` 用 `select!` + `kill_on_drop(true)`；本地策略默认 `allow_cloud=false, allow_model_download=false`；faster-whisper 分支注入 `local_files_only=True` 与 `HF_HUB_OFFLINE/TRANSFORMERS_OFFLINE/HF_DATASETS_OFFLINE=1`；无引擎时不启后端。核心机制未发现伪造结果、云端外发或安装动作。

## 作者未提供的反例、原始输入、实际输出、复现率

独立探针均位于 `/tmp/opencode/c01-review-probe/tests/c01_probe.rs`（隔离副本，未写入主工作区或候选目录），通过公开 API 构造最小输入；运行命令：

```sh
cd /tmp/opencode/c01-review-probe
CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C01-review CARGO_BUILD_JOBS=3 \
  cargo test --locked --test c01_probe -- --nocapture
```

实际结果：退出码 **101**；**3 passed / 4 failed / 0 ignored / 0 filtered**；两次完整运行均同样 4 个失败（每个反例 2/2 复现）。逐项原始输入、实际输出与影响：

1. **段毫秒越过总时长仍被可信缓存接受（作者未写）**：素材内容 `probe-media`，帧率 `25/1`，总帧 25，因此 `duration_ms=1000`；`Transcript` 的 `segments[0]` 设为 `start_ms=0,end_ms=5000,start_frame=0,end_frame=23,text="探测",words=[]`，经 `write_verified_transcript` 写入后 `load_verified_transcript` 读取。实际输出：`write` 成功，`load` 成功，断言显示 `COUNTEREXAMPLE: out-of-duration segment end_ms=5000 loaded as trusted (duration_ms=1000)`。该反例走的是产品写入/读取同一校验入口（也是 `transcribe_request` 写缓存的入口），不是伪造校验和。
2. **词毫秒越出父段与总时长、且帧/毫秒互不一致仍被接受（作者未写）**：同素材/键，`segments[0].words=[{word:"假", start_ms:9000, end_ms:9500, start_frame:0, end_frame:1}]`（父段为 0–920ms，总时长 1000ms）。实际输出：`COUNTEREXAMPLE: word ms [9000..9500] frames [0..1] accepted for duration_ms=1000`。校验只检查帧在 `[0,total_frames]` 内，未检查词是否在父段时间/帧内、毫秒是否在总时长内、帧与毫秒是否一致；下游按词边界生成索引或试听/剪辑可能得到越界或假精度。
3. **faster-whisper 本地模型目录更新后缓存键不变（作者未写，模型/配置变化漏失效）**：用假 Python 响应探测（输出版本 `1.0.0`），`whisper_model` 指向本地模型目录 `model-dir`，先写 `model.bin="model-v1"` 解析身份，再改写为 `model.bin="model-v2-completely-different"` 重新解析。实际输出：`COUNTEREXAMPLE: local faster-whisper model dir changed but model_version stayed "/tmp/.tmpg7GgLQ/model-dir@1.0.0" (same key=true)`，即模型内容变化但 `TranscriptCacheKey` 完全相同（2/2 复现）。原因是 `select_backend` 在 `Path::new(&model).is_file()` 为假（本地模型是目录）时回退到 `format!("{model}@{version}")`，只含路径与包版本，未对目录内容生成版本指纹。
4. **可信缓存拒绝语言不一致（较弱，列为观察）**：键语言 `Some("zh")`，写入 `Transcript.language=Some("en")`，实际输出 `COUNTEREXAMPLE: key language=Some("zh"), transcript language=Some("en") accepted`。是否必须拒绝需协调：若后端自动检测语言允许与请求语言不同，应明确 `transcript.language` 仅作显示信息、不作为可信身份一致性；否则应校验规范化语言一致。
5. **绝对宿主路径持久化（作者未写，正向探针证明当前行为）**：写入新 envelope 后读取缓存文件，实际输出 `stored effective_source=/tmp/.tmpE4AJN3/media.bin`，断言 `stored.contains(host_dir)` 通过。`cache.rs` 将 `fs::canonicalize` 后的绝对路径直接存入 `key.source.effective_source` 并写入项目 `media/*.transcript.json`；这会把本机用户名/目录名带入可复制/共享的项目数据，也使项目整体搬迁后同一内容的新缓存失配（旧无身份缓存本来就不能作为可信索引）。
6. **正向独立探针（非失败，补充作者未测分支）**：
   - 流式 SHA-256 在 14 个大小（1、55、56、57、63、64、65、119、120、127、128、129、1000、100000 字节）与 `session::publish::sha256_hex` 全部一致，`1 passed`；
   - 假 Python 走 faster-whisper 分支，验证 `local_only` 时注入 `HF_HUB_OFFLINE=1`、`TRANSFORMERS_OFFLINE=1`、`HF_DATASETS_OFFLINE=1`、参数传递 `local_files_only` 标识并生成脚本含 `kwargs["local_files_only"] = True`，模拟缺模型返回结构化 `local_model_unavailable`，无缓存/临时残留，`1 passed`。这补强了作者测试只覆盖 whisper-cli 替身、未覆盖 faster-whisper 分支的缺口。

### 问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 高 | `src/transcribe/cache.rs::validate_transcript`、`validate_transcript_segment`、`validate_transcript_word` | 探针 `probe_segment_ms_beyond_duration_must_be_rejected` 与 `probe_word_ms_outside_segment_and_duration_must_be_rejected`：`duration_ms=1000`，段 `end_ms=5000` 或词 `start_ms=9000/end_ms=9500` 且 `frames 0..1`，经 `write_verified_transcript` 后 `load_verified_transcript` 均成功；2/2 复现 | 可信缓存可携带超出素材时长、越出父段/时长的毫秒边界，或帧与毫秒不一致的逐字时间；修复前的 C02/后续语义剪辑若直接信任 `load_verified_transcript`，可产出越界/虚假词边界，与卡片“缓存损坏……不会生成假精度”和作者“非法词界/段界 corrupt”声明不符 | 在 `validate_transcript_segment`/`validate_transcript_word` 增加：`start_ms/end_ms <= key.duration_ms`、`start_ms < end_ms`、词毫秒与帧落在父段/总时长范围内、帧与毫秒换算在约定容差内一致；同步让 `build_segment` 对后端越界时间做明确截断/拒绝，避免合法后端输出被误杀；为这些边界各加拒绝用例并断言旧缓存字节不变 | `cargo test --locked --no-fail-fast --test transcribe_cache`、本探针 4 个边界用例、C02 索引/剪辑读取回归 |
| 普通 | `src/transcribe.rs::select_backend`（faster-whisper 分支，约 680–686 行）、`cache.rs::TranscriptCacheKey` 模型版本字段 | 探针 `probe_faster_whisper_local_model_dir_update_must_change_key`：假 Python 探测版本 `1.0.0`，本地模型目录内文件从 `model-v1` 改为 `model-v2-completely-different`，先后两次 `TranscriptIdentity::resolve` 得到相同 key/model_version `.../model-dir@1.0.0`；2/2 复现 | 真实安装 faster-whisper 且 `CUTLINE_WHISPER_MODEL` 指向本地模型目录时，模型文件更新不会使缓存失效，热读会复用旧模型转写；违反“模型版本在键内/配置或模型变化失效”，下游可能拿到与当前模型不符的文本 | 为本地模型目录计算稳定指纹（建议按文件名排序后的路径+大小+mtime 或内容哈希；大模型可只对多文件元数据做摘要，并在 `model_version_override` 设置时使用显式覆盖）；或在无覆盖时拒绝不可指纹化的目录并给出结构化配置错误；补充目录内容变化失效测试，保留模型名/包版本场景 | `cargo test --locked --no-fail-fast --test transcribe_cache`、新增本地模型目录变更探针、真实模型环境复验 |
| 普通 | `src/transcribe/cache.rs::TranscriptCacheKey::build`/`SourceBinding.effective_source`、`write_atomic_sync` 持久化记录 | 探针 `probe_cache_persists_absolute_host_path`：写入后用缓存 JSON 字符串断言包含 `tempdir` 绝对路径，实际输出 `stored effective_source=/tmp/.tmpE4AJN3/media.bin` | 项目缓存文件持久化本机绝对路径，可能泄漏用户名/目录/客户名等私有路径信息；项目或素材根目录搬迁后同一内容也会因 `effective_source` 字符串变化而缓存失配 | 将键中的有效源改为非敏感身份（如对规范化 canonical 路径做域分隔 SHA-256，或项目内相对源标识 + 内容哈希），保留符号链接别名等价性；同步更新给 C02 的接口说明与测试，避免把绝对路径作为下游字段契约 | `transcribe_cache` 身份/符号链接用例、缓存迁移/搬目录探针、C02 接口核对 |
| 观察 | `src/transcribe/cache.rs::validate_transcript`（语言） | 探针 `probe_language_mismatch_must_be_rejected`：key `language=Some("zh")`、transcript `Some("en")` 被接受 | 若下游把 `transcript.language` 当请求语言，可能显示错误；但也可能是后端检测语言，需先约定语义，故不单独列为阻断 | 在缓存契约中明确 `Transcript.language` 是请求语言还是后端检测值；若属于身份字段则校验规范化一致，否则记录为显示字段并加说明/测试 | `transcribe_cache` 与 C02 读取用例 |
| 观察 | `tests/transcribe_cache.rs::missing_word_timing_is_preserved_and_invalid_word_precision_is_rejected`（1171–1192 行）、`cache_key_covers_identity_fields...`（329–337 行） | 阅读与运行：字幕分离段只构造内存 `Caption`，未调用真实字幕改写/项目持久化 API；路径断言 `ends_with(...) || is_absolute()` 在当前平台恒真；4 个进程替身/取消用例使用 `#[cfg(unix)]`，非 Unix 直接不编译而非 counted ignored | 字幕分离测试对真实行为几乎无区分力，路径断言不能发现有效源路径错误；跨平台测试计数看起来为 6 但 Windows/macOS 实际只编译 2 个，容易误读覆盖范围（作者报告已注明 cfg(unix) 和平台未测，但测试本身未显式呈现） | 用现有项目/Caption 持久化或 `subtitles` 读取路径做一次真实“改字幕不改原稿缓存”回归；把路径断言改为必须在规范临时目录下（去掉恒真 `is_absolute()` 分支）；在报告/测试约定中明确非 Unix 不编译计数，或改用运行时能力测试并显式标注 | `transcribe_cache` 目标测试、字幕相关回归（`speech_application`/C03 后续） |
| 观察 | `src/transcribe.rs::transcribe_request` 写缓存前后取消窗口；`cache.rs::write_atomic_sync` 崩溃残留 | 代码审阅：最后一个 `cancel.is_cancelled()` 在 `write_verified_transcript` 调用前，写入期间到达的取消不会中止写缓存且返回 `Fresh`；`NamedTempFile` 在 SIGKILL/断电时留下的 `.transcript-cache-*` 不会在后续启动清理 | 与 K3“处理中取消、确认未提交则清理”存在窄竞态：取消恰好落在写缓存提交窗口时仍会发布新缓存并返回成功（不是旧缓存损坏）；崩溃残留临时文件不进入可信路径，但会占用目录 | 明确缓存写入是否属于受保护提交点：若是，保持并记录语义/增加提交点说明；若要求取消不落盘，则在写入前后增加可取消检查或写前取消令牌检查并补故障注入测试；可选在读取/写入时清理本目录陈旧 `.transcript-cache-*`，仅清理确认属于本任务且无活跃写者的文件 | 取消/失败/并发写入 `transcribe_cache` 回归与 B05 集成 |

- 未测/环境缺项：本机无真实 `faster-whisper`/`whisper`/`whisper-cli` 及本地模型（`importlib.util.find_spec` 均 False，命令不存在），无真实授权中文人声；真实模型加载、语言/模型切换后的准确率与吞吐、真实模型目录指纹、真实云端显式 opt-in 网络/计费路径均未测；Windows/macOS 未实机编译运行（脚本替身、`/proc`、原子替换、路径大小写/分隔符未覆盖）；磁盘满/只读目录/断电崩溃注入未测。作者报告对真实模型/人声/平台未测的披露属实，不能把 Linux 替身结果外推为这些环境通过。

## 独立运行命令、计数和环境缺项

环境：Linux x86_64（本机 `cargo 1.100.1` / `rustc 1.100.1`，`ffmpeg n9.1`，Python 3.14.10；`faster_whisper`/`whisper` 模块均未安装，`whisper-cli`/`whisper`/`faster-whisper` 命令均不存在）。所有命令在隔离副本执行，环境变量 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C01-review`、`CARGO_BUILD_JOBS=3`；未使用 `/tmp` 作为构建输出，探针源码与日志仅在 `/tmp/opencode`。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略（内部跳过） | 证据 |
|---|---:|---|---|
| `cargo test --locked --no-fail-fast --test transcribe_cache --test audio_windows --test speech_application` | 0 | 合计 **37 passed / 0 failed / 0 ignored / 0 filtered**（`transcribe_cache` 6，`audio_windows` 13，`speech_application` 18）；`transcribe_cache` 的 4 个进程/取消/策略用例在 Linux 实际运行，非跳过 | `/tmp/opencode/c01-review-card.log` |
| `cargo check --locked --tests` | 0 | 编译通过，无警告；无测试执行计数 | `/tmp/opencode/c01-review-check.log` |
| `cargo test --locked --no-fail-fast --test inspect_application --test speech_api`（相关回归） | 0 | **12 passed / 0 failed / 0 ignored**（`inspect_application` 4，`speech_api` 8） | `/tmp/opencode/c01-review-related.log` |
| `git diff --check`（隔离副本） | 0 | 无空白错误 | 本报告核对命令输出 |
| 独立探针 `cd /tmp/opencode/c01-review-probe && CARGO_TARGET_DIR=... CARGO_BUILD_JOBS=3 cargo test --locked --test c01_probe -- --nocapture` | 101（预期，含反例断言） | 合计 **3 passed / 4 failed / 0 ignored / 0 filtered**；4 个反例各 2/2 轮复现，3 个正向探针（SHA-256 块边界、本地策略 faster-whisper 离线参数、缓存持久化绝对路径）通过 | `/tmp/opencode/c01-review-probe.log`、`/tmp/opencode/c01-review-probe-run2.log` |

- 作者原有日志/补丁核对：读取 `/home/k0/Code/.cutline-alpha-artifacts/C01/C01-card-verify-final.log`、`C01-check-tests-final.log`、`C01-related-regression.log` 与补丁 SHA-256，均与作者报告一致；但登录日志不替代本次独立复跑，独立复跑计数如上。
- 未独立复跑全量 `cargo test --locked --no-fail-fast`（其余与本卡无关的目标不在本次必需验证集）；未复跑作者报告之外的真实 FFmpeg 人声/模型测试（环境不存在，未伪造）。

## 是否允许下游接手及限制

- **当前不允许把 C01 作为已验收候选交接给 C02/B05**。必须先由原作者修复高/普通问题并重新送审：收紧可信缓存毫秒/词界/帧界校验并覆盖后端越界时间；为 faster-whisper 本地模型目录建立模型版本指纹或明确结构化拒绝；移除或哈希缓存键中的宿主绝对路径并同步 C02 接口说明；同时补齐字幕分离真实回归、强化路径断言、在报告中明确非 Unix 测试不编译计数。
- 修复后的最低复验集合：`cargo test --locked --no-fail-fast --test transcribe_cache --test audio_windows --test speech_application`、`cargo check --locked --tests`、本报告 4 个边界探针（至少越界毫秒、词界、本地模型目录变化、搬目录/路径泄漏用例）以及相关 `inspect_application`/`speech_api` 回归；若签署通过，仍需保留明确限制：真实安装模型/真实中文人声未测，Windows/macOS 未编译运行，显式云端网络/计费未测，不能把 Linux 替身结果扩大为这些平台或真实听感通过。
- 下游限制说明：C02 可先按现有报告字段阅读接口设计，但不得把当前 `load_verified_transcript` 视为已验收的“无假精度/模型变更必失效”闸门；B05 可复用取消替身模式，但写缓存提交窗口的取消语义和崩溃临时文件清理需另行确认。C01 的旧 `load_cached`/`transcribe` 签名与 `Transcript` 外部形状在当前 Linux 编译/回归中保持兼容，修复上述问题时不得破坏这些旧入口或删除既有断言。

---

# C01　独立复核　第 2 轮

- 复核人及被复核候选身份　同一独立复核 subagent（只读复核；未修改任何产品、测试或验收基准；未提交、未发布）。被复核候选为作者第 2 轮返工，隔离副本 `/home/k0/Code/.cutline-alpha-work/C01-review`；复核基线 HEAD 仍为 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。候选三文件与作者第 2 轮报告逐字节一致：
  - `src/transcribe.rs`（mode 0755，1502 行）SHA-256 `02bfa6d2b2690dc04bf2adf4d9c1b20e87f73c45516d9d4412cfc21c34e928fb`
  - `src/transcribe/cache.rs`（mode 0644，1341 行）SHA-256 `023163284c67bb650fe69e657f277e60fa7a5472ae263fa213c3e1f43bd56bf5`
  - `tests/transcribe_cache.rs`（mode 0644，1804 行）SHA-256 `ae0ee7fdac217b652fcd88b2205c8a064c09a5ab791fa19060cf476cbd02d6f2`
  - 既有 `tests/audio_windows.rs` SHA-256 `bdc7b3b3c69b851b886665f14fe9ad7b42c9782118f75d3a976b8052bbf8c217`、`tests/speech_application.rs` SHA-256 `464ea50705e320061b6c047c66c3bc25d453644b1be66398c86b1241a448d19f` 与第 1 轮基线逐字节一致；累计补丁 SHA-256 `b6f4c49f5041e091c6826953b5968e6904d44d25b7e535b97fe909dd59564957`、返工增量补丁 `1886f6fe8194a4d00bc168ed97dbabcb98d4576d71d4ed2169faa014d1225478` 与作者报告一致。
  - 工具链 `cargo 1.100.1` / `rustc 1.100.1`，Linux x86_64 uid 1000；构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C01-review-rework`、`CARGO_BUILD_JOBS=3`。新独立探针副本在 `/tmp/opencode/c01-review-probe2`（未写入主工作区或候选副本）。
- 结论　**通过（仅限 Linux 本机已实测范围；须保留下列观察项与未测限制）**。第 1 轮的高等级校验漏检、两个普通等级缓存身份/路径问题均已修复，旧探针更新后全部转绿；schema 3、旧 schema 2/无身份缓存拒绝、旧项目裸 `Transcript` 兼容、真实 `project::plan` 字幕分离、取消感知写入与陈旧临时清理均有独立验证。发现 1 项低概率模型目录路径编码碰撞观察项（Unix 反斜杠文件名与嵌套路径映射同名）及若干性能/平台/真实环境限制，未发现阻断或高等级缺陷；允许 C02/B05 在明确限制下接手。

## 独立推导的预期、与原卡的差异

1. 本轮独立预期：第 1 轮反例（段 `end_ms=5000 > duration=1000`、词 `9000..9500` 帧 `0..1`、`zh` 键配 `en` 上报）必须被拒绝；`zh` 配 `zh-CN` 与自动检测键 `None` 配任意合法上报语言必须接受；`frame_span_for_ms` 投影须与段/词帧一致；真实合法输出（含非整数帧率、略超时长的后端段）应截断到 `[0,duration_ms]` 后被接受并写入缓存，不能误拒。旧项目裸 `Transcript` 仍可经 `load_cached` 读；新可信入口拒绝旧无身份缓存与第 1 轮未发布的 schema 2 envelope（`unsupported_cache_schema`）；`Transcript` 字段/JSON 形状不变。
2. 缓存键与模型身份预期：键由素材内容 SHA-256+大小、规范化 source_id/asset_map、约分帧率、总帧/时长、引擎、模型版本、语言、参数构成；不持久化任何宿主绝对路径，素材/缓存搬迁同内容同绑定命中，改内容或换绑定/映射失配。faster-whisper 本地模型目录内容 v1→v2 必须改变 `model_version` 并使缓存失效；模型路径/文件符号链接别名同内容同指纹，路径消失/不可读应结构化 `local_model_unavailable`；指纹应避免宿主路径、符号链接环与明显内容碰撞。语言固定请求键要求主语言子标签一致，自动检测键不限制上报语言。
3. 取消/写入与字幕分离预期：缓存写入以原子 `persist` 为提交点；取消发生在提交点之前应删除临时文件返回 `Cancelled` 且旧缓存字节不变，提交点成功后完整缓存保留；陈旧 `.transcript-cache-*` 只清理普通文件且按年龄阈值，不触碰符号链接/目录/非前缀文件；字幕经 `Store`/`Workspace` 与 `project::plan` 持久化改写后原始转写缓存逐字节不变，可信重读仍是原始发音稿。
4. 与原卡的差异：第 1 轮核对发现的合约偏离已消除。作者报告第 2 轮对 `SourceBinding` 去除 `effective_source` 的说明、schema 3 迁移、`write_verified_transcript_cancellable`、`cleanup_stale_cache_temps` 与给 C02/B05 的新接口均与实现一致；原卡片“有效源”改由素材内容身份表达，独立判断其足以覆盖转写输出身份且避免路径泄漏（碰撞分析见下）。作者报告残留在真实模型/人声、Windows/macOS、云端与写缓存提交窗口等未测项仍属实。

## 核对过的变更与未跟踪文件

- 本卡三文件差异保持在本卡写入范围（`M src/transcribe.rs`、新增 `src/transcribe/cache.rs`、新增 `tests/transcribe_cache.rs`）；未改 `src/agent.rs`、`src/api.rs`、既有 `audio_windows`/`speech_application` 测试或其他产品文件。复核 `git diff --check`（隔离副本）退出码 0。
- 旧测试断言核对：逐段阅读 `rework.patch`，第 1 轮测试中的旧断言未删除或放宽；`cache_key...` 把原先恒真的 `|| is_absolute()` 路径断言替换为“key JSON 不含宿主绝对路径”的强断言；`legacy_shape...` 新增 schema 2 拒绝；进程替身新增语言回显支持；其余旧流程断言保留并继续全绿。
- 未跟踪/基线文件：隔离副本中的 `docs/alpha/*`、`docs/evidence/*`、宿主集成、`packaging/*`、`tests/host_integration.rs` 等仍为基线既有文件，不属 C01 本轮修改；主工作区仅追加本复核报告。
- 关键实现核对：
  - `cache.rs` schema 升至 3，`SourceBinding` 仅 `{source_id, asset_map}`，无 `effective_source`；`validate()` 校验映射值可解析 UUID（注意仅解析、规范化写入由 `normalize_binding` 完成）。
  - `validate_transcript` 校验语言主标签、段/词 ms 跨度、`frame_span_for_ms` 精确投影、词在父段/总时长内；`build_segment` 对超长/越界后端时间截断到总时长与父段范围；`parse_segments_json` 与 `run_whisper_cpp` 将空白语言归一为缺失。
  - `fingerprint_model_path` 对文件流式 SHA-256，对目录按相对路径排序、长度前缀并流式哈希内容与大小；`collect_model_files` 用规范路径 visited 集防符号链接环，`fs::metadata` 跟随文件/目录符号链接；顶层非普通文件/目录或不可读文件/目录/目录项错误返回 `SourceUnreadable`，由 `model_content_version` 映射结构化 `local_model_unavailable`（仅文件名标签，无宿主路径）。本地模型 `model_version` 为 `content:file@...`/`content:dir@...`，faster-whisper 带 `fw<版本>:` 前缀，`model_version_override` 仍可显式固定。
  - `write_verified_transcript_cancellable` 在写前、清理后、创建临时文件后、`sync_all` 后、`persist` 前检查取消；`persist` 为受保护提交点；陈旧临时清理仅删除前缀匹配的普通文件且 `symlink_metadata` 排除符号链接/目录，写入前自动以 1 小时阈值调用。
  - 语言不匹配拒绝、`project::plan` 真实字幕改写测试与非 Unix `#[cfg(unix)]` 头部/报告计数说明均属实。

## 作者未提供的反例、独立探针与实际输出

新独立探针 `/tmp/opencode/c01-review-probe2/tests/c01_probe.rs`（仅隔离副本）运行命令：

```sh
cd /tmp/opencode/c01-review-probe2
CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C01-review-rework CARGO_BUILD_JOBS=3 \
  cargo test --locked --test c01_probe -- --nocapture
```

实际结果：退出码 **101**；**5 passed / 1 failed / 0 ignored / 0 filtered**，两次完整运行一致（唯一失败为下面低风险碰撞反例）。逐项：

1. **第 1 轮反例复验全部转绿**：`probe_boundary_language_and_frame_validation` 通过——段 `end_ms=5000` 写缓存返回 `CacheErrorCode::Corrupt`，词 `9000..9500`/帧 `0..1` 返回 `Corrupt`，段帧与毫秒不一致返回 `Corrupt`，`zh` 键配 `en` 返回 `Corrupt`；`zh` 键配 `zh-CN` 接受并可信读取；自动检测键（`language=None`）配上报 `en` 接受。`probe_faster_whisper_model_dir_change_relocation_and_paths` 通过——目录 `v1→v2` 后 `model_version` 由 `fw1.0.0:content:dir@...` 变为不同值且键不等、模型目录搬迁同内容键相等、符号链接目录别名同指纹、`model_version` 不含模型宿主路径。
2. **去路径、搬迁、schema 2、取消写入与陈旧清理**（`probe_cache_no_path_relocation_schema2_and_cleanup`，通过）：缓存文件不含 `tempdir` 绝对路径、`effective_source` 或 `project-a`；素材 `project-a/...` 与缓存复制到 `project-b/.../renamed.bin` 后同内容同绑定键相等、可信加载命中；实际构造含 `schema_version=2` 与旧 `key.source.effective_source` 的 envelope，`load_verified_transcript` 返回 `UnsupportedSchema`、`load_cached` 返回 `None`；旧裸 `Transcript` 经 `load_cached` 可读而可信入口返回 `LegacyUnverified`。预取消写覆盖返回 `Cancelled` 且旧缓存字节不变；自动清理删除 mtime 设为 2 小时前的 `.transcript-cache-old`，保留新临时文件/目录/指向 victim 的符号链接且 victim 字节不变；二次 `cleanup_stale_cache_temps(dir, Duration::ZERO)` 仅移除剩余普通临时文件（removed=1）。
3. **非整数帧率合法后端输出不被误拒**（`probe_fractional_rate_backend_overshoot_is_accepted_and_cacheable`，通过）：假 `whisper-cli` 在 `Rate=30000/1001`、300 帧（`duration_ms=10010`）下输出 0–1234ms 与 9000–12000ms 两段，第二段被截断为 `end_ms=10010,end_frame=300`，`transcribe_request` 返回 `Fresh{cache_written:true}` 且 `load_verified_transcript` 重读一致；说明合法越界后端输出没有被新校验误杀。
4. **模型指纹符号链接/权限/大文件边界**（`probe_model_fingerprint_symlink_loop_permissions_and_large_file`，通过）：模型目录内 `sub/loop -> self` 符号链接环下解析正常终止且权重内容 v1→v2 改变指纹；模型文件 chmod `000` 后解析返回结构化 `LocalModelUnavailable`（消息不含临时宿主路径），恢复权限后解析成功；2MiB 模型文件（超过 64KiB 内部缓冲）最后 1 字节变化使指纹变化。
5. **独立发现的低概率指纹碰撞反例（作者未写）**：`probe_model_fingerprint_backslash_and_lossy_name_collision`——模型目录 A 为嵌套文件 `a/b`（内容 `same-bytes`），模型目录 B 为根目录文件名 `a\b`（内容同为 `same-bytes`）；在 Linux 下先后解析得到完全相同的 `model_version = fw1.0.0:content:dir@37129fbd8f771726`，断言不等失败，2/2 复现。原因是 `collect_model_files` 无条件 `to_string_lossy().replace('\\', "/")`，把 Unix 合法文件名字符 `\` 与路径分隔符 `/` 合并；同类还有非 UTF-8 文件名经 `to_string_lossy` 变成 `U+FFFD` 的潜在碰撞（未另跑）。仅影响含反斜杠/非法 UTF-8 文件名的非常规本地模型目录；常规模型目录不受影响，故列观察项。最小修复：按路径组件保留原始字节/长度前缀（Unix `OsStrExt`）或仅对 Windows 路径分隔符做转换并转义 `\`/分隔符，避免 lossy 合并。

### 第 2 轮问题与观察表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 观察 | `src/transcribe/cache.rs::collect_model_files`/`fingerprint_model_path` | 探针 `probe_model_fingerprint_backslash_and_lossy_name_collision`：目录 A `a/b` 与目录 B 根文件 `a\b` 内容相同，`TranscriptIdentity::resolve` 得到同一 `fw1.0.0:content:dir@37129fbd8f771726`；2/2 复现 | 非常规 Unix 文件名布局（反斜杠或非法 UTF-8）可产生模型内容指纹碰撞，极端情况下模型目录布局改变但缓存键不变；正常模型目录无碰撞 | 路径组件使用原始字节编码+长度前缀（或在非 Windows 取消 `\`→`/` 并把分隔符与 `\` 区分转义），避免 `to_string_lossy` 丢失信息；补反斜杠/非 UTF-8 文件名微测 | `transcribe_cache` 模型目录指纹测试 + 该碰撞探针 |
| 观察 | `src/transcribe.rs::model_content_version`（每次 `TranscriptIdentity::resolve` 调用 `fingerprint_model_path`） | 代码审阅：即使缓存热读，解析身份仍对本地模型目录所有文件做全量流式 SHA-256；本机仅验证 2MiB 合成文件，未装真实模型/未测吞吐 | 真实数 GB 模型目录每次热读/索引读取都需顺序读取全部模型字节，可能使缓存命中延迟显著增加；作者报告已披露未测大模型开销 | 在有真实模型环境测量冷/热耗时；若不可接受，可评估基于目录清单+大小+mtime 的元数据指纹或独立持久化内容指纹缓存，但须保持内容变化失效证据，不得用仅 mtime 覆盖未测风险 | 真实模型安装环境性能/失效测试、Linux 与平台回归 |
| 观察 | `src/transcribe.rs::build_segment` 词越界截断 | 代码审阅：后端词起点/终点完全落在父段外时 clamp 到父段边界并至少 1ms（如 5000..5100ms 对 0..1000ms 段得到 999..1000ms）；未在作者测试中直接断言该分支 | 后端异常/幻觉词时间会被保留为边界 1ms 逐字边界，虽非均分造词，仍可能给下游提供无意义的极短词精度 | 评估将完全越出父段的词丢弃或仅在合理容差内 clamp，并加假后端越界词用例；若维持 clamp，在交接中明确其语义与 C02 缺词判断配合 | `transcribe_cache` 边界/词级用例、C02 索引缺词回归 |
| 观察 | `src/transcribe/cache.rs::validate_transcript` 语言标签、`parse_segments_json` 云端路径 | 代码审阅：固定键 `en`/`zh` 仅接受主标签一致的上报值（如 `en` vs `english` 或云端返回语言名会被判 `language_mismatch`）；本机无真实云/模型未验证各后端语言字段实际格式 | 本地已知后端按语言代码上报未见问题；若后续显式云或某后端返回语言全名，合法转写会被当作 `InvalidBackendResult` 拒绝且不写缓存 | 在有授权云/真实模型环境核对各后端 `language` 字段；在契约中明确接受 BCP-47 代码或增加安全的全名映射/自动检测键使用说明，并以真实响应加测试 | 真实模型/显式云端授权测试、语言字段回归 |
| 观察 | `src/transcribe.rs::transcribe_request`/`cache.rs::write_atomic_sync` 取消窗口与陈旧清理触发点 | 代码审阅与探针：取消在 `persist` 前各检查点可返回 `Cancelled` 并删临时文件，但最后检查与 `persist` 之间仍有窄窗口（作者报告已声明）；陈旧临时清理只在下次写该目录时运行，未在读取时扫描；崩溃后残留文件需等到后续写入才清理 | 提交点竞态在约定“persist 为受保护提交点”下可接受，但 B05 若要求取消后绝不发布需知悉；长期只读目录不会自动清理崩溃残留（不影响可信读取） | 与 B05 固定提交点/取消语义；若需更强，可在实际 rename 前做可取消的最后检查或提供受控故障注入；按需在读取路径或维护任务调用陈旧清理，补测试 | 取消/崩溃注入回归、B05 集成 |
| 观察 | 平台与测试覆盖限制 | 测试文件顶部与作者报告已明确 `#[cfg(unix)]` 4 个进程/脚本替身用例在非 Unix 不编译、不计通过/忽略；Linux 实测 11 个（7 跨平台 + 4 Unix）；未在 Windows/macOS 编译运行 | 非 Unix 实际只运行 7 个跨平台核心测试；Windows 原子替换、路径大小写/分隔符、`/proc` 进程存活、脚本权限等仍无实机证据；不得把 Linux 11 个通过写成全平台 11 个通过 | 按平台能力在 CI/授权机器实际编译运行并分别记录 7/11 计数；未测平台保留限制；后续改指纹/路径编码时补 Windows 编译检查 | Windows/macOS 真实构建与运行、CI 日志 |

- 未测/环境缺项：本机仍无真实安装的 `faster-whisper`/`whisper`/`whisper-cli` 及本地模型、无真实授权中文人声；真实模型目录加载/离线缓存指纹/准确率与吞吐、语言名称上报、显式云端网络与计费、磁盘满/只读目录/断电写入失败注入、Windows/macOS 实机均未测。非 Unix 测试未编译运行，Linux 结果不能外推。作者报告对上述限制的披露属实。

## 独立运行命令、计数和环境缺项

环境：Linux x86_64，uid 1000，`cargo 1.100.1` / `rustc 1.100.1`，`ffmpeg n9.1`，Python 3.14.10；`faster_whisper`/`whisper` 模块与 `whisper-cli`/`whisper` 命令均不存在。所有命令在隔离副本执行，环境变量 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C01-review-rework`、`CARGO_BUILD_JOBS=3`；未使用 `/tmp` 作为构建输出。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略（内部跳过） | 证据 |
|---|---:|---|---|
| `cargo test --locked --no-fail-fast --test transcribe_cache --test audio_windows --test speech_application` | 0 | 合计 **42 passed / 0 failed / 0 ignored / 0 filtered**：`transcribe_cache` **11**（7 跨平台 + 4 `cfg(unix)`，Linux 全部实际运行），`audio_windows` 13，`speech_application` 18 | `/tmp/opencode/c01-review2-card.log` |
| `cargo check --locked --tests` | 0 | 编译通过，无警告 | `/tmp/opencode/c01-review2-check.log` |
| `cargo test --locked --no-fail-fast --test inspect_application --test speech_api` | 0 | **12 passed / 0 failed / 0 ignored**（`inspect_application` 4、`speech_api` 8） | `/tmp/opencode/c01-review2-related.log` |
| `git diff --check`（隔离副本） | 0 | 无空白错误 | 本报告核对命令输出 |
| 独立探针 `cd /tmp/opencode/c01-review-probe2 && CARGO_TARGET_DIR=... CARGO_BUILD_JOBS=3 cargo test --locked --test c01_probe -- --nocapture` | 101（预期，唯一失败为碰撞反例断言） | **5 passed / 1 failed / 0 ignored / 0 filtered**，两次完整运行一致；覆盖第 1 轮反例复验、去路径/搬迁/schema2/取消清理、非整数帧率合法输出、指纹符号链接环/权限/大文件及反斜杠碰撞反例 | `/tmp/opencode/c01-review-probe2.log`、`/tmp/opencode/c01-review-probe2-run2.log` |

- 作者第 2 轮日志 `/home/k0/Code/.cutline-alpha-artifacts/C01/C01-rework-card-final.log`、`C01-rework-check.log`、`C01-rework-related.log` 与报告计数一致（42/0/0、check 0、12/0/0）；本轮独立复跑计数如上。未重跑全量 `cargo test --locked --no-fail-fast`，未执行真实模型/真人声/云端/Windows/macOS 测试。

## 是否允许下游接手及限制

- **允许 C02/B05 在下列限制下接手本第 2 轮候选**。C02 使用 schema 3 接口：`SourceBinding { source_id, asset_map }`（无 `effective_source`）；`TranscriptIdentity::resolve(...)` + `identity.load_verified(&workspace.asset_transcript_path(asset_id))`；身份键包含素材内容 SHA-256+大小、归约帧率/总帧/时长、引擎、模型内容指纹、语言与参数；不得信任 schema<3、`legacy_cache_unverified`、`cache_corrupt`、身份/语言/帧毫秒不一致记录；缺词时保留句级。B05 可用 `write_verified_transcript_cancellable`/`CacheWriteOutcome::{Published,Cancelled}` 与 `cleanup_stale_cache_temps`，以 `persist` 为提交点，并知悉最后取消检查与 `persist` 的窄窗口及陈旧清理仅写入时触发。
- 明确限制：
  1. 真实安装模型与真实中文人声未测，真实模型目录指纹/离线模型加载/准确率与吞吐待授权环境归档；真实大模型目录热读全量哈希开销未测量，不能把 2MiB 合成探针外推为性能通过。
  2. Windows/macOS 未编译运行；非 Unix 仅 7 个跨平台测试可编译，4 个 Unix 进程/脚本替身用例不编译、不计通过/忽略；原子替换/路径分隔符/权限/进程存活等平台行为未验证。
  3. 模型目录路径编码碰撞观察项（Unix 反斜杠/非法 UTF-8 文件名）不阻断常规模型目录使用；若后续要求对非常规文件名做对抗性身份保证，应先按上述最小修复改用原始字节路径编码并补测。
  4. 语言主标签规则对本地已测后端正常；显式云端或返回语言全名的后端未实测，接入云端前须核对 `language` 字段格式；后端越界词 clamp 到边界 1ms 的语义需与 C02 缺词/低置信策略确认。
  5. 显式云端网络/计费、磁盘满/只读/断电故障注入、B05 的完整取消/崩溃矩阵未测，不能据本轮结果宣称已覆盖。
- 后续变更最低复验集合：`cargo test --locked --no-fail-fast --test transcribe_cache --test audio_windows --test speech_application`、`cargo check --locked --tests`、`cargo test --locked --no-fail-fast --test inspect_application --test speech_api`、本报告探针（第 1 轮边界/路径/模型目录复验、非整数帧率、指纹符号链接环/权限/大文件/清理及碰撞用例）与真实模型/平台补充验证（如接入）。
