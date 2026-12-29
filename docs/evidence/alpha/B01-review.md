# B01　独立复核　第 1 轮

- 复核人及被复核候选身份　独立复核人（未参与 B01 实现）。被复核副本 `/home/k0/Code/.cutline-alpha-work/B01-review`，HEAD `58c3086`（`58c30868bca8336e0c599a65f6c88a4d0aec1001`）；快照含基线未提交修改 15 个文件、未跟踪文件 82 个，其中相对主工作区可归到 B01 的文件仅为：`M src/application/mod.rs`、`M src/agent.rs`、`M src/session/mod.rs`、新增 `src/application/edit.rs`（2114 行，0644）、新增 `tests/edit_application.rs`（875 行，0644）。核对时的主工作区 `/home/k0/Code/cutline` 尚未包含这 5 个 B01 差异（主工作区自身的另外几项差异属于其他任务）。候选文件 SHA-256：`src/application/mod.rs cb47c4e5…`、`src/agent.rs c8426f99…`、`src/session/mod.rs 490f5b06…`、`src/application/edit.rs 11ddc0e5…`、`tests/edit_application.rs 8e325fd4…`。作者报告补丁 `/home/k0/Code/.cutline-alpha-artifacts/B01/B01.patch` SHA-256 为 `e0ec02f3d26dd10687da11bf7a3f3bb6b5f4b700b8d354f9d45d17ab1501a8fd`，与作者报告一致。只读复核：未修改被复核副本、主工作区产品或测试文件；仅新增本报告。
- 结论　**返工**。主事务顺序、单次 T07 提交、锁顺序、预览分离、Pi 旧入口及既有回归基本成立，但发现 1 个确定的内容规范化幂等缺陷（同义请求被误判 `request_conflict`）和 1 个确定的重放写锁依赖缺陷（已有提交在写锁被占用时返回 `workspace_busy` 而非原 UUID）；另有 2 项观察项。至少前两项需最小修复并复验后再验收。

## 独立推导的预期、与原卡的差异

1. **正常请求预期**　`project_task(action="apply_edit")` 收紧后（B03 接线）必须带真实 `project_id`、稳定 `request_id`、显式固定 `expected_revision`（空时间线仅 JSON `null`）。同一项目、同一请求号、同一固定父版、同一规范化内容重放时，先查共享 T07 账本，返回原 UUID、`replayed=true`，不新增版本、Turn、转写、预览渲染，不把当前游标拨回历史版本（撤销回 v1 或当前在 v3 时均保持当前游标）。显式父版别名（如 `v1`、完整 UUID）归一到父 UUID；默认值、可选字段、展示选项（`proof`/`compact`）不得改变规范化内容。
2. **失败请求预期**　同号异父版、异内容或跨操作类型必须 `request_conflict`；新号旧父版、占用时间线传 `null` 必须 `parent_conflict`；错 `project_id` 为 `project_mismatch`；缺失/空串/伪 `null`/`none`/`empty`/`current`/`latest` 及大小写、空白变体和非法请求号均为 `invalid_request`；上述及提交前规划失败（无变化、越界、缺素材等）均零写入：不改 `project.json`、不新增 Turn、不写账本记录。不同号基于同一父版并发最多一次成功，失败方应为 `parent_conflict` 或可解释 `workspace_busy`。
3. **事务与兼容预期**　新路径只允许：解析/无锁快照 → 只读共享账本预检 → 仅持不可变快照异步准备 → 唯一 `session::commit_revision`（目录锁 → writer 锁，在同步 build 闭包内再次核对项目身份、父版、计划依赖与引用）→ 落盘后独立预览。不得外层先 `Workspace::acquire()` 再进提交，不得调用旧 `Workspace::publish` 二次建版，不得另写第二套账本；提交落盘后预览失败必须保留版本并返回可 `lookup`/同号重放的 `commit` 凭据；T29 记录修复语义、无号旧脚本显式父版、Pi 旧 `use_tool("apply_edit")` 的 `compact` 默认、短 ID、高级操作、字幕、警告、核验帧、无变化拒绝、内部令牌均保持旧行为。
4. **与原卡的差异/实现选择**
   - 本卡仅交付应用层与共享账本抽取，未改 `src/mcp/tools.rs`；A01 的 MCP 固定号红测仍应为 7 红 1 绿，B03 接入属直接下游，不单独判 B01 失败，但 B01 报告已如实声明。
   - 新业务码 `preview_failed`、`edit_dependency_changed` 为本卡定义，需 B03 显式映射，不能丢失 `error.commit`。
   - 无 `request_id` 的旧脚本路径仍会用随机 `internal-edit-<uuid>` 在共享 T07 账本写记录，只提供父版冲突保护；这仍是一套 T07 账本，不是第二套账本，但会使旧脚本调用也增长 `commits.json`，属于可接受的实现选择，需下游知晓。
   - 作者报告声称“顶层缺省/空操作数、可选 null 字段做确定性归一”，但实现未覆盖 `captions:null`/`overlays:null` 与 `Move.after_clip_id:null`（见问题 1）；作者报告未说明已提交请求重放仍要求 writer 锁（见问题 2）。

## 核对过的变更和未跟踪文件

- 核对 `git diff --stat`、`git diff --summary`、`git diff --check`（退出 0）及未跟踪文件清单：未发现可执行位变更或空白错误；`tests/edit_application.rs` 无 `#[ignore]`/过滤跳过，7 个测试均为真实 `#[tokio::test]`。
- 核对 B01 范围：`src/application/edit.rs` 为新增的共用解析/高级操作/字幕/质量警告/核验帧/渲染结果与 `submit_edit*`/`lookup_edit_commit`；`src/agent.rs` 删除旧内嵌副本改为复用，Pi 旧流程仍走 `plan_base` → `render` → `Workspace::publish`；`src/session/mod.rs` 抽出 `load_commit_state`/`check_existing_request` 供 `commit_revision`、`preflight_commit`、`lookup_commit` 共用，未发现第二套账本或 Journal 规则改写；`src/application/mod.rs` 仅导出 `edit`。
- 对照原 `session::commit_revision`（`git show HEAD:src/session/mod.rs`）：日志恢复、pending journal 与 index 对账、重放修复顺序、错误分支未变；`speech_application` 18 项与 `session_commit` 10 项通过支持这一结论。
- 核对 A01 对照：候选副本不含 `tests/mcp_edit_retry.rs`；A01 原测 SHA-256 `227ee162ede1c42a3a67db77b8f1f90f653930f513a01c9d593a5d09c2f058fc`。在临时副本只读复制该文件运行，真实结果 1 通过 / 7 失败 / 0 忽略，7 项失败均为当前 MCP 基线预期的 `-32602: apply_edit.input 包含未知字段: project_id`（以及 `current` 分支 `50→45→40` 复现），与 A01 报告和 B01 报告“B03 待接”一致；B01 未改 A01 断言。
- 核对现有测试未被 B01 改动或放宽：新增 `tests/edit_application.rs` 使用真实 `Store`/`Workspace`/ffmpeg 合成片与缓存转写；复核运行全部原断言通过。

## 作者未提供的反例、原始输入、实际输出与复现率

以下反例均在 `/tmp/opencode/B01-review-probe`（从候选副本复制出的隔离副本）新增临时测试 `tests/edit_application_probe.rs` 实际运行；未修改候选副本及主工作区。探针文件中共 5 项测试：首轮 4 失败 / 1 通过（退出 101）；`Move` 反例首轮因单片段移动无变化被 `invalid_edit`，改为两片段夹具后单项复跑 1 失败（退出 101）；所有缺陷反例均 1/1 复现。日志：`/tmp/opencode/B01-review-probe.log`、`/tmp/opencode/B01-review-probe-move.log`、`/tmp/opencode/B01-review-A01.log`。

1. **内容规范化误冲突（反例 A/B/C，作者未写）**　夹具：`Fixture::new` 建 25fps 一个 25 帧素材 `a1`，`seed-v1` 提交 v1（`expected_revision:null`，append `a1[0,25)`）。探针 A 首次请求（`render_preview=false`）：
   ```json
   {"project_id":"<真实UUID>","request_id":"caption-null","expected_revision":"v1",
    "operations":[{"op":"remove_range","start_frame":5,"end_frame":10}],
    "captions":null,"proof":"none","compact":true}
   ```
   首次成功得到 v2（同 UUID 记录在账本）；随后发送语义相同但省略 `captions` 的同号请求。期望：`replayed=true` 且返回同一 v2 UUID，`project.json` 字节不变。实际：`Err(EditApplicationError { code:"request_conflict", message:"request_id「caption-null」已用于不同的请求内容或父版本" })`，`project.json` 字节未变；复现率 1/1。探针 B 用 `overlays:null` 与省略 `overlays`，同样 1/1 得 `request_conflict`。探针 C 用两片段 v1（append `[0,10)`+`[10,20)`）提交 `move c2 after_clip_id:null`，再重放省略 `after_clip_id` 的 `move c2`，同样 1/1 得 `request_conflict`。原因在 `normalize`/`canonical_edit_content`：顶层空值跳过条件明确排除 `overlays`/`captions`，而 `normalize_operation` 的 `_` 分支未把 `Move.after_clip_id` 的显式 null 归一为缺省。
2. **已提交请求重放仍受 writer 锁阻塞（反例 D，作者未写）**　夹具同上；提交 `request_id:"replay-busy"` 的 v1→v2（`render_preview=false`）成功，得到 v2 UUID；用 `let guard = fixture.workspace.acquire().expect("hold writer");` 模拟其他活动写入持有 writer，然后原样重发同一请求。期望：返回已提交原 v2 UUID 与 `replayed=true`（只读 replay 不应依赖无关写入），或至少不误报成需要新提交的忙碌。实际：`Err { code:"workspace_busy", retryable:true, message:"当前项目的写入锁正被其他写入占用" }`；释放 guard 后可重放。复现率 1/1（零写入，无新版本）。
3. **独立正向探针（反例对照）**　同一隔离副本 `probe_high_level_ops_new_path_replay`：预置缓存转写后以新路径 `keep_segments` 基于 v1 提交 v2，再同号重放；1/1 通过，`replayed=true`、同一 v2 UUID，说明高级操作展开与重放主路径本身可用（但作者 `edit_application` 未单测新路径高级操作）。

## 问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 高 | `src/application/edit.rs::canonical_edit_content`（`normalized.is_null()` 分支）与 `normalize_operation`（`_ => {}` 的 `Move`/`after_clip_id`） | 见反例 A/B/C：先以 `captions:null`、`overlays:null` 或 `move.after_clip_id:null` 提交并记录 UUID，再发送省略对应可选字段的同号同父请求；均为 1/1 复现 `request_conflict` | 语义相同的重试（常见于客户端序列化省略/输出 null）被永久拒绝为 `request_conflict`，无法取回已提交 UUID，违反 K1 规范化与幂等重放入口；不重复写入，但迫使客户端误判失败/需要人工排查 | 在 canonical payload 中把 `captions:null`/`overlays:null` 视为缺省（保留 `[]` 与缺省不同，因空数组具有清空语义）；将 `Move.after_clip_id` 的 null（并按需约定空串/`"null"` 归一）归一为缺省；补同义重放与 `[]` 语义差异测试 | `edit_application`、新增规范化单测、`session_commit`、`speech_application`、`project_task_mcp`/`mcp_stdio` |
| 普通 | `src/application/edit.rs::submit_edit_with_options` 的 `CommitPrecheck::Replayed` 分支（1724–1735 行）再次调用 `session::commit_revision` | 反例 D：提交固定号成功 → `workspace.acquire()` 持有 writer → 原样重放同一请求；1/1 返回 `workspace_busy` | 已提交请求的重放在有任意并发写入时失败，不能“先取回已记录结果”；虽然可重试且零写入，但削弱跨入口/并发下的幂等可用性，B03 可能把已成功提交展示为忙碌失败 | 预检已判定 `Replayed` 时直接返回账本结果与当前预览状态；若需修复 pending journal/index，放在目录锁内的只读/最佳努力修复，或仅在 `writer_busy` 时降级返回原提交而不报错；保留落盘后账本修复测试 | `edit_application`（含 repair 与新增 busy replay 用例）、`session_commit`、并发同父测试 |
| 观察 | `src/application/edit.rs::submit_edit_with_options`（解析用 `parse_snapshot`，准备用第二次 `workspace.snapshot()`；1770–1797 行） | 静态检查：预检释放目录锁后、第二次快照前若有并发提交把当前游标从固定父版前移，准备快照的 `plan_base` 会以 `expected == current` 失败并映射为 `invalid_edit`，而非 `parent_conflict`；本轮未稳定实跑命中（0 次） | 极小竞态窗口下失败错误码不符合 R02.4“失败方收到冲突或可解释忙碌”；零写入，无重复版本风险 | 在取得准备快照后显式比较 `snapshot.current` 与请求固定父版，不等时先映射 `parent_conflict`；或将解析/准备统一使用同一不可变快照并检查身份/父版变化 | `edit_application` 并发测试、`session_commit`、新增可注入竞态的用例（如可实现） |
| 观察 | `src/application/edit.rs` 的 `impl From<&EditApplicationError> for crate::application::ApplicationError`（212–229 行） | 代码检查：`storage` 与 `edit_dependency_changed` 不在匹配表，会落到 `"internal"` | 若 B03 或其他调用方误用该 `From` 转换，会丢失稳定业务码；不影响当前直接读取 `EditApplicationError.code` 的接口，故非阻断 | 补齐 `storage`/`edit_dependency_changed` 映射，或明确只允许直接读取本错误结构并在模块文档标注；补错误映射测试 | `cargo check --locked --tests`、`edit_application` |

## 独立运行命令、计数和环境缺项

环境：Linux CachyOS x86_64（内核 7.4.0），`cargo 1.100.1`、`rustc 1.100.1`、`ffmpeg/ffprobe n9.1`、`node v26.15.0`；`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B01-review`、`CARGO_BUILD_JOBS=3`；已 `unset CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_URL CUTLINE_PORT OPENAI_API_KEY CUTLINE_DATA`。无缺失的 Rust 测试依赖或合成媒体依赖。

| 实际命令或手工步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cd /home/k0/Code/.cutline-alpha-work/B01-review && CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B01-review CARGO_BUILD_JOBS=3 cargo test --locked --no-fail-fast --test edit_application --test session_commit --test speech_application --test internal_tool_auth --test version_preview_lifecycle` | 0 | 合计 46 / 0 / 0 / 0（edit_application 7、session_commit 10、speech_application 18、internal_tool_auth 1、version_preview_lifecycle 10） | `/tmp/opencode/B01-review-validation.log`；与作者 `validation.log` 计数一致 |
| `... cargo check --locked --tests` | 0 | 编译检查通过，0 warning | `/tmp/opencode/B01-review-check.log` |
| `... cargo test --locked --no-fail-fast --test preview_tasks --test mcp_stdio --test project_task_mcp --test host_integrations` | 0 | 合计 41 / 0 / 0 / 0（preview_tasks 14、mcp_stdio 22、project_task_mcp 1、host_integrations 4） | `/tmp/opencode/B01-review-regression.log`；比作者多跑 `host_integrations` |
| 隔离副本探针 `cargo test --locked --no-fail-fast --test edit_application_probe -- --nocapture`（先全组，后单跑 Move 用例） | 101（首轮 4 失败/1 通过）；Move 单项复跑 101（1 失败） | 失败 4 / 通过 1（首轮）；缺陷反例均 1/1 复现 | `/tmp/opencode/B01-review-probe.log`、`/tmp/opencode/B01-review-probe-move.log` |
| 隔离副本只读复制 A01 红测 `cargo test --locked --no-fail-fast --test mcp_edit_retry` | 101 | 1 通过 / 7 失败 / 0 忽略 | `/tmp/opencode/B01-review-A01.log`；预期红测，MCP 接线归 B03 |
| `git diff --check`（候选副本） | 0 | 无空白错误 | 终端输出 `DIFF_CHECK_EXIT=0` |

未测/缺项：未跑前端构建与浏览器用例（B01 无前端改动）；未做真实 stdio MCP 新入口（A01 7 项红仍待 B03）、桌面/CLI 跨进程共享 Store、Windows/macOS、真实中文素材/模型、FCP 真机、真实宿主；这些不对 B01 本轮结论形成环境阻断，但不能写成已通过。

## 是否允许下游接手及限制

- **不允许 B03 在当前候选上正式解锁实施/验收**（与 README“卡片未验收不解锁依赖卡”一致）。B01 需先修复问题 1（内容规范化）与问题 2（重放不依赖无关 writer），补测 `captions:null`/`overlays:null`/`Move.after_clip_id:null` 同义重放、空数组语义保持及 writer 占用时重放返回原 UUID，并按上表复验集合重跑。
- 修复并复核通过后，B03 可按下述限制接手：只调用 `application::edit::submit_edit*` 并读取 `EditCommitCredential`/`EditApplicationError` 的稳定 `code`；必须先去掉 `run_tool_action` 对 `apply_edit` 的外层 `Workspace::acquire()`/预建 Turn，不得把返回版本再交旧 `agent::render`/`Workspace::publish`；必须同时映射 `preview_failed`/`edit_dependency_changed` 并保留 `error.commit`，同步/异步 job 信封都带上 `commit`；不得放宽 A01 的重复剪辑/游标约束。B02 不依赖 B01 验收，但若复用本卡预览凭据字段，需注意 `render_preview=false` 的 `saved` 仅由兼容读回产生、异步 worker 与悬挂恢复仍未在本卡实现。
- 当前候选的锁顺序、单次 T07 提交、T29 记录修复、Pi 旧入口与回归结果可作为下游预读材料，但不得当作 B01 已验收基线冻结。

---

# B01　独立复核　第 2 轮

- 复核人及被复核候选身份　第 2 轮独立复核。已读主工作区更新后的 `docs/evidence/alpha/B01.md`（第 1 轮保留，末尾追加第 2 轮），同步核对 `/home/k0/Code/.cutline-alpha-work/B01-review` 最新 5 个候选文件：`src/application/mod.rs` SHA-256 `cb47c4e5…`（未变）、`src/agent.rs` `c8426f99…`（未变）、`src/session/mod.rs` `8b3cd5d9…`、`src/application/edit.rs` `a8914e74…`、`tests/edit_application.rs` `93a12d5a…`；其中 `edit.rs` 2204 行、`tests/edit_application.rs` 1477 行，`tests/edit_application.rs` 无 `#[ignore]`，旧 7 项断言只保留未放宽（对照作者 `round1/tests/edit_application.rs` 仅新增 import 与测试函数）。候选补丁 `B01.patch` SHA-256 `5bc73cee9dfe9e13075430cf0fe4659206fb843cb8ff3f74e1adae52c20231e6`，`rework.patch` `44163703990dad7e6f400a92dfea59d7cbef36c1ae7446fd75dfe1a271a36b32`，与报告一致。主工作区只追加本复核报告，未改产品/测试，未提交。
- 结论　**返工**。第 1 轮两项必修问题（高：可选 null 同义重放误冲突；普通：持 writer 时重放返回 `workspace_busy`）均已真实修复，预检修复安全性、损坏账本保留、错误映射与竞态归类经代码审查和实跑未见回归；但按本轮要求检查“所有可选/嵌套字段规范化”时，发现 2 个仍可稳定复现的同义重放误冲突（`SetClip` 的 `clear_transition:true` 与冗余 `transition_in`；overlay 显式 UUID `id` 两侧空白）。均零写入、不改版本/游标，不是数据安全阻断，但属于 K1“全部改变结果的字段/明确归一”的确定性遗漏，需最小修复并复验后再验收。

## 独立推导的预期与差异

1. 第 2 轮候选应同时满足：第 1 轮应用层事务、单次 T07 提交、锁顺序、预览分离、旧入口兼容预期不变；`captions:null`、`overlays:null`、`Move.after_clip_id:null` 与省略字段同义重放返回原 UUID/`replayed=true`；非 null 的 `captions:[]`/`overlays:[]` 保留清空语义（与省略仍为 `request_conflict`）；`operations` 等数组顺序仍影响内容；真正异值/异父版/跨操作仍冲突零写入；JSON 对象键序/空白无关；T29/T07 键序规则不被破坏。
2. 已提交同号精确重放应可在持有无关 `Workspace::acquire()` 时从共享账本返回原 UUID/`replayed=true`，不渲染、不建 Turn；只允许共享 `load_commit_state`/`check_existing_request`，不能另起账本；预检修复只能在目录锁内写 journal/index，必须发生在完整校验之后：损坏账本当 `CorruptLedger` 原字节保留，同号异内容 `RequestConflict` 零写入，不写 `project.json`/版本、不取 writer；首次提交仍只能经 `commit_revision`（目录锁→writer→同步 build 闭包权威复验），不得绕过；并发首提仍最多成功一次。
3. 预检与准备快照间游标变化应显式归为 `parent_conflict` 而非 `invalid_edit`；`From<&EditApplicationError> for ApplicationError` 应保留全部稳定业务码；观察项修复不得引入新回归。
4. 独立推导发现的实际差异：规范化仍未覆盖“被显式覆盖而结果无效”的嵌套字段 `SetClip.transition_in`（`clear_transition:true` 时 `plan_base` 直接忽略它），以及 `OverlayInput.id` 的解析前 trim（`into_overlay` 会 trim 后解析 UUID）。因此两类同义请求仍误报 `request_conflict`。作者第 2 轮报告称已覆盖可选/嵌套字段，但未覆盖这两个语义路径。

## 核对过的变更和未跟踪文件

- 核对 `git diff --check`（退出 0）、候选快照文件列表与第 2 轮补丁/文件副本：B01 范围仍仅 `src/application/mod.rs`、`src/application/edit.rs`、`src/agent.rs`、`src/session/mod.rs`、`tests/edit_application.rs`；`application/mod.rs` 与 `agent.rs` 第 2 轮未改；未改 `src/mcp/tools.rs`、A01 测试或既有其它测试断言。
- `src/session/mod.rs`：`preflight_commit` 与 `commit_revision` 共用 `load_commit_state`/`check_existing_request`；精确重放时仅在目录锁内最佳努力写 journal/index（`state.index.get` 存在则写 journal committed，`index_changed` 时写 index），不碰 `project.json`、不取 writer、不调用 build 闭包；新请求仍走原 `commit_revision`，其目录锁→writer→build 权威校验代码与第 1 轮一致。未发现第二套账本或锁序回归。
- `src/application/edit.rs`：`canonical_edit_content` 顶层所有 null 省略且非 null 空数组保留；`normalize_operation` 递归前先丢 null、补齐 append/insert 默认值、规范 Move 目标为缺省、SetClip 去 null/去 `clear_transition:false`；角色别名映射与 `Role::parse` 完全一致；`mix` 内 0/0.0/false/空 cues 归一与 `MixInput::into_mix` 语义一致；`caption_ops patch` 的 `clear_highlight:true` 与 `highlight:""` 归一与 `apply_caption_ops` 一致；`captions`/`overlays` 非 null 空数组仍保持清空语义。未发现过度归一导致不同编辑意图被合并：`SetClip`/`overlay patch`/`caption patch`/`cue patch` 的可选字段缺省仍表示“不修改”，未被填入默认值；顶层 `source_gain_db:0` 与 `duck_music:false` 仍与省略区分（正确覆盖语义）。但发现两处遗漏，见问题表。
- `submit_edit_with_options`：`CommitPrecheck::Replayed` 分支直接读取账本结果与预览状态，不再二次调用 `commit_revision`；准备快照后新增 `snapshot.id` 与 `snapshot.current != parsed.parent` 检查，后者返回 `parent_conflict` 带 expected/current 细节；首次提交闭包内的项目身份/父版/计划依赖/引用/版本号复验保留。
- `EditApplicationError` → `ApplicationError` 已补 `edit_dependency_changed`、`storage`；测试覆盖全部 11 个稳定码与未知码 `internal`。
- A01 对照：候选副本仍未包含 `tests/mcp_edit_retry.rs`，A01 原文件 SHA-256 `227ee162…` 未变；独立复制到隔离副本重跑仍 1 通过 / 7 失败，失败仍为 MCP 基线 `-32602: apply_edit.input 包含未知字段: project_id` 及 `current` 50→45→40 缺口，A01 断言未改。

## 作者未提供的第 2 轮新反例、原始输入、实际输出与复现率

以下在 `/tmp/opencode/B01-review-r2-probe`（候选副本的隔离副本）新增 `tests/edit_application_probe_r2.rs` 实际运行；未改候选与主工作区。首轮复核的 `tests/edit_application_probe.rs` 原 5 项先重跑确认 **5 通过 / 0 失败**（原 probe A/B/C/D 与高级操作正向均转绿）；第 2 轮新增 5 项为 **3 通过 / 2 失败**，退出 101。日志：`/tmp/opencode/B01-review-r2-probes.log`。

1. **SetClip `clear_transition:true` 忽略 `transition_in` 的同义重放（作者未提供，1/1 复现）**
   - 原始输入：25fps、25 帧素材 `a1`；seed v1 为 `append a1[0,25)` 且 `transition_in:{"kind":"fade","duration_frames":2}`。首次请求（`render_preview=false`）：
     ```json
     {"project_id":"<UUID>","request_id":"clear-transition","expected_revision":"v1",
      "operations":[{"op":"set_clip","clip_id":"c1","scale":1.1,
                     "clear_transition":true,"transition_in":{"kind":"fade","duration_frames":3}}],
      "proof":"none","compact":true}
     ```
     首次成功得到 v2（scale=1.1、transition 被清除）；重放同一请求但省略 `transition_in`（`op:set_clip, clip_id:c1, scale:1.1, clear_transition:true`）。`plan_base` 在 `clear_transition` 分支直接令 `next_trans=None`，忽略传入的 `transition_in`，两次编辑结果相同。期望 `replayed=true` 返回原 v2；实际 `EditApplicationError { code:"request_conflict", message:"request_id「clear-transition」已用于不同的请求内容或父版本" }`，零写入；复现率 1/1。
   - 原因：`normalize_operation` 的 `set_clip` 分支只删除 `clear_transition:false`，未在 `clear_transition:true` 时删除被覆盖的 `transition_in`（与作者已实现的 `CaptionOp Patch clear_highlight:true` 删除 `highlight` 不一致）。
2. **overlay 显式 UUID `id` 空白 trim 的同义重放（作者未提供，1/1 复现）**
   - 原始输入：seed v1；首次请求 `request_id:"overlay-id-space"`、`overlays:[{"id":"  <合法UUID>  ","source":{"kind":"asset","id":"a1"},"start_frame":0,"end_frame":5}]` + `remove_range[5,10)`；`into_overlay` 会 trim 后解析出该 UUID（已断言 revision 中 `overlay.id == <UUID>`）。重放同号同父请求把 `id` 改为 `"<合法UUID>"`（无空白）。期望 `replayed=true` 原 UUID；实际 `request_conflict`，零写入；复现率 1/1。
   - 原因：`normalize_overlay_input` 只判断空白 `id` 为空则删除，非空 `id` 未按 `into_overlay` 的 `trim()` 归一，也未按解析后的 UUID 形式归一；属于与作者“短别名按字面保留”不同的显式 UUID 字段解析前处理。
3. **第 2 轮新增正向/安全反例（3 通过）**　① 持 writer 时同号异内容返回 `request_conflict`，且 `project.json`、`commits.json`、全部 `commit-journal` 字节均不变（零写入）；② 持 writer 时把含目标请求号的 journal 文件写成 `{not-json`，重放返回 `corrupt_ledger`、无 `commit`，且损坏 journal、`commits.json`、`project.json` 字节全部原样保留；③ `captions:[]` 与省略字段冲突且 `operations` 数组换序冲突，`project.json`+`commits.json` 不变。另有作者测试覆盖损坏 index、writer 占用时并发双路重放、持 writer 预检修复 pending journal/index、错误码转换，均在本轮验证中通过。

## 第 2 轮问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通 | `src/application/edit.rs::normalize_operation` 的 `"set_clip"` 分支 | 见新反例 1：seed 带 fade transition 的 v1；提交 `set_clip c1 scale=1.1 clear_transition=true transition_in=fade3` 得 v2；同号重放省略 `transition_in`；1/1 返回 `request_conflict` | 包含被 `clear_transition:true` 明确覆盖的冗余 `transition_in` 时，同义重试无法取回已提交 UUID，K1“只含改变结果的字段/明确默认值归一”仍有遗漏；零写入、无重复版本 | `clear_transition` 为 true 时在 canonical 中移除 `transition_in`（与 `clear_highlight:true` 处理对齐）；补同义重放与 `clear_transition:false`/不同 transition 仍冲突用例 | `edit_application`（新增/更新规范化测试）、`session_commit`、`speech_application`、`project_task_mcp` |
| 观察 | `src/application/edit.rs::normalize_overlay_input` 的 `id` 归一 | 见新反例 2：overlay `id` 前后带空白的合法 UUID 与去空白同 UUID 同号重放；1/1 返回 `request_conflict`（`into_overlay` 实际结果相同） | 仅影响 explicit UUID 带空白的重试；零写入，无数据安全影响；与作者已声明的短别名按字面保留边界相邻，但该字段是显式 UUID，解析前会 trim | 对非空 `id` 做 `trim()`，可选地把合法 UUID 归一为小写标准形式；若选择保留字面，则在规范文档明确该边界并保持与 `into_overlay` 一致的最小处理；补测试 | `edit_application`、规范化测试、`cargo check --locked --tests` |
| 观察 | 跨字段覆盖字段的规范化边界（`set_clip` 同类扩展：顶层 `source_gain_db` 覆盖 `mix.source_gain_db`、顶层 `duck_music` 覆盖 `mix.duck_music`；以及素材/片段短别名空白/大小写） | 代码审查：请求同时含 `mix.source_gain_db:5` 与顶层 `source_gain_db:3` 与只含顶层 `source_gain_db:3` 会规划出相同 mix，但 canonical 保留被覆盖的 mix 字段；本轮未实跑专项测试 | 可能产生进一步同义重放误冲突；不影响当前版本唯一性或零写入 | 明确“只规范默认值/可选 null 还是连被覆盖字段与别名拼写也归一”的契约；至少将发现的无歧义覆盖字段纳入 canonical 并补测试，或在报告中列为已知限制 | `edit_application`、`session_commit`、`speech_application` |

## 独立运行命令、计数和环境缺项

环境：Linux CachyOS x86_64（内核 7.4.0），`cargo 1.100.1`、`rustc 1.100.1`、`ffmpeg/ffprobe n9.1`、`node v26.15.0`；`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B01-review-rework`、`CARGO_BUILD_JOBS=3`；已 `unset CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_URL CUTLINE_PORT OPENAI_API_KEY CUTLINE_DATA`。无缺失的 Rust 测试依赖或合成媒体依赖；未测项见下。

| 实际命令或手工步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cd /home/k0/Code/.cutline-alpha-work/B01-review && CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B01-review-rework CARGO_BUILD_JOBS=3 cargo test --locked --no-fail-fast --test edit_application --test session_commit --test speech_application --test internal_tool_auth --test version_preview_lifecycle` | 0 | 合计 51 / 0 / 0 / 0（edit_application 12、internal_tool_auth 1、session_commit 10、speech_application 18、version_preview_lifecycle 10） | `/tmp/opencode/B01-review-r2-validation.log`；与作者 `validation-r2.log` 计数一致 |
| `... cargo check --locked --tests` | 0 | 编译检查通过，0 warning | `/tmp/opencode/B01-review-r2-check.log` |
| `... cargo test --locked --no-fail-fast --test host_integrations --test mcp_stdio --test preview_tasks --test project_task_mcp` | 0 | 合计 41 / 0 / 0 / 0（host_integrations 4、mcp_stdio 22、preview_tasks 14、project_task_mcp 1） | `/tmp/opencode/B01-review-r2-regression.log` |
| 隔离副本原第 1 轮探针 `cargo test --locked --no-fail-fast --test edit_application_probe -- --nocapture` | 0 | 5 / 0 / 0 / 0 | `/tmp/opencode/B01-review-r2-probes.log`（原 null/move/busy/正向探针全绿） |
| 隔离副本第 2 轮新探针 `cargo test --locked --no-fail-fast --test edit_application_probe_r2 -- --nocapture` | 101 | 3 / 2 / 0 / 0（失败为上述新反例 1/2；3 个安全/清空/顺序反例通过） | `/tmp/opencode/B01-review-r2-probes.log` |
| 隔离副本只读复制 A01 红测 `cargo test --locked --no-fail-fast --test mcp_edit_retry` | 101 | 1 / 7 / 0 / 0（预期红测，MCP 接线归 B03） | `/tmp/opencode/B01-review-r2-A01.log`；A01 文件未改 |
| `git diff --check`（候选副本） | 0 | 无空白错误 | 终端输出 `DIFF_CHECK=0` |

未测/缺项与第 1 轮相同：未跑前端构建（B01 无前端改动）；未接入真实 stdio MCP 新入口（A01 7 红仍待 B03）；未做桌面/CLI 跨进程共享 Store、Windows/macOS、真实中文素材/模型、FCP 真机与真实宿主；预检与准备快照间的毫秒级竞态仅静态代码确认已显式比较并归 `parent_conflict`，未稳定注入命中；上述新反例已实跑但作者专项测试未覆盖。

## 是否允许下游接手及限制

- **B03 仍不允许在当前候选上正式解锁实施/验收**：B01 需先修复新反例 1（`SetClip` `clear_transition:true` 时归一 `transition_in`）并对新反例 2/跨字段规范化边界给出最小修复或明确契约限制，按上表复验集合重跑后再由复核确认。核心两项第 1 轮问题已经修复，预检修复没有绕过首次提交锁内复验，也未发现账本损坏/并发/锁序回归。
- 复验通过后 B03 约束不变：只调用 `application::edit::submit_edit*` 并读取 `EditApplicationError` 稳定 `code`；必须先去掉 `run_tool_action` 对 `apply_edit` 的外层 `Workspace::acquire()`/预建 Turn；不得把返回版本再交旧 `agent::render`/`Workspace::publish`；成功/失败信封保留 `commit` 凭据（含 `preview_failed`/`edit_dependency_changed` 的 `error.commit`），异步 job 完成结果同样带 `commit`；保留 `captions:[]`/`overlays:[]` 清空语义与 `proof`/`compact` 展示选项不影响内容；不得改 A01 断言放宽重复剪辑/游标约束。B02 仍不依赖 B01 验收，但其复用预览凭据时需注意 B01 只提供提交/预览分离与失败凭据，异步 worker/重启悬挂恢复尚未实现。

---

# B01　独立复核　第 3 轮

- 复核人及被复核候选身份　第 3 轮独立复核。已读主工作区更新后的 `docs/evidence/alpha/B01.md`（前两轮保留，末尾追加第 3 轮），同步核对 `/home/k0/Code/.cutline-alpha-work/B01-review` 最新 5 个文件：`src/application/mod.rs` `cb47c4e5…`（未变）、`src/agent.rs` `c8426f99…`（未变）、`src/session/mod.rs` `8b3cd5d9…`（未变）、`src/application/edit.rs` `7865fc17…`（2338 行）、`tests/edit_application.rs` `9210f2a3…`（1871 行，15 个测试）；`git diff --check` 退出 0；对照作者 `round2/tests/edit_application.rs` 仅有新增测试、无删除/修改旧断言，无 `#[ignore]`。`B01.patch`/`rework-r3.patch` 与报告声明一致（`228c4639…` / `64d976d6…`）。主工作区只追加本报告，未改产品/测试，未提交。
- 结论　**通过**（附 1 项非阻断观察）。第 1、2 轮全部必修问题与第 2 轮遗漏均已在代码和独立探针中验证修复；新增跨字段覆盖、ID/UUID/短别名规范化与文档规则未发现过度归一、短别名与 UUID 错误折叠或不同意图碰撞；无第二套账本、锁序/单次提交/错误映射/T29/Pi 回归。仍记录一项上下文相关的有效字段归一观察（`Mix::normalize` 在无 music cue 时强制 `duck_music=false`）作为已知边界，不阻断本卡验收和 B03 按限制接手。

## 第 3 轮独立核对与结论依据

1. **第 2 轮反例与旧探针复验**　隔离副本 `/tmp/opencode/B01-review-r3-probe` 原第 1 轮 5 项探针与第 2 轮 5 项探针重跑均 **5/5 通过**：`captions:null`/`overlays:null`/`Move.after_clip_id:null` 同义重放、writer 占用重放、`keep_segments` 正向、`SetClip.clear_transition:true` 带/不带 `transition_in`、overlay UUID 空白、corrupt journal 保留字节、writer 占用异内容零写入、`captions:[]`/操作数组顺序冲突全部通过。加上第 3 轮新增 5 项探针共 **14 通过 / 1 失败**；失败项即下方观察项，非本轮必修复项。
2. **第 3 轮覆盖/忽略规则核对**　逐项比对 `plan_base`/`expand_high_level_ops` 最终语义：
   - `SetClip.clear_transition:true` 在 `plan_base` 直接令 `next_trans=None`、忽略 `transition_in`；canonical 删除 `transition_in`，`clear_transition:false` 等价省略，正确。
   - `CaptionOp::Patch` 在 `clear_highlight:true` 时清空且忽略 `highlight`，`highlight:""` 同样清空；canonical 归一一致，且不误折叠 `clear_highlight:false + highlight:""`（同样清空）与不同非空 highlight。
   - 顶层 `source_gain_db`/`duck_music` 在 `MixInput::into_mix` 之后覆盖；canonical 仅移除被覆盖的 `mix.source_gain_db`/`mix.duck_music`，保留 `mix` 其余字段及 `mix` 是否存在（`mix:{}` 清空 vs 省略保留的差异保持）。
   - `trim_silences.asset_id`：有固定父版时 `snapshot.current == parent`，展开器只分析当前时间线原声、不读 `asset_id`；无父版（空时间线）才使用 `asset_id` 选素材；canonical 按 `parent.is_some()` 移除/保留，匹配。
   - overlay `track`：`into_overlay`、`OverlayOp::Add`、`OverlayOp::Patch` 均 `max(1)`；canonical `track:0→1` 且 patch 缺省不填默认，正确；作者 `edit_application` 未单列 track0 测试，本轮独立探针验证 `track:0` 与 `1` 重放同 UUID、`track:2` 冲突零写入。
   - `OverlayInput.id`：合法 UUID（含空白/大写/简单格式）解析后规范为小写连字符 UUID；非 UUID 在 `into_overlay` 中随机生成、canonical 等价省略（独立探针确认不同非 UUID 串按文档等价重放，不影响确定性结果）。短别名与 UUID 不折叠：独立探针确认同请求号 `asset_id:"a1"` vs 该素材 UUID 返回 `request_conflict` 零写入；`" C1 "`/`"c1"`、`" A1 "`/`"a1"`、UUID 格式归一与异 overlay UUID 冲突（作者测试 + 本轮探针）符合标识解析语义。
   - 角色别名映射与 `Role::parse` 一致；`normalize_mix` 内默认 0/false/空 cues 与 `MixInput::into_mix` 一致；`SetClip`/patch 类的缺省 Option 未被填默认（保留“不修改”语义），未发现过度归一或碰撞；T07 `canonical_json` 仅排序对象键、保持数组顺序，T29 内容未受影响。
3. **账本/事务/错误回归**　`src/session/mod.rs` 第 3 轮未改，仍与 `commit_revision` 共用 `load_commit_state`/`check_existing_request`；预检重放仅目录锁内最佳努力修复 journal/index，不取 writer、不写 `project.json`，损坏/冲突先返回后零写入，首次提交仍唯一走 `commit_revision` 目录锁→writer→build 闭包复验；`error conversion` 完整覆盖 11 个稳定码；准备快照 `parent_conflict` 检查保留。以上由代码核对、作者 tests（12→15）与本轮旧/新探针共同确认无回归。
4. **测试真实性**　`tests/edit_application.rs` 15 项全部为真实集成测试（无 ignore/放宽），新增 3 项测试覆盖 `clear_transition`/`clear_highlight`、顶层覆盖 `mix`、`trim_silences.asset_id`、overlay UUID/短别名/UUID 格式；旧 12 项断言原样保留。A01 红测仍未合入、未改断言，只读复制重跑 **1 passed / 7 failed / 0 ignored**，退出 101，仍为 MCP 基线 `-32602` 未知 `project_id` 与 `current` 50→45→40。

## 第 3 轮问题表（剩余项）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 观察 | `src/project.rs::Mix::normalize` 与 `src/application/edit.rs::canonical_edit_content` 的边界 | 隔离探针 `probe_duck_music_true_vs_false_without_music_cues_effective_equivalence`：seed v1（无 cues，25fps）；请求 1 为 `request_id:"duck-inert"`、`expected_revision:"v1"`、`remove_range[5,10)`、`duck_music:true`；`plan_base` 末尾 `Mix::normalize` 因无 Music cue 强制得到 `duck_music=false` 的 v2。同号同父请求 2 改为 `duck_music:false`（有效 mix 完全相同）。期望同义重放原 v2；实际 `request_conflict`，`project.json` 不变；复现率 1/1 | 仅当请求显式切换一个最终会被 `Mix::normalize` 抹去的 `duck_music` 值时出现同义冲突；零写入、无重复版本/数据风险。该规则依赖最终 mix cues（可能来自输入 `cues`/`cue_ops` 或上一版混合），属于作者已声明的“依赖前序操作/状态字段保留原写法”边界但文档未点名 `Mix::normalize` | 建议在模块规范化文档明确 `Mix::normalize` 的 `duck_music` 规则，或在可获得固定父版/输入 cues 的确定场景下将最终为 false 的 `duck_music:true` 归一为省略；若按上下文边界保留，保持现状并在交接说明该已知边界即可。非阻断 | 可选新增回归用例 + `edit_application`、`session_commit` |

- **非阻断说明**：本轮未发现新的高/普通缺陷；作者新增测试未单独覆盖 `overlay track:0`，但代码路径与本轮独立探针已验证，建议后续顺手补样例即可，不阻塞验收。

## 独立运行命令、计数和环境缺项（第 3 轮）

环境：Linux CachyOS x86_64（内核 7.4.0），`cargo 1.100.1`、`rustc 1.100.1`、`ffmpeg/ffprobe n9.1`、`node v26.15.0`；`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B01-review-rework3`、`CARGO_BUILD_JOBS=3`；已 `unset CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_URL CUTLINE_PORT OPENAI_API_KEY CUTLINE_DATA`。无缺失的 Rust/ffmpeg 测试依赖。

| 实际命令或手工步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---:|---|---|
| `cd /home/k0/Code/.cutline-alpha-work/B01-review && CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B01-review-rework3 CARGO_BUILD_JOBS=3 cargo test --locked --no-fail-fast --test edit_application --test session_commit --test speech_application --test internal_tool_auth --test version_preview_lifecycle` | 0 | 合计 54 / 0 / 0 / 0（edit_application 15、internal_tool_auth 1、session_commit 10、speech_application 18、version_preview_lifecycle 10） | `/tmp/opencode/B01-review-r3-validation.log`；与作者 `validation-r3.log` 一致 |
| `... cargo check --locked --tests` | 0 | 编译检查通过，0 warning | `/tmp/opencode/B01-review-r3-check.log` |
| `... cargo test --locked --no-fail-fast --test host_integrations --test mcp_stdio --test preview_tasks --test project_task_mcp` | 0 | 合计 41 / 0 / 0 / 0（4、22、14、1） | `/tmp/opencode/B01-review-r3-regression.log` |
| 隔离副本旧探针：`edit_application_probe` + `edit_application_probe_r2` | 0 | 10 / 0 / 0 / 0（各 5/5） | `/tmp/opencode/B01-review-r3-probes.log` |
| 隔离副本第 3 轮新探针 `edit_application_probe_r3` | 101 | 4 / 1 / 0 / 0（失败仅为上述 duck 观察项；别名/UUID 不折叠、track0/2、无效 overlay id、不同转场 kind 冲突 4 项通过） | `/tmp/opencode/B01-review-r3-probes.log` |
| 隔离副本只读复制 A01 红测 `cargo test --locked --no-fail-fast --test mcp_edit_retry` | 101 | 1 / 7 / 0 / 0（预期红测，MCP 接线归 B03） | `/tmp/opencode/B01-review-r3-A01.log`；A01 文件 SHA-256 未变 `227ee162…` |
| `git diff --check`（候选副本） | 0 | 无空白错误 | 终端输出 `DIFFCHECK=0` |

未测/缺项：未跑前端（B01 无前端变动）；未接入真实 stdio MCP 新入口（A01 7 红待 B03）；未做桌面/CLI 跨进程、Windows/macOS、真实中文素材/模型、FCP 真机与真实宿主；预检/准备快照间毫秒竞态仍仅静态检查无稳定注入；`Mix::normalize` duck 边界与 clamp/前序状态相关字段不承诺全部语义等价归一。以上不阻断 B01 在本轮通过。

## 是否允许下游接手及限制（第 3 轮）

- **允许 B03 在本轮通过结论上接手实施**（B02 不依赖 B01，仍可独立推进）。限制：只调用 `application::edit::submit_edit*` 并读取 `EditCommitCredential`/`EditApplicationError` 的稳定 `code`；B03 必须先去掉 `run_tool_action` 对 `apply_edit` 的外层 `Workspace::acquire()` 和预建 Turn（否则新提交会 `workspace_busy`，且不得用外层 Turn 包裹），不得把返回版本再交给 `agent::render` 或 `Workspace::publish` 二次建版；成功/重放信封保留 `project`/`result`/`summary` 并新增顶层 `commit`，`preview_failed`/`edit_dependency_changed` 映射且失败时保留 `error.commit` 供查询，异步 job 完成结果同样带 `commit`；保留 `captions:[]`/`overlays:[]` 清空语义、`proof`/`compact` 展示选项不影响内容、固定父版与 `request_id`/`project_id` 校验；不得改 A01 断言放宽重复剪辑/游标约束；对 `Mix::normalize` 等已注明上下文依赖字段，客户端应按固定请求内容重试并遵循已发布的 canonical 规则，不要依赖未承诺的跨语义重写。B02 复用预览凭据时需知 B01 仅提供提交/预览分离与失败凭据，异步 worker/悬挂恢复仍由 B02 实现。
