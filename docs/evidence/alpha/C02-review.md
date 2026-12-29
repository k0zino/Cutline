# C02　独立复核　第 1 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未修改任何产品、测试或验收基准；未提交、未发布）。被复核候选为作者报告 `docs/evidence/alpha/C02.md` 与隔离副本 `/home/k0/Code/.cutline-alpha-work/C02-review`。核对 `HEAD=58c30868bca8336e0c599a65f6c88a4d0aec1001`，既有未提交基线 `15 files changed, 2990 insertions(+), 291 deletions(-)`；C01 上游三文件哈希与主工作区一致（`src/transcribe.rs` `02bfa6d2…e928fb`、`src/transcribe/cache.rs` `02316328…56bf5`、`tests/transcribe_cache.rs` `ae0ee7fd…2d6f2`），C01 报告哈希 `1d768d7a…82eb3`。候选三文件与作者副本 `/home/k0/Code/.cutline-alpha-work/C02`、文件副本及补丁逐字节一致：
  - `src/application/speech.rs`（mode 0755，3903 行，sha256 `70783ceb8d8ede74ca30cbb8914cf29806afd4afe9ae7c083bbc264cc4949a27`，相对基线净增 53 行）
  - `src/application/speech/index.rs`（mode 0644，3341 行，sha256 `55e23b9cb4afa1816691f90dcc54a9d5034c14d9fdc2445332c0effe019e44b3`，新增）
  - `tests/speech_index_build.rs`（mode 0644，1758 行，sha256 `ef30208fad1e6c4d975f4eac747379f1e9a90fb9d1c96496d28c674f6dc75856`，新增）
  - 可独立补丁 `c02-speech-index.patch` sha256 `c777b4190b9a201177a3a2b19042b3454d2ecd71bba1dde303c5ccf8227e15f3`。工具链 cargo/rustc 1.100.1，Linux x86_64 uid 1000；隔离构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review`、`CARGO_BUILD_JOBS=3`；探针副本 `/tmp/opencode/c02-review-probe`（未写入候选或主工作区）。
- 结论　**返工**。C02 主路径已独立验证通过：以已保存 Revision 的 UUID/别名解析为起点、从 C01 schema 3 可信缓存构建并注册 `SpeechSnapshot`/`SpeechTimingSnapshot`/`asset_map`、同源实例分离 ID、25fps 与 30000/1001fps 下 0.5×/1×/1.5×/2× 取整、左闭右开与 `last_inclusive` 提交、缓存/源/语言/配置失效后旧快照零提交与新提交阻断、历史重放、分页/正文显示分离、缺词不均分、转场/跨切/无余量降级、已提交接缝候选与零提交错误矩阵均与契约一致，卡片验证 104 通过/0 失败/0 忽略。但独立探针发现 2 个作者未覆盖的普通级可复现缺陷：跨切降级句的 `source_range` 越过片段裁切范围且与 `timeline_range` 不一致；`register_built_speech_index`/`load_speech_index_document` 未校验文稿与 timing 的完整数值一致性，能注册并使分页显示的范围与实际提交删除范围不同。两项修复并复验前，暂不把本候选作为已验收实现正式交接 C03/C04/C05/C06。

## 独立推导的预期、与原卡的差异

1. 正常请求预期（从卡片、CONTRACTS K5、VERIFY S01/S02 独立推导）：以已保存 Revision（支持 UUID/vN 等稳定别名，拒绝 `current`/`latest`）为唯一时间线起点，读取主轨每个片段引用素材的 C01 可信转写缓存；输出以解析后 UUID 统一 `revision_id` 的 `SpeechSnapshot`、`SpeechTimingSnapshot`、`asset_map`；同源复用的 c1/c4 等实例分别生成可定位的 clip/sentence/word ID；源/时间线区间左闭右开，按 `project`/`compile` 同一 `round(offset/speed)` 规则换算，`last_inclusive` 包含最后词；快照绑定项目、解析版本、素材映射摘要与逐素材缓存/引擎/模型/语言/参数/配置指纹；经现有 `register_speech_index` 注册、可重载分页读取并提交一次合法编辑，历史提交在缓存/源/语言变化后仍可重放。
2. 失败请求预期与必须保持不变的状态：空/带空白/控制字符/超长 snapshot ID、错误项目、缺失版本、`current`/`latest`、缺缓存、旧裸缓存、损坏缓存、坏映射/缺映射、索引或注册体重复键、损坏文稿、缺素材、源错配、旧版本快照/旧父版均结构化拒绝；失败不新增版本、不改变 `project.json` 字节、不写新索引/文稿或保持旧字节；不可靠词级时间降级整句并返回缺口，不按字数均分造词；转场重叠、跨切点句/词、无源余量、非精确往返边界明确降级；接缝恢复候选只来自可验证已提交记录与真实左右片段实例，含删词缺口不得作为纯停顿恢复。
3. 旧入口或旧项目兼容预期：`SpeechIndexRegistration`/`SpeechIndexRecord` 新增可选 `binding` 字段默认 `None`，不改变旧无绑定记录 JSON/校验和；`SpeechIndexRegistration::new`、`load_speech_index`、`register_speech_index`、`submit_speech_edit_value` 既有入口及错误码保持；旧无绑定索引仍按原路径提交，仅 C02 绑定记录启用提交期新鲜度校验；不改既有测试断言、不跳过用例、不改 `src/transcribe*`。
4. 与原卡/作者报告的差异：主路径与作者报告一致；但卡片“严格按裁切范围和项目整数边界换算”“载入/注册验证”在两处存在可复现缺口。作者报告未提及跨切降级句原始 `source_range` 未裁切/与时间线范围不对应；也未提及公开 `BuiltSpeechIndex.timing` 与 `document` 不一致时注册/载入均接受，导致分页与提交范围分离。另作者报告第 90 行称分页与文稿提供 `binding.fingerprint` 与“全局 gaps”，实际 `SpeechIndexPage` 无 `binding_fingerprint`，`gaps` 仅为当前页相关缺口，`total_gaps` 才是总数；`SpeechIndexDocument` 才有全量 `binding_fingerprint`/`gaps`。作者未列“跨代继承接缝”限制：`collect_restore_candidates(workspace, project, revision_id)` 只读取当前 `revision_id` 对应的单个 sidecar，后续无关编辑形成 v3 时不会带回 v2 旧接缝（C04 需自行沿父链或独立保存）。

## 核对过的变更和未跟踪文件

- C02 相对作者基线仅三文件：`M src/application/speech.rs`（+53 行，新增 `pub mod index`、可选 `binding` 字段/`new_with_binding`/校验和视图、注册/载入/同内容比较接入、提交闭包同步新鲜度校验）、新增 `src/application/speech/index.rs`、新增 `tests/speech_index_build.rs`。未改 `src/transcribe.rs`、`src/transcribe/cache.rs`、`src/project.rs`、`src/api.rs`、C01 测试或既有测试；未改可执行位（`speech.rs` 保持 0755，新文件 0644）。
- 既有相关测试未篡改：核对隔离副本 `tests/speech_application.rs` sha256 `464ea50…8d19f`、`speech_edit_ir.rs` `851c4eb…63e4d`、`speech_compile.rs` `d64b6f0…47ba4`、`speech_project_restore.rs` `db97535…fdb9`、`speech_api.rs` `c54d23f…c2694`、`transcribe_cache.rs` `ae0ee7f…2d6f2`，与主工作区/作者基线一致；未发现删改旧断言、过滤测试、关闭并行或静默跳过。`tests/speech_index_build.rs` 6 个用例全部实际运行。
- 未跟踪/基线文件：`docs/alpha/*`、`docs/evidence/*`、`integrations/*`、`packaging/arch/*`、`tests/host_integrations.rs`、`tests/project_task_mcp.rs`、`src/transcribe/cache.rs`、`tests/transcribe_cache.rs` 等为基线/上游既有差异，不属 C02；`git diff --stat` 与作者报告 15 文件 +2990/-291 一致。复核只在新路径 `/tmp/opencode/c02-review-probe` 加临时探针测试，未写入候选或主工作区产品/测试；主工作区唯一写入为本报告。
- 主模块静态核对：`SpeechIndexBinding` 指纹覆盖 schema/项目/解析版本/帧数/帧率/asset_map_digest/逐素材 `SpeechTranscriptBinding`（source/asset/asset_frames/rate/language/engine/model_version/params/cache_key/transcript_digest/词时间缺口）；`validate_binding_self` 校验绑定覆盖与 asset_map、缓存来源规范 UUID 映射、指纹、摘要、版本/帧率；注册层校验项目/版本/素材存在，载入层不查当前缓存，提交闭包 `verify_speech_index_freshness_sync` 重新核对当前版本、素材总帧、源文件 SHA-256+大小、缓存 schema 3/complete/checksum/key/identity/transcript 语义与转写摘要，重放跳过闭包；错误结构化且不写版本。分页默认 20、上限 200、limit=0 拒绝、短 ID/摘录/正文显示分离/页面缺口；安全窗口过滤 degraded/无余量/非精确往返；接缝候选只接受 `RemoveWords` 已提交记录与当前 revision 相邻同源实例并计算 `GapContainsRemovedWords`/无安全区间；纯停顿安全区间函数仅对合成正反例验证。

## 作者未提供的反例、原始输入、实际输出、复现率

独立探针位于 `/tmp/opencode/c02-review-probe/tests/c02_probe.rs`（隔离副本，未写入主工作区或候选目录）；所有素材/模型/转写为 tempdir 合成文件，不调用真实模型/网络/FFmpeg。命令：

```sh
cd /tmp/opencode/c02-review-probe
CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review CARGO_BUILD_JOBS=3 \
  cargo test --locked --test c02_probe -- --nocapture
```

实际结果：退出码 **101**；**0 通过 / 3 失败 / 0 忽略 / 0 filtered**，两次完整运行一致（2 个产品反例与 1 个设计观察反例均 2/2 复现）。原始输入、实际输出：

1. **跨切降级句 `source_range` 越过片段裁切范围且与 `timeline_range` 不一致（作者未写，普通）**　探针 `probe_cross_cut_sentence_source_range_must_stay_within_clip`：25fps、素材总帧 200；单片段 `c1` 时间线 `[0,50)`、源区间 `[50,100)`、`speed=1.0`；可信转写段源 `[40,60)`（4 词 `[40,45)/[45,50)/[50,55)/[55,60)`，跨过 `c1` 源入点 50）。`build` 输出 `document.clips[0].sentences[0]` 实际为：`clip source=[50,100)`、`sentence source_range=[40,60)`、`timeline_range=[0,10)`、`degraded=true`、`reasons=[CrossCutWord]`。断言 `source_range` 必须落在片段 `[50,100)` 内失败；`source_range` 起点 40 早于片段源入点 50，且同样 0 帧长度源区间在时间线上对应剪前位置，和 `[0,10)` 不对应。2/2 复现。
2. **注册/载入接受文稿与 timing 数值不一致，导致页面显示范围与实际提交删除范围不同（作者未写，普通）**　探针 `probe_register_built_must_reject_document_and_timing_mismatch`：25fps、素材 100 帧；片段 `c1` 时间线/源 `[0,40)`；转写段源 `[10,20)`、词 `w1=[10,15)`、`w2=[15,20)`；构建 `idx-doc-timing` 后在调用公开 `register_built_speech_index` 前修改公开 `built.timing.clips[0].sentences[0].words` 为 `w1=[20,25)`、`w2=[25,30)`（仍满足片段几何/速度/顺序、无重叠，不改 snapshot/document/binding，无需重算文档校验和）。实际：`register_built_speech_index` 成功，`load_speech_index` 与 `load_speech_index_document` 成功；`read_speech_index_page` 返回 `w1` 源范围 `[10,15)`，索引 timing 中 `w1` 为 `[20,25)`；随后 `submit_speech_edit_value` 删除 `w1` 提交成功，`version_count=2`，`plan.remove_words[0].source_range=[20,25)`，即实际删掉 `[20,25)` 而分页向调用方显示 `[10,15)`。根因：`register_built_speech_index` 只校验文稿自身校验和及项目/版本/binding fingerprint 相等，未校验文稿 `clip/sentence/word` 范围与 `built.timing`/`built.snapshot` 一致；`validate_document_against_index` 载入时只核对 ID/数量等，不核对源/时间线范围。2/2 复现。
3. **无源余量降级词仍可经 v1 提交删除（设计观察）**　探针 `probe_no_margin_word_submit_behavior`：片段 `c1` 源 `[0,60)`，转写段 `[0,40)`、首词 `w1=[0,10)`；文档标记 `sentence.degraded=false`、`w1.degraded=true`、`w1.safe_to_edit=false`、原因 `NoSourceMargin`；调用 `submit_speech_edit_value` 删除 `w1` 实际提交成功 `version_count=2`、删除源 `[0,10)`。说明“降级/不安全”仅体现在文档与安全窗口函数，v1 提交路径不读取文档 `safe_to_edit`，剩余源帧 >0 即允许删除；C03/C04/C06 必须把安全窗口/降级元数据当作硬约束，不能假设服务端据 `safe_to_edit=false` 拒绝。此项列为观察而非独立阻断（作者报告已写“定位保留但不可安全删除”，但未明确提交层不拒绝）。

### 问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通 | `src/application/speech/index.rs::build_speech_index_from_revision`（`segment_source_range`、`sentence_timeline_range` 约 1284–1295 行，及 gap 的 `source_range` 写入） | 探针 `probe_cross_cut_sentence_source_range_must_stay_within_clip`：25fps，片段源 `[50,100)`，转写段 `[40,60)` 跨源入点，构建后文档句 `source_range=[40,60)`、`timeline_range=[0,10)`；2/2 复现 | 降级整句虽无词 ID，但 `source_range` 指向裁切外源帧且与时间线范围不配对，违反卡片“严格按裁切范围换算”；C03/C04/C05 若用 `source_range` 建保护/定位/报告，可能覆盖片段外或与画面时间不符 | 文档句范围改用裁切后的 `[clipped_start, clipped_end)` 映射，保持 `degraded` 与 `CrossCutWord/SentenceCrossesCut` 原因；若需保留原段范围，另加明确命名字段并保证 `source_range↔timeline_range` 一致；补跨入/跨出切边用例断言范围包含于片段且可往返 | 卡片验证命令；探针 1；`speech_index_build` 正反例 |
| 普通 | `src/application/speech/index.rs::register_built_speech_index`（1716–1775 行）、`validate_document_against_index`（1831–1943 行）、`load_speech_index_document` | 探针 `probe_register_built_must_reject_document_and_timing_mismatch`：构建后只改公开 `built.timing` 两词范围为 `[20,25)`/`[25,30)`，注册/载入均成功；分页词范围仍 `[10,15)`，提交 `w1` 实际删除 `[20,25)` 并形成 v2；2/2 复现 | 注册/载入的“可校验文稿”与提交使用的 timing 可分离，调用方看到的分页源/时间线范围与实际剪辑结果不同；损坏/被改写且重算校验和的文稿也能绕过结构交叉校验。C03/C04/C05 依赖分页数据做保护/审片时可能错位 | 注册前校验 `document.snapshot_id/project_id/revision_id/resolved_revision_id/rate` 与 built snapshot/timing/binding 一致，并逐 clip/sentence/word 校验 `clip_uuid/source_id/asset_id/source_in_out/speed/timeline_start_end` 与 `built.timing` 和 `built.snapshot` 的 ID 顺序/源与时间线范围完全一致；载入时同样对照 `record.timing` 做范围与几何交叉校验（不重查当前缓存）；补充 timing 突变/文档范围篡改的注册与载入拒绝用例，失败零索引/文稿写入 | 卡片验证命令；探针 2（应转拒绝）；`speech_index_build`、`speech_application`、`speech_api` |
| 观察 | `src/application/speech/index.rs::build_speech_index_from_revision`（保留降级词）、`src/application/speech/index.rs::speech_index_safe_*`；`src/application/speech.rs::submit_speech_edit_value` | 探针 `probe_no_margin_word_submit_behavior`：首词 `[0,10)` 贴源边界，文档 `safe_to_edit=false/degraded=true`，v1 `remove_words` 仍提交 v2 删除 `[0,10)`；2/2 复现 | 直接使用 v1 提交的调用方可能误删文档已标不安全的无余量词；不会删空片段时不会产生运行错误，但与“不可安全删除”语义不一致，需下游过滤 | 明确契约：若服务端应在提交时拒绝，则用绑定文稿/降级元数据校验 `safe_to_edit` 或等价几何余量并零提交；若保持 v1 编译兼容，则写入 C03/C04/C06 交接并在 C04/C06 强制安全窗口过滤，补边界测试与文档说明 | 卡片验证命令；探针 3；C04/C06 接入后的安全窗口回归 |
| 观察 | `src/application/speech/index.rs::validate_speech_index_freshness_with_config`（3101–3189 行）、`validate_speech_index_freshness`/`validate_freshness_with_dir` | 代码核对：`_with_config` 重新解析身份时固定传 `entry.cache_key.language`，无法接收调用方当前语言配置；提交闭包只做同步缓存/源校验，不能重新解析 `LocalBackendConfig`；`validate_speech_index_freshness` 未比较 `project.rate`（提交几何校验会拒绝，但新鲜度报告仍 fresh） | 仅切换语言/引擎配置但尚未重写缓存时，旧绑定快照新鲜度 API 无法发现语言配置变化；无当前配置参数时提交层只发现缓存/源变化。作者报告残留 4 已披露提交层限制，但语言参数缺口未单独说明 | 若要求配置变更自动阻断，在 `_with_config`/提交入口增加显式当前 language/config 参数或持久化配置指纹并重新解析比对；至少在文档与 C05 接口中说明只覆盖缓存身份/显式传入配置；补“语言配置变化但缓存未写”行为测试 | `speech_index_build`/`speech_application` 与后续 C05 新鲜度用例 |
| 观察 | `src/application/speech/index.rs::collect_restore_candidates`（2273–2412 行）、作者报告交接第 89 行；`SpeechIndexPage`/作者报告第 90 行 | 代码核对：仅 `load_revision_speech_records(workspace, revision_id)` 读取当前子版 sidecar，跨后续无关编辑不聚合祖先接缝；`SpeechIndexPage` 字段无 `binding_fingerprint`，`gaps` 仅当前页相关，`total_gaps` 为总数 | C04 在后续编辑后的新版本上可能看不到更早已提交但物理上仍存在的接缝；C05 若按报告读取分页 `binding.fingerprint`/全局 gaps 需改读 `SpeechIndexDocument`/`load_speech_index` 记录，报告描述易误导 | 交接明确当前 `collect_restore_candidates` 仅覆盖当前 revision 记录；C04 需沿父链聚合或独立保存纯停顿记录时校验祖先接缝；修正作者报告第 90 行或给分页补 `binding_fingerprint`/全量 gaps 字段并加测试 | C04 接缝恢复/多代编辑回归；C05 审片分页输出回归；卡片验证命令 |
| 观察 | `src/application/speech/index.rs::register_built_speech_index` 写入顺序；作者报告残留 5 | 代码核对：先 `register_speech_index` 写索引，再 `write_new_sidecar_json` 写文稿；文稿写失败/已存在冲突时索引可能已落盘但无文稿 | 故障后存在“索引已注册、文稿缺失”的可修复中间态（作者已披露，重复注册可修复缺失文稿），但单次调用不是原子零写入 | 若要严格零写入，先做文档目标存在/校验检查或采用可回滚事务/暂存双文件；补只读目录/文档冲突故障注入测试；当前作为已知限制交接 | 存储故障注入回归、`speech_index_build` |
| 观察 | `docs/evidence/alpha/C02.md` 未测项与接口声明；测试覆盖边界 | 阅读/运行：真实 `faster-whisper`/`whisper-cli`/`whisper` 与本地模型、真实授权中文人声未测（本机模块/命令均不存在）；`shots`/`cover_speech` 为空；纯停顿安全区间仅合成正反例；Windows/macOS 未编译运行；侧车磁盘满/只读/断电未注入；旧无绑定快照提交不强制新鲜度 | 真实模型/听感、跨平台、覆盖镜头和故障注入不能据本机合成测试宣称通过；C03/C04/C05/C06 必须保留这些未测限制并自行补齐所需证据 | 在有模型/授权素材/目标平台环境按 VERIFY S01/S02 及各自卡片复验；C03 持久化保护并覆盖旧快照；C04 保存纯停顿父子证据后接安全区间；C05 用真实音频验证；C06 透出 `StaleSnapshot` 的 `context.reason` | 各下游卡片验证集 + 真实模型/平台补充记录 |

- 未测/环境缺项：本机无 `faster-whisper`/`whisper` Python 模块（`importlib.util.find_spec` 均 False）与 `whisper-cli`/`whisper`/`faster-whisper` 命令，亦无本地模型与授权真人中文素材；C02 及复核探针全部用合成源文件/模型占位/可信缓存，不启动真实模型或 FFmpeg。未跑 Windows/macOS 实机；未做磁盘满/只读目录/断电/权限故障注入；未跑全仓 `cargo test --locked --no-fail-fast`（仅卡片指定集合及探针）。作者报告对这些未测项的披露属实，不能把 Linux 合成结果扩大为真实听感、真实模型或跨平台通过。

## 独立运行命令、计数和环境缺项

环境：Linux x86_64 uid 1000，`cargo 1.100.1` / `rustc 1.100.1`，`ffmpeg n9.1`，Python 3.14.10；`faster_whisper=False`、`whisper=False`、`whisper-cli`/`whisper`/`faster-whisper` 均不存在。所有命令在隔离副本/C02-review 探针副本执行，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review`、`CARGO_BUILD_JOBS=3`；未使用 `/tmp` 作构建输出，临时测试仅在 `/tmp/opencode/c02-review-probe`。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cargo check --locked --tests` | 0 | 编译通过，**0 warning**；无测试执行计数 | `/tmp/opencode/c02-review-check.log` |
| `cargo test --locked --no-fail-fast --test speech_index_build --test speech_application --test speech_edit_ir --test speech_compile --test speech_project_restore --test speech_api --test transcribe_cache` | 0 | 合计 **104 通过 / 0 失败 / 0 忽略 / 0 filtered / 0 measured**：`speech_index_build` 6、`speech_application` 18、`speech_edit_ir` 17、`speech_compile` 25、`speech_project_restore` 19、`speech_api` 8、`transcribe_cache` 11；7 个目标全部实际运行 | `/tmp/opencode/c02-review-card.log` |
| `git diff --check`（C02-review 副本） | 0 | 无空白错误 | 本报告命令输出 |
| 独立探针 `cargo test --locked --test c02_probe -- --nocapture`（运行 2 次） | 101（预期，反例断言失败） | 每次 **0 通过 / 3 失败 / 0 忽略 / 0 filtered**；探针 1、2 为产品缺陷且 2/2 失败，探针 3 为设计观察且 2/2 复现 | `/tmp/opencode/c02-review-probe-run1.log`、`/tmp/opencode/c02-review-probe-run2.log` |
| 作者产物核对 | — | 作者隔离副本三文件/补丁/日志与报告一致；未修改既有测试断言、无过滤/跳过 | `/home/k0/Code/.cutline-alpha-artifacts/C02/`；本报告变更核对 |

## 是否允许下游接手，以及明确限制

- **当前结论为“返工”，不允许把本候选作为已验收实现正式合入/解锁 C03/C04/C05/C06 签收**。C03 可先按已冻结接口做保护适配/测试准备（读取 `SpeechIndexDocument`/`SpeechIndexRecord.binding`、按快照再校验保护），但不得依赖当前候选的跨切句 `source_range` 或把文稿视为已与 timing 全量交叉校验；C04/C05/C06 可在最新集成副本等待 C02 修复并复验后接入。修复后最低复验集合：卡片验证命令、`cargo check --locked --tests`、作者 6 个 `speech_index_build` 用例、本报告探针 1/2（修复后应拒绝且零写入：跨切范围落在片段内、文稿/timing 不一致注册/载入失败）以及探针 3 明确的安全窗口行为测试；两文件修复补丁只应用到最新集成副本三文件范围，不得用 C02 旧副本整目录覆盖主工作区（主工作区后续已有其他卡变更）。
- 修复后允许下游接手的限制与接口要点：
  - C03：继续使用 `clip_uuid`/短 `clip_id`/`sentence_id`/`word_id`/源与时间线范围建立保护；旧无绑定快照与绑定快照都必须在唯一提交临界区按当前保护状态重新校验，不能依赖旧快照绕锁；跨切/转场/缺词降级句没有可编辑词 ID，保留整句/保护，不将其投影为均分词。`binding` 只对 C02 绑定记录启用新鲜度，旧记录 `fresh=false`。
  - C04：用 `speech_index_safe_word_windows`/`speech_index_safe_window_for_word_range` 过滤可删词；该过滤器排除 `degraded`、无余量、非精确往返和降级句，但 v1 `submit_speech_edit_value` 本身不会因 `safe_to_edit=false` 拒绝（见观察项），C04/C06 必须硬过滤。`collect_restore_candidates` 当前只从当前 `revision_id` 的已提交 sidecar 和左右实例产生 `RemoveWords` 候选且恒 `breath_available=false`、`GapContainsRemovedWords`；纯停顿需 C04 独立保存父子版本/两侧源边界/无词安全区间后接 `compute_restore_safe_range`，不得把含词缺口当换气。后续无关编辑不会自动聚合祖先旧接缝，C04 需沿父链或独立记录处理。`shots` 为空，`cover_speech` 暂不支持。
  - C05：分页返回 `body_text`/`display_text`/`display_text_source`、逐词 `safe_to_edit`/`degradation_reasons`、页面相关 `gaps` 与 `total_gaps`；`binding_fingerprint` 和全量 `gaps` 在 `SpeechIndexDocument`/记录层，不在 `SpeechIndexPage` 顶层（作者报告第 90 行需修正）。新鲜度分层：`load_speech_index` 验证持久化/项目版本身份，不查当前缓存；`validate_speech_index_freshness` 查缓存/源/摘要，`_with_config` 查显式传入配置与身份但语言参数来自绑定键，无法发现仅调用方语言配置变化；缺音频/真实模型测试仍保留未确认，不得代替真人听感。
  - C06：调用 `build_speech_index_from_revision`（或 `build_speech_index_local`）→`register_built_speech_index`→`load_speech_index`/`read_speech_index_page`→`submit_speech_edit_value`；保持 `snapshot_id` 稳定、同号重放取原版本，新提交先取得结构化 `StaleSnapshot`（`context.reason` 如 `source_changed`/`cache_corrupt`/`cache_identity_mismatch`/`config_fingerprint_mismatch`/`revision_not_current`）零提交；不得只透出文案或把历史文档读取误当当前可提交；HTTP 侧车目录/0600/严格解析沿用现有 `speech/` 规则。

---

# C02　独立复核　第 2 轮

- 复核人及被复核候选身份　同一独立复核 subagent（只读复核；未修改任何产品、测试或验收基准；未提交、未发布）。被复核候选为作者第 2 轮报告 `docs/evidence/alpha/C02.md` 末尾“第 2 轮（返工）”及已同步隔离副本 `/home/k0/Code/.cutline-alpha-work/C02-review`；复核前本报告第 1 轮 sha256 与作者引用 `d2c346ed…fd5293b` 一致，`HEAD` 仍为 `58c30868bca8336e0c599a65f6c88a4d0aec1001`，既有基线 `15 files changed, 3002 insertions(+), 291 deletions(-)`（相对第 1 轮 +12 行在 `speech.rs`）。本轮候选三文件与主工作区隔离副本、作者副本 `/home/k0/Code/.cutline-alpha-work/C02`、`/home/k0/Code/.cutline-alpha-artifacts/C02/files` 及补丁逐字节一致：
  - `src/application/speech.rs`（3915 行，mode 0755，sha256 `35173cf47450d48f5d2e81e12619ed60bcc30a4d198259e153156ac29b409014`）
  - `src/application/speech/index.rs`（4111 行，mode 0644，sha256 `9f2f17eff607642ea82ffe977d27bfa5678b2fc45b891b22bd517f9b757404d6`）
  - `tests/speech_index_build.rs`（2544 行，mode 0644，sha256 `0bcd8d12eec42480162900d37fabef330d574214e8feaa8bddbacf21520b9efb`）
  - 补丁 `c02-speech-index.patch` sha256 `5353711e…ea1268a`、增量 `rework.patch` sha256 `d2f5dafe…f747a09`；上游 C01 三文件哈希仍未变。工具链 cargo/rustc 1.100.1，Linux x86_64 uid 1000；隔离构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework2`、`CARGO_BUILD_JOBS=3`；本轮探针副本 `/tmp/opencode/c02-review-rework2-probe`（未写入候选或主工作区）。
- 结论　**返工**。第 1 轮两个普通问题（跨切降级句范围未裁切、注册/载入未校验文稿与 timing 数值一致）及观察 1–5 的修复均已核对：旧探针 1–3 原封不动重跑 3/3 通过；第 2 轮新增 `timeline_digest`、文稿↔timing/snapshot/asset_map/binding/project 交叉校验、提交闭包文稿校验与 `unsafe_word_window` 拦截、`_with_config` 显式语言、祖先接缝聚合、分页 `binding_fingerprint`、侧车预检/修复均有代码与测试证据。但本轮新增的全量文稿交叉校验引入了确定的**正常路径过度拒绝**：C01 明确允许“固定请求语言 `zh` + 后端上报 `zh-CN`”和“自动检测键 `None` + 任意合法上报语言”，C02 构建成功后却因 `SpeechIndexDocument.clip.language` 取上报值、`SpeechTranscriptBinding.language` 取请求键值，在注册时被 `validate_document_against_geometry` 以 `CorruptRecord/document_clip_binding_mismatch` 拒绝，合法构建无法注册、载入、提交。该问题需最小修复并复验后再验收。

## 独立推导的预期、与原卡的差异

1. 本轮独立预期：第 1 轮探针 1 应输出裁剪后的 `sentence source_range=[50,60)` 与 `timeline_range=[0,10)`；探针 2 应拒绝被篡改的公开 `built.timing` 且零写侧车/零提交；探针 3 的无余量/doc 降级词应被绑定提交以 `InvalidTiming/unsafe_word_window` 零提交拒绝；安全内部词的合法编辑仍应提交；跨源入/出点、变速跨切、转场、缺词降级句与句/词缺口范围均应落在片段内且 `source_range↔timeline_range` 使用同一切符号映射；`timeline_digest` 与文稿全量交叉校验应拒绝篡改 timing/文稿/索引/绑定/asset_map/ID/顺序/数量，且不误拒构建器自身产生的合法输出；分页 `binding_fingerprint` 与文稿全量 `gaps` 语义应和报告一致；侧车预检不得因验证/冲突失败留下索引；祖先接缝只按当前 revision 唯一匹配实例返回。
2. 与作者报告/原卡的差异：作者报告第 2 轮新增“语言兼容”正面路径未覆盖——测试夹具全部令 `transcript.language` 与请求语言完全相同（如 `Some("zh")`/`"zh"`），未测试 C01 round2 明确支持的 `zh→zh-CN` 和自动检测 `None→zh`。结果构建出的合法 `BuiltSpeechIndex` 被本轮新交叉校验拒绝。另发现一个结构性交叉校验缺口（观察）：从降级文稿中删除全部 `gaps` 并重算文稿校验和后，`load_speech_index_document` 仍成功返回 `gaps=0`，说明 `gaps` 完整性未被交叉校验；以及 round1 绑定记录（无 `timeline_digest`）在绑定 schema 仍为 1 时会被当作 `CorruptRecord/invalid_structure` 读取失败（round1 未验收发布，列为兼容观察）。

## 核对过的变更和未跟踪文件

- C02 相对第 1 轮仅 `src/application/speech.rs`（+12 行提交闭包绑定词安全校验）、`src/application/speech/index.rs`（+770 行，第 1 轮 3341→4111 行）、`tests/speech_index_build.rs`（+786 行，1758→2544 行）三文件；未改 `src/transcribe*`、`src/project.rs`、`src/api.rs`、C01 测试或既有测试。既有相关测试哈希与主工作区/第 1 轮一致（`speech_application` `464ea50…8d19f`、`speech_edit_ir` `851c4eb…63e4d`、`speech_compile` `d64b6f0…47ba4`、`speech_project_restore` `db97535…fdb9`、`speech_api` `c54d23f…c2694`、`transcribe_cache` `ae0ee7f…2d6f2`）；`git diff --check` 退出码 0；无新增过滤/忽略/静默跳过。
- 测试改动核对：第 1 轮用例中把 c4 提交词从贴边词改为安全内部词、把分割片段后页句数从 2 更新为 3，属于第 2 轮安全词约定与不同切口导致的期望更新，旧断言未被删除或用宽断言掩盖；新增 4 个 `speech_index_build` 用例（裁剪范围/变速、timing/文稿篡改零写、侧车预检/修复、祖先接缝聚合）；`speech_index_build` 共 10 个用例全部通过。
- 静态核对修复点：`SpeechIndexBinding.timeline_digest` 为 snapshot+timing 规范 JSON SHA-256，纳入绑定指纹并在 `validate_binding_self` 重算；`register_built_speech_index` 写索引前完成 binding/项目/素材/几何/文稿全量校验及现有文稿预检，文稿存在相同内容时不重写、不同/损坏先拒绝，缺文稿中间态由载入/提交报 `missing_document` 且重复注册可补写；`validate_document_against_geometry` 逐片段/句/词/缺口核对 timing、snapshot、asset_map、绑定与项目 revision，并验证每题余量/往返/降级/安全标记；提交闭包在新鲜度后校验文稿与 `safe_to_edit`/`degraded` 词；`validate_freshness_with_dir` 补 `project.rate` 并统一公开/同步新鲜度；`_with_config` 新增 `current_language` 显式参数；分页顶层新增 `binding_fingerprint`；`collect_restore_candidates` 沿父链聚合、防环、唯一匹配当前 revision 相邻左右实例并去重。未发现侧车预检绕过、旧无绑定兼容破坏或哈希覆盖之外的 timing/asset_map/binding 绕过路径（除下述语言过拒与观察项）。

## 作者未提供的反例、原始输入、实际输出、复现率

独立探针副本 `/tmp/opencode/c02-review-rework2-probe`：
- 第 1 轮原封不动的 `tests/c02_probe.rs`（本轮构建）：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework2 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe -- --nocapture`，退出码 **0**，**3 通过 / 0 失败 / 0 忽略**。实际输出：探针 1 `COUNTEREXAMPLE-1 clip_source=[50, 100) sentence_source=[50, 60) sentence_timeline=[0, 10) degraded=true reasons=[CrossCutWord]` 且通过；探针 2 `OK-2 registration rejected mismatch: corrupt_record … binding_timeline_digest_mismatch`；探针 3 `OK-3 rejected: invalid_timing …`（`context.reason=unsafe_word_window`）。
- 新探针 `tests/c02_probe_round2.rs`（本轮作者未写）：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework2 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe_round2 -- --nocapture`，两次完整运行均退出码 **101**、**0 通过 / 2 失败 / 0 忽略 / 0 filtered**，每项 2/2 复现：
  1. **合法语言兼容构建被注册拒绝（高，作者未写）**　`probe_reported_vs_requested_language_must_register`：25fps、素材 100 帧、片段 `c1` 源/时间线 `[0,40)`，转写段 `[10,20)` 含两词。用例 1 请求语言 `Some("zh")`、可信缓存 `Transcript.language=Some("zh-CN")`（C01 明确接受主标签兼容）；实际输出 `LANG-CASE-1 doc_clip.language=Some("zh-CN") binding.language=Some("zh")`，`build_speech_index_from_revision` 成功，但 `register_built_speech_index` 返回 `SpeechApplicationError { code: CorruptRecord, reason: "document_clip_binding_mismatch", path: speech/documents/<sha>.json }`。用例 2 自动检测键 `current_language=None`、`Transcript.language=Some("zh")`（C01 明确允许自动键接受任意合法上报语言）；实际输出 `LANG-CASE-2 doc_clip.language=Some("zh") binding.language=None`，同样注册返回 `CorruptRecord/document_clip_binding_mismatch`。两例均未写索引/文稿，但合法构建完全无法注册/载入/提交；默认 `SpeechIndexBuildRequest::local_default` 使用 `language=None`，真实缓存一旦上报语言就会落入该路径。根因 `src/application/speech/index.rs` `validate_document_against_geometry` 第 2141–2144 行要求 `doc_clip.language == transcript_binding.language`，而构建处 `SpeechIndexClipDocument.language = transcript.language`（第 1669 行）与 `SpeechTranscriptBinding.language = key.language`（第 1288 行附近）语义不同。
  2. **删除降级缺口并重算文稿校验和仍可载入（观察，作者未写）**　`probe_gap_removal_with_recomputed_checksum`：25fps，单片段 `[0,40)`，可信转写只有缺词句段 `[10,20)`、`words=[]`，构建 `idx-gap` 产生 `MissingWordTiming` 缺口；正常注册后，从已注册文稿 JSON 的 `gaps` 清空并重算文稿校验和写回，调用 `load_speech_index_document`。实际输出 `OBSERVATION-GAP load accepted document with gaps removed (gaps=0)`；`validate_document_against_geometry` 只校验现有缺口引用/范围合法，未校验降级句/降级词必有对应缺口、缺口 `gap_id` 唯一或缺口与降级原因一致。2/2 复现。此项不影响可编辑词范围/删剪帧，但 C04/C05 若依赖全局缺口报告可能漏报；列为观察而非单独阻断。

### 第 2 轮问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 高（正常路径阻断） | `src/application/speech/index.rs::validate_document_against_geometry`（约 2141–2144 行 `doc_clip.language != transcript_binding.language`）与 `build_speech_index_from_revision` 的 `doc_clip.language`/`SpeechTranscriptBinding.language` 赋值（约 1280–1300、1669 行） | 探针 `probe_reported_vs_requested_language_must_register`：请求语言 `Some("zh")` + 缓存 `Transcript.language=Some("zh-CN")`；以及请求语言 `None` + 上报 `Some("zh")`；构建成功后 `register_built_speech_index` 均返回 `CorruptRecord/document_clip_binding_mismatch`；2/2 复现 | C01 round2 明确兼容的语言上报形式（主标签兼容、自动检测任意语言、以及上报为 `None` 的合法缓存）被 C02 构建器自身产出的索引拒绝，默认 `language=None` 的构建几乎对所有真实上报语言都不可注册，阻断正常注册/载入/提交，与卡片“语言变化正反例”和“不误拒合法输出”冲突 | 统一语言语义：要么构建时 `doc_clip.language` 直接使用绑定请求键（并在需要时另存上报语言），要么校验改为允许绑定 `Some(requested)` 与文档 `Some(reported)` 主标签兼容、上报 `None` 合法、绑定 `None` 自动检测接受任意合法上报语言；不要要求原始字符串相等。补充 `zh/zh-CN`、`None/zh`、`zh/None` 等合法注册/分页/提交用例，同时保留 `zh/en` 拒绝的负例 | 卡片验证命令；第 2 轮探针 `c02_probe_round2` 语言两例（应转绿）；本轮旧探针 3/3；`speech_index_build`、`speech_application`、`transcribe_cache` |
| 观察 | `src/application/speech/index.rs::validate_document_against_geometry`（缺口循环约 2433–2553 行）与 `compute_document_checksum` | 探针 `probe_gap_removal_with_recomputed_checksum`：删除降级文稿的唯一 `MissingWordTiming` 缺口并重算文稿校验和，`load_speech_index_document` 成功返回 `gaps=0`；2/2 复现 | 重算校验和后的文稿可丢失/伪造缺口报告（C04/C05 依赖缺口/降级原因展示）；不影响词/句范围与删剪帧安全，但因校验和不是认证，结构交叉校验可再补缺口与降级标志/词级降级原因一一对应及 `gap_id` 唯一性 | 在 `validate_document_against_geometry` 校验缺口集合完整性：每个降级句/降级词至少一个对应 sentence/word 缺口且原因匹配（或文档明确允许非完备列表），`gap_id` 唯一、`gap_id`/理由/引用与文档降级标记一致；补删缺口/改原因/重复 ID 的重算校验和拒绝用例 | `speech_index_build` 篡改矩阵用例、分页/文稿读取回归 |
| 观察（兼容） | `src/application/speech/index.rs::SpeechIndexBinding`（`timeline_digest` 必填但 `SPEECH_INDEX_BINDING_SCHEMA_VERSION` 仍为 1） | 代码核对：任一第 1 轮绑定的 `SpeechIndexRecord` JSON 缺少 `timeline_digest`，第 2 轮反序列化报 `CorruptRecord/invalid_structure`，不是明确的旧 schema 拒绝或迁移；旧无绑定记录/旧入口不受影响（既有测试全绿） | 第 1 轮候选未验收发布，当前无已发布工程迁移要求；若内部留有第 1 轮绑定 sidecar，会被当作结构损坏，诊断不清晰 | 因绑定字段形状变化，建议把 `SPEECH_INDEX_BINDING_SCHEMA_VERSION` 升为 2 并让旧版本走明确 `unsupported_binding_schema`（或若需兼容则提供 `timeline_digest` 缺省迁移并重建校验）；同步报告/测试 | `speech_index_build` 旧绑定/旧 schema 用例、`speech_application` 兼容回归 |
| 观察（残留/未测） | 作者报告第 2 轮残留 1–7；`register_built_speech_index` 侧车写入顺序 | 阅读/运行：侧车仍非跨文件原子事务（预检已覆盖验证/冲突/损坏失败零写，索引写后文稿写失败仍可能留索引缺文稿中间态，载入/提交报 `missing_document` 且重复注册可修复，未做磁盘满/只读/断电注入）；真实模型/人声、`shots`/`cover_speech`、纯停顿安全区间、旧无绑定快照不强制安全词/新鲜度、Windows/macOS 未测；`compute_restore_safe_range` 余量仍是左右片段源长度而非声学边界 | 与作者披露一致，不影响本轮已测 Linux 合成路径，但不得外推为真实模型/听感/跨平台/故障恢复通过；C03/C04/C05/C06 仍须按各自卡片补测 | 保持交接限制；有模型/素材/目标平台环境时按 VERIFY S01/S02 和各下游卡片补真实证据；侧车故障注入留 C02 后续或 C05 集成前验证 | 各下游卡片验证集与真实环境记录 |

- 未测/环境缺项：本机无 `faster-whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令、无本地模型/授权真实中文人声；C02 及两个复核探针仍全为 tempdir 合成源/模型占位/可信缓存，不启动真实模型或 FFmpeg；未跑 Windows/macOS，未做磁盘满/只读/断电故障注入；未跑全仓 `cargo test`（仅卡片指定集合、`inspect_application`、旧探针及新探针）。

## 独立运行命令、计数和环境缺项（第 2 轮）

环境：Linux x86_64 uid 1000，`cargo 1.100.1` / `rustc 1.100.1`，`ffmpeg n9.1`，Python 3.14.10；`faster_whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令均不存在。所有命令在隔离副本/复核探针副本执行，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework2`、`CARGO_BUILD_JOBS=3`。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cargo check --locked --tests` | 0 | 编译通过，**0 warning**；无测试执行计数 | `/tmp/opencode/c02-review2-check.log` |
| `cargo test --locked --no-fail-fast --test speech_index_build --test speech_application --test speech_edit_ir --test speech_compile --test speech_project_restore --test speech_api --test transcribe_cache` | 0 | 合计 **108 通过 / 0 失败 / 0 忽略 / 0 filtered / 0 measured**：`speech_index_build` 10、`speech_application` 18、`speech_edit_ir` 17、`speech_compile` 25、`speech_project_restore` 19、`speech_api` 8、`transcribe_cache` 11；7 个目标全部实际运行 | `/tmp/opencode/c02-review2-card.log` |
| `cargo test --locked --no-fail-fast --test inspect_application`（相关回归） | 0 | **4 通过 / 0 失败 / 0 忽略** | `/tmp/opencode/c02-review2-related.log` |
| `git diff --check`（C02-review 副本） | 0 | 无空白错误 | 本报告命令输出 |
| 第 1 轮原探针 `cargo test --locked --test c02_probe -- --nocapture`（`/tmp/opencode/c02-review-rework2-probe`） | 0 | **3 通过 / 0 失败 / 0 忽略**（第 1 轮 2 个缺陷与安全词观察全转绿） | `/tmp/opencode/c02-review2-probe-old.log` |
| 新探针 `cargo test --locked --test c02_probe_round2 -- --nocapture`（运行 2 次） | 101（预期，含语言过拒反例与缺口观察断言） | 每次 **0 通过 / 2 失败 / 0 忽略 / 0 filtered**；语言两例与缺口删除观察均 2/2 复现 | `/tmp/opencode/c02-review2-probe-new-run1.log`、`/tmp/opencode/c02-review2-probe-new-run2.log` |
| 作者产物核对 | — | 隔离副本/作者副本/文件副本/补丁 sha256 与报告一致；既有测试未改断言、无过滤/跳过 | `/home/k0/Code/.cutline-alpha-artifacts/C02/`、本报告变更核对 |

## 是否允许下游接手，以及明确限制（第 2 轮）

- **当前仍不允许把本候选作为已验收实现正式合入或解锁 C03/C04/C05/C06 签收**（本轮结论“返工”）。第 1 轮两个普通问题与主要观察项均已闭环并独立验证，但新增语言过拒使 C01 合法缓存（尤其默认自动语言/带地区后缀上报）无法注册，属正常主路径阻断，修复范围很小（集中在校验语言相等或构建赋值/兼容比较），修正后重跑上述最小复验集合即可重新送审。C03 可按已冻结接口继续做保护适配，但不得依赖当前候选注册任何带地区/自动语言上报的真实构建；C04/C05/C06 等修复复验通过后接入。
- 修复后最小复验集合：卡片验证命令（`speech_index_build` 应新增/覆盖语言兼容正例并保持 10+ 通过）、`cargo check --locked --tests`、`inspect_application`、第 1 轮旧探针 3/3、第 2 轮新探针语言用例（两例转绿；缺口观察若有修复则同测）、作者全部 `speech_index_build` 用例；若顺手处理缺口完整性与绑定 schema 版本观察项，再补对应删缺口/旧绑定负例。只应用三文件修复补丁到最新集成副本，勿用旧副本整目录覆盖主工作区（主工作区已有其他卡后续变更）。
- 修复后允许下游接手的限制（在作者第 2 轮交接基础上补充）：
  - C03：使用 `SpeechIndexDocument` 的短/长 ID 与已裁剪配对的源/时间线范围；降级句仍无词 ID，保护/锁定不得投影为均分词；旧无绑定快照不强制 C02 新安全词校验，必须在唯一提交临界区按当前保护重验。
  - C04：可删词必须经 `speech_index_safe_word_windows`/`speech_index_safe_window_for_word_range`（绑定提交会拒绝 `InvalidTiming/unsafe_word_window`）；`collect_restore_candidates` 已聚合当前及祖先已验证记录并在当前 revision 唯一匹配左右实例，但仍只覆盖 `RemoveWords` 含词缺口、`breath_available=false`，纯停顿须 C04 独立保存父子/两侧源边界/无词安全区间后调用 `compute_restore_safe_range`；`shots` 为空、`cover_speech` 暂不支持。
  - C05：分页顶层已有 `binding_fingerprint`，`gaps` 仅当前页相关、`total_gaps` 为总数；全量缺口/文稿用 `SpeechIndexDocument`。新鲜度/配置校验使用新签名 `validate_speech_index_freshness_with_config(..., current_language, ...)`；删除缺口并重算文稿校验和当前仍会被当作合法文稿（观察），在缺口完整性补齐前不要仅凭 `gaps` 判断无降级；真实模型/听感未测。
  - C06：保持 `build`→`register_built`→`load/page`→`submit` 链路与同号重放语义；透出 `StaleSnapshot`/`CorruptRecord`（`binding_timeline_digest_mismatch`、`document_*`、`missing_document`）和 `InvalidTiming/unsafe_word_window` 的 `context.reason`，失败零重试副作用；侧车索引缺文稿中间态须用重复 `register_built_speech_index` 修复，不能绕过。

---

# C02　独立复核　第 3 轮

- 复核人及被复核候选身份　同一独立复核 subagent（只读复核；未修改任何产品、测试或验收基准；未提交、未发布）。被复核候选为作者第 3 轮报告 `docs/evidence/alpha/C02.md` 末尾“第 3 轮（返工）”及已同步隔离副本 `/home/k0/Code/.cutline-alpha-work/C02-review`；复核前本报告（第 1–2 轮）sha256 `2899b6e51ba21d9c1a0291d63cfd276b6b181f393ee005dc297861b0f9c9329c` 与作者引用一致，`HEAD` 仍为 `58c30868bca8336e0c599a65f6c88a4d0aec1001`，既有基线 `15 files changed, 3002 insertions(+), 291 deletions(-)`。本轮候选三文件与主工作区隔离副本、作者副本 `/home/k0/Code/.cutline-alpha-work/C02`、`/home/k0/Code/.cutline-alpha-artifacts/C02/files` 及补丁逐字节一致：
  - `src/application/speech.rs`（3915 行，mode 0755，sha256 `35173cf47450d48f5d2e81e12619ed60bcc30a4d198259e153156ac29b409014`，与第 2 轮相同）
  - `src/application/speech/index.rs`（4314 行，mode 0644，sha256 `5b7ff0a3e85f9e0160eb10d1d3cc634d2865360252d0827d31293564a187e8fe`）
  - `tests/speech_index_build.rs`（3028 行，mode 0644，sha256 `8ecb479925c9cffa145010b3c482923ae1f90649f2781dcfd6683ae80c34e56d`）
  - 补丁 `c02-speech-index.patch` sha256 `4530d63c648cab18ade8a638156ba3c787c8a20c53a77303bc87ceece824569c`、第 2→3 增量 `rework-r3.patch` sha256 `8324ccfa…0165c64e`；上游 C01 三文件哈希未变。工具链 cargo/rustc 1.100.1，Linux x86_64 uid 1000；隔离构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework3`、`CARGO_BUILD_JOBS=3`；复核探针副本 `/tmp/opencode/c02-review-rework3-probe`（未写入候选或主工作区）。
- 结论　**返工（剩余两项普通级校验收口）**。第 2 轮高严重度语言误拒、缺口删除观察、schema1 兼容观察的前轮原探针已全部转绿：第 1 轮 3 个探针 3/3 通过、第 2 轮 2 个探针 2/2 通过；合法语言组合 `zh/zh-CN`、`None/zh` 均已能 build→register→load→page→submit，`zh/None`、`zh/ ZH-CN ` 由作者测试覆盖且通过；删除缺口重算校验和得 `document_gap_set_mismatch`；旧 schema1 绑定读取/新鲜度/提交/重放测试通过；卡片验证 111 通过/0 失败/0 忽略。但独立新探针仍发现两处作者未写的可复现普通缺口：**（1）`register_built_speech_index` 仍接受并新写出转换为旧 schema1（无 `timeline_digest`）的 built，违反“新记录写 schema2/不静默放宽新记录”，且降级为 schema1 后篡改 timing 时 `load_speech_index` 单独接受**（文稿载入/分页/提交因几何交叉校验拒绝，未形成提交绕过）；**（2）缺口重推信任被篡改的降级句原因，重复句级降级原因并同步多加对应缺口（重算文稿校验和）后仍能载入/分页**，未完全满足“多加/重复原因均拒绝”。两项均需最小修复并复验后再作为已验收候选正式交接。

## 独立推导的预期、与原卡的差异

1. 本轮独立预期：C01 兼容语言组合（请求 `zh`+上报 `zh-CN`、自动键 `None`+任意合法上报、请求 `zh`+上报 `None`、大小写/空白子标签）必须能完成构建、注册、文稿载入、分页和合法提交；真正不兼容的 `zh`/`en` 必须在注册、载入、提交以结构化语言原因拒绝且零写入，且语言检查不得替代 timing/文稿交叉校验。缺口集合必须由降级句/词标记确定性重推并与文稿逐字段相等，清空/漏项/改原因/重复 ID/多加/重排/改消息/重算校验和均拒绝；合法无缺口与多缺口文档不误拒。新绑定写入必须为 schema 2 且强制 `timeline_digest`；旧 schema 1 缺摘要只能按旧指纹视图读取、新鲜度校验、提交与重放，不得放宽新写入；schema 非 1/2 明确 `unsupported_binding_schema`；旧无绑定记录与既有接口保持兼容。前两轮跨切裁剪、timing/文稿篡改零写、`unsafe_word_window`、显式语言配置失效、祖先接缝聚合、分页 `binding_fingerprint`、侧车预检/修复均不得回归。
2. 与前两轮/作者第 3 轮报告的差异：语言误拒与删除缺口问题已按规定修复，旧 schema1 读取/新鲜度/提交/重放正向路径与作者测试一致；但作者测试的旧 schema1 是从当前 schema2 记录转换后仅验证“读取”，未检查写入入口是否拒绝 schema1 新记录；缺口测试覆盖了修改 gap 自身（清空/漏一条/改 gap.reason/重复 gap_id/加无因缺口/反转），未覆盖同时篡改句级 `degradation_reasons`（重复原因/非法句级原因）并同步构造对应缺口的自洽篡改。两项反例均在“重算校验和后再篡改”的同一验证模型内复现。

## 核对过的变更和未跟踪文件

- 本轮仅修改 `src/application/speech/index.rs`（+203 行，4111→4314 行）与 `tests/speech_index_build.rs`（+484 行，2544→3028 行）；`src/application/speech.rs`、`src/transcribe*`、`src/project.rs`、`src/api.rs` 及既有测试均未改。既有相关测试哈希与主工作区/前轮一致（`speech_application` `464ea50…8d19f`、`speech_edit_ir` `851c4eb…63e4d`、`speech_compile` `d64b6f0…47ba4`、`speech_project_restore` `db97535…fdb9`、`speech_api` `c54d23f…c2694`、`transcribe_cache` `ae0ee7f…2d6f2`）；`git diff --check` 退出码 0；无新增过滤/忽略/静默跳过；原有 10 个 `speech_index_build` 用例保留，新增 3 个共 13 个全部实际运行。
- 静态核对：新增 `normalize_language_tag`/`document_language_is_compatible` 与 C01 `normalize_language`/`language_tags_compatible` 的 trim/小写/64 字符/控制符与隐藏格式符/主标签规则一致；构建时文档片段语言写规范化上报值，绑定保留规范化请求键；不兼容文档返回 `document_clip_language_mismatch`，不绕过 timing/文稿/几何校验。`derive_expected_gaps_from_document` 与构建器共用 `sentence_gap_message`/`word_gap_message`，按 clip→sentence→word 顺序重推 `g1..` 缺口并与 `document.gaps` 全量比较，新增 `document_gap_set_mismatch`；但句级 `degradation_reasons` 本身未验证去重/排序/仅允许句级原因。绑定 schema 升至 2，`timeline_digest` serde default+空跳过；schema1 缺摘要走 V1 指纹视图，schema1 带摘要走新视图，schema2 强制摘要，其他版本 `unsupported_binding_schema`；`load`/`freshness`/`submit` 各层均运行文稿↔timing 几何交叉校验；旧无绑定/旧接口兼容未变。发现 `register_built_speech_index` 未限制新写 binding 必须为 schema2，且未区分“既有旧记录修复”与“全新写入”。

## 作者未提供的反例、原始输入、实际输出、复现率

独立探针副本 `/tmp/opencode/c02-review-rework3-probe`：
- 旧探针原封不动重跑：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework3 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe --test c02_probe_round2 -- --nocapture`，退出码 **0**，**5 通过 / 0 失败 / 0 忽略**：第 1 轮探针 1 输出 `clip_source=[50,100) sentence_source=[50,60) sentence_timeline=[0,10)` 并 ok；探针 2 `OK-2 ... binding_timeline_digest_mismatch`；探针 3 `OK-3 ... invalid_timing`；第 2 轮语言两例输出 `LANG-CASE-1 doc_clip.language=Some("zh-cn") ... registered ok`、`LANG-CASE-2 doc_clip.language=Some("zh") ... registered ok`；缺口删除输出 `OK-GAP load rejected gap removal: corrupt_record reason=document_gap_set_mismatch`。
- 新探针 `tests/c02_probe_round3.rs`（作者未写）：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework3 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe_round3 -- --nocapture`，两次完整运行均退出码 **101**、**1 通过 / 2 失败 / 0 忽略 / 0 filtered**（两个新反例各 2/2 复现；降级+篡改正向探针两次通过）：
  1. **新写入仍接受 schema1 无摘要绑定（普通，作者未写）**　`probe_register_built_accepts_new_schema1_without_timeline_digest`：25fps、素材 100 帧、片段 `[0,40)`、转写段 `[10,20)` 两词；正常构建 schema2 后，将公开 `built.binding` 改为 `schema_version=1`、清空 `timeline_digest`、按 V1 视图重算 `fingerprint`、同步更新 `document.binding_fingerprint` 并重算文档校验和（`built` 字段全部公开），在全新工作区调用 `register_built_speech_index`。实际输出 `OBSERVATION-R3-NEW-SCHEMA1 register_built accepted new legacy binding: schema=1 timeline_digest_empty=true replayed=false`；断言新写入应要求 schema2 失败。2/2 复现。影响：公开新写入口可创建没有 `timeline_digest` 的新绑定记录，与作者第 3 轮“新记录写 schema2/不静默放宽新记录”的声明不符；之后若直接信任 `load_speech_index` 的 timing 而不经文稿/新鲜度，无法发现旧 schema1 的 timing 篡改。
  2. **重复句级降级原因 + 同步多加缺口通过（普通，作者未写）**　`probe_duplicate_sentence_reason_and_gap`：25fps、素材 100 帧、片段 `[0,40)`、可信转写只有缺词句段 `[10,20)`、`words=[]`；构建并注册 `idx-r3`（文稿 1 条 `MissingWordTiming` 缺口 `g1`）；将句 `degradation_reasons` 从 `[MissingWordTiming]` 改为 `[MissingWordTiming, MissingWordTiming]`，追加完全相同的 `g2` 缺口，重算文稿校验和并写回，调用 `load_speech_index_document`。实际输出 `COUNTEREXAMPLE-R3-DUP reason duplicated, gaps accepted: reasons=[MissingWordTiming, MissingWordTiming] gaps=2`；断言应拒绝失败。2/2 复现。根因：`derive_expected_gaps_from_document` 直接遍历文档 `sentence.degradation_reasons`，而 `validate_document_against_geometry` 只校验句级原因非空，未校验句级原因去重/排序/属于句级合法集合，因此“多加缺口 + 多加对应原因”能自洽通过；同样可把句级原因替换为词级/接缝原因并同步改缺口。影响：重算校验和后可伪造重复/不可能的降级原因与缺口计数，C05 报告/缺口完整性不可靠；不改变可编辑词集合与删剪帧，未发现保护绕过。
  3. **降级 schema1 + 篡改 timing 的写入边界（正向探针）**　`probe_downgraded_schema1_timing_tamper_blocks_document_and_submit`（通过）：把已注册 schema2 记录降级为 schema1 无摘要并篡改 timing 两词范围为 `[20,25)/[25,30)`，重算索引校验和；实际输出 `R3-DOWNGRADE raw load_speech_index accepted=true`、`doc load rejected=true reason=document_geometry_identity_mismatch`、`submit rejected=true reason=document_geometry_identity_mismatch`，版本数仍 1、项目字节不变。说明旧 schema1 无摘要时单独 `load_speech_index` 无法校验 timing 与文稿一致（作者已披露依赖文稿交叉校验），分页/载入文稿/提交均拒绝；下游不得只读 `load_speech_index` 的 timing 做剪辑。

### 第 3 轮问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（新写入兼容/校验边界） | `src/application/speech/index.rs::register_built_speech_index`（约 2040 行起）与 `validate_binding_self`（295–311 行允许 schema1） | 探针 `probe_register_built_accepts_new_schema1_without_timeline_digest`：把正常 built 改为 schema1/空 `timeline_digest`/V1 指纹并重算文档校验和，全新工作区 `register_built_speech_index` 返回 Ok，写出 `schema=1`、`timeline_digest_empty=true` 的新索引；2/2 复现 | 新写入入口可静默创建无时间线摘要的旧格式记录，违反“新记录写 schema2/不静默放宽新记录”；虽然文稿↔timing 几何交叉校验仍保证分页/提交不误剪，但直接 `load_speech_index` 的 timing 不受摘要保护，且报告“新产物均 schema2”对公开注册入口不成立 | 在 `register_built_speech_index` 新写入路径要求 `built.binding.schema_version == SPEECH_INDEX_BINDING_SCHEMA_VERSION`（2）且 `timeline_digest` 非空；若需支持旧记录缺文稿修复/重放，仅当同 snapshot_id 的已存在索引恰为同内容 schema1 时允许复用旧绑定补写/校验文稿，不能凭空新建 schema1；`register_speech_index` 若保留旧手工兼容也需明确不得与 C02 built 新写混用；补“新 schema1 built 零写拒绝、既有 schema1 可读/修复/重放”测试 | 卡片验证命令；新探针 `c02_probe_round3` 第 1 例（应转拒绝/零写入）；旧探针 5/5；`speech_index_build`、`speech_application`、`speech_api` |
| 普通（缺口完整性） | `src/application/speech/index.rs::validate_document_against_geometry`（句级降级校验约 2530–2560 行、`derive_expected_gaps_from_document` 1129–1168 行） | 探针 `probe_duplicate_sentence_reason_and_gap`：缺词降级句 `[MissingWordTiming]` + 缺口 `g1`；复制为 `[MissingWordTiming, MissingWordTiming]` + `g2` 并重算文稿校验和，`load_speech_index_document` 成功返回重复原因与 2 条缺口；2/2 复现 | 句级 `degradation_reasons` 未做去重/排序/合法集合校验，重推缺口以被篡改原因为输入，导致“多加缺口”+“重复/非法句级原因”自洽通过；与要求“多加/改原因/重算校验和均拒绝”及构建器 `dedup_reasons` 输出语义不一致；影响缺口报告与文稿可信度，不改变词安全标记或删剪结果 | 在 `validate_document_against_geometry` 校验每个降级句 `degradation_reasons` 非空、严格排序且无重复、仅包含句级合法原因（`MissingWordTiming/InvalidWordTiming/CrossCutWord/SentenceCrossesCut/TransitionOverlap/SpeedBoundaryDegenerate`），再按规范化原因序列重推 gaps 并要求与 `document.gaps` 全量相等；补重复原因、非法句级原因、同步多加缺口/改原因重算校验和的拒绝用例；保持无缺口/合法多缺口不误拒 | 卡片验证命令；新探针第 2 例（应转拒绝）；旧探针 5/5；作者 `speech_index_build` 13 用例与缺口篡改矩阵 |
| 观察（旧 schema1 固有限制） | `src/application/speech/index.rs::validate_binding_self`（schema1 `legacy_missing_timeline_digest` 分支）与 `load_speech_index` | 探针 `probe_downgraded_schema1_timing_tamper_blocks_document_and_submit`：旧 schema1 无摘要记录篡改 timing 并重算索引校验和，`load_speech_index` 成功，而文稿载入/分页/提交以 `document_geometry_identity_mismatch` 拒绝且零提交；2/2 一致 | 旧 schema1 无摘要本身无法在索引单文件层校验 timing；作者交接已说明依赖文稿↔timing 交叉校验。若下游仅调用 `load_speech_index` 并信任 `record.timing`，可能看到被改写的时序；旧记录可在后续重建为 schema2 消除该限制 | 交接明确 C03/C05/C06 不得仅凭 `load_speech_index` 的 timing 做保护/剪辑/分页，必须走 `load_speech_index_document`/新鲜度/提交闭包交叉校验；如安全要求更高，可在加载旧 schema1 时强制同时验证文稿或将旧记录标 `legacy_schema1` 限制写操作，并建议重建 schema2 | C03/C05/C06 接入回归；旧 schema1 正反例探针；卡片验证命令 |
| 观察（未测/前轮残留） | 前两轮真实模型/人声、`shots`/`cover_speech`、纯停顿安全区间、旧无绑定快照、侧车跨文件原子性、Windows/macOS、故障注入 | 阅读与运行：本机仍无真实模型/命令/素材；全部 C02/复核探针为 tempdir 合成；侧车预检已覆盖验证/冲突/损坏失败零写，索引写后文稿写失败仍可能留“索引在、文稿缺”中间态且重复注册可修复，未注入磁盘满/只读/断电；未跑 Windows/macOS 与全仓 `cargo test` | 与作者第 3 轮披露一致；不阻断 Linux 合成路径结论，但不得外推真实听感/模型/跨平台/故障恢复通过；C03/C04/C05/C06 仍需按各自卡片补对应真实或集成证据 | 保留作者报告限制；真实模型/素材环境按 VERIFY S01/S02 与下游卡片补测；侧车故障注入与旧 schema1 重建按 C03/C05 集成前安排 | 各下游卡片验证集与真实环境记录 |

- 未测/环境缺项：本机无 `faster-whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令、无本地模型/授权真实中文人声；C02 与全部探针使用合成素材/模型占位/可信缓存，不启动真实模型或 FFmpeg；未跑 Windows/macOS、磁盘满/只读/断电故障注入；未跑全仓 `cargo test`（仅卡片指定集合、`inspect_application`、旧探针、新探针）。

## 独立运行命令、计数和环境缺项（第 3 轮）

环境：Linux x86_64 uid 1000，`cargo 1.100.1` / `rustc 1.100.1`，`ffmpeg n9.1`，Python 3.14.10；`faster_whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令均不存在。所有命令在隔离副本/复核探针副本执行，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework3`、`CARGO_BUILD_JOBS=3`。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cargo check --locked --tests` | 0 | 编译通过，**0 warning**；无测试执行计数 | `/tmp/opencode/c02-review3-check.log` |
| `cargo test --locked --no-fail-fast --test speech_index_build --test speech_application --test speech_edit_ir --test speech_compile --test speech_project_restore --test speech_api --test transcribe_cache` | 0 | 合计 **111 通过 / 0 失败 / 0 忽略 / 0 filtered / 0 measured**：`speech_index_build` 13、`speech_application` 18、`speech_edit_ir` 17、`speech_compile` 25、`speech_project_restore` 19、`speech_api` 8、`transcribe_cache` 11；7 个目标全部实际运行 | `/tmp/opencode/c02-review3-card.log` |
| `cargo test --locked --no-fail-fast --test inspect_application`（相关回归） | 0 | **4 通过 / 0 失败 / 0 忽略** | `/tmp/opencode/c02-review3-related.log` |
| `git diff --check`（C02-review 副本） | 0 | 无空白错误 | 本报告命令输出 |
| 旧探针 `cargo test --locked --test c02_probe --test c02_probe_round2 -- --nocapture`（`/tmp/opencode/c02-review-rework3-probe`） | 0 | **5 通过 / 0 失败 / 0 忽略**（第 1 轮 3/3 + 第 2 轮 2/2 全转绿） | `/tmp/opencode/c02-review3-probe-old.log` |
| 新探针 `cargo test --locked --test c02_probe_round3 -- --nocapture`（运行 2 次） | 101（预期，含两新反例断言） | 每次 **1 通过 / 2 失败 / 0 忽略 / 0 filtered**；新 schema1 写入接受、重复句级原因+多加缺口均 2/2 复现；降级+timing 篡改正向探针通过 | `/tmp/opencode/c02-review3-probe-new.log`、`/tmp/opencode/c02-review3-probe-new-run2.log` |
| 作者产物核对 | — | 隔离副本/作者副本/文件副本/补丁 sha256 与报告一致；既有测试未改断言、无过滤/跳过 | `/home/k0/Code/.cutline-alpha-artifacts/C02/`、本报告变更核对 |

## 是否允许下游接手，以及明确限制（第 3 轮）

- **当前仍不允许把本候选作为已验收实现正式合入或解锁 C03/C04/C05/C06 签收**（本轮“返工”）。第 2 轮高严重度语言误拒、缺口删除、旧 schema1 正向兼容与前两轮主要行为均已独立验证通过；剩余两项为校验收口：新写入必须拒绝 schema1 无摘要 built，句级降级原因必须去重/排序/合法化后再推导缺口。两项修复范围很小，修复后重跑最小复验集即可再次送审。C03/C04/C05/C06 可在最新集成副本按冻结接口准备适配，但不得依赖当前 `register_built` 新写 schema1 能力，也不得只凭 `load_speech_index` 的 timing 或未规范化句级降级原因做保护/报告。
- 修复后最小复验集合：卡片验证命令（`speech_index_build` 13+ 用例保持全绿）、`cargo check --locked --tests`、`inspect_application`、第 1/2 轮旧探针 5/5（`c02_probe` + `c02_probe_round2`）、第 3 轮新探针 `c02_probe_round3`（schema1 新写应拒绝/零写入，重复原因+多加缺口应 `document_gap_set_mismatch`，降级+篡改文稿/提交保持拒绝）；若修改旧记录修复路径，再补既有 schema1 读取/新鲜度/提交/重放及缺文稿修复回归。只应用三文件修复补丁到最新集成副本，勿用旧副本整目录覆盖主工作区。
- 修复后允许下游接手的限制（延续前轮并更新）：
  - C03：使用 `SpeechIndexDocument` 已裁剪配对的源/时间线范围；降级句无词 ID；旧无绑定快照与新绑定快照都在唯一提交临界区按当前保护重验；不得用被篡改句级降级原因/缺口报告推断可编辑范围，必须按文稿词安全标记/几何。
  - C04：安全窗口与 `InvalidTiming/unsafe_word_window` 拦截继续生效；缺口集合将由规范化句级/词级原因推导，可依赖 `SpeechIndexDocument.gaps`/分页页缺口；祖先 `RemoveWords` 含词缺口仍恒 `breath_available=false`，纯停顿需独立父子证据后接 `compute_restore_safe_range`；`shots`/`cover_speech` 仍未支持。
  - C05：分页顶层 `binding_fingerprint`、全量文稿用 `SpeechIndexDocument`；语言兼容按 C01 语义，`_with_config` 显式传当前语言；新绑定应为 schema2，旧 schema1 只能读取/重放/按文稿交叉校验，不可仅信 `load_speech_index` timing；真实模型/听感未测不得宣称。
  - C06：保持 `build`→`register_built`→`load/page`→`submit` 与同号重放；新写入仅接受 schema2 built（修复后），旧 schema1 既有索引按兼容限制读取并建议重建；透出 `document_clip_language_mismatch`、`document_gap_set_mismatch`、`binding_timeline_digest_mismatch`、`unsupported_binding_schema`、`missing_document`、`StaleSnapshot`、`InvalidTiming/unsafe_word_window` 等 `context.reason` 且失败零副作用。

---

# C02　独立复核　第 4 轮

- 复核人及被复核候选身份　同一独立复核 subagent（只读复核；未修改任何产品、测试或验收基准；未提交、未发布）。被复核候选为作者第 4 轮报告 `docs/evidence/alpha/C02.md` 末尾“第 4 轮（返工）”及已同步隔离副本 `/home/k0/Code/.cutline-alpha-work/C02-review`；复核前本报告（第 1–3 轮）sha256 `053f75f53533c92130b40328c5cd6277fbd7ec99f41d17e7a3701ccfc3ad28c1` 与作者引用一致，`HEAD` 仍为 `58c30868bca8336e0c599a65f6c88a4d0aec1001`，既有基线 `15 files changed, 3003 insertions(+), 291 deletions(-)`。本轮候选三文件与作者副本 `/home/k0/Code/.cutline-alpha-work/C02`、`/home/k0/Code/.cutline-alpha-artifacts/C02/files` 及补丁逐字节一致：
  - `src/application/speech.rs`（3916 行，mode 0755，sha256 `4e50fcd613b8351edcf64b7079b57a56326e534e08cc49610ffa3782b698adc1`）
  - `src/application/speech/index.rs`（4389 行，mode 0644，sha256 `60b487573f3a9b98dc5e5683ab719eaa60a606fcc349c7c6b9a41ebc2b2b52e8`）
  - `tests/speech_index_build.rs`（3274 行，mode 0644，sha256 `78c310b3d486f12c8b53153db579adfdd2d02d6e2fb3ef5279b947d86705b2aa`）
  - 完整补丁 `c02-speech-index.patch` sha256 `8a1e018e…df411a`、第 3→4 增量 `rework-r4.patch` sha256 `e73e8dfd…4baeb0`；上游 C01 三文件哈希未变。工具链 cargo/rustc 1.100.1，Linux x86_64 uid 1000；隔离构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework4`、`CARGO_BUILD_JOBS=3`；探针副本 `/tmp/opencode/c02-review-rework4-probe`（未写入候选或主工作区）。
- 结论　**返工（剩余一项普通级降级原因语义校验收口）**。第 3 轮两项普通问题均已修复并由原探针验证：全新工作区 schema1/空摘要/未知 schema/重算 V1 指纹与文稿校验和的 `register_built_speech_index` 与直接 `register_speech_index` 均 `CorruptRecord/new_registration_requires_schema2`/`new_registration_missing_timeline_digest` 零写入；schema2 摘要大写/短/长/非十六进制/空均拒绝零写；重复句级原因+多加缺口/重复单原因/逆序/词级原因混入句级均 `document_sentence_reason_set_invalid`；第 1/2/3 轮原探针 8/8 全部通过，卡片验证 113 通过/0 失败/0 忽略。但本轮新探针发现一项作者未写的普通级缺陷：句级降级原因现在只校验“合法枚举集合+去重+规范顺序”，未校验其与片段/转场/源区间的语义一致性；把 `MissingWordTiming` 降级句改为无转场片段上的 `TransitionOverlap`、或内部源区间的 `CrossCutWord`/`SentenceCrossesCut`，同步改对应缺口原因与消息并重算文稿校验和后，`load_speech_index_document` 仍接受。需补齐可判定的语义校验（或冻结相应限制）并复验后再正式交接。

## 独立推导的预期、与原卡的差异

1. 本轮独立预期：第 1/2/3 轮全部独立反例必须保持通过（共 8 项：跨切裁剪、公开 timing 篡改拒绝、无余量词拒绝、语言 `zh/zh-CN`、自动语言、删除缺口拒绝、新 schema1 拒绝、重复句级原因拒绝、降级 schema1+timing 篡改的文稿/提交拒绝）。新注册只能写出 schema2 且带 64 位小写有效 `timeline_digest`；任何 schema1/空/大写/短/长/非十六进制摘要/未知 schema 的新注册（含 `register_built_speech_index` 与直接 `register_speech_index`、重复注册同号、旧侧车重建）必须在写任何侧车/版本前结构化拒绝；既有 schema1 无摘要记录仍可加载、文稿载入、新鲜度、提交与历史重放，但不得作为新记录写回；旧无绑定路径与旧手工注册保持既有 v1 行为。句级/词级降级原因、缺口集合必须合法、去重、规范排序、无词级原因混入，并与推导一致；合法多原因/多缺口不误拒；重复/改原因/重排/未知原因/重算校验和均拒绝。前几轮跨切裁剪、文稿/timing 校验、`unsafe_word_window`、语言配置新鲜度、祖先接缝、分页 `binding_fingerprint`、侧车预检均无回归。
2. 与作者第 4 轮报告/原卡的差异：新写 schema 检查、摘要格式检查、旧 schema1 只读边界、句级原因合法集合/去重/规范顺序与第 3 轮两项问题与报告一致；作者新增测试的“改原因”只改 `gap.reason`（句级原因不变）或改为非法句级原因 `NoSourceMargin`，未测试改为**另一个合法但对该句/片段不可能的句级原因**并同步改缺口。独立探针 3 个此类原因均通过当前校验。缺口推导现在仍以“已通过格式校验但未做语义校验的句级原因”为输入，未完全满足“缺口推导确实不信任未校验原因/改原因全部拒绝”。

## 核对过的变更和未跟踪文件

- 本轮仅修改 `src/application/speech.rs`（+1 行：`register_speech_index` 绑定注册前调用新写校验）、`src/application/speech/index.rs`（+75 行：`validate_new_registration_binding`、句级原因合法集合/规范序校验）、`tests/speech_index_build.rs`（+246 行：新增 2 个用例）；未改 `src/transcribe*`、`src/project.rs`、`src/api.rs` 及既有测试。既有相关测试哈希与主工作区/前轮一致（`speech_application` `464ea50…8d19f`、`speech_edit_ir` `851c4eb…63e4d`、`speech_compile` `d64b6f0…47ba4`、`speech_project_restore` `db97535…fdb9`、`speech_api` `c54d23f…c2694`、`transcribe_cache` `ae0ee7f…2d6f2`）；`git diff --check` 退出码 0；旧 15 个 `speech_index_build` 用例（原 13+新2）保留且无跳过/过滤。
- 静态核对：`validate_new_registration_binding` 检查 schema==2、`timeline_digest` 为 64 字节小写十六进制；`register_built_speech_index` 在文稿自校验后、任何侧车预检/写入前调用，`register_speech_index` 对任意携带 `binding` 的新/重注册调用；`validate_binding_self` 仍对 schema2 强制重算摘要+新指纹，对 schema1 无摘要只读路径保留 V1 指纹，非 1/2 返回 `unsupported_binding_schema`；旧无绑定 `binding=None` 路径不变。`sentence_reasons_are_canonical` 仅检查非空、属于 6 个句级枚举、无重复且与 `dedup_reasons` 排序一致，未结合 clip/项目 revision 校验原因语义；`validate_document_against_geometry` 对词级原因仍按边距/往返精确重算，对句级原因只在格式通过后用于 `derive_expected_gaps_from_document`。既有 schema1 读取/新鲜度/提交/重放测试通过；降级 schema1+timing 篡改用例显示 `load_speech_index` 单文件仍接受（作者已明确旧 schema1 单文件限制），文稿载入/提交几何校验拒绝零提交。

## 作者未提供的反例、原始输入、实际输出、复现率

独立探针副本 `/tmp/opencode/c02-review-rework4-probe`：
- 旧探针原样重跑：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework4 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe --test c02_probe_round2 --test c02_probe_round3 -- --nocapture`，退出码 **0**，**8 通过 / 0 失败 / 0 忽略**：第 1 轮 3/3（跨切范围 `[50,60)/[0,10)`、timing 篡改 `binding_timeline_digest_mismatch`、无余量 `unsafe_word_window`）、第 2 轮 2/2（`zh/zh-CN` 与自动语言注册成功、删除缺口 `document_gap_set_mismatch`）、第 3 轮 3/3（新 schema1 拒绝 `new_registration_requires_schema2`、重复原因+缺口 `document_sentence_reason_set_invalid`、降级+timing 篡改文稿/提交拒绝）。
- 新探针 `tests/c02_probe_round4.rs`（作者未写）：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework4 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe_round4 -- --nocapture`，两次完整运行均退出码 **101**、**1 通过 / 1 失败 / 0 忽略 / 0 filtered**：
  1. **不可成立的句级降级原因 + 对应缺口被接受（普通，作者未写，2/2 复现）**　`probe_semantically_impossible_sentence_reason_with_matching_gap`：25fps、素材 100 帧、单片段 `c1` 源/时间线 `[0,40)`、无转场；可信转写单段 `[10,20)`、`words=[]`（无词级时间），构建并注册 `idx-r3`，基线句为 `MissingWordTiming`、`source_range=[10,20)`、`timeline_range=[10,20)`。依次把文稿句 `degradation_reasons` 与对应缺口 `reason`/`message` 同步改为（a）`TransitionOverlap`（片段无任何 transition）、（b）`CrossCutWord`（源区间 `[10,20)` 严格在片段 `[0,40)` 内部，不触边界）、（c）`SentenceCrossesCut`（同上），每种都重算文稿校验和并写回，调用 `load_speech_index_document`。实际输出三次均 `COUNTEREXAMPLE-R4-REASON ... accepted`：`transition-overlap-no-transition accepted: reasons=[TransitionOverlap] gap_reason=TransitionOverlap`、`cross-cut-word-interior-range accepted: reasons=[CrossCutWord] gap_reason=CrossCutWord`、`sentence-crosses-cut-interior-range accepted: reasons=[SentenceCrossesCut] gap_reason=SentenceCrossesCut`；断言应拒绝失败。根因 `sentence_reasons_are_canonical` 只检查枚举集合/去重/顺序，不校验原因对当前片段/转场/范围的语义可行性，`derive_expected_gaps_from_document` 继续信任它。影响：重算校验和后可将降级原因伪装成不可能的转场/跨切原因，C05 风险报告与 C04 降级理由不可信；句子仍无词 ID、`safe_to_edit`/词几何未变，未发现删剪或保护绕过，但直接违反要求“改原因/重算校验和均拒绝、缺口推导不信任未校验原因”。
  2. **新注册摘要格式矩阵（正向探针，通过）**　`probe_new_registration_digest_format_variants_rejected`：对 schema2 合法 `timeline_digest` 构造大写、63 字节、65 字节、末字符非十六进制、空五种变体，调用 `register_built_speech_index`；实际每种均 `CorruptRecord/new_registration_missing_timeline_digest` 且索引/文稿文件均不存在（5/5 通过，两次运行一致）。

### 第 4 轮问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（句级原因语义校验/缺口完整性） | `src/application/speech/index.rs::sentence_reasons_are_canonical`（约 1180 行）、`validate_document_against_geometry`（降级句分支约 2606 行）、`derive_expected_gaps_from_document`（约 1165 行） | 探针 `probe_semantically_impossible_sentence_reason_with_matching_gap`：片段 `[0,40)` 无转场、内部缺词句 `[10,20)` 基线 `MissingWordTiming`；同步把句级原因+缺口原因/消息改为 `TransitionOverlap`、`CrossCutWord` 或 `SentenceCrossesCut`，重算文稿校验和，`load_speech_index_document` 三次均接受；2/2 复现 | 不可成立的降级原因在重算校验和后被接受，缺口推导信任未做语义验证的句级原因；C04/C05 会展示错误降级/风险理由。降级句仍无词 ID、安全词标记与删剪范围不变，无保护绕过，但与“改原因...均拒绝/缺口推导不信任未校验原因”要求不符 | 在句级原因合法集合/规范序之外补语义校验：`TransitionOverlap` 仅当句 `timeline_range` 与项目 revision 对应片段实际 `transition_in` 区间相交时允许；`CrossCutWord`/`SentenceCrossesCut` 要求句 `source_range` 至少触及片段 `source_in` 或 `source_out` 边界（内部范围不可能由跨切产生）；`SpeedBoundaryDegenerate` 至少核对源范围映射退化条件或记录可核验事实；对无法仅凭文稿/项目几何判定的 `MissingWordTiming`/`InvalidWordTiming` 若要防互换，应把句级原因集合纳入绑定/可验证摘要或明确标注限制。补无转场片段伪造 `TransitionOverlap`、内部范围伪造 `CrossCutWord/SentenceCrossesCut`、合法转场/跨切正例与多原因正例；重算校验和篡改必须零载入/零提交 | 卡片验证命令；新探针 `c02_probe_round4` 全绿（含新增原因正反例）；旧探针 8/8；作者 `speech_index_build` 15+ 用例与缺口矩阵 |
| 观察（旧 schema1 固有限制） | `src/application/speech/index.rs::validate_binding_self` schema1 无摘要分支、`load_speech_index`；`validate_new_registration_binding` 新写拒绝 | 第 3 轮降级探针原样运行：schema1 无摘要既有记录篡改 timing 并重算索引校验和时 `load_speech_index` 单文件接受，文稿载入/分页/提交以 `document_geometry_identity_mismatch` 拒绝且零提交；新写 schema1/空摘要/未知 schema 均拒绝零写（2/2 一致） | 旧 schema1 无 `timeline_digest` 无法在索引单文件层校验 timing，作者已在交接第 4 条明确“不得仅凭 `load_speech_index` 的 timing”；新写入现已阻止继续产生此类记录。若下游直接读单文件索引 timing 而不走文稿/新鲜度/提交闭环，仍可能信任被改写时序；旧 schema1 缺文稿无法用旧 built 修复，需重建 schema2 | 保持并在 C03/C05/C06 交接中冻结“旧 schema1 仅读取/历史重放，timing 必须经文稿/新鲜度交叉校验，新写只走 schema2”；如需更强，可在读取旧 schema1 时强制同载文稿校验或提供显式重建入口；真实旧工程/旧 round1 文档（其历史非规范范围/原因）建议重建为 schema2 | C03/C05/C06 接入回归；旧 schema1 正反例探针；卡片验证命令 |
| 观察（未测/残留） | 作者报告第 4 轮残留 1–7：真实模型/人声、`shots`/`cover_speech`、纯停顿安全窗口、提交闭包无当前配置、侧车跨文件原子性、旧无绑定快照 v1 行为、Windows/macOS/故障注入 | 阅读/运行：本机仍无真实模型/命令/素材；全部 C02 与复核探针为 tempdir 合成；侧车预检覆盖验证/冲突/损坏失败零写，索引写后文稿写失败仍可能留“索引在、文稿缺”中间态且重复注册 schema2 可修复，未注入磁盘满/只读/断电；未跑全仓 `cargo test` | 与作者披露一致，不影响本轮 Linux 合成验证结论，但不得外推真实听感/模型/跨平台/故障恢复通过；C03–C06 需按各自卡片补真实或集成证据 | 保留作者限制；真实模型/素材环境按 VERIFY S01/S02 与下游卡片补测；侧车故障注入与旧 schema1 重建按 C03/C05 集成前安排 | 各下游卡片验证集与真实环境记录 |

- 未测/环境缺项：本机无 `faster-whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令、无本地模型/授权真实中文人声；C02 与全部探针使用合成素材/模型占位/可信缓存，不启动真实模型或 FFmpeg；未跑 Windows/macOS、磁盘满/只读/断电故障注入；未跑全仓 `cargo test`（仅卡片指定集合、`inspect_application`、三组旧探针、第 4 轮新探针）。

## 独立运行命令、计数和环境缺项（第 4 轮）

环境：Linux x86_64 uid 1000，`cargo 1.100.1` / `rustc 1.100.1`，`ffmpeg n9.1`，Python 3.14.10；`faster_whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令均不存在。所有命令在隔离副本/复核探针副本执行，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework4`、`CARGO_BUILD_JOBS=3`。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cargo check --locked --tests` | 0 | 编译通过，**0 warning**；无测试执行计数 | `/tmp/opencode/c02-review4-check.log` |
| `cargo test --locked --no-fail-fast --test speech_index_build --test speech_application --test speech_edit_ir --test speech_compile --test speech_project_restore --test speech_api --test transcribe_cache` | 0 | 合计 **113 通过 / 0 失败 / 0 忽略 / 0 filtered / 0 measured**：`speech_index_build` 15、`speech_application` 18、`speech_edit_ir` 17、`speech_compile` 25、`speech_project_restore` 19、`speech_api` 8、`transcribe_cache` 11；7 个目标全部实际运行 | `/tmp/opencode/c02-review4-card.log` |
| `cargo test --locked --no-fail-fast --test inspect_application`（相关回归） | 0 | **4 通过 / 0 失败 / 0 忽略** | `/tmp/opencode/c02-review4-related.log` |
| `git diff --check`（C02-review 副本） | 0 | 无空白错误 | 本报告命令输出 |
| 旧探针 `cargo test --locked --test c02_probe --test c02_probe_round2 --test c02_probe_round3 -- --nocapture`（`/tmp/opencode/c02-review-rework4-probe`） | 0 | **8 通过 / 0 失败 / 0 忽略**（第 1 轮 3 + 第 2 轮 2 + 第 3 轮 3 全转绿） | `/tmp/opencode/c02-review4-probe-old.log` |
| 新探针 `cargo test --locked --test c02_probe_round4 -- --nocapture`（运行 2 次） | 101（预期，含语义原因反例断言） | 每次 **1 通过 / 1 失败 / 0 忽略 / 0 filtered**；摘要格式矩阵 5 个变体均拒绝并通过；3 个不可成立句级原因均被接受，2/2 复现 | `/tmp/opencode/c02-review4-probe-new.log`、`/tmp/opencode/c02-review4-probe-new-run2.log` |
| 作者产物核对 | — | 隔离副本/作者副本/文件副本/补丁 sha256 与报告一致；既有测试未改断言、无过滤/跳过；旧 13 用例保留+新 2 用例共 15 个全跑 | `/home/k0/Code/.cutline-alpha-artifacts/C02/`、本报告变更核对 |

## 是否允许下游接手，以及明确限制（第 4 轮）

- **当前仍不允许把本候选作为已验收实现正式合入或解锁 C03/C04/C05/C06 签收**（本轮“返工”）。第 3 轮两项问题、新写 schema 约束、摘要格式矩阵、旧 schema1 只读/重放限制与前四轮主要行为均独立验证；剩余一项是句级降级原因语义校验（可判定的 `TransitionOverlap`/跨切原因需与片段几何/转场一致；否则重算文稿校验和后可伪造不可能原因/缺口）。修复范围集中在 `validate_document_against_geometry`/原因校验 helper 及对应测试，修复后重跑最小复验集即可再次送审。C03/C04/C05/C06 可按冻结接口准备适配，但不得依赖当前候选的降级原因作为可信语义；若仅按词安全标记/几何与已规范化缺口推导，仍需明白句级原因可能被伪造报告。
- 修复后最小复验集合：卡片验证命令（`speech_index_build` 15+ 用例全绿）、`cargo check --locked --tests`、`inspect_application`、旧探针 8/8（`c02_probe` + `c02_probe_round2` + `c02_probe_round3`）、第 4 轮新探针（摘要格式矩阵保持拒绝；不可成立 `TransitionOverlap`/`CrossCutWord`/`SentenceCrossesCut` 原因应拒绝且零写入/零提交；合法转场/跨切/多原因正例不误拒）；若改动绑定摘要覆盖文档原因，补旧 schema1 读取/重放兼容回归。只应用三文件修复补丁到最新集成副本，勿用旧副本整目录覆盖主工作区。
- 修复后允许下游接手的限制（延续前轮并更新）：
  - C03：使用 `SpeechIndexDocument` 已裁剪配对的源/时间线范围；降级句无词 ID；旧无绑定快照与新绑定快照都在唯一提交临界区按当前保护重验；不得仅凭句级降级原因推断保护范围，须按词安全标记/几何与当前项目状态。
  - C04：可删词必须经 `speech_index_safe_word_windows`/`speech_index_safe_window_for_word_range` 及绑定提交 `unsafe_word_window` 过滤；缺口完整性按规范化原因推导校验；祖先 `RemoveWords` 含词缺口恒 `breath_available=false`，纯停顿需 C04 独立保存父子/两侧源边界/无词安全区间后接 `compute_restore_safe_range`；`shots`/`cover_speech` 仍未支持。
  - C05：分页顶层 `binding_fingerprint`、全量文稿用 `SpeechIndexDocument`；语言兼容按 C01 语义，`_with_config` 显式传当前语言；新绑定只写 schema2，旧 schema1 只能读取/历史重放且不得仅信 `load_speech_index` 的 timing（单文件层无法验 timing，需文稿/新鲜度/提交闭环或重建 schema2）；在句级原因语义修复前不要将降级理由当作已证实的转场/跨切事实，真实模型/听感未测。
  - C06：保持 `build`→`register_built`→`load/page`→`submit` 与同号重放；新写入仅接受 schema2+有效 64 位小写摘要，拒绝 `new_registration_requires_schema2`/`new_registration_missing_timeline_digest`；透出 `document_clip_language_mismatch`、`document_gap_set_mismatch`、`document_sentence_reason_set_invalid`、`binding_timeline_digest_mismatch`、`unsupported_binding_schema`、`missing_document`、`StaleSnapshot`、`InvalidTiming/unsafe_word_window` 等 `context.reason` 且失败零副作用。

---

# C02　独立复核　第 5 轮

- 复核人及被复核候选身份　同一独立复核 subagent（只读复核；未修改任何产品、测试或验收基准；未提交、未发布）。被复核候选为作者第 5 轮报告 `docs/evidence/alpha/C02.md` 末尾“第 5 轮（返工）”及已同步隔离副本 `/home/k0/Code/.cutline-alpha-work/C02-review`；复核前本报告（第 1–4 轮）sha256 `7ec7ef96b2e3f2dc828d685a2a8b16c4d30a2248655966325ea8b83ecc66cd6d` 与作者引用一致，`HEAD` 仍为 `58c30868bca8336e0c599a65f6c88a4d0aec1001`，既有基线 `15 files changed, 3003 insertions(+), 291 deletions(-)`。本轮候选三文件与作者副本 `/home/k0/Code/.cutline-alpha-work/C02`、`/home/k0/Code/.cutline-alpha-artifacts/C02/files` 及补丁逐字节一致：
  - `src/application/speech.rs`（3916 行，mode 0755，sha256 `4e50fcd613b8351edcf64b7079b57a56326e534e08cc49610ffa3782b698adc1`，与第 4 轮相同）
  - `src/application/speech/index.rs`（4548 行，mode 0644，sha256 `3632969bdb54867a07eeb3b20da5fde064a48ebfb12032bb5ce29b8c808c1c4f`）
  - `tests/speech_index_build.rs`（3426 行，mode 0644，sha256 `d3a8340d06d17170f74f547ae9d54c47f055414ade258e50994173f730b37732`）
  - 完整补丁 `c02-speech-index.patch` sha256 `0520e6c8…cdcc05c2`、第 4→5 增量 `rework-r5.patch` sha256 `040776c4…ee6a8b7`；上游 C01 三文件哈希未变。工具链 cargo/rustc 1.100.1，Linux x86_64 uid 1000；隔离构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework5`、`CARGO_BUILD_JOBS=3`；探针副本 `/tmp/opencode/c02-review-rework5-probe`（未写入候选或主工作区）。
- 结论　**返工（剩余一项普通级原因组合/变速语义校验收口）**。第 4 轮唯一普通问题已修复并由原探针验证：无转场伪造 `TransitionOverlap`、内部范围伪造 `CrossCutWord`/`SentenceCrossesCut`、伪造缺口消息均被拒绝；真实转场/跨切/多原因/变速/缺词/无余量合法构建测试（`speech_index_build` 16 个）全部通过；第 1–4 轮原探针 10/10 全部通过；卡片验证 114 通过/0 失败/0 忽略。但本轮新探针发现一项作者未写的普通级语义组合漏洞：`validate_degraded_sentence_reason_semantics` 只在 `raw_degenerate` 为真时强制要求 `SpeedBoundaryDegenerate`，未限制 `raw_degenerate` 为假时该原因不能与 `MissingWordTiming`/`InvalidWordTiming`/`CrossCutWord`/`SentenceCrossesCut`/`TransitionOverlap` 等其他原因组合；在 1.5× 非退化映射的合法缺词句上追加 `SpeedBoundaryDegenerate` 与对应缺口、重算文稿校验和后，`load_speech_index_document` 仍接受。需补最小组合约束并复验后再正式交接。

## 独立推导的预期、与原卡的差异

1. 本轮独立预期：第 1–4 轮全部 10 个独立探针/反例原样重跑必须保持通过；无转场伪造 `TransitionOverlap`、内部范围伪造 `CrossCutWord`/`SentenceCrossesCut`、伪造缺口消息/原因+重算校验和必须零接受/零提交；真实转场重叠、真实触及源入/出点、缺词/非法词时间、变速退化等合法构建必须仍可注册/加载/提交（不误拒）。句级原因语义校验应与构建器共享同一转场区间/边界/速度映射/原因互斥规则，缺口推导不能信任与真实几何/构建器路径不一致的原因；不能存在可伪造仍自洽的错误原因组合。前 4 轮新写 schema2+digest、旧 schema1 只读/重放、缺口完整、跨切裁剪、文稿/timing 校验、`unsafe_word_window`、语言兼容、配置新鲜度、祖先接缝、分页、侧车预检不得回归。
2. 与作者第 5 轮报告的差异：作者语义校验覆盖了转场真实性、跨切边界接触、跨切互斥、缺词/非法互斥、词级跨切互斥、非法+跨切互斥、`raw_degenerate => has_speed` 及 1× 不得有 speed；但未覆盖反向组合：`!raw_degenerate` 时构建器只有在**无任何其他句级原因**、进入词级映射检查并发生 `speed_failed` 时才可能产生 `SpeedBoundaryDegenerate`；任何已有 Missing/Invalid/Cross/Sentence/Transition 原因的句子会跳过词级映射分支，故 `!raw_degenerate` 下 speed 只能单独出现。当前校验允许把 `SpeedBoundaryDegenerate` 追加到任意非退化映射的多原因降级句并同步构造缺口，形成构建器不可能产出的自洽错误语义。作者新增测试只覆盖了伪造转场/跨切/消息，未覆盖该组合。

## 核对过的变更和未跟踪文件

- 本轮仅修改 `src/application/speech/index.rs`（+159 行，4389→4548 行）与 `tests/speech_index_build.rs`（+152 行，3274→3426 行）；`src/application/speech.rs` 与第 4 轮相同（sha256 `4e50fcd…98adc1`）；未改 `src/transcribe*`、`src/project.rs`、`src/api.rs` 及既有测试。既有相关测试哈希与主工作区/前轮一致（`speech_application` `464ea50…8d19f`、`speech_edit_ir` `851c4eb…63e4d`、`speech_compile` `d64b6f0…47ba4`、`speech_project_restore` `db97535…fdb9`、`speech_api` `c54d23f…c2694`、`transcribe_cache` `ae0ee7f…2d6f2`）；`git diff --check` 退出码 0；原 15 个 `speech_index_build` 用例保留且新增 1 个，共 16 个全部实际运行，无跳过/过滤/放宽旧断言。
- 静态核对：新增共享 `clip_transition_range`（构建器与校验器复用），转场区间 `[clip.start, min(start+duration, clip_end))` 与构建器原逻辑一致；`sentence_overlaps_clip_transition` 使用左闭右开相交条件（`range.start < sentence.end && sentence.start < range.end`）；`validate_degraded_sentence_reason_semantics` 在规范枚举/去重/顺序之后、缺口推导之前运行，检查跨切原因必须触及片段 source_in/out、`CrossCutWord` 与 `SentenceCrossesCut` 互斥、`MissingWordTiming` 与 `InvalidWordTiming`/`CrossCutWord` 互斥、`InvalidWordTiming` 不与跨切原因共存、`has_transition` 与项目 revision 对应片段实际转场相交一致、`raw_degenerate` 时强制 `has_speed`、1× 禁止 `has_speed`；非降级句与转场相交也被拒绝；`validate_document_against_geometry` 现要求 project Some，确保注册/载入/提交各层都有项目事实。词级原因仍按边距/往返精确重算；缺口仍由规范化原因经共享文案函数推导并与 `doc.gaps` 全量相等；旧 schema1 读取/重放/新写 schema2 限制逻辑未改。未发现转场区间闭开/多片段索引匹配或旧 schema1 兼容回归；发现上述 `!raw_degenerate && has_speed 且伴随其他原因` 组合未校验。

## 作者未提供的反例、原始输入、实际输出、复现率

独立探针副本 `/tmp/opencode/c02-review-rework5-probe`：
- 旧探针原样重跑：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework5 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe --test c02_probe_round2 --test c02_probe_round3 --test c02_probe_round4 -- --nocapture`，退出码 **0**，**10 通过 / 0 失败 / 0 忽略**：第 1 轮 3/3、第 2 轮 2/2、第 3 轮 3/3、第 4 轮 2/2 全部保持通过；第 4 轮语义探针三项输出 `OK-R4-REASON ... document_sentence_reason_semantically_invalid`，摘要格式矩阵 5 个变体继续拒绝且零写。
- 新探针 `tests/c02_probe_round5.rs`（作者未写）：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework5 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe_round5 -- --nocapture`，两次完整运行均退出码 **101**、**0 通过 / 1 失败 / 0 忽略 / 0 filtered**：
  - **非退化映射缺词句追加 `SpeedBoundaryDegenerate` 及对应缺口被接受（普通，作者未写，2/2 复现）**　`probe_speed_reason_combo_must_reject_when_raw_mapping_nondegenerate`：25fps、素材 100 帧、单片段 `c1` 源 `[0,30)`、时间线 `[0,20)`、`speed=1.5`（无转场）；可信转写单段 `[5,25)`、`words=[]`。构建 `idx-r5` 后基线句为 `source_range=[5,25)`、`timeline_range=[3,17)`（偏移 5..25 在 1.5× 映射为 `round(3.33)=3..round(16.67)=17`，非退化）、原因 `[MissingWordTiming]`、1 条缺口；正常注册后篡改文稿句 `degradation_reasons=[MissingWordTiming, SpeedBoundaryDegenerate]`（规范枚举顺序），追加 `g2` 缺口 `reason=SpeedBoundaryDegenerate`、`message="变速取整导致词区间退化，降级保留整句"`，重算文稿校验和并写回，调用 `load_speech_index_document`。实际输出 `R5-BASELINE speed=1.5 source=SpeechFrameRange { start_frame: 5, end_frame: 25 } timeline=SpeechFrameRange { start_frame: 3, end_frame: 17 } reasons=[MissingWordTiming] gaps=1`；`COUNTEREXAMPLE-R5-SPEED-COMBO accepted: reasons=[MissingWordTiming, SpeedBoundaryDegenerate] gap_reasons=[MissingWordTiming, SpeedBoundaryDegenerate]`；断言应拒绝失败，2/2 复现。根因：构建器在 `sentence_reasons` 非空时跳过词级映射分支，`!raw_degenerate` 下不会追加 speed，只有无其他原因时词级 `speed_failed` 才能单独产生 `SpeedBoundaryDegenerate`；校验器未限制 `!raw_degenerate && has_speed` 时不能伴随其他句级原因。影响：重算校验和后可在任意非退化多原因降级句上伪造速度退化原因/额外缺口，C04/C05 对退化理由/缺口计数失真；句无词 ID、词安全标记与删剪几何不变，未发现保护绕过，但不满足“原因组合矛盾/变速退化误判全部拒绝”。

### 第 5 轮问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（原因组合/变速语义） | `src/application/speech/index.rs::validate_degraded_sentence_reason_semantics`（约 2331–2352 行 `raw_degenerate`/`has_speed` 分支，及 2247–2310 行互斥规则） | 探针 `probe_speed_reason_combo_must_reject_when_raw_mapping_nondegenerate`：1.5× 片段源 `[0,30)`/时间线 `[0,20)`、内部缺词句源 `[5,25)` 映射 `[3,17)` 非退化、基线 `MissingWordTiming`；同步追加 `SpeedBoundaryDegenerate` 与对应 `g2` 缺口、重算文稿校验和，`load_speech_index_document` 接受 `[MissingWordTiming, SpeedBoundaryDegenerate]` 与 2 条缺口；2/2 复现 | 构建器不可能在非退化映射且已有其他原因时产生 `SpeedBoundaryDegenerate`，但校验器允许该组合；重算校验和后可伪造变速退化原因/缺口，报告与降级理由不可信。无词 ID/安全标记/删剪范围变化，无保护绕过，但不满足“原因组合矛盾/变速退化误判/重算校验和全部拒绝” | 在语义校验中补：`!raw_degenerate && has_speed` 时必须满足 `reasons == [SpeedBoundaryDegenerate]`（因为仅无其他原因的词级映射失败可产生非退化 speed 退化句），否则返回 `document_sentence_reason_semantically_invalid`；保留 `raw_degenerate && has_speed` 与合法多原因组合（如缺词+转场、缺词+跨切、raw-degenerate 的缺词+speed、单独 speed 等）不误拒；补非退化 `Missing/Invalid/Cross/Sentence/Transition + Speed` 全部拒绝、单独 `Speed`（词级映射失败）允许、raw-degenerate 组合允许的正反例 | 卡片验证命令；新探针 `c02_probe_round5`（应转拒绝）；旧探针 10/10；作者 `speech_index_build` 16+ 用例；补合法 speed 组合回归 |
| 观察（旧 schema1 单文件限制） | `src/application/speech/index.rs::validate_binding_self` schema1 无摘要分支、`load_speech_index`；`validate_new_registration_binding` 新写拒绝 | 第 3 轮降级探针原样运行：schema1 无摘要既有记录篡改 timing 并重算索引校验和时 `load_speech_index` 单文件接受，文稿载入/分页/提交以 `document_geometry_identity_mismatch` 拒绝且零提交；新写 schema1/空摘要/未知 schema 均拒绝零写（2/2 一致） | 旧 schema1 无 `timeline_digest` 无法在索引单文件层校验 timing，作者已明确交接不得仅凭 `load_speech_index` 的 timing；新写入已阻止继续产生此类记录；旧 schema1 缺文稿不能借旧 built 修复，需重建 schema2 | 保持交接限制；C03/C05/C06 必须走 `load_speech_index_document`/新鲜度/提交闭环交叉校验或重建 schema2；如安全要求更高可在旧 schema1 读取时强制同载文稿校验 | C03/C05/C06 接入回归；旧 schema1 正反例探针；卡片验证命令 |
| 观察（未测/残留） | 作者报告第 5 轮残留 1–7：真实模型/人声、`MissingWordTiming` vs `InvalidWordTiming` 精确区分限制、旧 schema1 timing 限制、`shots`/`cover_speech`、纯停顿安全窗、配置闭包限制、侧车跨文件原子性、旧无绑定快照、Windows/macOS/故障注入 | 阅读/运行：本机仍无真实模型/命令/素材；全部 C02/复核探针为 tempdir 合成；侧车预检覆盖验证/冲突/损坏失败零写，索引写后文稿写失败仍可能留中间态且重复注册 schema2 可修复，未做磁盘满/只读/断电注入；未跑全仓 `cargo test` | 与作者披露一致，不影响 Linux 合成路径结论，但不得外推真实听感/模型/跨平台/故障恢复；`MissingWordTiming`/`InvalidWordTiming` 仍无法仅凭文档/几何互换检测（作者已明确限制），下游不得将二者当作彼此可替代事实 | 保留作者限制；真实环境按 VERIFY S01/S02 与各下游卡片补测；如需防互换可将原始段事实/原因摘要纳入绑定保护或重读可信缓存；旧 schema1 重建与侧车故障注入按集成前安排 | 各下游卡片验证集与真实环境记录 |

- 未测/环境缺项：本机无 `faster-whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令、无本地模型/授权真实中文人声；C02 与全部探针使用合成素材/模型占位/可信缓存，不启动真实模型或 FFmpeg；未跑 Windows/macOS、磁盘满/只读/断电故障注入；未跑全仓 `cargo test`（仅卡片指定集合、`inspect_application`、四组旧探针、第 5 轮新探针）。

## 独立运行命令、计数和环境缺项（第 5 轮）

环境：Linux x86_64 uid 1000，`cargo 1.100.1` / `rustc 1.100.1`，`ffmpeg n9.1`，Python 3.14.10；`faster_whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令均不存在。所有命令在隔离副本/复核探针副本执行，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework5`、`CARGO_BUILD_JOBS=3`。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cargo check --locked --tests` | 0 | 编译通过，**0 warning**；无测试执行计数 | `/tmp/opencode/c02-review5-check.log` |
| `cargo test --locked --no-fail-fast --test speech_index_build --test speech_application --test speech_edit_ir --test speech_compile --test speech_project_restore --test speech_api --test transcribe_cache` | 0 | 合计 **114 通过 / 0 失败 / 0 忽略 / 0 filtered / 0 measured**：`speech_index_build` 16、`speech_application` 18、`speech_edit_ir` 17、`speech_compile` 25、`speech_project_restore` 19、`speech_api` 8、`transcribe_cache` 11；7 个目标全部实际运行 | `/tmp/opencode/c02-review5-card.log` |
| `cargo test --locked --no-fail-fast --test inspect_application`（相关回归） | 0 | **4 通过 / 0 失败 / 0 忽略** | `/tmp/opencode/c02-review5-related.log` |
| `git diff --check`（C02-review 副本） | 0 | 无空白错误 | 本报告命令输出 |
| 旧探针 `cargo test --locked --test c02_probe --test c02_probe_round2 --test c02_probe_round3 --test c02_probe_round4 -- --nocapture`（`/tmp/opencode/c02-review-rework5-probe`） | 0 | **10 通过 / 0 失败 / 0 忽略**（第 1–4 轮原探针全绿） | `/tmp/opencode/c02-review5-probe-old.log` |
| 新探针 `cargo test --locked --test c02_probe_round5 -- --nocapture`（运行 2 次） | 101（预期，含组合漏洞反例断言） | 每次 **0 通过 / 1 失败 / 0 忽略 / 0 filtered**；非退化缺词句追加 `SpeedBoundaryDegenerate`+缺口被接受，2/2 复现 | `/tmp/opencode/c02-review5-probe-new.log`、`/tmp/opencode/c02-review5-probe-new-run2.log` |
| 作者产物核对 | — | 隔离副本/作者副本/文件副本/补丁 sha256 与报告一致；既有测试未改断言、无过滤/跳过；原 15 用例保留+新 1 用例共 16 个全跑 | `/home/k0/Code/.cutline-alpha-artifacts/C02/`、本报告变更核对 |

## 是否允许下游接手，以及明确限制（第 5 轮）

- **当前仍不允许把本候选作为已验收实现正式合入或解锁 C03/C04/C05/C06 签收**（本轮“返工”）。第 4 轮语义伪造（转场/跨切/消息）已修复且旧 10 探针全绿；剩余一项是 `!raw_degenerate && SpeedBoundaryDegenerate` 与非速度原因的组合约束遗漏（构建器不可能产生但校验器接受，重算校验和后可伪造变速退化原因/缺口）。修复范围很小（语义校验增加一条组合约束+正反例），修复后重跑最小复验集即可送审。C03/C04/C05/C06 可按冻结接口准备适配，但暂不得把降级原因/缺口当作完全不可伪造的强事实；词安全标记/几何与规范化缺口仍可用，且不得依赖当前 `load_speech_index` 单文件 timing 处理旧 schema1。
- 修复后最小复验集合：卡片验证命令（`speech_index_build` 16+ 用例全绿）、`cargo check --locked --tests`、`inspect_application`、旧探针 10/10（`c02_probe`+`round2`+`round3`+`round4`）、第 5 轮新探针 `c02_probe_round5`（`Missing/Invalid/Cross/Sentence/Transition + Speed` 非退化组合应拒绝，单独 `Speed`、raw-degenerate 组合与真实合法多原因不误拒）。只应用三文件修复补丁到最新集成副本，勿用旧副本整目录覆盖主工作区。
- 修复后允许下游接手的限制（延续前轮并更新）：
  - C03：使用 `SpeechIndexDocument` 已裁剪配对的源/时间线范围；降级句无词 ID；新旧快照（含旧无绑定）均须在唯一提交临界区按当前保护重验；不得仅凭句级降级原因推断保护范围，须按词安全标记/几何与当前项目状态。
  - C04：可删词必须经 `speech_index_safe_word_windows`/`speech_index_safe_window_for_word_range` 及绑定提交 `unsafe_word_window` 过滤；缺口完整性按规范化原因推导校验；祖先 `RemoveWords` 含词缺口恒 `breath_available=false`，纯停顿需独立父子/两侧源边界/无词安全区间后接 `compute_restore_safe_range`；`shots`/`cover_speech` 仍未支持。
  - C05：分页顶层 `binding_fingerprint`、全量文稿用 `SpeechIndexDocument`；语言兼容按 C01 语义，`_with_config` 显式传当前语言；新写仅 schema2，旧 schema1 仅读取/历史重放且单文件 `load_speech_index` 无法验 timing，必须走文稿/新鲜度/提交闭环或重建 schema2；`MissingWordTiming`/`InvalidWordTiming` 精确区分仍受限制，不得把降级理由当作强事实；真实模型/听感未测。
  - C06：保持 `build`→`register_built`→`load/page`→`submit` 与同号重放；新写拒绝 schema1/空摘要/非法摘要并透出 `new_registration_requires_schema2`/`new_registration_missing_timeline_digest`；透出 `document_clip_language_mismatch`、`document_gap_set_mismatch`、`document_sentence_reason_set_invalid`、`document_sentence_reason_semantically_invalid`、`binding_timeline_digest_mismatch`、`unsupported_binding_schema`、`missing_document`、`StaleSnapshot`、`InvalidTiming/unsafe_word_window` 等 `context.reason`，失败零副作用。

---

# C02　独立复核　第 6 轮

- 复核人及被复核候选身份　同一独立复核 subagent（只读复核；未修改任何产品、测试或验收基准；未提交、未发布）。被复核候选为作者第 6 轮报告 `docs/evidence/alpha/C02.md` 末尾“第 6 轮（返工）”及已同步隔离副本 `/home/k0/Code/.cutline-alpha-work/C02-review`；复核前本报告（第 1–5 轮）sha256 `6819636216700d20bef28636e6fa89d8f649c407336411eb58fb53aeb6558499` 与作者引用一致，`HEAD` 仍为 `58c30868bca8336e0c599a65f6c88a4d0aec1001`，既有基线 `15 files changed, 3003 insertions(+), 291 deletions(-)`。本轮候选三文件与作者副本 `/home/k0/Code/.cutline-alpha-work/C02`、`/home/k0/Code/.cutline-alpha-artifacts/C02/files` 及补丁逐字节一致：
  - `src/application/speech.rs`（3916 行，mode 0755，sha256 `4e50fcd613b8351edcf64b7079b57a56326e534e08cc49610ffa3782b698adc1`，与第 5 轮相同）
  - `src/application/speech/index.rs`（4560 行，mode 0644，sha256 `a9a9225c94e26cf6ad8658ff2f3474abef4cf618889b44a644b3ab47a888531a`）
  - `tests/speech_index_build.rs`（4106 行，mode 0644，sha256 `fc03d7547a1e7f2e6d0c20ee2fee7eaca46e24c5110c0194ff6a758af33b4f59`）
  - 完整补丁 `c02-speech-index.patch` sha256 `1276ad1e…36901e26`、第 5→6 增量 `rework-r6.patch` sha256 `6cfb64c8…60cbf6`；上游 C01 三文件哈希未变。工具链 cargo/rustc 1.100.1，Linux x86_64 uid 1000；隔离构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework6`、`CARGO_BUILD_JOBS=3`；探针副本 `/tmp/opencode/c02-review-rework6-probe`（未写入候选或主工作区）。
- 结论　**返工（剩余一项普通级速度语义边界的校验收口）**。第 5 轮问题已修复并由原探针验证：非退化 1.5× 缺词句追加 `SpeedBoundaryDegenerate` 被 `CorruptRecord/document_sentence_reason_semantically_invalid` 拒绝；真实非退化单独 Speed（2× 词级映射失败）、原始退化 `Missing+Speed`/`CrossCutWord+Speed` 正例保持通过；第 1–5 轮原 11 个探针在环境重启前实际运行的输出全部通过（3+2+3+2+1），卡片验证 117 通过/0 失败/0 忽略。但本轮新探针发现一项作者未写的普通级语义漏洞：在 **`speed < 1.0`（如 0.5×）** 的片段上，源→时间线映射按 `round(offset/speed)` 只会扩展区间，既不会产生原始映射退化，也不会产生词级映射失败，构建器不可能输出 `SpeedBoundaryDegenerate`；但当前语义校验只禁止 `abs(speed-1)<1e-4`，允许 `!raw_degenerate && has_speed && reasons==[SpeedBoundaryDegenerate]`，因此可在 0.5× 非退化缺词句上把唯一原因改为 `SpeedBoundaryDegenerate`、同步改缺口消息并重算文稿校验和后仍被 `load_speech_index_document` 接受。需补 `has_speed` 仅允许 `speed > 1.0 + 1e-4`（或等价）的约束并复验后再正式交接。

## 独立推导的预期、与原卡的差异

1. 本轮独立预期：第 1–5 轮全部 11 个独立探针/反例必须保持通过；非退化映射缺词句追加 `SpeedBoundaryDegenerate` 必须拒绝；合法非退化单独 `SpeedBoundaryDegenerate`（仅当构建器可产生，例如 2× 词级映射失败）、原始映射退化 `Missing+Speed`/`跨切+Speed` 组合、真实转场/跨切/缺词/词级退化等合法构建必须接受且不过度拒绝；句级原因集合/互斥/转场/边界/速度/规范顺序/缺口消息/词级边距往返应与构建器真实逻辑同构或明确拒绝不可产生组合；前 6 轮新写 schema2+digest、旧 schema1 只读/重放、语言兼容、gaps 完整、裁剪、文稿/timing 校验、`unsafe_word_window`、配置新鲜度、祖先接缝、分页、侧车预检均无回归。
2. 与作者第 6 轮报告的差异：作者第 6 轮补齐了 `!raw_degenerate && has_speed => reasons.len()==1` 并测试了 1.5×/2× 组合；但 `validate_degraded_sentence_reason_semantics` 的 `1× 禁 Speed` 仅检查 `(speed-1).abs()<1e-4`，未检查 `speed < 1.0`。构建器在 `speed < 1` 时：源区间 `[a,b)` 有 `b>a`，`round((b-in)/s) - round((a-in)/s) >= 1`（`1/s > 1`）故 raw 不退退化；词级映射亦严格单调且每个非空词跨度至少映射 1 个时间线帧，`tl_start < tl_end` 且不重叠，永不触发 `speed_failed`。所以 solo `SpeedBoundaryDegenerate` 在 `speed < 1` 不可产生，但当前校验接受。作者 6×63 矩阵夹具速度只覆盖 1.0/1.5/2.0，未覆盖 `<1` 速度。

## 核对过的变更和未跟踪文件

- 本轮仅修改 `src/application/speech/index.rs`（+12 行，4548→4560 行：在 `validate_degraded_sentence_reason_semantics` 增加非退化 Speed 仅可单独存在的约束）与 `tests/speech_index_build.rs`（+680 行，3426→4106 行：新增非退化/退化 Speed 组合正反例、6×63 句级原因子集矩阵、4×4 词级原因子集与消息矩阵）；`src/application/speech.rs` 与第 5 轮相同；未改 `src/transcribe*`、`src/project.rs`、`src/api.rs` 及既有测试。既有相关测试哈希与主工作区/前轮一致（`speech_application` `464ea50…8d19f`、`speech_edit_ir` `851c4eb…63e4d`、`speech_compile` `d64b6f0…47ba4`、`speech_project_restore` `db97535…fdb9`、`speech_api` `c54d23f…c2694`、`transcribe_cache` `ae0ee7f…2d6f2`）；`tests/speech_index_build.rs` 旧 16 用例保留且新增 3 个共 19 个全部实际运行，无跳过/过滤/放宽旧断言；`git diff --check` 退出码 0。
- 静态核对：新增条件 `!raw_degenerate && has_speed && reasons.len() != 1` 正确补上非退化多原因组合，且保留 `raw_degenerate && has_speed`、单独 Speed（非退化词级失败）正例；矩阵测试用 `expected_sentence_reason_subset_allowed` 校验 6 组几何的 63 非空子集、词级 4 组 4 子集与消息伪造；但矩阵几何仅 1×/1.5×/2×，未含 0.5×/0.25× 等 `speed<1`；语义校验仍只拒绝 `abs(speed-1)<1e-4` 的 Speed，未拒绝 `speed<1` 的 Speed。其余前轮语义/几何/缺口/schema/语言/侧车逻辑未见回归。

## 作者未提供的反例、原始输入、实际输出、复现率

探针副本 `/tmp/opencode/c02-review-rework6-probe`：
- 第 1–5 轮原探针在环境重启前已实际运行：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework6 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe --test c02_probe_round2 --test c02_probe_round3 --test c02_probe_round4 --test c02_probe_round5 -- --nocapture`，退出码 **0**，**11 通过 / 0 失败 / 0 忽略**（第 1 轮 3 + 第 2 轮 2 + 第 3 轮 3 + 第 4 轮 2 + 第 5 轮 1；第 5 轮输出 `OK-R5-SPEED-COMBO rejected ... document_sentence_reason_semantically_invalid`）。随后运行环境发生服务重启并清理了 `/tmp/opencode` 下旧探针源码/日志，因此这些旧探针未在重启后重复执行；重启后重新复跑了卡片命令、check、`inspect_application` 与本轮新探针并保留日志。
- 新探针 `tests/c02_probe_round6.rs`（作者未写）：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework6 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe_round6 -- --nocapture`，完整两次运行均退出码 **101**、**0 通过 / 1 失败 / 0 忽略 / 0 filtered**：
  - **0.5× 片段伪造单独 `SpeedBoundaryDegenerate` 被接受（普通，作者未写，2/2 复现）**　`probe_speed_below_one_cannot_have_speed_boundary_degenerate`：25fps、素材 100 帧、单片段 `c1` 源 `[0,30)`、时间线 `[0,60)`、`speed=0.5`（无转场）；可信转写单段 `[5,25)`、`words=[]`。构建 `idx-r6` 后基线句 `source_range=[5,25)`、`timeline_range=[10,50)`（非退化）、原因 `[MissingWordTiming]`、1 条缺口；正常注册后篡改句原因 `degradation_reasons=[SpeedBoundaryDegenerate]`，同步把 `g1` 的 `reason` 改为 `SpeedBoundaryDegenerate`、`message` 改为 `"变速取整导致词区间退化，降级保留整句"`，重算文稿校验和写回，调用 `load_speech_index_document`。实际输出 `R6-BASELINE speed=0.5 source=SpeechFrameRange { start_frame: 5, end_frame: 25 } timeline=SpeechFrameRange { start_frame: 10, end_frame: 50 } reasons=[MissingWordTiming] gaps=1`；`COUNTEREXAMPLE-R6-SPEED-BELOW-ONE accepted: reasons=[SpeedBoundaryDegenerate] gap_reason=SpeedBoundaryDegenerate`；断言应拒绝失败。2/2 复现。根因：校验器只判断 `raw_degenerate && !has_speed` 与 `has_speed && abs(speed-1)<1e-4`；`speed=0.5` 两条件均不触发，`!raw_degenerate && has_speed && len==1` 也满足，因此接受；而构建器在 `speed<1` 时原始映射永不退化、词级映射永不失败，根本不会产出 `SpeedBoundaryDegenerate`。影响：重算校验和后可在任何 `speed<1` 的合法降级句上伪造速度退化原因/缺口，C04/C05 退化理由与缺口计数失真；句子无词 ID、词安全标记/删剪几何未变，未发现保护绕过，但与“原因组合与构建器真实逻辑一致、变速退化误判拒绝”要求不符。

### 第 6 轮问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（速度语义边界） | `src/application/speech/index.rs::validate_degraded_sentence_reason_semantics`（约 2344–2350 行 `has_speed && (speed - 1.0).abs() < 1e-4` 分支及 2331–2354 行 `raw_degenerate`/speed 组合） | 探针 `probe_speed_below_one_cannot_have_speed_boundary_degenerate`：0.5× 片段源 `[0,30)`/时间线 `[0,60)`、内部缺词句 `[5,25)` 映射 `[10,50)` 非退化（基线 `MissingWordTiming`）；篡改为单独 `SpeedBoundaryDegenerate`+对应缺口消息并重算校验和，`load_speech_index_document` 接受；2/2 复现 | 构建器在 `speed<1` 时 `round(offset/speed)` 扩展且严格单调，raw/词级映射均不可能退化或失败，不能产生 `SpeedBoundaryDegenerate`；当前校验允许，重算校验和后可在 0.5× 等片段伪造变速退化原因与缺口。无词 ID/安全标记/删剪范围变化，无保护绕过，但语义接受集合与构建器可行集合不一致 | 将 Speed 允许条件收紧为 `has_speed` 仅当 `time_clip.speed > 1.0 + 1e-4`（同时拒绝 `speed<=1.0+1e-4` 的 solo/raw/组合 Speed；`raw_degenerate` 本身在 `speed<=1` 也不应为真）；保留 1.5×/2× 非退化单独 Speed（词级映射失败正例）、2× 原始退化 `Missing+Speed`/`CrossCutWord+Speed`、1× 禁 Speed；补 0.5×/0.25× solo Speed、0.5× raw degenerate 声称等拒绝用例及合法 2×/1.5× 正例 | 卡片验证命令；新探针 `c02_probe_round6`（应转拒绝）；旧探针 11/11；作者 `speech_index_build` 19+ 用例；补 `<1×` 速度正反例 |
| 观察（旧 schema1 单文件限制） | `src/application/speech/index.rs::validate_binding_self` schema1 无摘要分支、`load_speech_index`；`validate_new_registration_binding` 新写拒绝 | 第 3 轮降级探针原样运行（重启前）：schema1 无摘要既有记录篡改 timing 并重算索引校验和时 `load_speech_index` 单文件接受，文稿载入/分页/提交以 `document_geometry_identity_mismatch` 拒绝且零提交；新写 schema1/空摘要/未知 schema 均拒绝零写 | 旧 schema1 无 `timeline_digest` 无法在索引单文件层校验 timing，作者已明确交接不得仅凭 `load_speech_index` 的 timing；新写入已阻止继续产生此类记录；旧 schema1 缺文稿不能借旧 built 修复，需重建 schema2 | 保持交接限制；C03/C05/C06 必须走 `load_speech_index_document`/新鲜度/提交闭环交叉校验或重建 schema2；如安全要求更高可在旧 schema1 读取时强制同载文稿校验 | C03/C05/C06 接入回归；旧 schema1 正反例探针；卡片验证命令 |
| 观察（未测/残留） | 作者报告第 6 轮残留 1–7：真实模型/人声、`MissingWordTiming`/`InvalidWordTiming` 精确区分限制、旧 schema1 timing 限制、`shots`/`cover_speech`、纯停顿安全窗、配置闭包限制、侧车跨文件原子性、旧无绑定快照、Windows/macOS/故障注入 | 阅读/运行：本机仍无真实模型/命令/素材；全部 C02/复核探针为 tempdir 合成；侧车预检覆盖验证/冲突/损坏失败零写，索引写后文稿写失败仍可能留中间态且重复注册 schema2 可修复，未做磁盘满/只读/断电注入；未跑全仓 `cargo test` | 与作者披露一致，不影响 Linux 合成路径结论，但不得外推真实听感/模型/跨平台/故障恢复；`MissingWordTiming`/`InvalidWordTiming` 仍无法仅凭文档/几何互换检测（作者已明确限制），下游不得将二者当作彼此可替代事实 | 保留作者限制；真实环境按 VERIFY S01/S02 与各下游卡片补测；如需防互换可将原始段事实/原因摘要纳入绑定保护或重读可信缓存；旧 schema1 重建与侧车故障注入按集成前安排 | 各下游卡片验证集与真实环境记录 |

- 未测/环境缺项：本机无 `faster-whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令、无本地模型/授权真实中文人声；C02 与全部探针使用合成素材/模型占位/可信缓存，不启动真实模型或 FFmpeg；未跑 Windows/macOS、磁盘满/只读/断电故障注入；未跑全仓 `cargo test`（仅卡片指定集合、`inspect_application`、重启前旧探针、本轮新探针）。运行环境在复核中途重启，清理了 `/tmp/opencode` 下旧探针源码/日志，重启后已复跑 check、卡片测试、`inspect_application` 与新探针；旧 11 探针结果仅保留重启前会话输出。

## 独立运行命令、计数和环境缺项（第 6 轮）

环境：Linux x86_64 uid 1000，`cargo 1.100.1` / `rustc 1.100.1`，`ffmpeg n9.1`，Python 3.14.10；`faster_whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令均不存在。所有命令在隔离副本/复核探针副本执行，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework6`、`CARGO_BUILD_JOBS=3`。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cargo check --locked --tests`（重启后复跑） | 0 | 编译通过，**0 warning**；无测试执行计数 | `/tmp/opencode/c02-review6-check.log` |
| `cargo test --locked --no-fail-fast --test speech_index_build --test speech_application --test speech_edit_ir --test speech_compile --test speech_project_restore --test speech_api --test transcribe_cache`（重启后复跑） | 0 | 合计 **117 通过 / 0 失败 / 0 忽略 / 0 filtered / 0 measured**：`speech_index_build` 19、`speech_application` 18、`speech_edit_ir` 17、`speech_compile` 25、`speech_project_restore` 19、`speech_api` 8、`transcribe_cache` 11；7 个目标全部实际运行 | `/tmp/opencode/c02-review6-card.log` |
| `cargo test --locked --no-fail-fast --test inspect_application`（相关回归，重启后） | 0 | **4 通过 / 0 失败 / 0 忽略** | `/tmp/opencode/c02-review6-related.log` |
| `git diff --check`（C02-review 副本） | 0 | 无空白错误 | 本报告命令输出 |
| 第 1–5 轮旧探针（重启前执行，`/tmp/opencode/c02-review-rework6-probe`） | 0 | **11 通过 / 0 失败 / 0 忽略**（第 1 轮 3 + 第 2 轮 2 + 第 3 轮 3 + 第 4 轮 2 + 第 5 轮 1） | 重启前会话输出；旧源码/日志被环境重启清理 |
| 新探针 `cargo test --locked --test c02_probe_round6 -- --nocapture`（重启后运行 2 次） | 101（预期，含速度语义反例断言） | 每次 **0 通过 / 1 失败 / 0 忽略 / 0 filtered**；0.5× solo Speed 被接受，2/2 复现 | `/tmp/opencode/c02-review6-probe-new.log`、`/tmp/opencode/c02-review6-probe-new-run2.log` |
| 作者产物核对 | — | 隔离副本/作者副本/文件副本/补丁 sha256 与报告一致；既有测试未改断言、无过滤/跳过；旧 16 用例保留+新 3 用例共 19 个全跑 | `/home/k0/Code/.cutline-alpha-artifacts/C02/`、本报告变更核对 |

## 是否允许下游接手，以及明确限制（第 6 轮）

- **当前仍不允许把本候选作为已验收实现正式合入或解锁 C03/C04/C05/C06 签收**（本轮“返工”）。第 5 轮非退化 Speed 组合问题已修复且旧 11 探针通过；剩余一项是 `speed < 1.0` 下 `SpeedBoundaryDegenerate` 的语义边界（构建器不可能产生但校验器允许单独伪造）。修复范围很小（收紧 Speed 允许速度为 `> 1.0 + 1e-4` 并补 `<1×` 正反例），修复后重跑最小复验集即可送审。C03/C04/C05/C06 可按冻结接口准备适配，但暂不得把降级原因/缺口当作完全不可伪造的强事实；词安全标记/几何与规范化缺口仍可用，且不得依赖旧 schema1 `load_speech_index` 单文件 timing。
- 修复后最小复验集合：卡片验证命令（`speech_index_build` 19+ 用例全绿）、`cargo check --locked --tests`、`inspect_application`、旧探针 11/11（`c02_probe`+`round2`+`round3`+`round4`+`round5`）、第 6 轮新探针 `c02_probe_round6`（0.5×/0.25× Speed 应拒绝；1× 禁 Speed；2× 非退化单独 Speed 与原始退化组合保持通过）。只应用三文件修复补丁到最新集成副本，勿用旧副本整目录覆盖主工作区。
- 修复后允许下游接手的限制（延续前轮并更新）：
  - C03：使用 `SpeechIndexDocument` 已裁剪配对的源/时间线范围；降级句无词 ID；新旧快照（含旧无绑定）均须在唯一提交临界区按当前保护重验；不得仅凭句级降级原因推断保护范围，须按词安全标记/几何与当前项目状态。
  - C04：可删词必须经 `speech_index_safe_word_windows`/`speech_index_safe_window_for_word_range` 及绑定提交 `unsafe_word_window` 过滤；缺口完整性按规范化原因推导校验；祖先 `RemoveWords` 含词缺口恒 `breath_available=false`，纯停顿需独立父子/两侧源边界/无词安全区间后接 `compute_restore_safe_range`；`shots`/`cover_speech` 仍未支持。
  - C05：分页顶层 `binding_fingerprint`、全量文稿用 `SpeechIndexDocument`；语言兼容按 C01 语义，`_with_config` 显式传当前语言；新写仅 schema2，旧 schema1 仅读取/历史重放且不得仅信 `load_speech_index` 单文件 timing（需文稿/新鲜度/提交闭环或重建 schema2）；`MissingWordTiming`/`InvalidWordTiming` 精确区分仍受限制，不得把降级理由当作强事实；真实模型/听感未测。
  - C06：保持 `build`→`register_built`→`load/page`→`submit` 与同号重放；新写拒绝 schema1/空摘要/非法摘要并透出 `new_registration_requires_schema2`/`new_registration_missing_timeline_digest`；透出 `document_clip_language_mismatch`、`document_gap_set_mismatch`、`document_sentence_reason_set_invalid`、`document_sentence_reason_semantically_invalid`、`binding_timeline_digest_mismatch`、`unsupported_binding_schema`、`missing_document`、`StaleSnapshot`、`InvalidTiming/unsafe_word_window` 等 `context.reason`，失败零副作用。


---

# C02　独立复核　第 7 轮

- 复核人及被复核候选身份　同一独立复核 subagent（只读复核；未修改任何产品、测试或验收基准；未提交、未发布）。被复核候选为作者第 7 轮报告 `docs/evidence/alpha/C02.md` 末尾“第 7 轮（返工）”及已同步隔离副本 `/home/k0/Code/.cutline-alpha-work/C02-review`；复核前本报告（第 1–6 轮）sha256 `61506fa6cd6d2be2012b02c3576faaaba4b4caab8a37823826c89ca74aecaf64` 与作者引用一致，`HEAD` 仍为 `58c30868bca8336e0c599a65f6c88a4d0aec1001`，既有基线 `15 files changed, 3003 insertions(+), 291 deletions(-)`。本轮候选三文件与作者副本 `/home/k0/Code/.cutline-alpha-work/C02`、`/home/k0/Code/.cutline-alpha-artifacts/C02/files` 及补丁逐字节一致：
  - `src/application/speech.rs`（3916 行，mode 0755，sha256 `4e50fcd613b8351edcf64b7079b57a56326e534e08cc49610ffa3782b698adc1`，与第 6 轮相同）
  - `src/application/speech/index.rs`（4682 行，mode 0644，sha256 `6a714648a8a6cf3bf7ca0a9b9a194bbb634d92ea0415ac9c5b85525e24b3325b`）
  - `tests/speech_index_build.rs`（4294 行，mode 0644，sha256 `368e69c72d3c6feedbc35387ce30cebfb997027040b507f66e583710256b7df4`）
  - 完整补丁 `c02-speech-index.patch` sha256 `1db03434…f560aff`、第 6→7 增量 `rework-r7.patch` sha256 `ea72fed1…dc513ce`；上游 C01 三文件哈希未变。工具链 cargo/rustc 1.100.1，Linux x86_64 uid 1000；隔离构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework7`、`CARGO_BUILD_JOBS=3`；探针副本 `/tmp/opencode/c02-review-rework7-probe`（未写入候选或主工作区）。
- 结论　**返工（剩余一项普通级速度阈值边界缺陷）**。第 6 轮问题已修复并由原探针验证：0.5× 片段伪造单独 `SpeedBoundaryDegenerate` 被 `CorruptRecord/document_sentence_reason_semantically_invalid` 拒绝；新增共享几何/转场/边界/退化 helper、11 组几何×63 原因子集矩阵、词级原因矩阵、摘要格式 5 变体等均通过；卡片验证 118 通过/0 失败/0 忽略。但本轮新探针发现一项作者未写的普通级**过度拒绝**：在速度恰为 `f32(1.0 + 1e-4)`（Rust 表达式 `1.0_f32 + 1e-4_f32`）的片段上，构建器判定 `(speed - 1.0).abs() < 1e-4` 为假（f32 差值为 `0.00010001659 > 1e-4`），按非 1× 映射并在偏移 4999 附近产生真实原始映射退化，正常构建出 `[MissingWordTiming, SpeedBoundaryDegenerate]` 文稿；但校验器 `speed_can_generate_degenerate` 用严格 `speed > 1.0 + 1e-4`，对同一 f32 值返回假，导致 `register_built_speech_index` 拒绝构建器自己的合法输出（`CorruptRecord/document_sentence_reason_semantically_invalid`）。需统一阈值判断并复验后再正式交接。

## 独立推导的预期、与原卡的差异

1. 本轮独立预期：第 1–6 轮全部独立反例必须保持通过或被等价重建；0.25×/0.5×/0.75×/0.9999× 的 solo `SpeedBoundaryDegenerate` 与 1.001× 无塌缩几何必须拒绝；真实可产生退化（1.5×/2× 词级塌缩、原始映射退化、`CrossCut+Speed` 等）必须合法并可注册/载入；速度阈值 `1.0±1e-4` 必须在构建器 `checked_timeline_offset_for_source` 与校验器 `speed_can_generate_degenerate` 中使用完全相同的判据，不能在边界产生接受集合差异；共享 helper 应与构建器同源；前 7 轮 schema2/旧 schema1、语言兼容、gaps、裁剪、文稿/timing 校验、`unsafe_word_window`、配置新鲜度、祖先接缝、分页、侧车与原因矩阵均无回归。
2. 与作者第 7 轮报告的差异：作者第 7 轮把 Speed 可产生条件写为 `speed > 1.0 + 1e-4`，并称“与构建器真实算法一一对应”；但构建器实际条件为 `(speed - 1.0).abs() < 1e-4` 时视作 1×，其余按 `round(offset/speed)`。由于 f32 下 `(1.0 + 1e-4) - 1.0 = 0.00010001659` 而常量 `1e-4_f32 = 0.000099999974`，恰好等于 `f32(1.0 + 1e-4)` 的速度在构建器中不是 1×（差值不小于 1e-4），而在 `speed_can_generate_degenerate` 中 `speed > 1.0 + 1e-4` 为假（相等）。该边界值下构建器会真实生成 `SpeedBoundaryDegenerate`，校验器却一律拒绝，形成确定性误拒。作者新增矩阵几何仅覆盖 0.25/0.5/0.75/0.9999/1/1.001/1.5/2，未覆盖精确 f32 阈值。

## 核对过的变更和未跟踪文件

- 本轮仅修改 `src/application/speech/index.rs`（+122 行，4560→4682 行：新增共享 helper、收紧 speed<1 判定、`nondegenerate_solo_speed_degenerate_possible` 扫描）与 `tests/speech_index_build.rs`（+188 行，4106→4294 行：新增 `speed_below_one_and_no_collapse_geometry_reject_solo_speed_degenerate`、矩阵扩至 11 组、摘要变体回归），`src/application/speech.rs` 与第 6 轮相同。未改 `src/transcribe*`、`src/project.rs`、`src/api.rs` 及既有测试；既有相关测试哈希与主工作区/前轮一致（`speech_application` `464ea50…8d19f`、`speech_edit_ir` `851c4eb…63e4d`、`speech_compile` `d64b6f0…47ba4`、`speech_project_restore` `db97535…fdb9`、`speech_api` `c54d23f…c2694`、`transcribe_cache` `ae0ee7f…2d6f2`）；`git diff --check` 退出码 0；`speech_index_build` 原 19 用例保留新增 1 个共 20 个全跑，无跳过/过滤/放宽旧断言。
- 静态核对：共享 helper `mapped_timeline_offset_clamped`、`source_range_mapped_raw_bounds`、`source_range_mapping_degenerate`、`source_range_touches_clip_boundary`、`frame_ranges_overlap`、`nondegenerate_solo_speed_degenerate_possible` 已被构建器与校验器复用，映射公式 `checked_timeline_offset_for_source`（含 `abs(speed-1)<1e-4` 的 1× 特判）一致；`nondegenerate_solo_speed_degenerate_possible` 按句源范围逐整数偏移检查夹取后映射是否 `left >= right`，与词级长度 1 区间塌缩条件一致；`source_range_mapping_degenerate` 与构建器初始退化检查同源。唯一发现的不一致是阈值比较：`speed_can_generate_degenerate` 使用 `speed > 1.0 + 1e-4`，而构建器按 `abs(speed-1) < 1e-4` 判 1×；在 f32 精确边界 `speed == f32(1.0+1e-4)` 处构建器非 1× 且可产生退化，校验器却判为不可产生。

## 作者未提供的反例、原始输入、实际输出、复现率

探针副本 `/tmp/opencode/c02-review-rework7-probe`：
- 可用第 6 轮原探针重建/重跑：`cargo test --locked --test c02_probe_round6 -- --nocapture`，退出码 **0**，**1 通过 / 0 失败 / 0 忽略**；输出 `OK-R6-SPEED-BELOW-ONE rejected: corrupt_record reason=document_sentence_reason_semantically_invalid`。第 1–5 轮原探针源码已在复核环境重启中被清理，无法原样重跑；其对应行为由作者 20 个 `speech_index_build` 测试和本轮新探针的旧探针复核覆盖（本报告记录该限制）。
- 新探针 `tests/c02_probe_round7.rs`（作者未写）：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework7 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe_round7 -- --nocapture`，两次完整运行均退出码 **101**、**0 通过 / 1 失败 / 0 忽略 / 0 filtered**：
  - **精确 f32 阈值速度下构建器合法输出被注册拒绝（普通，作者未写，2/2 复现）**　`probe_speed_exact_threshold_builder_output_must_register`：25fps、素材 5001 帧、单片段 `c1` 源 `[0,5000)`、时间线 `[0,4999)`、`speed = 1.0_f32 + 1e-4_f32`（≈1.0001000166）；可信转写单段 `[4999,5000)`、`words=[]`。构建 `idx-r7` 实际得到 `speed=1.0001`、`source_range=[4999,5000)`、`timeline_range=[4998,4999)`、原因 `[MissingWordTiming, SpeedBoundaryDegenerate]`、2 条缺口（构建器按 `round(offset/speed)` 在偏移 4999/5000 处真实退化：两者均映射 4999，doc 映射夹取为 `[4998,4999)`）。调用 `register_built_speech_index` 实际输出 `COUNTEREXAMPLE-R7-THRESHOLD builder output rejected: code=corrupt_record reason=document_sentence_reason_semantically_invalid`；断言应允许注册合法构建器输出失败。根因：`speed_can_generate_degenerate` 的 `speed > 1.0 + 1e-4` 对 `speed == f32(1.0+1e-4)` 为假，而构建器 `(speed - 1.0).abs() < 1e-4` 对该值也为假（差值 0.00010001659 >= 0.000099999974），因此构建器视其为非 1× 并产生真实退化，校验器却拒绝其声明 Speed 原因。2/2 复现。影响：合法构建/注册在阈值速度边界被误拒，违反“不误拒合法输出”与共享同源阈值要求；不涉及删剪错误或绕过。

### 第 7 轮问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（速度阈值边界/过度拒绝） | `src/application/speech/index.rs::speed_can_generate_degenerate`（约 1150 行 `speed > 1.0 + 1e-4`）与 `checked_timeline_offset_for_source`（`(speed-1.0).abs() < 1e-4` 1× 特判）、`validate_degraded_sentence_reason_semantics` | 探针 `probe_speed_exact_threshold_builder_output_must_register`：5001 帧素材、片段源 `[0,5000)`/时间线 `[0,4999)`、`speed=1.0_f32+1e-4_f32`、转写段 `[4999,5000)` 无词；`build_speech_index_from_revision` 产出 `[MissingWordTiming, SpeedBoundaryDegenerate]`，`register_built_speech_index` 返回 `CorruptRecord/document_sentence_reason_semantically_invalid`；2/2 复现 | 构建器与校验器对 `1.0±1e-4` 边界判据不一致：精确 f32 阈值速度下构建器判定非 1× 并产生真实退化，校验器却判为不可能产生 Speed，误拒合法构建器输出，无法注册/载入/提交；只影响极窄速度边界，不导致误剪或绕过 | 抽出共享 `speed_is_treated_as_one(speed)`（与 `checked_timeline_offset_for_source` 完全同一比较 `(speed - 1.0).abs() < 1e-4`），`speed_can_generate_degenerate` 基于同一谓词定义为 `speed.is_finite() && speed > 1.0 && !speed_is_treated_as_one(speed)`（或等价 `speed - 1.0 >= 1e-4` 且明确 f32 语义），确保构建器/校验器边界集合完全一致；补精确 `f32(1.0+1e-4)` 正例（原始退化与 solo 塌缩）、阈值下方（1.0、1.0000999、0.9999）拒绝、1.001× 无塌缩拒绝、1.5×/2× 合法退化正例；同时复核 `nondegenerate_solo_speed_degenerate_possible` 使用同一阈值 helper | 卡片验证命令；新探针 `c02_probe_round7`（应通过注册）；第 6 轮原探针；作者 `speech_index_build` 20+ 用例（含 11 组矩阵扩阈值边界）；旧探针可重建部分 |
| 观察（旧 schema1 单文件限制） | `src/application/speech/index.rs::validate_binding_self` schema1 无摘要分支、`load_speech_index`；`validate_new_registration_binding` 新写拒绝 | 第 6 轮前旧探针行为由作者测试/前轮记录覆盖：schema1 无摘要既有记录篡改 timing 并重算索引校验和时 `load_speech_index` 单文件接受，文稿载入/分页/提交以 `document_geometry_identity_mismatch` 拒绝且零提交；新写 schema1/空摘要/未知 schema 均拒绝零写 | 旧 schema1 无 `timeline_digest` 无法在索引单文件层校验 timing，作者已明确交接不得仅凭 `load_speech_index` 的 timing；新写入已阻止继续产生此类记录；旧 schema1 缺文稿需重建 schema2 | 保持交接限制；C03/C05/C06 必须走 `load_speech_index_document`/新鲜度/提交闭环交叉校验或重建 schema2 | C03/C05/C06 接入回归；旧 schema1 正反例探针；卡片验证命令 |
| 观察（未测/残留） | 作者报告第 7 轮残留 1–8：真实模型/人声、`MissingWordTiming`/`InvalidWordTiming` 精确区分限制、旧 schema1 timing 限制、`shots`/`cover_speech`、纯停顿安全窗、配置闭包限制、侧车跨文件原子性、旧无绑定快照、Windows/macOS/故障注入、第 1–5 轮旧探针源码丢失 | 阅读/运行：本机仍无真实模型/命令/素材；全部 C02/复核探针为 tempdir 合成；侧车预检覆盖验证/冲突/损坏失败零写，索引写后文稿写失败仍可能留中间态且重复注册 schema2 可修复，未做磁盘满/只读/断电注入；第 1–5 轮旧探针源码被 `/tmp/opencode` 重启清理 | 与作者披露一致，不影响 Linux 合成验证结论，但不得外推真实听感/模型/跨平台/故障恢复；旧探针原始文件不可复现，需以作者 20 个测试和本报告重建探针作为当前可复验依据 | 保留作者限制；真实环境按 VERIFY S01/S02 与各下游卡片补测；如需完整旧探针档案可从本报告前轮记录重建或从作者副本恢复对应测试；旧 schema1 重建与侧车故障注入按集成前安排 | 各下游卡片验证集与真实环境记录 |

- 未测/环境缺项：本机无 `faster-whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令、无本地模型/授权真实中文人声；C02 与全部探针使用合成素材/模型占位/可信缓存，不启动真实模型或 FFmpeg；未跑 Windows/macOS、磁盘满/只读/断电故障注入；未跑全仓 `cargo test`（仅卡片指定集合、`inspect_application`、第 6 轮原探针、第 7 轮新探针）。第 1–5 轮旧探针源码/日志被环境重启清理，本轮未原样重跑，未伪造其结果。

## 独立运行命令、计数和环境缺项（第 7 轮）

环境：Linux x86_64 uid 1000，`cargo 1.100.1` / `rustc 1.100.1`，`ffmpeg n9.1`，Python 3.14.10；`faster_whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令均不存在。所有命令在隔离副本/复核探针副本执行，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework7`、`CARGO_BUILD_JOBS=3`。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cargo check --locked --tests` | 0 | 编译通过，**0 warning**；无测试执行计数 | `/tmp/opencode/c02-review7-check.log` |
| `cargo test --locked --no-fail-fast --test speech_index_build --test speech_application --test speech_edit_ir --test speech_compile --test speech_project_restore --test speech_api --test transcribe_cache` | 0 | 合计 **118 通过 / 0 失败 / 0 忽略 / 0 filtered / 0 measured**：`speech_index_build` 20、`speech_application` 18、`speech_edit_ir` 17、`speech_compile` 25、`speech_project_restore` 19、`speech_api` 8、`transcribe_cache` 11；7 个目标全部实际运行 | `/tmp/opencode/c02-review7-card.log` |
| `cargo test --locked --no-fail-fast --test inspect_application`（相关回归） | 0 | **4 通过 / 0 失败 / 0 忽略** | `/tmp/opencode/c02-review7-related.log` |
| `git diff --check`（C02-review 副本） | 0 | 无空白错误 | 本报告命令输出 |
| 第 6 轮原探针 `cargo test --locked --test c02_probe_round6 -- --nocapture`（`/tmp/opencode/c02-review-rework7-probe`） | 0 | **1 通过 / 0 失败 / 0 忽略**（0.5× solo Speed 拒绝转绿） | `/tmp/opencode/c02-review7-probe-old.log` |
| 新探针 `cargo test --locked --test c02_probe_round7 -- --nocapture`（运行 2 次） | 101（预期，含阈值边界误拒反例断言） | 每次 **0 通过 / 1 失败 / 0 忽略 / 0 filtered**；精确 f32 阈值速度下合法构建器输出被注册拒绝，2/2 复现 | `/tmp/opencode/c02-review7-probe-new.log`、`/tmp/opencode/c02-review7-probe-new-run2.log` |
| 第 1–5 轮旧探针 | — | 源码/日志被环境重启清理，未原样重跑；对应行为由作者 20 个 `speech_index_build` 用例覆盖并通过 | 本报告限制说明；作者测试日志 |
| 作者产物核对 | — | 隔离副本/作者副本/文件副本/补丁 sha256 与报告一致；既有测试未改断言、无过滤/跳过；原 19 用例保留+新 1 用例共 20 个全跑 | `/home/k0/Code/.cutline-alpha-artifacts/C02/`、本报告变更核对 |

## 是否允许下游接手，以及明确限制（第 7 轮）

- **当前仍不允许把本候选作为已验收实现正式合入或解锁 C03/C04/C05/C06 签收**（本轮“返工”）。第 6 轮 `speed<1` 伪造问题已修复且共享 helper/矩阵通过；剩余一项是 f32 精确阈值 `speed == f32(1.0+1e-4)` 下构建器与校验器判据不一致导致合法构建器输出被误拒。修复范围很小（统一阈值 helper）并补边界正反例即可送审。C03/C04/C05/C06 可按冻结接口准备适配，但暂不得将本候选作为可验收候选交接；词安全标记/几何与规范化缺口仍可用，且不得依赖旧 schema1 单文件 timing。
- 修复后最小复验集合：卡片验证命令（`speech_index_build` 20+ 用例全绿）、`cargo check --locked --tests`、`inspect_application`、第 6 轮原探针（0.5× 拒绝）、第 7 轮新探针 `c02_probe_round7`（精确 f32 阈值速度构建器输出应可注册/载入；阈值下方与 1.001× 无塌缩拒绝；1.5×/2× 合法退化仍通过）。如有条件，从本报告前轮记录恢复第 1–5 轮旧探针源码再跑 11 项；当前以作者 20 个测试作为对应行为回归。只应用三文件修复补丁到最新集成副本，勿用旧副本整目录覆盖主工作区。
- 修复后允许下游接手的限制（延续前轮并更新）：
  - C03：使用 `SpeechIndexDocument` 已裁剪配对的源/时间线范围；降级句无词 ID；新旧快照（含旧无绑定）均须在唯一提交临界区按当前保护重验；不得仅凭句级降级原因推断保护范围，须按词安全标记/几何与当前项目状态。
  - C04：可删词必须经 `speech_index_safe_word_windows`/`speech_index_safe_window_for_word_range` 及绑定提交 `unsafe_word_window` 过滤；缺口完整性按规范化原因推导校验；祖先 `RemoveWords` 含词缺口恒 `breath_available=false`，纯停顿需独立父子/两侧源边界/无词安全区间后接 `compute_restore_safe_range`；`shots`/`cover_speech` 仍未支持。
  - C05：分页顶层 `binding_fingerprint`、全量文稿用 `SpeechIndexDocument`；语言兼容按 C01 语义，`_with_config` 显式传当前语言；新写仅 schema2，旧 schema1 仅读取/历史重放且不得仅信 `load_speech_index` 单文件 timing（需文稿/新鲜度/提交闭环或重建 schema2）；`MissingWordTiming`/`InvalidWordTiming` 精确区分仍受限制，不得把降级理由当作强事实；真实模型/听感未测。
  - C06：保持 `build`→`register_built`→`load/page`→`submit` 与同号重放；新写拒绝 schema1/空摘要/非法摘要并透出 `new_registration_requires_schema2`/`new_registration_missing_timeline_digest`；透出 `document_clip_language_mismatch`、`document_gap_set_mismatch`、`document_sentence_reason_set_invalid`、`document_sentence_reason_semantically_invalid`、`binding_timeline_digest_mismatch`、`unsupported_binding_schema`、`missing_document`、`StaleSnapshot`、`InvalidTiming/unsafe_word_window` 等 `context.reason`，失败零副作用。


---

# C02　独立复核　第 8 轮

- 复核人及被复核候选身份　同一独立复核 subagent（只读复核；未修改任何产品、测试或验收基准；未提交、未发布）。被复核候选为作者第 8 轮报告 `docs/evidence/alpha/C02.md` 末尾“第 8 轮（返工）”及已同步隔离副本 `/home/k0/Code/.cutline-alpha-work/C02-review`；复核前本报告（第 1–7 轮）sha256 `e7ab946be7642dcf0ccb0af70837de711553faae604d721a0b2eb3d88893d152` 与作者引用一致，`HEAD` 仍为 `58c30868bca8336e0c599a65f6c88a4d0aec1001`，既有基线 `15 files changed, 3003 insertions(+), 291 deletions(-)`。本轮候选三文件与作者副本 `/home/k0/Code/.cutline-alpha-work/C02`、`/home/k0/Code/.cutline-alpha-artifacts/C02/files` 及补丁逐字节一致：
  - `src/application/speech.rs`（3916 行，mode 0755，sha256 `4e50fcd613b8351edcf64b7079b57a56326e534e08cc49610ffa3782b698adc1`，与第 7 轮相同）
  - `src/application/speech/index.rs`（4689 行，mode 0644，sha256 `4638331be4046a1311a1ee76d570fadad1d1e54b16f33288cfdc0daf3df0f43f`）
  - `tests/speech_index_build.rs`（4418 行，mode 0644，sha256 `d6c75a43cf8e9a7ea55dd0c30966faad501547274d79c6dfb89f017e84e08ee5`）
  - 完整补丁 `c02-speech-index.patch` sha256 `a9cc6d9d…fb74d9dd`、第 7→8 增量 `rework-r8.patch` sha256 `fb2070e6…93b450ff`；上游 C01 三文件哈希未变。工具链 cargo/rustc 1.100.1，Linux x86_64 uid 1000；隔离构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework8`、`CARGO_BUILD_JOBS=3`；探针副本 `/tmp/opencode/c02-review-rework8-probe`（未写入候选或主工作区）。
- 结论　**通过（仅限 Linux 本机合成输入已实测范围；保留下列观察项与未测限制）**。第 7 轮精确 f32 阈值速度误拒已修复：`speed_is_treated_as_one(speed) = (speed - 1.0).abs() < 1e-4` 为唯一 1× 谓词，`checked_timeline_offset_for_source`、`checked_source_offset_for_timeline`、`speed_can_generate_degenerate` 及原始/词级低速退化路径全部复用；精确阈值 `1.0_f32+1e-4_f32` 构建器产出 `[MissingWordTiming, SpeedBoundaryDegenerate]` 正常注册/载入，next f32 above 接受、next f32 below 视为 1× 且伪造 Speed 拒绝；0.5× 等 `<1` 伪造 solo Speed 继续拒绝；1.5×/2× 真实词级塌缩与原始退化、`CrossCut+Speed` 等合法构建保持通过。第 6 轮原探针 1/1、第 7 轮原探针 1/1、本轮新增独立边界探针 2/2 全部通过；卡片验证 119 通过/0 失败/0 忽略。独立审查共享 speed/映射/边界/转场 helper 与构建器一致，未发现新的阻断、高或普通级缺陷；允许在明确限制下将本候选作为已验收实现交接下游（仍需按各自卡片完成集成复验，真实模型/人声、跨平台与故障注入未测）。

## 独立推导的预期、与原卡的差异

1. 本轮独立预期：第 6/7 轮原探针必须保持通过（0.5× solo Speed 拒绝；精确 f32 阈值速度构建器输出注册成功）；`speed_is_treated_as_one` 必须在所有速度比较/映射/原始与词级退化/solo 塌缩判定中唯一使用，f32 阈值上/下/临界、next f32、1.0、0.9999、NaN/Inf/0/负值/越界速度下构建器输出与校验器接受集合一致；非退化 solo Speed 仍要求源范围内存在真实整数帧塌缩区间；前 8 轮 schema2/旧 schema1、语言兼容、gaps 完整、跨切裁剪、文稿/timing 交叉校验、`unsafe_word_window`、原因语义/组合矩阵、配置新鲜度、祖先接缝、分页、侧车预检均无回归。
2. 与作者第 8 轮报告的差异：作者本轮修复与报告一致。经逐处核对，`index.rs` 中 `speed_is_treated_as_one` 为唯一 f32 1× 谓词，`speed_can_generate_degenerate` 额外要求有限、速度域 `[0.25,4]`、`speed > 1.0` 且非 1×；`checked_timeline_offset_for_source`/`checked_source_offset_for_timeline` 先拒绝非有限/越界/负偏移再应用同一谓词；构建器/校验器均复用 `source_range_mapped_raw_bounds`/`source_range_mapping_degenerate`/`frame_ranges_overlap`/`source_range_touches_clip_boundary`/`nondegenerate_solo_speed_degenerate_possible`。未发现并行阈值或构建器-校验器接受集合差异。第 1–5 轮旧探针原始文件仍因复核环境重启被清理，未能原样重跑；其对应行为由作者 21 个 `speech_index_build` 测试覆盖并全绿（本报告如实保留该证据缺口）。

## 核对过的变更和未跟踪文件

- 本轮仅修改 `src/application/speech/index.rs`（+7 行，4682→4689 行：抽出 `speed_is_treated_as_one`，统一映射/回转/速度可行性与组合检查中的 1× 判断，并补有限/域/`>1` 条件）与 `tests/speech_index_build.rs`（+124 行，4294→4418 行：新增 `speed_threshold_f32_boundaries_share_exact_predicate_with_builder`、矩阵参考谓词同源化、矩阵扩至 12 组几何含精确阈值，共 21 个用例）；`src/application/speech.rs` 与第 7 轮相同；未改 `src/transcribe*`、`src/project.rs`、`src/api.rs` 及既有测试。既有相关测试哈希与主工作区/前轮一致（`speech_application` `464ea50…8d19f`、`speech_edit_ir` `851c4eb…63e4d`、`speech_compile` `d64b6f0…47ba4`、`speech_project_restore` `db97535…fdb9`、`speech_api` `c54d23f…c2694`、`transcribe_cache` `ae0ee7f…2d6f2`）；`git diff --check` 退出码 0；`speech_index_build` 原 20 用例保留新增 1 个共 21 个全跑，无跳过/过滤/放宽旧断言。
- 静态核对（速度/几何）：`project::Clip::duration`、`compile.rs` 与 C02 构建器/校验器对 1× 均使用 `(speed - 1.0).abs() < 1e-4`；`checked_round_f64_to_i64` 对 NaN/Inf/越界返回 None；`Nondegenerate solo Speed` 扫描句源范围所有整数帧 `[k,k+1)`，以共享 `mapped_timeline_offset_clamped` 验证夹取后 `left >= right`，与构建器词级长度 1 塌缩条件等价；原始映射退化、转场相交（左闭右开）、源边界触达、规范原因顺序/互斥、缺口消息模板/全量比对、词级边距/往返精确推导均同源；`validator` 对 `speed_can_generate_degenerate` 为假的任何 `SpeedBoundaryDegenerate` 拒绝，对非退化 solo 无塌缩区间拒绝；`raw_degenerate` 由共享 helper 唯一判定并要求含 Speed。未发现漏掉的合法构建路径、可伪造路径或新旧语义混用。

## 作者未提供的反例、原始输入、实际输出、复现率

探针副本 `/tmp/opencode/c02-review-rework8-probe`：
- 第 6/7 轮原探针重跑：`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework8 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe_round6 --test c02_probe_round7 -- --nocapture`，退出码 **0**，**2 通过 / 0 失败 / 0 忽略**；输出 `OK-R6-SPEED-BELOW-ONE rejected: corrupt_record reason=document_sentence_reason_semantically_invalid`、`R7-BASELINE speed=1.0001 source=[4999,5000) timeline=[4998,4999) reasons=[MissingWordTiming, SpeedBoundaryDegenerate]`、`R7-THRESHOLD registered builder output ok`。
- 新独立边界探针 `tests/c02_probe_round8.rs`（作者未写；包含作者未写的精确阈值非退化 solo 塌缩正例与阈值无塌缩伪造反例）：命令 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework8 CARGO_BUILD_JOBS=3 cargo test --locked --test c02_probe_round8 -- --nocapture`，两次完整运行均退出码 **0**、**2 通过 / 0 失败 / 0 忽略**：
  1. `probe_threshold_nondegenerate_solo_collapse_positive`：5001 帧素材、片段源 `[0,5000)`/时间线 `[0,4999)`、`speed=1.0_f32+1e-4_f32`、转写段 `[4998,5000)` 含词 `[4999,5000)`；构建器输出 `source_range=[4998,5000)`、`timeline_range=[4998,4999)`、`reasons=[SpeedBoundaryDegenerate]`、1 条缺口（原始区间偏移 4998..5000 映射 4998..4999 非退化，但词 `[4999,5000)` 夹取后塌缩为同一时间线帧），`register_built_speech_index` 成功；输出 `R8-SOLO register ok=true`。说明精确阈值下非退化 solo 塌缩正例不再被误拒。
  2. `probe_threshold_no_collapse_solo_speed_forged_rejected`：同阈值速度片段，转写段 `[10,20)` 无词（基线 `MissingWordTiming`，源/时间线 `[10,20)`，该区间不存在相邻偏移塌缩）；将句与缺口改为单独 `SpeedBoundaryDegenerate` 并重算文稿校验和，`load_speech_index_document` 实际输出 `OK-R8-NOCOLLAPSE rejected: corrupt_record reason=document_sentence_reason_semantically_invalid`，断言拒绝通过。说明 `nondegenerate_solo_speed_degenerate_possible` 不会对无塌缩区间过度接受。
  - 本轮未构造出能推翻候选的新失败反例；上述两个未写边界用例均按预期通过。第 1–5 轮旧探针未能原样重跑（源码已清理），作者 21 个 `speech_index_build` 测试覆盖对应行为并全绿。

### 第 8 轮问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 无未解决阻断/高/普通问题 | — | 第 6/7 轮原探针 2/2、本轮独立新边界探针 2/2、作者 `speech_index_build` 21 用例、卡片其余 6 目标、`inspect_application` 全绿；本轮未发现新失败反例 | — | — | — |
| 观察（已知旧 schema1 单文件限制） | `src/application/speech/index.rs::validate_binding_self` schema1 无摘要分支、`load_speech_index`；`validate_new_registration_binding` 新写拒绝 | 第 6 轮前旧探针行为由作者测试/前轮记录覆盖：schema1 无摘要既有记录篡改 timing 并重算索引校验和时 `load_speech_index` 单文件接受，文稿载入/分页/提交以 `document_geometry_identity_mismatch` 拒绝且零提交；新写 schema1/空摘要/未知 schema 均拒绝零写 | 旧 schema1 无 `timeline_digest` 无法在索引单文件层校验 timing，作者已明确交接不得仅凭 `load_speech_index` 的 timing；新写入只接受 schema2；旧 schema1 缺文稿需重建 schema2 | 保持交接限制；C03/C05/C06 必须走 `load_speech_index_document`/新鲜度/提交闭环交叉校验或重建 schema2；如需更强可在旧 schema1 读取时强制同载文稿校验 | C03/C05/C06 接入回归；旧 schema1 正反例探针；卡片验证命令 |
| 观察（原因语义固有可观测性限制） | `src/application/speech/index.rs::validate_degraded_sentence_reason_semantics`；作者报告残留 2 | 文档层已限制 `MissingWordTiming`/`InvalidWordTiming` 互斥与组合/转场/跨切/速度合法集合，但无法仅凭文稿/几何区分二者单独互换后重算校验和；作者已在第 5–8 轮交接披露 | 下游若把这两类句级降级原因作为彼此可替代的强事实会被误导；不影响词 ID、安全标记、删剪几何与规范化缺口校验 | 保持限制，必要时将原始段事实/原因摘要纳入受绑定保护或重放时重读可信缓存；下游按词安全标记/几何与规范化缺口使用 | 下游涉及降级原因展示/风险报告的回归 |
| 观察（未测/残留） | 作者报告第 8 轮残留 1–8：真实模型/人声、旧 schema1 timing、`shots`/`cover_speech`、纯停顿安全窗、配置闭包限制、侧车跨文件原子性、旧无绑定快照、Windows/macOS/故障注入、第 1–5 轮旧探针源码丢失 | 阅读/运行：本机仍无真实模型/命令/素材；全部 C02/复核探针为 tempdir 合成；侧车预检覆盖验证/冲突/损坏失败零写，索引写后文稿写失败仍可能留中间态且重复注册 schema2 可修复，未做磁盘满/只读/断电注入；第 1–5 轮旧探针源码被 `/tmp/opencode` 重启清理 | 与作者披露一致；Linux 合成验证通过不能外推真实听感/模型/跨平台/故障恢复；旧探针原始文件不可复现，当前以作者 21 测试和本报告第 6/7/8 轮探针为可复验依据 | 保留作者限制；真实环境按 VERIFY S01/S02 与各下游卡片补测；旧 schema1 重建与侧车故障注入按集成前安排；如保留旧探针档案，后续请放入稳定 non-/tmp 位置或随测试落盘 | 各下游卡片验证集与真实环境记录 |

- 未测/环境缺项：本机无 `faster-whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令、无本地模型/授权真实中文人声；C02 与全部探针使用合成素材/模型占位/可信缓存，不启动真实模型或 FFmpeg；未跑 Windows/macOS、磁盘满/只读/断电故障注入；未跑全仓 `cargo test`（仅卡片指定集合、`inspect_application`、第 6/7/8 轮探针）。第 1–5 轮旧探针源码/日志已在先前环境重启时被清理，本轮未原样重跑，未伪造其结果。

## 独立运行命令、计数和环境缺项（第 8 轮）

环境：Linux x86_64 uid 1000，`cargo 1.100.1` / `rustc 1.100.1`，`ffmpeg n9.1`，Python 3.14.10；`faster_whisper`/`whisper` 模块与 `whisper-cli`/`whisper`/`faster-whisper` 命令均不存在。所有命令在隔离副本/复核探针副本执行，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C02-review-rework8`、`CARGO_BUILD_JOBS=3`。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cargo check --locked --tests` | 0 | 编译通过，**0 warning**；无测试执行计数 | `/tmp/opencode/c02-review8-check.log` |
| `cargo test --locked --no-fail-fast --test speech_index_build --test speech_application --test speech_edit_ir --test speech_compile --test speech_project_restore --test speech_api --test transcribe_cache` | 0 | 合计 **119 通过 / 0 失败 / 0 忽略 / 0 filtered / 0 measured**：`speech_index_build` 21、`speech_application` 18、`speech_edit_ir` 17、`speech_compile` 25、`speech_project_restore` 19、`speech_api` 8、`transcribe_cache` 11；7 个目标全部实际运行 | `/tmp/opencode/c02-review8-card.log` |
| `cargo test --locked --no-fail-fast --test inspect_application`（相关回归） | 0 | **4 通过 / 0 失败 / 0 忽略** | `/tmp/opencode/c02-review8-related.log` |
| `git diff --check`（C02-review 副本） | 0 | 无空白错误 | 本报告命令输出 |
| 第 6/7 轮原探针 `cargo test --locked --test c02_probe_round6 --test c02_probe_round7 -- --nocapture`（`/tmp/opencode/c02-review-rework8-probe`） | 0 | **2 通过 / 0 失败 / 0 忽略**（0.5× solo Speed 拒绝；精确阈值构建器输出注册通过） | `/tmp/opencode/c02-review8-probe-old.log` |
| 新独立边界探针 `cargo test --locked --test c02_probe_round8 -- --nocapture`（运行 2 次） | 0 | 每次 **2 通过 / 0 失败 / 0 忽略 / 0 filtered**（阈值非退化 solo 塌缩正例注册成功；阈值无塌缩伪造 solo Speed 拒绝） | `/tmp/opencode/c02-review8-probe-new.log`、`/tmp/opencode/c02-review8-probe-new-run2.log` |
| 第 1–5 轮旧探针 | — | 源码/日志已在先前复核环境重启被清理，未原样重跑；对应行为由作者 21 个 `speech_index_build` 用例覆盖并通过 | 本报告限制说明；作者测试日志 |
| 作者产物核对 | — | 隔离副本/作者副本/文件副本/补丁 sha256 与报告一致；既有测试未改断言、无过滤/跳过；原 20 用例保留+新 1 用例共 21 个全跑 | `/home/k0/Code/.cutline-alpha-artifacts/C02/`、本报告变更核对 |

## 是否允许下游接手，以及明确限制（第 8 轮）

- **允许在下列明确限制下将本候选作为已验收实现交接下游（结论“通过”，仅限 Linux 本机合成输入已实测范围）**。第 7 轮问题已修复且第 1–8 轮验收行为（第 1–5 轮探针源码缺失部分由作者 21 个 `speech_index_build` 测试覆盖）均通过；合并时只应用三文件补丁到最新集成副本并重跑最小复验集，勿用隔离副本整目录覆盖主工作区（主工作区可能已有其他卡后续变更）。下游仍需按各自卡片完成集成与真实环境验收，不能把本机合成结果扩大为真实模型/听感/跨平台/故障注入通过。
- 最小复验集合（合并/修复后）：卡片验证命令（`speech_index_build` 21+ 用例全绿）、`cargo check --locked --tests`、`inspect_application`、第 6/7 轮原探针（`c02_probe_round6` + `c02_probe_round7`）、第 8 轮独立边界探针（`c02_probe_round8`）及下游 C03/C04/C05/C06 各自卡片验证集。若后续能恢复第 1–5 轮旧探针源码，建议补跑 11 项；当前以作者 21 个测试覆盖对应行为。
- 下游限制与接口要点：
  - C03：使用 `SpeechIndexDocument` 已裁剪配对的源/时间线范围；降级句无词 ID；旧无绑定快照与新绑定快照都必须在唯一提交临界区按当前保护状态重验；不得仅凭句级降级原因推断保护范围，须按词安全标记/几何与当前项目状态；旧 schema1 绑定只能经文稿/新鲜度/提交闭环交叉校验，不能单信 `load_speech_index` timing。
  - C04：可删词必须经 `speech_index_safe_word_windows`/`speech_index_safe_window_for_word_range` 及绑定提交 `unsafe_word_window` 过滤；缺口集合由规范化句/词原因确定性推导校验，可依赖 `SpeechIndexDocument.gaps`/分页页缺口与 `total_gaps`；祖先 `RemoveWords` 含词缺口恒 `breath_available=false`/`GapContainsRemovedWords`，纯停顿需 C04 独立保存父子/两侧源边界/无词安全区间后接 `compute_restore_safe_range`；`shots`/`cover_speech` 仍未支持。
  - C05：分页顶层 `binding_fingerprint`、全量文稿用 `SpeechIndexDocument`；语言兼容按 C01 语义，`_with_config` 显式传当前语言；新写仅 schema2，旧 schema1 仅读取/历史重放；`MissingWordTiming`/`InvalidWordTiming` 精确区分仍受限制，不得把降级理由当作强事实；真实模型/听感未测，不得宣称已验收。
  - C06：保持 `build`→`register_built`→`load/page`→`submit` 与同号重放；新写仅接受 schema2+有效 64 位小写摘要并拒绝 `new_registration_requires_schema2`/`new_registration_missing_timeline_digest`；透出 `document_clip_language_mismatch`、`document_gap_set_mismatch`、`document_sentence_reason_set_invalid`、`document_sentence_reason_semantically_invalid`、`binding_timeline_digest_mismatch`、`unsupported_binding_schema`、`missing_document`、`StaleSnapshot`、`InvalidTiming/unsafe_word_window` 等 `context.reason`，失败零副作用。
