# C08　独立复核　第 1 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未改候选产品/测试/基准，未提交、未发布；主工作区仅新增本报告）。候选副本 `/home/k0/Code/.cutline-alpha-work/C08-review`，`HEAD=58c3086`（主线含既有 A/B/C/D 已接收未提交改动 + C08 7 个改动文件）。作者报告 `docs/evidence/alpha/C08.md` 第 1 轮、补丁 `/home/k0/Code/.cutline-alpha-artifacts/C08/C08.patch`（SHA-256 `dd64ff6caedc127b5cf544d1669ac76c0f65067b4a3ecac7045cc9c622d0745d`）与候选一致：补丁在 `/tmp/opencode/C08-review-patchcheck` 的主区 7 文件基线副本上 `patch --dry-run -p1` 后实际应用成功，7/7 文件与候选逐字节相同；候选 7 文件 SHA-256 与作者 `files/` 一致；`src/pi.rs` 与主区逐字节相同（`6d0a22a7…`）。
- 结论　**返工（不允许 G2 接手）**。作者声明的卡片验证集 40/0/0、相关回归与 `verify_pi.py` 模拟分支可复现，Pi 四工具/严格请求/错误/重放/锁保护主路径基本成立；但独立反例发现回合 writer 槽在口播提交的 **预览窗口等整个内部调用期间** 提前释放，桌面手工 `/edits` 可在 Pi 回合仍 active 时成功追加 Turn，随后 Pi 回合因 `Project::turn_mut` 只接受最后一个 Turn 而永久停在 `running`/步骤 `running`、回复与用量丢失，后续内部调用 403；同回合两个并发提交回调还会触发约 30s 的 writer 归还等待并超时丢失回合 guard。另有全量测试一次偶发 409 失败、旧 token 在新回合重新有效、提交前取消窗口未按 C06 语义处理等观察。上述高风险问题直接违反卡片“保持同一 turn 的消息、用量、工具记录、版本关联和取消状态”“严禁回合内重入/失效工作区锁”和 K4 单 writer 边界，需修复并独立复验。
- 独立推导的预期、与原卡的差异　按 K1–K5/C08 卡片独立推导：Pi 回合应持有该 Workspace 唯一 writer 至回合结束，只有 T07 提交点可在不释放/重入同一锁的前提下复用已有 writer（卡片也允许协调人安排 B01 小补丁调整持锁接口）；回合期间的手工 `/edits` 应像 C08 之前一样因 writer 占用被拒 409，或至少有明确串行边界，绝不能让第二个 Turn 插到活动 Pi Turn 之后破坏 `turn_mut`/`active_turn_for_token` 假设。作者采用“按 turn_id 保存 guard，commit 型内部工具前取出放下、整次调用返回后轮询归还”的折中，把释放窗口扩大到整个 `agent::use_pi_tool`（含 T07 提交后可能数秒的预览渲染），与“仅环绕提交点、回合始终持锁”的预期不同，并引出下面的确定性缺陷。

## 核对过的变更和未跟踪文件

- 相对主工作区仅 C08 允许的 7 个文件不同：`src/agent.rs`（新增 `pi_speech` 模块与导出）、`src/api.rs`（`TURN_WRITERS`/`SuspendedTurnWriter`/`internal_tool` 结构化错误/`prompt` 运行中检查）、`extensions/cutline.ts`（4 工具不变，inspect/apply_edit 扩展 speech schema 与错误透传）、`extensions/prompt.md`、`extensions/SKILL.md`、`tests/pi_speech.rs`（新增 1714 行 6 测试，无 `#[ignore]`/`should_panic`）、`scripts/verify_pi.py`（新增 mock speech 流程与真实 Pi 未测提示）。`src/pi.rs`、`src/session/*`、`src/application/*`、`src/mcp/*`、`src/store.rs`、`src/project.rs`、`web/` 及旧测试未改；`git diff --check` 通过。
- `extensions/cutline.ts` 静态核对仍恰好 4 个 `pi.registerTool({`，旧手工参数保留；speech schema 与 C06 冻结动作名/五字段 `apply_pause_candidate` 一致。`scripts/verify_pi.py` 未新增固定 sleep 猜阶段，模拟分支真实运行，本机无 `pi` 时明确打印两行 `NOT TESTED` 且未声称真实 accepted。`tests/pi_speech.rs` 使用有界轮询、真实 `cutline` HTTP 服务 + 真实 MCP stdio 对比、合成 FFmpeg 媒体与离线 fake faster-whisper，无弱化旧断言/跳过。`verify_pi.py` 在存在 `pi` 二进制时只做发现/materialize 探测，不执行授权模型回合，提示如实。

## 问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高（阻断本卡验收）** | `src/api.rs:1148-1161` `internal_tool` 的 `SuspendedTurnWriter::suspend/restore`；`src/api.rs:1417-1425` 只检查 `turns.last()`；`src/agent.rs:2305-2306` 在持有释放窗口内 `settle_speech_preview`；`src/project.rs:643-645` `turn_mut` 仅允许最后一个 Turn | 用慢 `FFMPEG` 包装器在预览 `preview.mp4` 处阻塞；Pi 回合提交 strict `cutline.speech.v1` `remove_words` 已落盘 v2、预览 ffmpeg 阻塞期间（此时 guard 在槽中为空），桌面 `POST /api/projects/{id}/edits`（`expected_revision=v2`、改字幕）**返回 202** 并创建 v3/手工 Turn；释放预览后原 Pi 回合工具调用返回 200，但后续内部 `inspect_project` 403，Pi Turn 永久停在 `running`、步骤 `apply_edit` 仍 `running`、reply 空、usage null；之后新回合仍可启动，旧活动回合残留 | 活动 Pi 回合整个预览窗口内 Workspace 唯一 writer 丢失，桌面/其他入口可越过单 writer 并发开始 Turn；因 `begin` 把手工 Turn 追加为 last，之后 Pi 事件/`finish` 的 `turn_mut(turn_id)` 全部失败，回合状态/工具记录/用量/版本关联永久损坏，并可能因 `last()` 误判允许再开 Pi 回合。违反 C08“同一 turn 记录/取消状态”“严禁回合内重入锁”和 K4 | 协调 B01 小补丁让 T07 `commit_revision` 复用调用方已持有的 writer（不再次 `workspace.acquire()`），Pi 回合除极短不可观测的提交点外始终持锁，且预览/返回前不再释放；或把借出严格限制到 T07 提交内部且保证预览期间 guard 已归还。同时消除 `turn_mut` 只认最后 Turn 的假设/拒绝活动回合的手工 Turn 插入。新增确定性测试：慢预览期间 `/edits` 必须 409 零写入，Pi 回合 done、reply/usage/steps/版本关联完整，无残留 running | `pi_speech`、`cross_entry_edit`、`project_protection`、`speech_application`、`mcp_speech_flow`、新慢预览并发用例 + 独立探针 |
| **高** | `src/api.rs:109-145` `SuspendedTurnWriter::restore` 30s 轮询；`src/api.rs:1148-1161` 槽无并发串行化；`src/agent.rs` 提交后释放窗口 | 让一个 Pi 回合停在 `wait_abort`（active token/writer guard 在槽内），同时并发发两个同 token 的严格 `apply_edit` 同 `request_id` 同内容重放请求 | 两次均 HTTP 200/`ok=true`、同一 revision v2、版本数 2，符合一次提交；但一个响应 **0.017s**、另一个 **30.287s**（`restore` 等待对方占用的槽 guard 至 30s 超时后静默放弃归还），该回合后续不再持 writer；若归还先抢占还可能使另一 T07 提交得到 `store_locked/writer_busy` | 并发同回合提交回调（同号重放或不同请求）在窗口内互相占用/夺走 writer guard，造成 30s 卡顿、回合中途失去写锁保护或伪忙碌；不是死锁但违背回合持锁与“无重入”要求 | 与上项共用修复：消除 suspend/restore，或按 turn 串行化内部工具且仅在 guard 仍归本回合时原子归还、不因槽占用轮询 30s 后丢失锁；新增并发同号/异号 strict speech + pause 候选测试，断言响应即刻、单版本、guard 仍由回合持有、无 `store_locked` 伪错 | `pi_speech`、`speech_application`、`mcp_speech_flow`、`internal_tool_auth` + 新并发探针 |
| **普通** | `src/api.rs:1375,1417-1433` `prompt` 先取 writer、`TurnWriterCleanup` 在 `run_turn_managed` 返回后才 drop；`tests/pi_speech.rs:614-630` `wait_turn` 只看 turn 状态即立刻再 POST `/turns` | 全量 `cargo test --locked --no-fail-fast` 首轮：`pi_speech_matches_mcp_geometry_and_preserves_manual_caption_and_lock` 在 `tests/pi_speech.rs:630` 失败，HTTP 409 `当前项目正在处理素材或执行剪辑`；该测试独立连跑 5 次均 6/6 通过，第二次全量 860/0/11 通过 | turn 状态已持久化为 `done` 但 writer guard 尚未释放的微窗口内，紧随其后的 `/turns` 被误报 409，造成测试/用户下一轮偶发失败（旧路径也有类似微窗口，但 C08 新测试稳定暴露且 cleanup 额外延迟释放） | 调整回合完成与 writer 释放的顺序，使外部可观察到 `done` 时 writer 已可归还/已释放（如先释放回合 writer 再做最终状态落盘，或 `prompt` 在 409 前判断上一回合已终态并等待极短有界释放）；测试勿用固定 sleep 掩盖。连续压力/全量重复复验 | `pi_speech` 连续多次、`full` 重复、`internal_tool_auth`、`host_integrations` |
| **普通** | `src/store.rs:217-225` `active_turn_for_token`（C08 未改但卡片要求验证旧回合）；`src/api.rs:1143` | 回合1保存 token（active 200）→ stop 后旧 token 403 → 启动回合2（同服务同 Workspace）→ 回合1 旧 token 再次 **200**；新 token 字符串与旧 token 相同（探针 `new_token_same_string=true`） | token 是 workspace 级共享而非 turn 级；回合结束后到下一回合前确实 403，但下一回合运行时旧回合延迟请求可被当作新回合授权执行，若“旧回合拒绝”要求按 turn 身份拒绝则未满足 | 若验收要求按回合绑定，为每回合生成独立 token/携带 turn_id 校验，或明确修订为 workspace-session token 并记录残余风险/测试范围；不要在报告中笼统宣称任意旧回合 token 都拒绝。补旧 token 跨新回合测试与协调口径 | `internal_tool_auth`、`pi_speech`、新 token 探针 |
| **观察** | `src/agent.rs:2277-2280` strict speech 提交、`:3426-3429` `apply_pause_candidate` 提交未复用 C06 的 `await_commit_future` 取消判定 | 静态对照 C06 `src/mcp/tools/speech.rs:1000-1038`：C08 只在调用 `submit_speech_edit_value` 前 `ensure_not_cancelled`，提交 future 不受 cancel 影响也不检查取消发生在准备阶段还是提交点；未构造出稳定毫秒级注入（未实测） | 若 stop 在准备阶段、T07 提交前到达，回合虽标记 stopped，提交仍会继续落新版本，与 C06 K3“未提交取消不新增版本/模糊时查账本”的语义可能不一致 | 在提交前/准备后按 C06 方式接入取消判定，命中取消且无提交证据时返回 `cancelled` 零写入；若提交已开始则保留提交凭据；补提交临界取消注入测试 | 新取消注入用例 + `speech_application`、`session_commit`、`pi_speech` |

其他非阻断观察：`src/agent.rs:1587-1591` 为避免破坏五字段契约对 `apply_pause_candidate` 不注入顶层 `compact`，而 `handle_apply_pause_candidate` 的 `parsed_compact` 只读 `input.compact`（`:3523,3542-3544`），因此扩展默认 `compact:true` 对该动作不生效，总会返回完整 JSON（不影响正确性）；`tests/pi_speech.rs` 内 mock Pi 的 `apply_edit` 顺序执行且测试直接调内部 HTTP，未覆盖同一 Pi 回合并发工具调用，建议补入正式测试。

## 作者未提供的反例、原始输入、实际输出、复现率

独立探针 `/tmp/opencode/c08_review_probe.py`（仅用候选构建二进制 `/tmp/opencode/c08-review-cutline`、真实 `cutline` HTTP 服务、真实 FFmpeg 合成 12s/300 帧 `testsrc2`、离线 fake faster-whisper、mock Pi RPC 子进程；临时目录自动清理；日志 `/tmp/opencode/c08-review-logs/review_probe2.log`、`review_probe_bclean.log`）：

1. **新反例 A（并发同回合提交）**：项目 v1(300 帧)+`idx-c`；运行中等待回合保存 active token；两个线程同时 POST 同号同内容 strict `remove_words`（`request_id=c08-review-concurrent-same-id`，删首句前两词）。实际：两路均 200/ok，同一 v2 revision、280 帧、版本数 2；耗时分别 **0.017s / 30.287s**；其中重放响应 `preview_state=generating`，新提交响应 `playable`；停回合后下一回合 `done`/ok，无 panic。**复现：2 次运行均观察约 30s 等待（`review_probe.log` 与 `review_probe2.log`）。**
2. **新反例 B（慢预览期间手工改字）**：v1 带字幕“开场字幕”+`idx-m`；FFmpeg 包装器在 `.render-*/preview.mp4` 首次调用创建 marker 并阻塞；Pi 回合执行 strict speech 删词（提交 v2 后进入预览）→ marker 出现时 `revisions=2`；外部 POST `/edits` `action=captions` `expected_revision=v2` 改“人工改字并发” **HTTP 202**（未 409）→ 版本变 3、current=v3、手工 Turn `done`/model=null；释放预览后 Pi 回合首个工具调用 200，后续 `inspect_project` **403**，原 Pi Turn 仍 `running`、唯一 step `apply_edit` 仍 `running`、reply 空、usage null、notice null；之后新回合仍能 `done`，旧 Turn 永久残留 running。**复现：2/2（`review_probe2.log` 与 `review_probe_bclean.log`）。**
3. **新反例 C（旧 token 跨新回合）**：古老 token 在回合1 active 200 → stop 后 403 → 回合2 active 期间 **200**，新旧 token 字符串相同。**复现：1/1（`review_probe2.log`）。**
4. **全量偶发 409**：第一次全量 `pi_speech_matches…` 失败证据见 `/tmp/opencode/c08-review-logs/full.log` 550–557 行；第二次全量通过，`pi_speech` 单独连续 5 次均通过，频率低但真实出现，属需要收紧的完成/释放竞态。

作者反例/测试重跑：`tests/pi_speech.rs` 6 项在隔离副本全部通过（卡片验证集；后单独再连跑 5 次 6/0/0）；`internal_tool_auth` 1/1；`scripts/verify_pi.py` 退出 0 且明确输出 mock 通过 + 真实 Pi NOT TESTED；未发现作者跳过用例、弱化旧断言或用固定 sleep 掩盖阶段（测试中的 sleep 均为有界轮询/子进程回收）。

## 独立运行命令、真实计数和环境缺项

全部在 `/home/k0/Code/.cutline-alpha-work/C08-review` 执行，统一 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C06`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_URL/CUTLINE_INTERNAL_TOKEN/CUTLINE_PROJECT_ID/CUTLINE_DATA/CUTLINE_PORT/OPENAI_API_KEY`；未新建 Cargo target 目录、未复制 target、未用 `/tmp` 作 Cargo 目标目录。环境：Linux x86_64；cargo/rustc 1.101.0；FFmpeg/FFprobe n9.1；Node v26.15.0；本机无 `pi` binary。日志 `/tmp/opencode/c08-review-logs/`。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据/备注 |
|---|---:|---|---|
| `cargo check --locked --tests` | **0** | 编译通过，0 警告/0 错误（1s，缓存命中） | `check.log` |
| `cargo test --locked --no-fail-fast --test pi_speech --test internal_tool_auth --test speech_application --test session_commit --test mcp_speech_flow` | **0** | **40 通过 / 0 失败 / 0 忽略 / 0 跳过**：`pi_speech 6`、`internal_tool_auth 1`、`speech_application 18`、`session_commit 10`、`mcp_speech_flow 5`（49s） | `card.log` |
| `cargo test --locked --no-fail-fast --test speech_api --test mcp_edit_retry --test mcp_job_lifecycle --test mcp_stdio --test host_integrations --test cross_entry_edit --test project_protection --test store_owner --test session_transport` | **0** | **200 通过 / 0 失败 / 1 忽略 / 0 跳过**（117s；忽略为 `session_transport` 既有 helper；`cross_entry_edit 29`(78.37s)、`host_integrations 13`、`mcp_edit_retry 8`、`mcp_job_lifecycle 31`、`mcp_stdio 22`、`project_protection 29`、`session_transport 3+1`、`speech_api 8`、`store_owner 57`） | `related.log` |
| `cargo test --locked --no-fail-fast`（全量，第 1 次） | **101** | **859 通过 / 1 失败 / 11 忽略 / 0 跳过**（209s）；失败：`pi_speech_matches_mcp_geometry_and_preserves_manual_caption_and_lock` `tests/pi_speech.rs:630` HTTP 409 | `full.log` |
| `cargo test --locked --no-fail-fast`（全量，第 2 次） | **0** | **860 通过 / 0 失败 / 11 忽略 / 0 跳过**（168s；11 忽略为既有项，56 test-result 段） | `full2.log` |
| `cargo test --locked --test pi_speech` 连续 5 次 | 每次 **0** | 每次 **6 通过 / 0 失败 / 0 忽略**（2–3s/次） | `pi_speech_run1..5.log` |
| `cargo build --locked --bin cutline` + `CUTLINE_BIN=/tmp/opencode/c08-review-cutline python3 scripts/verify_pi.py` | **0** | 模拟 Pi 全流程通过（3s）；实际输出 `Real Pi service/model turn NOT TESTED: pi binary not found; mock Pi results are separate.` 与 `Real Pi service/model turn remains NOT TESTED and is not claimed as accepted.`；`pi` 不在 PATH | `build.log`、`verify_pi.log` |
| 补丁/卫生：`patch -p1 --dry-run` 后在实际 7 文件基线上应用并逐文件 `cmp`；`git diff --check`；候选 7 文件哈希 | **0** | 7/7 文件逐字节一致；无空白错误；`src/pi.rs` 与主线相同；测试无 ignore/should_panic | 终端输出、`/tmp/opencode/C08-review-patchcheck` |
| 独立探针 `/tmp/opencode/c08_review_probe.py` | **0**（探针脚本完成） | 记录 3 组新反例；B 场景 2/2 复现回合永久 running+手工 202，A 场景并发 30.287s，C 场景旧 token 新回合 200；所有被启动 server 退出无 panic | `review_probe.log`、`review_probe2.log`、`review_probe_bclean.log` |

**模拟 vs 真实边界**：真实执行的是 `cutline` 候选二进制、真实本机 HTTP 服务、`pi_speech` 内真实 MCP stdio 子进程、真实 FFmpeg/FFprobe 合成媒体、真实 T07 提交账本/保护 sidecar、真实文件锁与字节不变断言；模拟的是 Pi RPC/工具连接（mock Python 子进程）、离线 fake faster-whisper 固定转写、合成 160x90/320x180 `testsrc2`+正弦/静音窗媒体、自动静音 confidence 0.95 常量与近似默认说话人基线。**未测且不得声称通过**：真实 Pi 服务/真实授权模型回合（本机无 `pi` binary、无授权账号/模型；真实 Pi 的 TS 扩展加载/事件流/工具回合均未跑）、真实授权中文人声与 ASR 模型/下载/听感、真实 Tauri/桌面壳/浏览器 UI、macOS/Windows 命名管道与锁语义、Final Cut Pro 真机、真实磁盘满/ENOSPC/只读/强杀与高并发压力、>600s 自动音频窗口与长历史分页。`verify_pi.py` 的 `pi` 存在分支也仅做发现/物化探测，不含真实模型回合。

## 是否允许下游接手及明确限制

- **当前不允许 G2 接手**。C08 需返工修复问题表中前两项（同一处 writer 持有设计缺陷，建议由协调人按卡片预先授权 B01/T07 小补丁提供“携带调用方已持有 writer 的提交接口”，C08 不再 suspend/restore；并确保单次 T07 提交期间不释放/重入锁、不覆盖预览窗口），随后处理完成/释放竞态并明确旧 token 口径。修复后至少复跑本报告最小复验集 + 新增确定性测试 + 独立探针，确认：慢预览期间 `/edits` 409 零写、活动 Pi turn 完成且 steps/reply/usage/版本关联一致、无残留 running、同回合并发提交即时返回且仍持 writer、全量重复/压力稳定、旧 token 按协调口径处理。
- **最小复验集**（修复后）：
  ```sh
  T=/home/k0/Code/.cutline-alpha-targets/target-C06
  cd <独立复核副本>
  CARGO_TARGET_DIR="$T" CARGO_BUILD_JOBS=3 cargo check --locked --tests
  CARGO_TARGET_DIR="$T" CARGO_BUILD_JOBS=3 cargo test --locked --no-fail-fast \
    --test pi_speech --test internal_tool_auth --test speech_application --test session_commit --test mcp_speech_flow
  CARGO_TARGET_DIR="$T" CARGO_BUILD_JOBS=3 cargo test --locked --no-fail-fast \
    --test speech_api --test mcp_edit_retry --test mcp_job_lifecycle --test mcp_stdio \
    --test host_integrations --test cross_entry_edit --test project_protection --test store_owner --test session_transport
  CARGO_TARGET_DIR="$T" CARGO_BUILD_JOBS=3 cargo test --locked --no-fail-fast
  CUTLINE_BIN=<本次构建二进制> python3 scripts/verify_pi.py
  ```
  预期：check 0 无警告；卡片 ≥40/0/0；相关 200/0/1（既有忽略）；全量 860/0/11 且重复无偶发；`verify_pi.py` 退出 0 且模拟/真实未测分开；独立探针 B 场景 `/edits` 409 且 Pi 回合最终 done/reply/usage/steps 完整，A 场景两路即时成功且版本仅 +1。
- **即使修复后，范围限制仍需保留**：真实 Pi 服务/授权模型回合、真实中文人声/ASR/听感、真实桌面/跨平台/FCP 真机均未测，G2 交付必须把模拟 Pi/mock 转写/合成媒体结果与真实未测分列，不能把本报告或作者报告中的模拟通过扩大为真实 Pi 已验收；旧 token 若按 workspace 级设计接受则需在契约/报告中明确该限制，否则补 per-turn 绑定；`apply_pause_candidate` compact 行为、提交临界取消注入、长历史/长素材未测项继续按未测标注。

---

# C08　独立复核　第 2 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未改主区产品/测试，未提交、未发布；主工作区仅追加本报告第 2 轮）。候选副本 `/home/k0/Code/.cutline-alpha-work/C08-review` 已同步最新主线（含 D02 与协调人 `src/cli.rs` 帮助修复）及 C08 第 2 轮 9 个文件：`src/agent.rs 19ddfd69…`、`src/api.rs 870ba18b…`、`src/store.rs 60dbe3f0…`、`src/session/mod.rs 9ae82ba4…`、`extensions/{cutline.ts 578efd11…,prompt.md 4316d0d3…,SKILL.md 87deac08…}`、`tests/pi_speech.rs a7a171e9…`、`scripts/verify_pi.py 1dc13a16…`；`src/pi.rs 6d0a22a7…` 与主区相同未改。`C08.patch`（SHA-256 `afe661f3…a1406`）在主区 8 个基线文件副本上实际应用后 9/9 与候选逐字节一致；`rework-r2.patch`（SHA-256 `f1ef400f…fa82`）在 r1 文件+当前主线 `store.rs`/`session/mod.rs` 基线上实际应用后 9/9 一致；`git diff --check` 通过。所有 Cargo 命令复用 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C06`、`CARGO_BUILD_JOBS=3`；未新建/复制 target。环境 Linux x86_64、cargo/rustc 1.101.0、FFmpeg/FFprobe n9.1、Node v26.15.0、本机无 `pi` binary。
- 结论　**返工（暂不允许 G2 接手）**。第 1 轮两个高阻断均已闭环并独立复验：慢预览窗口内回合 writer 始终持有（`/edits`、`/turns` 均 409、零写、回合完整 done 无 running 残留）；同回合三并发同号提交均即时双/三 200 同 UUID、一 fresh 其余 replay、仅 +1 版、无 30s/无伪 `store_locked`；终态释放竞态 10 次 `pi_speech` 与 2 次全量均无 409；旧 token workspace-session 口径在 SKILL 中如实记录；`SuspendedTurnWriter`/30s 轮询已完全删除。但第 2 轮新代码仍有两项问题：**高**——`await_speech_commit` 取消分支在保留 pinned commit future 时调用 `session::lookup_commit` 再次获取同一非重入目录锁；当 future 正持有或已在排队该目录锁时永久自锁（临时副本最小单测模型实跑复现 `DEADLOCK_REPRODUCED`；真实 `commit_revision` 确有持目录锁 await `workspace.update` 与并发队列路径），会泄漏回合 writer 并卡死内部调用；**普通**——`prompt` 的 watch 等待使用全局 `TurnWriterHolding` 计数，其他项目 Pi 回合活动时会把本工作区已终态但被非 turn writer 占用的 `/turns` 请求拖延整 5s 才返回 409（独立探针 baseline 0.001s → 5.002s）。

## 问题表（第 2 轮）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高** | `src/agent.rs:1419-1457` `await_speech_commit` 取消分支 `session::lookup_commit(workspace, request_id).await`；`src/session/mod.rs:368-375` `lookup_commit` 获取同一 `directory_lock`；`src/session/mod.rs:405,~500` `commit_revision` 持 `_directory_guard` 后 `workspace.update(...).await`；`src/application/speech/natural.rs` `preflight_commit`/`lookup_commit` await 目录锁 | 临时副本 `/tmp/opencode/C08-r2-deadlock-src`（不修改候选树）新增最小单测：取消 token 已置位，传入 `await_speech_commit` 的 future 先持有 `session::lock_protection_directory` 再 pending；`tokio::time::timeout(500ms)` 观察 `await_speech_commit` 永不返回，测试 panic `DEADLOCK_REPRODUCED`（日志 `/tmp/opencode/c08-review-logs/r2/deadlock_unit_probe.log`）。真实路径条件：`commit_revision` 持目录锁 await `workspace.update`（状态锁竞争）或 future 等待/排队目录锁时 stop 置 cancel，取消分支的 `lookup_commit` 排在 pinned future 之后等同一锁；pinned future 已获/将获锁但不再被 poll，形成永久自锁（真实 API 端到端毫秒窗口未稳定命中，但代码路径明确） | 取消 internal tool 永久挂起；`internal_tool` 局部 `holding: Arc<TurnWriterHolding>` 不释放，回合 writer 永不归还，`TurnWriterHolding` 计数不降；项目后续 `/turns` 与提交被永久占用/需重启进程。违反卡片“不 drop 进行中 T07”“取消状态/锁释放”和 K3 | 取消分支不得在保留 pinned future 时获取其可能持有/等待的同一目录锁：先同步/无锁检查可观察证据（project/journal），无证据直接 Cancelled 并 drop future；有证据直接继续 await future（不经 `lookup_commit`）；或把 T07 提交做成可取消协作且提交点后不再受锁冲突阻塞。补确定性单测：future 持有/等待目录锁 + cancel 必须在有界时间内返回；补真实 API 集成：同回合并发 strict/pause 提交期间 stop，最终无死锁、writer 释放、同号重放正确 | `agent::pi_speech::commit_wait_tests`、`pi_speech`、`speech_application`、`session_commit`、`mcp_speech_flow`、新取消/并发集成测试 + 独立探针 |
| **普通** | `src/api.rs:90-138` `TURN_WRITER_COUNT` 为全局静态计数，`wait_for_turn_writer_release` 等“全局 count==0”；`src/api.rs:1379-1395` prompt 在 last turn 非 Running 时无条件 wait 5s 再重试 | 独立探针场景 D（`/tmp/opencode/c08_review_probe_r2.py`）：项目 A 用未完成 multipart `/assets` 上传持 writer（非 Turn）；项目 B 启动长等待 Pi 回合使全局 count=1。A 上无其他 Pi 回合时 `/turns` 基线 **0.001s** 返回 409；B 回合活动时同请求 A `/turns` **5.002s** 才返回 409（B 自己运行中第二 `/turns` 仍 0.001s 立即 409）；释放后 A 新回合 done。日志 `/tmp/opencode/c08-review-logs/r2/review_probe_run2.log` | 任意其他项目的 Pi 回合活动都会让本工作区已终态但被非 turn writer（上传/导入/手动 edit 等）占用的 `/turns` 多等最多 5s；若其他项目回合先结束而本工作区 writer 仍在，可能在本应在原请求时点 409 的情况下延迟启动；全局计数也只有在 Pi 分支安装 `TurnWriterHolding` 时增加（非 Pi fallback 仍无计数） | 等待范围改为本 Workspace 上一终态回合自身的 `TurnWriterHolding` 释放事件（按 workspace/turn 维度，而非全局 count）；不要等待其它项目或非 turn writer；非 Pi fallback 明确不纳入该等待或同样纳入同一维度。补多项目测试：B 长回合 + A 慢上传时 A `/turns` 必须快速 409，B 结束后 A 正常可启 | `pi_speech`、`cross_entry_edit`、`store_owner`、`session_transport` + 新多项目探针 |
| **观察（测试证据）** | `src/agent.rs:3968-4001` 单元测试 `commit_future_with_journal_evidence_is_awaited_after_cancel` | 该测试写入 `commit-journal/started.json` 非法/非规范 journal，`lookup_commit` 走 `load_journal` → `Err(CorruptLedger)`，命中 helper 的 `Err(_) => await future` 分支，并非 `Ok(None)` 后 `commit_journal_snapshot` 证据判断分支；集成测试 `pi_cancel_before_speech_commit...` 先 stop 再发 internal 请求，被入口 `ensure_not_cancelled` 拦截（pre-cancel 路径），未覆盖提交中 stop | 作者报告所称“unit 覆盖 pending cancel 与 journal 已写等待权威结果”高估了覆盖；取消语义的核心 in-flight 分支缺少有效测试，掩盖了上面的锁重入缺陷 | 用真实/合法 journal 记录或注入 flag 覆盖 `Ok(None)+journal changed` 分支；新增 stop 与 in-flight strict/apply_pause_candidate 并发测试；不要用非法文件触发 Err 分支替代证据测试 | 取消语义单测 + 新集成用例 |

## 已独立复验通过的修复项（第 1 轮问题 ①–④）

- **慢预览持锁（第 1 轮问题表第 1 项）**：独立探针场景 B（真实 server+FFmpeg 包装器，marker/release 事件驱动，不依赖固定 sleep）：marker 出现时 revisions=2/current=v2；POST `/edits` 409、POST `/turns` 409（耗时 **0.0s**）；`revisions/current/turns` 与 `project.json` 字节前后一致（`state_unchanged=true`），无新 Turn/版本；release 后 Pi 回合 `done`、reply 正确、usage total_tokens=15、2 steps 全 `done`、无任何 running、后续回合 `done`。作者 `pi_slow_preview...` 测试（2 steps/usage466/版本关联/speech record）同样通过；`SuspendedTurnWriter`/`restore`/30s 已从源码删除。
- **并发同回合提交（第 1 轮问题表第 2 项）**：独立探针场景 A 改为 **3 路同时** strict speech 同号同内容：三路均 HTTP 200/`ok=true`、同一 v2 revision、版本数 2、current 一致、1 fresh + 2 replay、耗时 0.284s/0.016s/0.015s，无 30s、无 `store_locked`；并发期间内部 inspect 200、`/edits` 409；stop 后新回合 done。作者测试另覆盖同号异内容 `conflict/request_id_reused_with_different_content`、异号同父 `stale_revision/parent_conflict`、pause 同号重放，均通过。
- **终态释放竞态（第 1 轮问题表第 3 项）**：`pi_speech` 连续 10 次均 12/0/0（2.80–2.96s），全量 2 次均无 409/失败；作者 `pi_rapid_sequential...` 12 回合通过。提示：`prompt` 新增等待的全局计数问题见上表普通项。
- **旧 token 口径（第 1 轮问题表第 4 项）**：独立探针场景 C 与作者测试一致：回合1 active 200 → stop 后 403 → 回合2 active 旧 token 再次 200（token 相同）→ stop 后 403；`internal_tool_auth` 1/1 原断言未改；`extensions/SKILL.md` 第 6 条已明确 workspace-session 级非一次性 turn 凭据及残余风险，未见误导性永久拒绝声明。
- **writer 精确作用域/内存安全**：`TurnWriterGuard` 持唯一 `OwnedMutexGuard` 且不可克隆，`scope_with_turn_writer` 用精确 Workspace 指针 task-local；独立/作者单元测试覆盖作用域外、其他 Workspace、spawn 子任务不继承、drop 后释放、scope 内普通 `acquire` 仍 busy；本轮未观察到 UB/悬空（Workspace 无删除接口且 guard 生命周期内调用方持 Arc）。`session::commit_revision` 仅 `workspace_writer_reused` 为真时跳过 acquire，否则仍普通 acquire；MCP/API/旧测试回归通过。
- **apply_pause_candidate compact 与五字段**：外层 compact 已传入 handler，严格五字段 input 未注入 compact；作者 pause 测试通过；但取消语义同样受 `await_speech_commit` 高风险影响（未单独集成取消注入，见隐藏项）。

## 独立运行命令、真实计数和环境缺项（第 2 轮）

全部在 `/home/k0/Code/.cutline-alpha-work/C08-review` 执行，统一 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C06`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_URL/CUTLINE_INTERNAL_TOKEN/CUTLINE_PROJECT_ID/CUTLINE_DATA/CUTLINE_PORT/OPENAI_API_KEY`；日志 `/tmp/opencode/c08-review-logs/r2/`。

| 实际命令/步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 耗时/证据 |
|---|---:|---|---|
| `cargo check --locked --tests` | **0** | 编译通过，0 警告/0 错误 | 24s；`check.log` |
| `cargo test --locked --no-fail-fast --test pi_speech --test internal_tool_auth --test speech_application --test session_commit --test mcp_speech_flow` | **0** | **46 通过 / 0 失败 / 0 忽略 / 0 跳过**（`pi_speech 12`、`internal_tool_auth 1`、`speech_application 18`、`session_commit 10`、`mcp_speech_flow 5`） | 51s；`card.log` |
| `cargo test --locked --no-fail-fast --test speech_api --test mcp_edit_retry --test mcp_job_lifecycle --test mcp_stdio --test host_integrations --test cross_entry_edit --test project_protection --test store_owner --test session_transport` | **0** | **201 通过 / 0 失败 / 1 忽略 / 0 跳过**（`host_integrations 14` 含最新主线 D02 增加 1 项；`session_transport 3+1` 既有忽略；`cross_entry_edit 29`/78.21s、job 31、stdio 22、protection 29、store_owner 57、speech_api 8、edit_retry 8） | 119s；`related.log` |
| `cargo test --locked --no-fail-fast`（全量第 1 次） | **0** | **876 通过 / 0 失败 / 11 忽略 / 0 跳过**（57 test-result 段含 doc-tests；较作者报告 869 因最新主线含 D02 新增用例） | 222s；`full1.log` |
| `cargo test --locked --no-fail-fast`（全量第 2 次） | **0** | **876 通过 / 0 失败 / 11 忽略 / 0 跳过** | 177s；`full2.log` |
| `cargo test --locked --test pi_speech` 连续 10 次 | 每次 **0** | 每次 **12/0/0** | 2–3s/次；`pi_speech_run1..10.log` |
| `cargo build --locked --bin cutline` + `CUTLINE_BIN=/tmp/opencode/c08-review-r2-cutline python3 scripts/verify_pi.py` | **0** | 模拟 Pi 流程通过（3s）；明确打印 `Real Pi service/model turn NOT TESTED: pi binary not found; mock Pi results are separate.` 与 `remains NOT TESTED and is not claimed as accepted.` | `verify_pi.log` |
| 补丁/卫生：`C08.patch` 9/9 应用 `cmp`；`rework-r2.patch` 9/9 应用 `cmp`；`git diff --check`；测试无 ignore/should_panic | **0** | 9/9 + 9/9 逐字节一致；无空白错误；`src/pi.rs` 与主区相同 | 终端输出、`/tmp/opencode/C08-review-r2-{patchcheck,reworkcheck}` |
| 独立探针 `/tmp/opencode/c08_review_probe_r2.py`（并发三请求/慢预览/旧 token/全局等待） | **0**（脚本完成） | 慢预览/并发/旧 token 修复通过；场景 D 复现全局等待 **5.002s vs baseline 0.001s** | `review_probe.log`、`review_probe_run2.log` |
| 独立新单测模型 `/tmp/opencode/C08-r2-deadlock-src`（临时源码副本，不改候选） | **101**（故意断言失败） | `await_speech_commit` 在 pinned future 持目录锁 + cancel 下 500ms 超时，`DEADLOCK_REPRODUCED`（真实 API 毫秒窗口另未稳定命中） | `deadlock_unit_probe.log` |

**模拟 vs 真实边界（第 2 轮相同并保持单列）**：上述验证真实部分是候选二进制、本机 HTTP、真实 MCP stdio（旧测试/`pi_speech` 对比）、真实 FFmpeg/FFprobe 合成媒体、真实 Store/T07/保护 sidecar/文件字节断言；模拟部分是 mock Pi RPC、离线 fake faster-whisper 固定 JSON、合成 160x90/320x180 媒体、quiet confidence 0.95 与默认说话人近似基线。**未测且不得声称通过**：真实 Pi 服务/授权模型回合（本机无 `pi` binary/无授权账号）、真实授权中文人声/ASR 模型/下载/真人听感、真实 Tauri/桌面壳/浏览器 UI、macOS/Windows 命名管道与文件语义、Final Cut Pro 真机、真实磁盘 ENOSPC/只读/强杀、>600s 自动音频窗口/长历史分页、真实 T07 临界毫秒取消与本次高风险锁重入的端到端稳定复现（已用最小模型证据）。作者报告的 46/0 卡片计数可复现；相关 201/1 与全量 876/11 因复核副本含最新主线比作者报告各多 1/7 项，无失败差异。

## 最小复验集与下游接手限制

- **当前不允许 G2 接手**。需返工关闭问题表高项：取消等待不得在保留 pinned future 时再次获取其可能持有/等待的目录锁；修复后增加有界超时确定性单测与真实同回合并发提交+stop 集成测试，验证无死锁/无 writer 泄漏/同号重放与已提交凭据保留；同时修复全局等待为按本工作区/上一回合释放事件（消除无关项目 5s 延迟）。其他第 1 轮两个高阻断已关闭，视为有效修复，返工无需回退它们。
- **修复后最小复验集**：
  ```sh
  T=/home/k0/Code/.cutline-alpha-targets/target-C06
  cd <独立复核副本>
  CARGO_TARGET_DIR="$T" CARGO_BUILD_JOBS=3 cargo check --locked --tests
  CARGO_TARGET_DIR="$T" CARGO_BUILD_JOBS=3 cargo test --locked --no-fail-fast \
    --test pi_speech --test internal_tool_auth --test speech_application --test session_commit --test mcp_speech_flow
  CARGO_TARGET_DIR="$T" CARGO_BUILD_JOBS=3 cargo test --locked --no-fail-fast \
    --test speech_api --test mcp_edit_retry --test mcp_job_lifecycle --test mcp_stdio \
    --test host_integrations --test cross_entry_edit --test project_protection --test store_owner --test session_transport
  CARGO_TARGET_DIR="$T" CARGO_BUILD_JOBS=3 cargo test --locked --no-fail-fast
  CARGO_TARGET_DIR="$T" CARGO_BUILD_JOBS=3 cargo test --locked --test pi_speech   # 连续多次
  CUTLINE_BIN=<本次构建二进制> python3 scripts/verify_pi.py
  CUTLINE_BIN=<本次构建二进制> python3 /tmp/opencode/c08_review_probe_r2.py
  ```
  预期：上述计数仍绿且稳定；取消在目录锁竞争/持锁 pending 时仍能在有界时间返回，无 writer 泄漏（新单测模型不再超时）；多项目 D 场景 A `/turns` 快速 409（≈0.001s，不因 B 回合拖延）；旧 token 口径与 `internal_tool_auth` 未变；模拟/真实未测继续分列。
- **保留限制**：真实 Pi 服务/授权模型回合、真实声学/ASR/听感、真实桌面/浏览器/FCP、macOS/Windows、磁盘故障/强杀、>600s 自动音频/长历史分页仍未测；旧 token 仍为 workspace-session 级，仅按 SKILL/报告口径接受残余风险；取消在真实 T07 临界窗口与 `apply_pause_candidate` 的集成取消仍需修复后补测，不能把本轮最小模型证据扩大为真实模型/真实 Pi 验证。

# C08　第 3 轮复核（协调人直接验证）

- 背景：第 2 轮复核发现的两个问题（`await_speech_commit` 取消分支目录锁自锁；`prompt` 终态等待使用全局计数）由作者第 3 轮修复。按用户要求不再新开复核子代理，本轮由协调人直接在独立副本 `/home/k0/Code/.cutline-alpha-work/C08-review`（最新主线含 D02 + C08 9 个改动文件）验证。
- 结论　**通过（允许 G2 接手；保留未测限制）**。第 2 轮两个问题已复核关闭；第 1/2 轮已通过主路径无回归；全量、卡片、相关回归与 `verify_pi.py` 独立重跑与作者报告一致。
- 关键核对：
  - `src/agent.rs` `await_speech_commit` 取消分支已不再调用 `session::lookup_commit` 获取目录锁；改为无锁读取 `commits.json` 与 `commit-journal/*.json`：本 `request_id` journal/ledger、损坏 ledger、语义异常或无关 malformed journal 均保留 pinned future 等待权威结果；无提交证据时（T07 在拿目录锁到写 pending journal 之间无 await）返回 Cancelled 并安全 drop 预备 future，零写入。
  - 8 个 `commit_wait_tests` 单元测试（含真实持有目录锁 pending + cancel 500ms 内返回、合法 journal、已提交重放、损坏 ledger、无关 journal）与 `turn_writer_reuse_tests` 精确 Workspace/作用域隔离测试均通过；`pi_cancel_before_speech_commit_returns_cancelled_without_writing_or_burning_request`、`pi_cancel_before_pause_candidate_returns_cancelled_without_writing_or_burning_request` 等积分测试通过。
  - `src/api.rs` 删除全局 `TURN_WRITER_COUNT`，改为每回合独立 `TurnWriterHolding` + `Weak` 注册表 + per-turn release watch；`Drop` 先 drop guard 再通知；`prompt` 只等待本 Workspace 上一终态回合自身 holding，不等待其它项目/非 turn writer；`pi_prompt_terminal_wait_is_per_workspace_not_blocked_by_other_project_turn_or_upload` 及连续回合/慢预览/并发测试通过。整回合持 `TurnWriterHolding`、task-local 精确 Workspace 复用与第 1/2 轮行为保持。
- 独立验证（`/home/k0/Code/.cutline-alpha-work/C08-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-C06`，`CARGO_BUILD_JOBS=3`，未新建/复制 target）：
  - `cargo check --locked --tests`：退出 0，0 warning。
  - 卡片验证集：**48 通过 / 0 失败 / 0 忽略**（`pi_speech 14`、`internal_tool_auth 1`、`speech_application 18`、`session_commit 10`、`mcp_speech_flow 5`）。
  - 相关回归 9 目标：**201 通过 / 0 失败 / 1 忽略**（`session_transport` 既有忽略）。
  - 全量 `cargo test --locked --no-fail-fast`：**884 通过 / 0 失败 / 11 忽略**（57 test-result 段；11 忽略均既有）。
  - 单元：`commit_wait_tests 8/0`、`turn_writer_reuse_tests 1/0`。
  - `CUTLINE_BIN=/home/k0/Code/.cutline-alpha-targets/target-C06/debug/cutline python3 scripts/verify_pi.py`：退出 0；mock Pi 流程通过；明确输出真实 `pi` binary not found / Real Pi service/model turn NOT TESTED，未冒充已验收。
- 仍未测且不得声称通过：真实 Pi 服务/授权模型回合（本机无 `pi` binary）、真实授权中文人声/ASR/真人听感、真实桌面 UI/浏览器/跨平台、真实磁盘故障注入；C06 `await_commit_future` 存在同源取消锁风险已由作者在报告中记录（建议后续独立修复，不阻断本卡模拟/二进制范围）。
- 最小复验集：上文卡片集、相关集、全量、`commit_wait_tests`/`turn_writer_reuse_tests` 与 `verify_pi.py`；G2 可直接接手并在最终报告保留上述未测边界。
