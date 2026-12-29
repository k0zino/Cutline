# B02　独立复核　第 1 轮

- 复核人及被复核候选身份　独立复核 subagent；被复核候选为作者隔离副本 `/home/k0/Code/.cutline-alpha-work/B02-review`（与作者副本 `/home/k0/Code/.cutline-alpha-work/B02` 逐文件一致，`diff -qr` 退出码 0）。基线 HEAD `58c30868bca8336e0c599a65f6c88a4d0aec1001`，继承主工作区开工时的未提交差异。本卡补丁仅三项：修改 `src/preview_tasks.rs`（`+9/-4`，仅文档注释与 `pub mod worker;`，保持原 755 权限）、新增 `src/preview_tasks/worker.rs`（749 行，0644）、新增 `tests/preview_worker.rs`（1563 行，0644）；与作者产出的 `/home/k0/Code/.cutline-alpha-artifacts/B02/B02.patch`（2347 行，仅含这三个文件）一致。注意：该隔离副本的 `.github/workflows/ci.yml`、`src/session/lease.rs`、`tests/delivery_reconnect.rs` 早于当前主工作区（主区已合入 A03 第 2 轮与 A04 补丁），属于副本基线时差，不在 B02 补丁内；集成时只应用 `B02.patch`，不得整目录覆盖主区。上游 A01 台账当前仍为“待复核（红测已移交）”，协调人已解锁 B02；A01 给 B02 的预览断言已被本候选相关用例覆盖，但不改变 A01 尚未正式验收的事实。
- 结论　**返工**。核心实现、真实 FFmpeg 生成与解码、缓存命中、同版单生成租约、旧结果隔离、取消、真实子进程 SIGKILL 回收、纯工程导出不触发 worker 均经独立运行确认；但构造并复现了 1 个作者未覆盖的崩溃恢复反例：`PreviewTaskCoordinator::complete` 目录替换两次 rename 之间进程退出，重启回收后若显式重试再次失败，旧可播 `preview.mp4` 只剩无 revision 标识的 `.preview-backup-*` 孤儿目录，版本目录路径不可读，违反卡片/VERIFY R03“失败保留旧可播产物、重启后保留旧可播版本”的要求。其余为接口/集成限制类观察项。

## 独立推导的预期、与原卡的差异

1. **提交与预览分离**　worker 只接受 `Arc<Workspace>` 与已提交 `revision_id`，不得新增/删除 Revision、Turn 或移动 `current`；不调用 `save_revision_only` 或 `Workspace::publish`；预览五态 `saved/pending/generating/playable/failed` 均带不可变 `revision_id`，`playable` 必须对应真实可读文件，`failed` 必须带结构化原因；首次生成、缓存命中、显式重试均只改该 UUID 的预览任务/目录；提交耗时与预览耗时分开记录；纯工程导出不创建任务、租约或目录，不触发 FFmpeg。
2. **版本与父版只读隔离**　即使 `project.current` 已指向别的版本，也只读取目标版本及其直接父版，不跟随 current；父版 remix 复用前必须确认父版可播、可视相同、`preview.mp4`/`poster.jpg` 与所需原声音轨齐备；旧 v1 晚于 v2 完成只更新 v1；旧 generation、旧 handle 或旧请求的晚到完成/失败不得覆盖新 generation。
3. **所有权、恢复与取消**　同一 revision 同时最多一个有效生成；第二个 worker 句柄只能返回活跃状态（或明确的 pending/generating），不得重复排队、抢占或新增代次；对外部活跃进度只能以版本租约是否可取得作为无主证据，存活所有者持锁时必须拒绝回收；进程退出后任务可从持久化 `pending/generating` 回收为 `failed/preview_worker_terminated` 并在同一 UUID 上以新代次恢复；取消不得新增版本/文件，且真实 FFmpeg 子进程应被终止并清理暂存；真实 FFmpeg 产物必须可完整解码音视频。
4. **与原卡的差异**　（a）作者用 `stage_view` 构造只读 Project 视图代替修改共享 `render.rs`，当前已核对 `render::stage` 只依赖 `project.current()` 与 `project.revisions`，行为满足卡片，但依赖共享文件现状（见观察项）。（b）作者让 `generate` 遇到已 `Failed` 任务只返回失败报告、不自动重试，需显式 `retry_preview`，这与契约“重试只调用预览/显式重试模式”一致，交接已写明。（c）我按“失败保留旧可播产物 + 重启恢复”把“生成安装临界区进程退出后仍保留旧可播预览”纳入复核；作者报告明确列出该 SIGKILL 窗口未测，反例即落在该处。

## 核对过的变更和未跟踪文件

- `src/preview_tasks.rs`：`git diff` 仅见顶部模块文档更新与 `pub mod worker;`；协调器既有 `submit/retry/start/complete/fail/run_task`、任务/状态结构、持久化字段零改动，未修改既有测试断言。
- `src/preview_tasks/worker.rs`：通读全部 749 行。确认未出现 `save_revision_only`/`Workspace::publish`；`run_generation` 在提交前取得 revision 租约并持锁到 `complete/fail` 返回，`RevisionLease` 同时使用进程内集合与 `File::try_lock`，Drop/进程死亡释放；`recover_abandoned` 仅在可取得租约后标记失败；`stage_revision`/`stage_view` 只保留目标与直接父版，父版 pin 前检查可播、可视相同、`preview.mp4`/`poster.jpg` 与 `audio::original` 所需音轨；取消通过 `tokio::select!` 包裹生成 future；报告字段与错误码与交接一致；未改 `render.rs`、`audio.rs`、`store.rs`。
- `tests/preview_worker.rs`：通读全部 1563 行。14 个有效用例 + 1 个 `#[ignore]` 子进程 helper；真实 FFmpeg 用例实际执行 `ffprobe` 帧数/音频与 `ffmpeg -f null -` 完整解码，真实子进程 SIGKILL 用例验证子进程存活时 OS 锁不可得、退出后租约释放才回收；无静默跳过、无过滤/弱化旧断言、未改既有测试或夹具。
- 未跟踪/变更范围：B02-review 内未跟踪的新增仅 `src/preview_tasks/`、`tests/preview_worker.rs` 及基线继承的文档/集成/其它未跟踪目录；`git diff --check` 退出码 0；作者补丁与副本三文件一致。主工作区复核期间只写本报告，未改任何产品/测试/验收基准，未提交。

## 作者未提供的反例、原始输入、实际输出、复现率

隔离副本 `/tmp/opencode/B02-review-probe`（从 B02-review 复制的完整副本，仅新增 `tests/b02_review_probe.rs`；构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B02-review-probe`）。共运行 3 个作者未写的探针，2 通过、1 失败：

1. **失败反例（崩溃替换窗口丢失旧可播预览，复现 2/2，确定性）**
   - **原始输入/状态**：临时 `Store` 新建项目，导入 160×90、25 fps、50 帧、含 AAC 的合成源，保存 `v1`（`Saved`）后在 `revisions/<v1>/` 放入既有可播内容 `preview.mp4=old-playable-movie`、`poster.jpg=old-playable-poster`、`transcript.json=old-transcript`。用 `PreviewTaskCoordinator::submit/start` 将任务持久化为 `Generating`（generation=1）。随后模拟 `complete` 第一次 rename 后、第二次 rename 前进程被杀后的磁盘状态：把 `revisions/<v1>` 改名为 `revisions/.preview-backup-probe`（目标目录不存在），重开 `Store`。
   - **操作**：`recover_abandoned_previews(workspace)` → 预期回收 1 条 `Failed/preview_worker_terminated`；接着 `PreviewWorker::retry_with_generator` 注入 `render_failed` 的失败重试。
   - **实际输出**：回收 1 条、失败重试返回 `Failed/render_failed`，均未增版/动 current；但 `workspace.revision_dir(v1)/preview.mp4` 不存在（断言 `left: None`），旧字节仅存在于 `.preview-backup-probe`（`read_dir` 返回 `[".preview-backup-probe"]`），`preview_status` 为 `Failed`。即重启恢复与失败重试后，旧可播预览在版本路径不可读且备份目录成为无主残留。
   - **首个失败点/影响**：`PreviewTaskCoordinator::complete` 的备份名 `.preview-backup-<uuid>` 不含 revision 标识，`prepare_preview_dir`/`recover_abandoned`/`run_generation` 均不识别或恢复备份；成功重试才会重新渲染修复，失败重试则使该版本在磁盘上无可用预览。未改写源片与版本清单，旧字节仍在磁盘，可通过人工移动备份或后续成功重试恢复，但违反“失败保留旧可播产物 / 重启保留旧可播版本”。
   - **日志**：`/home/k0/Code/.cutline-alpha-targets/B02-review-probe.log`（整组 2 通过/1 失败，退出码 101）；`B02-review-probe-crash-rerun.log`（单用例精确复跑，退出码 101，0 通过/1 失败/2 filtered，复现率 2/2）。
2. **通过探针 P1（真实 FFmpeg 生成中取消，作者只测了受控挂起 generator，1/1 通过）**　以 30 秒 sleep 脚本替换 `engines.ffmpeg` 启动真实 `generate_preview_cancellable`，待子进程 PID 落盘且任务 `Generating` 后取消：5 秒内返回 `Failed/Cancelled`、错误码 `preview_cancelled`、generation=1；`/proc/<pid>` 确认子进程已终止；无 `.render-*/.reuse-*/.remix-*` 暂存残留、无版本目录；随后换回真实 FFmpeg `retry_preview` 成功得到 `Playable/Retried` gen2、同一 `v1` UUID、版本数仍 1、`ffprobe` 50 帧/AAC、全片解码退出 0。
3. **通过探针 P2（新代次正在生成时旧代次晚到，1/1 通过）**　先持久化 gen1 `Generating`，worker 回收无主 gen1 后在 gen2 生成阻塞期间调用 `coordinator.complete/fail(gen1.handle())`：均返回 `Stale`，gen2 task 不变、未写文件；释放 gen2 后 `Playable` gen2，预览字节为 gen2 内容，版本数 1。

## 问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（恢复边界） | `src/preview_tasks.rs` `PreviewTaskCoordinator::complete`（备份/替换段）、`src/preview_tasks/worker.rs` `recover_abandoned`/`run_generation` | 保存既有可播预览的 `v1`；提交并 `start` 一个 `Generating` 任务；模拟 SIGKILL 落在 `rename(destination, .preview-backup-*)` 与 `rename(prepared, destination)` 之间（目标目录缺失、旧目录在随机 `.preview-backup-*`）；重开 Store；`recover_abandoned_previews` 后执行一次失败的 `retry_preview`。见探针 `probe_crash_between_preview_swap_renames_preserves_old_playable_preview`。 | 崩溃恢复后旧可播预览不在 `revisions/<id>/preview.mp4`，失败重试使版本停在 `Failed` 且无可读预览，`.preview-backup-*` 永久残留；不增版、不改 current、不损坏源片与备份字节。 | 让备份可归属到 revision（如 `.preview-backup-<revision_id>` 或崩溃日志记录 revision_id），并在恢复/生成入口对账：目标目录缺失且有备份则先恢复，目标存在且有备份则清理；为“两 rename 之间”和“第二次 rename 后、persist 前”写重启恢复测试（可用模拟崩溃后磁盘状态或故障注入）。 | `preview_worker`（含新增崩溃窗口用例）、`preview_tasks`、`version_preview_lifecycle`、`recovery_faults`；探针 C1 与整组复跑。 |
| 观察（集成约束） | `src/preview_tasks/worker.rs` `RevisionLease`/`recover_abandoned` 与 `src/preview_tasks.rs` 低层 `PreviewTaskCoordinator::submit/start/complete/fail/run_task` | 任何不经过 worker 租约、直接调用协调器 `run_task` 的活跃生成，在另一 worker 执行 `recover_abandoned` 或 `generate` 时会看到租约空闲，被标 `Failed/preview_worker_terminated`（代码核对；作者报告已列为假设）。 | 低层 API 仍公开，若 B03/C05 后续直接使用协调器而非 worker 入口，活跃任务可能被回收/抢占，破坏“活跃任务不被抢”。 | 在交接冻结“生产入口只走 worker 自由函数/`PreviewWorker`”；或把租约下沉到协调器生成入口、将低层测试用 API 收窄为 `#[cfg(test)]`/crate 私有，并加一条直接协调器并发回归。 | 同卡片验证集；B03 接入后的预览/取消回归。 |
| 观察（共享契约脆弱性） | `src/preview_tasks/worker.rs` `stage_view`、`stage_revision` | 当前 `stage_view` 复制 `render.rs`/`reuse.rs`/`audio::original` 对 `current`、revisions、`preview.mp4`/`poster.jpg`/`original.m4a` 的假设；D01 修改 `render::stage`/`reuse` 读取契约时可能静默失配。 | 现阶段已核对目标与父版隔离正确，但后续改 `render.rs` 若新增其他 revision 读取会绕过该只读视图。 | 维持作者登记的最小共享补丁建议：`render::stage` 显式接收 `reuse_parent`/允许 revisions 列表；D01 动 `render.rs` 时必须同步复核并复跑 `preview_worker`/`version_preview_lifecycle`。 | `preview_worker`、`version_preview_lifecycle`、D01 相关导出/渲染测试。 |

补充观察（静态核对，非阻断）：`report_while_owned_elsewhere` 在租约被占但尚未出现活跃任务时会等待约 50 ms 后返回 `outcome=Active`（可能伴随 `state=saved`）；若所有者恰在等待窗口内完成，可能返回 `outcome=Active` 而 `state=playable`。当前不改状态且 `state`/文件字段权威，但 B03 映射 `commit.preview_state` 时应以 `state` 为准，必要时后续收紧该分支。

## 独立运行命令、计数和环境缺项

环境：Linux；`cargo 1.100.1`、`rustc 1.100.1`、`ffmpeg/ffprobe n9.1`、`node v26.15.0`；构建统一 `CARGO_BUILD_JOBS=3`，未放 `/tmp` 构建；复核目标目录 `/home/k0/Code/.cutline-alpha-targets/target-B02-review`（探针另用 `target-B02-review-probe`）。以下命令均在隔离副本运行，主工作区未构建、未改文件：

| 命令 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 日志 |
|---|---|---|---|
| `cargo test --locked --no-fail-fast --test preview_worker --test preview_tasks --test version_preview_lifecycle --test recovery_faults` | 0 | 总计 **44 / 0 / 2 / 0**；`preview_worker` 14/0/1（ignored 为子进程 helper）、`preview_tasks` 14/0/0、`version_preview_lifecycle` 10/0/0、`recovery_faults` 6/0/1（ignored 为 `t26b_subprocess_helper`） | `/home/k0/Code/.cutline-alpha-targets/B02-review-card-tests.log` |
| `cargo check --locked --tests` | 0 | 编译检查全部测试目标通过，0 错误 | `/home/k0/Code/.cutline-alpha-targets/B02-review-check-tests.log` |
| `cargo test --locked --no-fail-fast --test regression_faults --test project_task_mcp --test mcp_stdio --test session_commit` | 0 | 总计 **41 / 0 / 0 / 0**（8 + 1 + 22 + 10） | `/home/k0/Code/.cutline-alpha-targets/B02-review-related.log` |
| 探针整组 `cargo test --locked --no-fail-fast --test b02_review_probe`（隔离副本 `/tmp/opencode/B02-review-probe`） | 101 | **2 / 1 / 0 / 0**（P1、P2 通过；C1 失败） | `/home/k0/Code/.cutline-alpha-targets/B02-review-probe.log` |
| 探针 C1 精确复跑 `cargo test --locked --test b02_review_probe probe_crash_between_preview_swap_renames_preserves_old_playable_preview -- --exact` | 101 | 0 / 1 / 0 / 0（2 filtered） | `/home/k0/Code/.cutline-alpha-targets/B02-review-probe-crash-rerun.log` |

环境缺项与未测项：仅 Linux 实测；macOS/Windows 的 `File::try_lock`/路径/崩溃行为未测；真实 Final Cut Pro、真实宿主（Codex/Claude Code/桌面）、中文口播素材、前端构建与浏览器验收未测；MCP/HTTP/Pi/桌面服务尚未接线 worker（属 B03/C05，未伪装为已接）；未调用真实 `audio::audition`/`trial_audio` 混音（只验证试听源 helper 与父版 remix 真实输出）；探针 C1 使用“模拟崩溃后的磁盘状态”而非在两次 rename 间计时发 SIGKILL，但磁盘状态与恢复入口等价，且真实子进程生成中 SIGKILL 回收由作者用例和探针 P1 覆盖；未运行全仓所有测试目标；作者声称的 3 次 `preview_worker` 重复运行本轮只独立跑 1 次。

## 是否允许下游接手，以及明确限制

- **当前不允许把本候选作为已验收实现合并或解锁 B03/C05 正式验收**（“返工”结论；按总调度“卡片未验收不解锁依赖它的实施工作”）。B03/C05 可基于已冻结接口先做本地适配/测试准备，但合入与联调必须等上表普通问题修复并在最新集成副本复验通过。
- **合并方式限制**：只应用 `/home/k0/Code/.cutline-alpha-artifacts/B02/B02.patch` 或等价三文件改动到最新集成副本，重新运行卡片验证集与 `cargo check --locked --tests`；不要把旧 B02 副本整目录覆盖主区，否则会回退 A03/A04 在主区的后续修复。
- **接口限制（修复后仍适用）**：B03 只把已提交 `commit.revision_id` 交给 `generate_preview`/`retry_preview`/`recover_abandoned_previews`（或 `PreviewWorker`），不得经低层 `PreviewTaskCoordinator::run_task` 绕过租约；先回收无主任务再生成，纯工程导出绝不调用 worker，`commit.preview_state` 以报告结构化 `state` 为准；C05 先用 `ensure_preview` 确认 `playable`，失败按 `report.error` 展示并用 `retry_preview` 重试同一 UUID，默认 mix 试听源 `preview.mp4`、非默认 mix 且保留原声时 `original.m4a`；任何读取/生成只允许针对明确 revision 及其父版，不跟随 current；共享 `render.rs` 若被 D01 修改须重新复核 `stage_view` 假设。

---

# B02　独立复核　第 2 轮（返工复核）

- 复核人及被复核候选身份　独立复核 subagent（第 2 轮）。被复核候选 `/home/k0/Code/.cutline-alpha-work/B02-review` 已与作者返工副本 `/home/k0/Code/.cutline-alpha-work/B02` 同步一致（`diff -qr` 无差异）；作者报告 `docs/evidence/alpha/B02.md` 已追加“第 2 轮（返工）”。三文件为：`src/preview_tasks.rs`（888 行，`+331/-30` 相对基线，权限保持 755）、`src/preview_tasks/worker.rs`（804 行，0644）、`tests/preview_worker.rs`（2151 行，0644）。独立核对 SHA-256 为 `31b9da91…f23cd` / `b8394edd…e578` / `5a42bb49…d5af2a`，与作者报告及 `/home/k0/Code/.cutline-alpha-artifacts/B02/final/` 副本一致；`B02.patch`（3429 行，仅三文件）对当前主工作区 `git apply --check` 退出码 0；`git diff --check` 退出码 0。主工作区复核期间只追加本复核报告，未改产品/测试/验收基准，未提交。
- 结论　**返工（剩余问题为普通级）**。第 1 轮阻断的替换窗口崩溃反例已修复并由原封不动的复核探针转绿；新的归属备份/marker/暂存命名、`preview_lock` 串行化、`reconcile_preview_storage` 在两替换窗口、首次安装、无归属备份单 revision、显式 `recover_abandoned`/`generate`/`retry`/缓存命中入口、真实 FFmpeg 取消、并发与锁顺序、状态一致返回、低层协调器边界说明和 D01 复审约束均已独立验证。但按本轮复核重点继续构造的 4 个边界反例仍失败：旧版无归属备份在“目标已存在未提交新目录”（旧代码第二次 rename 后崩溃）时未恢复旧可播产物，旧字节继续孤立在 `.preview-backup-*`；备份路径为普通文件或符号链接时未做类型/符号链接校验，可令已提交缓存命中返回 `ENOTDIR`，或把普通文件/跨 revision 符号链接搬成 revision 目录。两项均在 `src/preview_tasks.rs` 恢复对账范围内，修复很小，需复验后再允许正式合入。

## 独立推导的预期与本轮复核重点

1. **替换窗口恢复（含旧版歧义边界）**　任何未提交（`Pending/Generating/Failed`）替换都必须保留或恢复旧可播预览到 `revisions/<revision_id>/preview.mp4`，清除本次未提交目标、marker、归属暂存与旧备份；已提交（`Playable` 且文件存在）必须保留新目标并清理旧备份/marker/暂存。新代码全部使用 revision 归属名；旧版无归属 `.preview-backup-*` 仅在单 revision、唯一 active 任务、目标缺失、唯一候选时可恢复，多 revision/多 active/多候选不得误抢或误删。复核额外要求：同样无歧义的旧版备份在“目标已存在未提交新目录”时也应识别未提交目标并恢复旧备份；已提交状态不应留下可明确归属的旧备份；恢复/清理不得改动其他 revision 的备份与活跃任务。
2. **路径与文件类型安全**　`.preview-backup-<uuid>`、`.preview-swap-<uuid>.json`、`.preview-install-<uuid>-*`、`.preview-marker-<uuid>-*` 均由 UUID 生成，不拼接用户输入；恢复前应确认“备份”是真实目录而非普通文件或符号链接，清理用能区分文件/目录/符号链接的删除；损坏/错 revision 的 marker 不得把未提交目录标成可播，也不得删除旧可播字节；特殊文件名、缺失、损坏 marker 与不存在 revision 均应安全拒绝或保留诊断。
3. **入口对账与状态返回**　`recover_abandoned` 仅在可取得版本租约时对账并回收 active 任务；`generate/retry` 在租约内先恢复未提交替换再判断状态；缓存命中只做已提交清理、绝不回滚可播目标；`acquire_lease_or_report` 在 active 状态立即返回 `Active`（`state` 为 `pending/generating`），非 active 状态有界等待后可返回 `Cached/Failed` 或明确错误，不得出现 `Active/saved` 这类不一致报告；纯工程导出仍不触发 worker、租约或目录，且不新增 Revision、不调用 `publish`/`save_revision_only`。
4. **并发与锁顺序**　`preview_lock`（workspace 级）与 revision 租约/状态锁顺序必须无环：worker 先持 revision 租约，再经 `reconcile_preview_storage`/`complete` 取 `preview_lock`，而 `complete` 在 `preview_lock` 内取状态更新锁；无反向获取路径。不同 revision 并发安装不得混用备份，活跃任务（含 Pending/Generating）不可被另一 worker 回收或抢占。
5. **边界文档**　低层 `PreviewTaskCoordinator` 必须明确标为不取 revision 租约的测试/显式恢复原语，B03/C05 生产入口只能走 worker；`stage_view` 依赖 `render::stage`/`reuse::stage` 现状，D01 修改共享渲染读取契约必须复审并复跑本卡测试。作者本轮已在类型/模块/`stage_view` 文档和报告写入上述限制，文字上足以约束（尚未用私有可见性强制）。

## 核对过的变更和未跟踪文件

- `src/preview_tasks.rs`（相对第 1 轮新增约 331 行）：通读全部 888 行。核对 `PreviewTaskCoordinator` 既有 `submit/retry/start/fail/run_task` 语义与持久化字段未变；`complete` 新增 `preview_lock`、先对账、写 `.preview-swap-<id>.json` marker、固定归属备份 `.preview-backup-<id>`、归属暂存/marker 临时名前缀；成功先删备份再删 marker；Stale/Err 均先对账回滚再按原逻辑返回/记失败；`reconcile_preview_storage`/`reconcile_swap_files` 按 `preview_status(...).is_playable()` 判定 committed，已提交保留新目标并清理，未提交优先恢复归属备份、首次安装无旧目标时按 marker `destination_existed=false` 丢弃未提交新目录；legacy 备份采用单 revision/唯一 active/目标缺失/唯一候选窄规则；`remove_path` 可区分目录/文件/符号链接。发现并验证两处对账边界缺陷见问题表（legacy 目标存在未恢复；备份类型未校验/已提交清理用 `remove_dir_all`）。
- `src/preview_tasks/worker.rs`（相对第 1 轮新增约 55 行）：通读全部 804 行。`run_generation` 在 Playable+文件命中前只做 committed 清理并二次确认后 `Cached`；租约获取改为 `acquire_lease_or_report`（active 即返 `Active`，非 active 200 ms 内重试租约，超时按 state 返 `Cached/Failed` 或明确错误）；持租约后先对账再回收无主 active、提交/重试；`recover_abandoned` 扫描所有 revision 中 active 或存在替换残留者，200 ms 等租约后持租约对账再标 `Failed/preview_worker_terminated`；模块文档说明低层协调器不持租约、B03/C05 必须走 worker；`stage_view` 文档记录 D01 复审约束；未调用 `save_revision_only`/`publish`（`preview_tasks.rs` 中仅既有 `commit_revision_only` 方法保留，worker 未调用）。
- `tests/preview_worker.rs`（2151 行）：新增 9 个崩溃恢复/对账/租约状态用例（23 通过 + 1 个 ignored 子进程 helper）；比对第 1 轮副本确认旧测试断言未被删除或弱化，仅增强并发 outcome/state 断言、重试断言附错误输出、测试内 Store 重开改为 2 s 重试 `open_store_eventually`（注释说明只吸收并行测试 fork 继承锁 fd 的短暂窗口，真实占用仍超时 panic，不属静默跳过）。无新增业务 ignored/过滤/静默跳过。
- 未跟踪/范围：B02 仅三文件；`B02.patch`/`rework.patch`/`final/`/`round1/` 与报告一致；B02-review 副本仍不含主区后续其它卡变更（主区已继续合入 A04/B01/C01 等），集成仍只应用 B02 补丁。

## 作者未提供的反例、原始输入、实际输出、复现率

隔离副本 `/tmp/opencode/B02-review-round2-probe`（由最新 B02-review 复制，仅新增复核探针 `tests/b02_review_probe.rs`；构建目标 `/home/k0/Code/.cutline-alpha-targets/target-B02-review-round2-probe`，`CARGO_BUILD_JOBS=3`）。探针共 10 个：**6 通过 / 4 失败**，整组独立运行 2 次均 6 通过/4 失败（退出码 101×2；失败均为确定性磁盘状态，复现率 2/2）。日志 `B02-review-round2-probe.log`、`B02-review-round2-probe-rerun.log`。

**第 1 轮反例复验（转绿）**
- `probe_crash_between_preview_swap_renames_preserves_old_playable_preview`：复跑第 1 轮原字符输入（单 revision、任务 `Generating`、旧目录移到旧版无归属 `.preview-backup-probe`、目标缺失、重开 Store、`recover_abandoned_previews` 后失败重试）。新代码实际恢复 `preview.mp4=old-playable-movie`、`poster.jpg`、`transcript.json` 到 `revisions/<v1>`，旧备份被移回，任务 `Failed/preview_worker_terminated`；失败重试后旧字节仍在且无 marker/备份残留，版本数/current 不变。**通过（2/2）**。

**本轮新增失败反例（4 项）**
1. **`probe_legacy_backup_with_uncommitted_destination_preserves_old_playable`（旧版无归属备份 + 第二次 rename 后崩溃，复现 2/2）**
   - 原始状态：新建项目/`v1`（160×90、25 fps、50 帧合成源）；`revisions/<v1>/` 含 `preview.mp4=old-playable-movie`、`poster.jpg=old-playable-poster`；`PreviewTaskCoordinator::submit/start` 持久化 `Generating` gen1；模拟旧第 1 轮代码第二次 rename 后、persist 前崩溃：把旧目录改名为无归属 `.preview-backup-probe`，再创建 `revisions/<v1>/` 写入未提交的 `preview.mp4=new-uncommitted-movie`、`poster.jpg=new-uncommitted-poster`（无 marker，与旧代码一致）；重开 Store 后调用 `recover_abandoned_previews`。
   - 期望与实际：期望在单 revision/唯一 active/唯一无归属备份仍无歧义时恢复旧可播字节并清理旧备份（或将未提交新目录安全清理且旧字节可恢复）；实际任务被标 `Failed`，`v1/preview.mp4` 读到 `new-uncommitted-movie`（`left: Some([...new-uncommitted...])`, `right: Some([...old-playable...])`），`legacy=true` 仍孤立存在。失败重试后旧字节仍只在 `.preview-backup-probe`，版本路径无旧可播内容。
   - 首因：`reconcile_swap_files` 未提交分支对 legacy 候选额外要求 `!destination.exists()`；旧代码在第二次 rename 后崩溃时目标已存在（未提交新目录），于是既不选 legacy 备份，也没有 marker 可丢弃目标，旧可播字节保持孤立。相关：即便已提交 `Playable`，已提交分支也不清理 legacy 备份，可能长期残留（静态核对，未另列失败断言）。
2. **`probe_regular_file_backup_does_not_break_committed_cache_hit`（备份路径为普通文件破坏已提交缓存命中，复现 2/2）**
   - 原始状态：`v1` 经受控生成已 `Playable`（`preview.mp4=good-movie`、`poster.jpg=good-poster`）；在 `revisions/.preview-backup-<v1>` 放置普通文件 `b"foreign-regular-file"`（模拟外来/损坏残留）；调用 `generate_with_generator`（generator 会 panic，确认不得触发渲染）。
   - 实际输出：返回 `Err(Not a directory (os error 20))`，而非 `Cached`；首因 `reconcile_swap_files` 已提交分支 `fs::remove_dir_all(&backup)?` 对普通文件返回 `ENOTDIR`，使缓存命中路径报错、旧可播文件虽未被删但调用失败。
3. **`probe_regular_file_backup_is_not_adopted_as_revision_directory`（普通文件备份被搬成 revision 目录，复现 2/2）**
   - 原始状态：`v1` 任务 `Generating`、目标目录不存在；在 `revisions/.preview-backup-<v1>` 放置普通文件 `b"not-a-directory"`；重开 Store 调 `recover_abandoned_previews`。
   - 实际输出：`reconcile_swap_files` 仅以 `backup.exists()` 判定并把该普通文件 `rename` 到 `revisions/<v1>`；实际 `symlink_metadata` 显示 `v1` 目录成为普通文件（`is_file: true, len: 15`），assert 失败。后续 `prepare_preview_dir` 会因目标非目录失败，使 revision 预览路径被非目录占位。
4. **`probe_symlink_backup_is_not_cross_linked_to_another_revision`（符号链接备份被采纳为 revision 目录，复现 2/2）**
   - 原始状态：项目 `v1`、`v2`（`v2` 目录含 `preview.mp4=v2-movie`、`poster.jpg=v2-poster`）；`v1` 任务 `Generating`、目标不存在；创建符号链接 `revisions/.preview-backup-<v1>` → `revisions/<v2>`；重开 Store 调 `recover_abandoned_previews`。
   - 实际输出：符号链接被 `rename` 为 `revisions/<v1>`；`v1` 目录成为指向 `v2` 的符号链接（`is_symlink: true`），`v1/preview.mp4` 可经链接读到 `v2` 字节（虽然状态仍 `Failed` 不可播）；`v2` 原始字节未被删改。根因同 3：`backup.exists()` 跟随符号链接且未校验 `symlink_metadata` 真实目录。

**本轮新增通过探针（6 项，均 1/1，整组两次均通过）**
- `probe_corrupt_marker_with_uncommitted_destination_is_not_playable`：损坏 JSON marker + 未提交首次目标存在 → 回收后任务 `Failed`、状态非 `Playable`、损坏 marker 被清理、失败重试仍未误标可播。
- `probe_concurrent_two_revision_installs_keep_owned_bytes_and_no_leftovers`：两 revision 并发安装各自写入正确字节，无 `.preview-*` 残留，无死锁/混用备份。
- `probe_lease_wait_returns_failed_and_pending_consistently`：外部持租约时，`Failed` revision 200 ms 有界返回 `Failed/Failed` 且不触发 generator；`Pending` revision 立即返回 `Pending/Active`，不误报 `Active/saved`。
- `probe_old_generation_result_rejected_while_new_generation_is_generating`：gen2 正在生成时旧 gen1 `complete/fail` 均 `Stale`，gen2 字节保留（第 1 轮探针，仍通过）。
- `probe_real_ffmpeg_cancel_kills_child_cleans_staging_and_retry_recovers`：真实 FFmpeg 取消立即返回 `Failed/Cancelled`、子进程终止、渲染暂存清理、失败后真实 FFmpeg 重试同 UUID 生成可解码 50 帧 AAC（第 1 轮探针，仍通过）。
- 第 1 轮崩溃探针转绿见上。

## 问题表（第 2 轮剩余）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（旧版恢复边界） | `src/preview_tasks.rs` `reconcile_swap_files`（legacy 候选选择 `!destination.exists()`、已提交分支未处理 legacy） | 单 revision、唯一 active 任务、唯一真实目录型无归属 `.preview-backup-*`；模拟旧版第二次 rename 后崩溃：目标目录已存在未提交新 `preview.mp4`、无 marker；重开 Store 调 `recover_abandoned_previews` 后再做失败重试。见探针 `probe_legacy_backup_with_uncommitted_destination_preserves_old_playable`。 | 旧可播字节继续孤立在 `.preview-backup-*`，版本路径是未提交新内容且状态 `Failed`；失败重试后仍无旧可播产物；不增版/不改 current/不损坏源片。已提交 `Playable` 下 legacy 备份亦不清理（静态核对）。 | 在单 revision、唯一 active 为目标、唯一 legacy 候选且经 `symlink_metadata` 确认真实目录时，即使 `destination` 存在也按未提交处理：删除未提交目标并恢复 legacy（与归属备份窗口 2 一致）；已提交且无歧义时可清理 legacy，歧义时继续保留不猜。补窗口 1/2、首次安装、已提交残留及多 revision/multi-active 不误删测试。 | `preview_worker`（含新增 legacy 窗口测试）、`preview_tasks`、`version_preview_lifecycle`、`recovery_faults`；复核探针 10 项（原 C1 + 新增 N1 转绿）。 |
| 普通（路径/文件类型安全） | `src/preview_tasks.rs` `reconcile_swap_files`（归属备份 `backup.exists()` 与 `fs::remove_dir_all(&backup)?`、legacy 候选过滤）、`remove_path` 未用于备份清理 | (a) 已提交可播 `v1` 下 `revisions/.preview-backup-<v1>` 为普通文件后调 `generate`（缓存命中路径）；(b) 未提交 `Generating`、目标缺失、归属备份为普通文件或指向另一 revision 目录的符号链接后 `recover_abandoned_previews`。见探针 `probe_regular_file_backup_does_not_break_committed_cache_hit`、`probe_regular_file_backup_is_not_adopted_as_revision_directory`、`probe_symlink_backup_is_not_cross_linked_to_another_revision`。 | (a) 缓存命中返回 `Err(Not a directory)` 而非 `Cached`；(b) 普通文件/符号链接被搬成 `revisions/<id>`，revision 目录成为文件或指向另一 revision 的跨链接（状态仍 failed，其他 revision 字节未删）。来源可为损坏残留/外来文件/符号链接。 | 选择任何备份前用 `symlink_metadata` 要求 `file_type().is_dir()` 且非符号链接（归属与 legacy 均适用）；失败则保留残留并返回明确诊断/不影响可播缓存命中，绝不 `rename` 成 revision 目录；清理统一用 `remove_path`（对文件/目录/符号链接安全），`complete` 成功清理也改用 `remove_path`；补普通文件、指向他版目录符号链接、损坏 marker 目录型残留测试。 | 同上；复核探针 3 项转绿、原 C1 与全部作者用例保持通过。 |
| 观察（已记录限制，非本轮阻断） | `src/preview_tasks.rs` 类型文档、`src/preview_tasks/worker.rs` 模块文档/`stage_view` 文档、作者报告第 2 轮 | 低层 `PreviewTaskCoordinator::submit/start/complete/run_task` 仍公开且不取 revision 租约；混用低层直接启动与 worker 回收没有自动保护。 | 作者已在文档与交接明确 B03/C05 只能走 worker/自由函数，当前仓库无生产调用低层启动；但 API 未强制，后续维护误用风险仍在。 | 继续保持交接冻结；后续可收窄低层可见性或加显式 `ProductionEntry` 包装/测试约束；本轮不要求改既有测试兼容性。 | B03/C05 接入后的预览/取消回归；卡片验证集。 |
| 观察（边界语义） | `src/preview_tasks/worker.rs` `acquire_lease_or_report`/`recover_abandoned` 200 ms `LEASE_WAIT`、`src/preview_tasks.rs` marker 文件名设为目录等特殊项 | 活跃 owner 若在提交任务前被另一 revision 的 `preview_lock` 长时安装阻塞 >200 ms，同版 peer 会收到明确“占用/尚未出现”错误而非 `Active`；`.preview-swap-<id>.json` 若为目录，`marker_path.is_file()` 为假且前缀清理不匹配，writer 可能持续失败。 | 前者不产生重复生成且返回明确错误，B03 可重试；后者仅在恶意/损坏残留时阻塞该 revision 安装，不影响旧可播字节（仍保留）。 | 文档明确 200 ms 有界错误可重试；可把 marker/backup 特殊类型统一纳入对账拒绝与清理；补超时错误与 marker 目录用例（非阻断）。 | 卡片验证集；后续并发/异常文件回归。 |

## 独立运行命令、计数和环境缺项（第 2 轮）

环境：Linux；`cargo 1.100.1`、`rustc 1.100.1`、`ffmpeg/ffprobe n9.1`、`node v26.15.0`；构建 `CARGO_BUILD_JOBS=3`，未放 `/tmp`；复核构建目标 `/home/k0/Code/.cutline-alpha-targets/target-B02-review-rework`（探针目标 `target-B02-review-round2-probe`）。均在隔离副本运行，未改主工作区产品/测试：

| 命令 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 日志 |
|---|---|---|---|
| `cargo test --locked --no-fail-fast --test preview_worker --test preview_tasks --test version_preview_lifecycle --test recovery_faults` | 0 | 总计 **53 / 0 / 2 / 0**；`preview_worker` 23/0/1（ignored 为子进程 helper）、`preview_tasks` 14/0/0、`recovery_faults` 6/0/1、`version_preview_lifecycle` 10/0/0 | `/home/k0/Code/.cutline-alpha-targets/B02-review-rework-card-tests.log` |
| `cargo check --locked --tests` | 0 | 全部测试目标编译检查通过，0 错误 | `/home/k0/Code/.cutline-alpha-targets/B02-review-rework-check-tests.log` |
| `cargo test --locked --no-fail-fast --test regression_faults --test project_task_mcp --test mcp_stdio --test session_commit` | 0 | 总计 **41 / 0 / 0 / 0**（8 + 1 + 22 + 10） | `/home/k0/Code/.cutline-alpha-targets/B02-review-rework-related.log` |
| 连续 5 次 `cargo test --locked --test preview_worker`（默认并行） | 每次 0 | 5/5 次均 23 通过 / 0 失败 / 1 忽略 / 0 跳过 | `B02-review-rework-preview-worker-loop-{1..5}.log` |
| 探针整组 `cargo test --locked --no-fail-fast --test b02_review_probe`（`/tmp/opencode/B02-review-round2-probe`，独立跑 2 次） | 101 / 101 | 每次 **6 / 4 / 0 / 0**（4 个失败为 legacy 目标存在、普通文件缓存、普通文件 adopted、符号链接 adopted；失败复现 2/2） | `B02-review-round2-probe.log`、`B02-review-round2-probe-rerun.log` |
| `git diff --check`；`git apply --check /home/k0/Code/.cutline-alpha-artifacts/B02/B02.patch`（当前主区） | 0 / 0 | 无空白错误；最终三文件补丁可应用 | 本轮终端与补丁核对 |

环境缺项与未测项：仅 Linux 实测；macOS/Windows 的 `File::try_lock`/路径/改名/崩溃恢复未测；真实 Final Cut Pro、真实宿主、真实中文口播素材、前端构建/浏览器未测；MCP/HTTP/Pi/桌面服务尚未接线 worker（属 B03/C05）；未调用真实 `audio::audition`/`trial_audio` 混音；未运行全仓全部测试目标；两个替换窗口仍以等价崩溃磁盘状态＋重开 Store 确定性注入，未在真实进程两次 rename 指令间计时刻发 SIGKILL；作者声称连续 20 次 `preview_worker` 通过，本轮独立复跑 5 次通过，未复跑 20 次；探针的特殊文件/符号链接/旧版备份状态为构造的反例输入，不是既有用户数据。

## 是否允许下游接手，以及明确限制（第 2 轮）

- **当前仍不允许把候选作为已验收实现合并或解锁 B03/C05 正式签收**（本轮结论“返工”）。第 1 轮阻断问题已闭环，新格式归属备份在正常两窗口/首次安装/已提交清理均通过；剩余两项普通问题集中在旧版无归属备份的目标存在窗口与备份路径特殊文件/符号链接校验，修复范围小且不影响已稳定的对外 worker 报告/错误码接口。B03/C05 可继续按接口做本地适配与测试准备，但合并/联调须等修复并复验通过。
- **合并方式限制**：只把 `B02.patch`（或修复后的等效三文件补丁）应用到最新集成副本并重跑卡片验证集、`cargo check --locked --tests` 与复核探针；不得用隔离副本整目录覆盖主区，避免回退主区后续 A04/B01/C01 等变更（本轮 `B02.patch` 对当前主工作区 `git apply --check` 通过，但修复后补丁需重查）。
- **接口/使用限制**：B03/C05 只能经 `preview_tasks::worker`/`PreviewWorker`/自由函数入口，不得直接调用低层 `PreviewTaskCoordinator::start/complete/run_task` 绕过 revision 租约；租约被占且尚未出现 active 状态时 200 ms 后可能返回明确忙碌错误，调用方应重试或展示明确状态而非自行生成；B03 只传已提交 `commit.revision_id`，纯工程导出不得调用 worker，`commit.preview_state` 以 `state` 为准；C05 先 `ensure_preview` 检查 `playable`，失败按 `error` 展示并用 `retry_preview` 重试同一 UUID，试听源按默认/非默认 mix 取 `preview.mp4`/`original.m4a`；多 revision/多 active 的旧版无归属备份仍按保守策略保留人工处理（新代码不应再有此类无归属备份）；`stage_view` 依赖共享渲染读取契约，D01 改 `render.rs`/`reuse.rs` 必须同步复审并复跑 `preview_worker`/`version_preview_lifecycle`。
- **修复后最小复验集**：`preview_worker`、`preview_tasks`、`version_preview_lifecycle`、`recovery_faults`（当前 53/0/2）；`cargo check --locked --tests`；`regression_faults`/`project_task_mcp`/`mcp_stdio`/`session_commit`（41/0/0）；作者新增 9 个崩溃/对账用例；复核探针 10 项（预期 10/10，其中 `probe_crash_between_preview_swap_renames_preserves_old_playable_preview`、legacy 窗口与 3 个普通文件/符号链接用例全绿）；仍须如实标注 macOS/Windows、真实 NLE/宿主与服务入口未测。

---

# B02　独立复核　第 3 轮（返工复核）

- 复核人及被复核候选身份　独立复核 subagent（第 3 轮）。被复核候选 `/home/k0/Code/.cutline-alpha-work/B02-review` 已与作者副本 `/home/k0/Code/.cutline-alpha-work/B02` 同步一致（`diff -qr` 无差异）；主工作区 `docs/evidence/alpha/B02.md` 已追加“第 3 轮（返工）”。三文件：`src/preview_tasks.rs`（935 行，权限 755，相对基线 `+385/-37`）、`src/preview_tasks/worker.rs`（804 行，0644）、`tests/preview_worker.rs`（2477 行，0644）。独立核对 SHA-256 为 `68c66f27…ff425f` / `29bba953…63c2cfc` / `d9b0d583…2e68beb`，与作者报告及 `/home/k0/Code/.cutline-alpha-artifacts/B02/final/` 一致；`B02.patch`（3828 行，仅三文件）对当前主工作区 `git apply --check` 退出码 0；`rework-r3.patch` 688 行；`git diff --check` 退出码 0。主工作区复核期间只追加本复核报告，未改产品/测试/验收基准，未提交。
- 结论　**返工（剩余 1 个普通级状态归属问题）**。第 2 轮两项普通问题（旧版无归属备份遇到未提交目标、普通文件/符号链接备份与畸形残留）已修复，第 1 轮原探针（3/3）、第 2 轮原探针（10/10）全部转绿；新归属备份、两替换窗口、首次安装、已提交清理、旧版无归属单 revision 的未提交恢复/已提交清理、多 revision 不误删、marker 目录/错 revision、目标符号链接拒绝、真实 FFmpeg 取消、租约等待、纯工程导出等均独立通过。但继续审查“已提交残留 + 已完成文件丢失”状态时发现并复现 1 个新反例：崩溃后残留的已提交目标备份（`.preview-backup-<id>` + marker）在随后 `preview.mp4` 被删除时会优先于 `preview_missing` 对账恢复，把旧备份字节重新装为 `Playable` 并返回 `Cached`（generation 不变、不调用生成器），掩盖已完成预览丢失并让旧字节覆盖当前状态。该问题在恢复状态判定范围内，需最小修复后复验。

## 独立推导的预期与本轮复核重点

1. **第 2 轮两项问题**　（a）旧版无归属备份：单 revision、唯一 active 目标、唯一真实目录候选时，无论目标缺失还是存在未提交新目录，均应恢复旧可播备份并安全丢弃未提交目标；已提交 `Playable` 且单 revision、唯一真实目录候选时应清理旧遗留备份；多 revision/多 active/多候选/畸形非目录必须不猜测、不误删。（b）路径安全：备份、marker、目标目录、`preview.mp4`/`poster.jpg`/原声音轨均以 `symlink_metadata` 判断真实目录/普通文件且非符号链接；清理统一 `remove_path`，符号链接只删链接自身；普通文件/符号链接/跨 revision 链接不得被搬成 revision 目录，也不得删除其他 revision 字节；`prepare_preview_dir`/`complete` 拒绝非真实目录目标；缓存/报告/`stage_view` 不跟随符号链接。
2. **状态归属与已完成文件丢失**　“未提交替换窗口崩溃”对应持久化的 `Pending/Generating`（或旧项目无记录）状态；已提交 `Playable` 后的崩溃残留属于旧备份/清理未完成。若已提交预览文件随后丢失（R03 要求推导 `preview_missing` 并可重试恢复），对账不得把旧备份当成当前提交恢复为 `Playable/Cached`；应清理旧的残留备份/marker 并保留 `Failed/preview_missing`，由 `generate`/`retry` 生成新代次安装新字节（generation 递增、调用生成器）。旧结果只能影响自身，不得以旧 generation 的字节冒充当前缓存命中。
3. **并发/幂等/路径与其他边界**　`preview_lock` 与 revision 租约/状态锁顺序保持无环；旧版恢复只在单 revision/唯一真实目录候选条件下操作，其他 revision 的归属备份与内容不得被删除或改动；路径均由 UUID 生成、无用户输入穿越；marker/暂存/备份名称固定前缀清理，符号链接不跟随；损坏 marker/错 revision marker/目录 marker 安全忽略并清理；TOCTOU 仅在外部并发改写工作区文件系统时存在检查-使用窗口（正常 Store 排他与 `preview_lock` 下无内部并发路径）。
4. **无回归**　作者第 3 轮报告声明 worker 对外签名、五态、错误码、租约与协调器 API 不变；纯工程导出不触发 worker，worker 仍不调用 `save_revision_only`/`Workspace::publish`；共享 `render.rs`/`reuse.rs`/`store.rs` 未改；D01 复审约束继续有效。

## 核对过的变更和未跟踪文件

- `src/preview_tasks.rs`（935 行，相对第 2 轮 +47 行级修改）：通读全部；新增 `path_entry_exists`/`is_real_directory`/`is_regular_file`/`read_swap_marker`，`preview_exists`/`preview_status` 判定改用真实目录+普通文件不跟随链接；`preview_swap_artifacts_exist` 增加真实目录型 legacy 备份检测；`reconcile_swap_files` 已提交分支用 `remove_path` 清理归属备份、单 revision 唯一真实目录 legacy 备份、marker 与暂存；未提交分支允许 legacy 在目标存在时恢复并在恢复前 `remove_path(destination)`；畸形目标备份（普通文件/符号链接）用 `remove_path` 安全删除且不计入 legacy；legacy 候选只取真实非符号链接目录；marker 目录/符号链接/损坏/错 revision 以 `read_swap_marker` 返回 `(None, true)` 后安全清理；`prepare_preview_dir` 用 `symlink_metadata` 拒绝非真实目录目标，`complete` 更新前再次校验目标与备份路径且成功清理改用 `remove_path`；`PreviewReconcileReport` 新增 `removed_committed_legacy_backup`/`removed_malformed_backups`。发现剩余状态归属缺陷见问题表；另静态核对：`PreviewReconcileReport` 虽 `#[derive(Default)]` 但字段无 `#[serde(default)]`，作者报告“serde 默认兼容旧 JSON 读数”不准确（该结构当前未被持久化/反序列化旧 JSON，仅报告描述问题）；`reconcile_preview_storage` 文档注释仍写 legacy 仅“destination is missing”，与第 3 轮实际行为不符（文档陈旧）。
- `src/preview_tasks/worker.rs`（804 行）：仅将 `preview_path.is_file()`、`fs::metadata`、`dir.join("preview.mp4").is_file()`、`poster.jpg`/原声 stem 的存在判断统一换为 `is_regular_file`/`symlink_metadata`；核心租约、200 ms 等待、`recover_abandoned`、`run_generation`、`stage_view`、`audition_audio_source*` 逻辑未变；未调用 `save_revision_only`/`Workspace::publish`。
- `tests/preview_worker.rs`（2477 行，相对第 2 轮 +326 行）：新增 8 个用例（legacy 目标存在恢复、已提交 legacy 清理、普通文件缓存命中、普通文件不搬入、符号链接目标/legacy 不跨 revision、marker 目录安全拒绝清理、错 revision marker、目标符号链接在 `complete` 拒绝）；总 31 通过 +1 ignored helper；比对第 2 轮副本仅追加新测试与用例内辅助，旧断言未被弱化/删除，无新增业务忽略/过滤/静默跳过。
- 未跟踪/范围：B02 补丁仅三文件；`B02.patch`/`B02-round2.patch`/`rework-r3.patch`/`final/`/`round2/` 与报告一致；主区只追加本复核报告。未修改 `render.rs`/`reuse.rs`/`store.rs`/`project.rs` 或既有夹具。

## 作者未提供的反例、原始输入、实际输出、复现率

隔离探针副本：第 1 轮原探针 `/tmp/opencode/B02-review-probe`（3 用例）、第 2 轮原探针 `/tmp/opencode/B02-review-round2-probe`（10 用例，另追加本轮 2 个新探针为 12 用例），均已 rsync 同步到第 3 轮最新产品源码；构建使用 `CARGO_BUILD_JOBS=3`，目标仍在 `/home/k0/Code/.cutline-alpha-targets/`（`target-B02-review-probe`、`target-B02-review-round2-probe`），未放 `/tmp`。日志 `B02-review-rework3-probe-round1.log`、`B02-review-rework3-probe-round2.log`、`B02-review-rework3-probe-round2-extended.log`、`B02-review-rework3-probe-stale-resurrect-{1,2}.log`。

**前两轮原探针复验（全绿）**
- 第 1 轮原探针 `cargo test --locked --no-fail-fast --test b02_review_probe`：退出码 0，**3 通过 / 0 失败 / 0 忽略**；原 C1 崩溃替换窗口、P1 真实 FFmpeg 取消、P2 旧代次晚到均通过。
- 第 2 轮原探针：退出码 0，**10 通过 / 0 失败 / 0 忽略**；上一轮 4 个失败项（legacy 目标存在未恢复、普通文件破坏缓存命中、普通文件搬成 revision 目录、符号链接备份跨 revision）全部转绿，其余 6 项保持通过。
- 追加正向探针 `probe_committed_multi_revision_keeps_ambiguous_legacy_backup`（通过）：两个 revision 且 `v1` 已提交 `Playable` 时，多 revision 下 `.preview-backup-probe` 真实目录旧备份不被猜测或删除，`v1` 字节保持 `v1-committed`。

**本轮新失败反例（1 项，复现 3/3：整组扩展探针 1 次 + 单用例精确复跑 2 次）**
- **`probe_stale_committed_backup_is_not_resurrected_after_preview_file_deleted`**
  - **原始输入/状态**：临时 Store 新建项目与 `v1`（160×90、25 fps、50 帧合成源）；受控 worker 生成 `v1` 为 `Playable`（`preview.mp4=new-committed`、`poster.jpg=committed-poster`，task/`preview_tasks` generation=1 `Playable`）；模拟“已提交后、清理前”崩溃残留：创建真实目录 `revisions/.preview-backup-<v1>` 含 `preview.mp4=stale-old-backup-movie`、`poster.jpg=stale-old-backup-poster`（22 字节旧电影），写入合法 marker `.preview-swap-<v1>.json`（`revision_id=v1`、`task_id`/`generation` 与当前任务一致、`destination_existed=true`）；随后删除 `revisions/<v1>/preview.mp4` 模拟已完成文件丢失；重开 Store。
  - **操作与期望**：`inspect_preview` 应报 `Failed/preview_missing`（实际已报，正确）；随后 `generate_with_generator(v1, ...)` 应清理旧残留备份/marker 并以 `preview_missing` 路径进入重试（预期 `Retried`、generation=2、调用生成器 1 次、安装 `regenerated-movie`）。
  - **实际输出**：`inspect_preview` 为 `Failed/preview_missing`，但 `generate_with_generator` 内对账将 `v1` 判为未提交（因 `preview_status(..., preview_exists=false)` 返回 failed），把目标备份当旧可播恢复：返回 `PreviewReport { state: Playable, error: None, generation: Some(1), outcome: Cached, size_bytes: Some(22), ... }`，生成器调用计数 **0**，`revisions/<v1>/preview.mp4` 字节变为 `stale-old-backup-movie`（`bytes=Some([115,116,97,108,101,45,111,108,100,...])`），旧备份被搬走、marker 清理；版本数仍 1、current 不变。未新增版本或改源片，但已完成预览丢失被旧备份冒充 `Cached/Playable` 掩盖。
  - **首个失败点/根因**：`reconcile_preview_storage_locked` 仅以 `preview_status(revision_id, preview_exists)` 的 `is_playable()` 判定 committed。这里持久化 `previews` 记录是 `Playable`，但 `preview_exists=false` 使 `preview_status` 派生为 `Failed/preview_missing`，于是 `committed=false`，走未提交分支选用真实目录 `.preview-backup-<id>` 并覆盖当前已缺失目标的版本目录。无法区分“替换窗口崩溃（持久化记录为 `Generating/Pending`）”与“已提交后旧清理残留 + 当前预览文件丢失（持久化记录为 `Playable`）”。若整目录被删同样会恢复旧备份。`recover_abandoned_previews` 也会因备份存在而对该非 active 任务执行同样恢复（不增任务）。
  - **最小修复方向**：在 `reconcile_swap_files` 决策前读取原始持久化 `PreviewState`（或 marker 与任务代次/状态关联）：仅当原始记录仍为未提交态（`Pending/Generating`，或旧项目无记录）时把目标备份当未提交回滚；若原始记录已经是 `Playable`，即使预览文件/目录缺失也属于“已完成文件丢失”，应只清理旧备份/marker（保留未知/其他 revision 字节策略）并维持 `preview_missing`，让 worker 走显式重试生成新代次；为“已提交后残留 + 删除 preview.mp4”和“整目录被删”各补测试，确保 `inspect` Failed/preview_missing、`generate` Retried 且 generation+1、生成器被调用、新字节安装，同时既有窗口 1/2（记录 `Generating`）仍恢复旧备份。

## 问题表（第 3 轮剩余）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（状态归属/已完成文件丢失） | `src/preview_tasks.rs` `reconcile_preview_storage_locked`/`reconcile_swap_files`（`committed` 由 `preview_status` 派生，未区分原始记录 `Playable` 与未提交态） | 生成 `v1` 为 `Playable`（gen1）；放置真实目录 `.preview-backup-<v1>` 含旧 `preview.mp4` 字节与合法 `destination_existed=true` marker（模拟已提交后清理前崩溃）；删除 `revisions/<v1>/preview.mp4`；重开 Store 后先 `inspect_preview` 再 `generate_with_generator`。见 `probe_stale_committed_backup_is_not_resurrected_after_preview_file_deleted`（整组 1 次、精确复跑 2 次，3/3 失败）。 | 删除已完成预览后未按 `preview_missing` 重新生成：旧备份字节被当作当前可播结果恢复，报告 `Cached/Playable`、generation 仍 1、生成器未调用；旧结果掩盖当前状态。若删除的是整个 version 目录，同样路径恢复旧备份。不增版、不动 current/源片。 | 以原始持久化 `PreviewState`（及 marker 归属/任务状态）区分未提交崩溃回滚与已提交文件丢失：原始 `Playable` 时不得从旧备份恢复为 current；清理旧残留并保持 `preview_missing` 让 `generate/retry` 生成新代次；只有原始 `Pending/Generating`（或旧项目无记录）才走未提交恢复。补两个测试（仅删 `preview.mp4`、删除整个版本目录）并保持窗口 1/2 与作者全部崩溃测试通过。 | `preview_worker`（新增 2 例）、`preview_tasks`、`version_preview_lifecycle`、`recovery_faults`；第 1/2 轮原探针 3/3、10/10；扩展探针 12/12（当前 11/12）。 |
| 观察（文档/兼容声明） | `src/preview_tasks.rs` `PreviewReconcileReport`、`reconcile_preview_storage` 文档注释 | 新字段无 `#[serde(default)]`，但报告声称 serde 默认兼容旧 JSON 读数；文档注释仍写 legacy 仅目标缺失时采用（第 3 轮已支持目标存在未提交）。 | 当前 `PreviewReconcileReport` 未持久化/旧 JSON 反序列化，无运行时回归；仅声明与文档不一致，后续若保存/读旧报告会失败；注释可能误导维护。 | 若保留旧 JSON 兼容声明，给结构体/新字段加 `#[serde(default)]`；更新 `reconcile_preview_storage` 注释为第 3 轮实际规则。 | 文档校对与 `cargo check --locked --tests`。 |
| 观察（未变限制/边界） | `src/preview_tasks/worker.rs` 低层协调器边界、`preview_swap_artifacts_exist`、`Workspace::preview_status` | 低层协调器仍不取 revision 租约（文档冻结 B03/C05 只走 worker）；`preview_swap_artifacts_exist` 会把他 revision 的真实归属备份视为当前 revision 有残留从而多一次租约/对账尝试（不删除，本轮多 revision 探针通过）；`Workspace::preview_status` 仍用跟随符号链接的 `is_file()`（worker/report/reconcile 已改用不跟随普通文件判定）。 | 无本轮阻断；若后续入口直接用低层协调器或 `workspace.preview_status` 判断可播性，仍可能混用/跟随链接；多 revision 对账有轻微额外开销/诊断租约文件。 | 保持交接限制，B03/C05 以 worker 报告/`inspect_preview` 为准；如需进一步收紧可将低层 API 收窄或让 artifact 检测排除其他已知 revision 归属备份；`Workspace::preview_status` 可统一 `symlink_metadata` 判定。 | 后续 B03/C05 接入回归与卡片验证集。 |

## 独立运行命令、计数和环境缺项（第 3 轮）

环境：Linux；`cargo 1.100.1`、`rustc 1.100.1`、`ffmpeg/ffprobe n9.1`、`node v26.15.0`；`CARGO_BUILD_JOBS=3`，未放 `/tmp` 构建；主构建目标 `/home/k0/Code/.cutline-alpha-targets/target-B02-review-rework3`；探针副本使用 `/home/k0/Code/.cutline-alpha-targets/target-B02-review-probe`、`target-B02-review-round2-probe`。均在隔离副本运行，主工作区未改产品/测试：

| 命令 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 日志 |
|---|---|---|---|
| `cargo test --locked --no-fail-fast --test preview_worker --test preview_tasks --test version_preview_lifecycle --test recovery_faults` | 0 | 总计 **61 / 0 / 2 / 0**；`preview_worker` 31/0/1（ignored helper）、`preview_tasks` 14/0/0、`recovery_faults` 6/0/1、`version_preview_lifecycle` 10/0/0 | `/home/k0/Code/.cutline-alpha-targets/B02-review-rework3-card-tests.log` |
| `cargo check --locked --tests` | 0 | 全部测试目标编译检查通过，0 错误 | `B02-review-rework3-check-tests.log` |
| `cargo test --locked --no-fail-fast --test regression_faults --test project_task_mcp --test mcp_stdio --test session_commit` | 0 | 总计 **41 / 0 / 0 / 0**（8 + 1 + 22 + 10） | `B02-review-rework3-related.log` |
| 连续 3 次 `cargo test --locked --test preview_worker`（默认并行） | 每次 0 | 3/3 次均 31 通过 / 0 失败 / 1 忽略 / 0 跳过 | `B02-review-rework3-preview-loop-{1..3}.log` |
| 第 1 轮原探针 3 用例（最新源码同步副本，独立目标） | 0 | **3 / 0 / 0 / 0** | `B02-review-rework3-probe-round1.log` |
| 第 2 轮原探针 10 用例（最新源码同步副本，独立目标） | 0 | **10 / 0 / 0 / 0** | `B02-review-rework3-probe-round2.log` |
| 扩展探针 12 用例（原 10 + 本轮 2）整组 | 101 | **11 / 1 / 0 / 0**（失败为 stale committed backup resurrection） | `B02-review-rework3-probe-round2-extended.log` |
| 新失败探针精确复跑 2 次 | 101 / 101 | 每次 0 通过 / 1 失败 / 0 忽略 / 11 filtered（复现 3/3） | `B02-review-rework3-probe-stale-resurrect-{1,2}.log` |
| `git diff --check`；`git apply --check /home/k0/Code/.cutline-alpha-artifacts/B02/B02.patch`（当前主工作区） | 0 / 0 | 无空白错误；最终三文件补丁可应用 | 本轮终端与补丁核对 |

环境缺项与未测项：仅 Linux 实测；macOS/Windows 的符号链接/权限语义、`File::try_lock`、rename 与崩溃窗口未测；未运行全仓全部测试目标；真实 FCP/宿主/中文口播素材/前端/MCP/HTTP/Pi/桌面服务接线未测（属 B03/C05）；未调用真实 `audio::audition`/`trial_audio` 混音；替换窗口仍以等价崩溃磁盘状态+重开 Store 注入，未在真实进程两次 rename 指令间计时刻发 SIGKILL；作者 5 次 `preview_worker` 重复运行本轮独立复跑 3 次均通过；新失败探针的状态（已提交后清理前崩溃残留 + 随后删预览文件）为构造反例输入，确定性 3/3；TOCTOU 仅在外部并发改写工作区时理论存在，正常 Store 排他与 `preview_lock` 下未构造内部竞态失败。

## 是否允许下游接手，以及明确限制（第 3 轮）

- **当前仍不允许把候选作为已验收实现合并或解锁 B03/C05 正式签收**（本轮结论“返工”）。第 2 轮两项普通问题已闭环，新归属备份、旧版恢复与路径安全对常规/畸形单目录案例均通过；剩余 1 个普通问题集中在“已提交残留备份 + 已完成预览文件丢失”的状态归属，修复范围集中在 `reconcile_swap_files`/持久化状态判定，不改变对外 worker 报告/错误码/租约接口。B03/C05 可继续按接口做本地适配与测试准备，合并/联调须等修复并在最新集成副本复验通过。
- **合并方式限制**：只应用修复后的 `B02.patch`（或等效三文件改动）到最新集成副本并重跑卡片验证集、`cargo check --locked --tests`、作者新增用例及第 1/2 轮原探针与扩展探针；不得用隔离副本整目录覆盖主区，避免回退主区后续 A04/B01/C01 等变更（当前 `B02.patch` 对主区 `git apply --check` 通过）。
- **接口/使用限制**：B03/C05 只能经 `preview_tasks::worker`/`PreviewWorker`/自由函数入口，不得直接调用低层 `PreviewTaskCoordinator::start/complete/run_task`；B03 只把已提交 `commit.revision_id` 交给 worker，纯工程导出不得调用 worker，`commit.preview_state` 以 `state` 为准；判断可播性/文件存在应使用 worker 报告或 `inspect_preview`（已用 `symlink_metadata` 不跟随链接），不要绕过 worker 直接依赖 `Workspace::preview_status` 的链接跟随行为；C05 先 `ensure_preview` 确认 `playable`，失败按 `error` 展示并用 `retry_preview` 重试同一 UUID，试听源按默认/非默认 mix 取 `preview.mp4`/`original.m4a`；多 revision 旧版无归属备份继续保守保留人工处理；D01 改 `render.rs`/`reuse.rs` 必须同步复审 `stage_view` 并复跑 `preview_worker`/`version_preview_lifecycle`。
- **修复后最小复验集**：`preview_worker`、`preview_tasks`、`version_preview_lifecycle`、`recovery_faults`（当前 61/0/2）；`cargo check --locked --tests`；相关回归 41/0/0；作者 8 个新增路径/legacy 用例；复核第 1 轮原探针 3 项、第 2 轮原探针 10 项、扩展探针 12 项（新增 2 个“已提交残留 + 文件丢失”用例须转绿，预期 12/12）；仍须如实标注 macOS/Windows、真实 NLE/宿主与服务入口未测。

---

# B02　独立复核　第 4 轮（返工复核）

- 复核人及被复核候选身份　独立复核 subagent（第 4 轮）。被复核候选 `/home/k0/Code/.cutline-alpha-work/B02-review` 已与作者副本 `/home/k0/Code/.cutline-alpha-work/B02` 同步一致（`diff -qr` 无差异）；主工作区 `docs/evidence/alpha/B02.md` 已追加“第 4 轮（返工）”。三文件：`src/preview_tasks.rs`（967 行，权限 755，相对基线 `+418/-38`）、`src/preview_tasks/worker.rs`（811 行，0644）、`tests/preview_worker.rs`（2682 行，0644）。独立核对 SHA-256 为 `a881c590…dade64` / `8d5d0e42…1928e5` / `2d6ca2b0…f73473`，与作者报告及 `/home/k0/Code/.cutline-alpha-artifacts/B02/final/` 一致；`B02.patch`（4081 行，仅三文件）对当前主工作区 `git apply --check` 退出码 0；`rework-r4.patch` 421 行；`git diff --check` 退出码 0。主工作区复核期间只追加本复核报告，未改产品/测试/验收基准，未提交。
- 结论　**返工（剩余 1 个普通级“Failed 状态误删旧可播字节”问题）**。第 3 轮阻断的“已提交 Playable 文件/目录丢失被旧备份冒充 Cached”已修复并验证：第 1 轮原探针 3/3、第 2 轮原探针 10/10、第 3 轮扩展 12/12 全部通过；`inspect=Failed/preview_missing`、`generate/retry` 实际调用生成器并递增 generation、安装新字节；`PreviewReconcileReport` `#[serde(default)]`、注释与 `preview_swap_artifacts_exist` 按 known revisions 过滤已修复；既有新归属备份、窗口 1/2、首次安装、legacy、路径/符号链接、租约、真实 FFmpeg 取消、纯工程导出等均无回归。但按本轮要求审查原始 `PreviewState` 的所有组合时，构造并复现了原始记录为 `Failed` 且磁盘上保留未提交替换窗口的 marker/归属备份（destination 已移入备份）的反例：显式失败恢复后 worker 对账走“已记录状态清理”分支，直接删除唯一旧可播备份字节，既不恢复也不保留，失败重试后版本路径无旧预览。需最小修复后复验。

## 独立推导的预期与本轮复核重点

1. **Playable 已完成文件丢失**　原始持久化 `PreviewState::Playable` 且 `preview.mp4` 或整个版本目录缺失时，对账不得把旧归属备份还原为 current；`inspect_preview` 保持 `Failed/preview_missing`；清理旧备份/marker 后，`generate`/`retry` 按 `existing_task Playable && !file_exists` 进入重试，generation 递增、真正调用生成器并安装新字节。`Playable` 且文件仍存在则保持缓存命中/已提交清理旧残留。
2. **原始持久化状态分类**　仅原始记录 `Pending`/`Generating`（或旧项目缺记录）对应“未提交替换窗口崩溃”，应恢复旧备份/按 marker 丢弃首次未提交目录；原始 `Saved`/`Playable`/`Failed` 不属于未提交替换恢复。但“只清理残留”不得误删唯一旧可播字节：原始 `Failed` 与显式恢复原语（`PreviewTaskCoordinator::fail`，既有 `recovery_faults` 手动失败流程）可形成“任务已 Failed，但未提交替换的 marker + 归属备份仍在、目标缺失”的合法状态；此时旧可播字节只存在于备份，恢复/清理必须保留或恢复它（状态仍为 Failed，不能标 Playable），随后失败重试不能丢失旧预览。
3. **序列化/过滤与入口**　`PreviewReconcileReport` 缺字段按默认反序列化；`preview_swap_artifacts_exist` 只用已知 revision 区分其他版本归属备份，legacy 随机名仅单 revision 计入；`recover_abandoned` 快照 known ids 传参正确，不产生误清理或漏对账；缓存判定、报告、`stage_view`、`audition_audio_source*` 均不跟随符号链接；`preview_lock` 与 revision 租约顺序无环，纯工程导出不触发 worker，无新增 Revision/publish/save_revision_only。
4. **前四轮正确行为无回归**　新归属备份两窗口/首次安装/已提交清理、legacy 单 revision 恢复与清理、多 revision 不猜测、普通文件/符号链接/marker 目录/错 revision 安全处理、目标符号链接拒绝、`Failed`/`Pending` 租约等待一致返回、真实 FFmpeg 取消、取消/旧代次/并发/租约模型保持。

## 核对过的变更和未跟踪文件

- `src/preview_tasks.rs`（967 行，相对第 3 轮 +32 行级修改）：通读全部；`PreviewReconcileReport` 增加 `#[serde(default)]`；`reconcile_preview_storage_locked` 改为读取 `snapshot.preview_record(revision_id).map(|s| s.state)`，仅 `None`/`Pending`/`Generating` 置 `restore_uncommitted=true`，`Playable/Failed/Saved` 走 `if !restore_uncommitted` 清理分支；`reconcile_swap_files` 参数由 `committed` 改为 `restore_uncommitted`，清理分支保留目标/缺失事实，仅 `remove_path` 删除归属备份、单 revision 唯一真实目录 legacy、marker、暂存残留；未提交分支仍按归属备份（真实目录）/唯一 active 目标的 legacy 恢复与首次安装 marker 丢弃；`preview_swap_artifacts_exist` 收窄为 `pub(crate)` 并新增 `known_revision_ids` 参数，忽略其他已知 revision 的归属备份、仅单 revision 时检测真实 legacy 备份；文档注释已同步。发现 `Failed` 落入清理分支会删除未提交备份旧字节（见问题表）；前一轮 `Failed` 分支“历史项目失败只清理不复活”说明未覆盖显式 failure + marker 备份状态。
- `src/preview_tasks/worker.rs`（811 行）：`recover_abandoned` 取快照 revisions 作 known ids，调用新 `preview_swap_artifacts_exist(..., &known_revision_ids)`；其余租约、200 ms 等待、`acquire_lease_or_report`、`run_generation`、`stage_view`、报告/试听源 `is_regular_file` 判定未变；仍不调用 `save_revision_only`/`Workspace::publish`。
- `tests/preview_worker.rs`（2682 行）：新增 4 个用例（`PreviewReconcileReport` 旧 JSON `{}` 默认反序列化、已提交残留仅删 `preview.mp4` 重新生成 gen2、已提交残留删整个版本目录不复活并可重试、其他 revision 归属备份不误触发当前 revision 租约/对账）；共 35 通过 +1 ignored helper；比对第 3 轮副本仅追加新测试/导入，旧断言未删除/弱化，无新增业务忽略/过滤/静默跳过。
- 未跟踪/范围：B02 补丁仅三文件；`B02.patch` 4081 行、`B02-round3.patch` 3828 行、`rework-r4.patch` 421 行、`final/`/`round3/` 与报告一致；主区只追加本复核报告，未修改共享 `render.rs`/`reuse.rs`/`store.rs`/`project.rs` 或既有夹具。

## 作者未提供的反例、原始输入、实际输出、复现率

探针副本：第 1 轮原探针 `/tmp/opencode/B02-review-probe`（3 用例）、第 2/3 轮原探针 `/tmp/opencode/B02-review-round2-probe`（原 12 用例，另追加本轮 1 个新探针为 13 用例），均已 rsync 同步到第 4 轮最新产品源码；`CARGO_BUILD_JOBS=3`，目标 `/home/k0/Code/.cutline-alpha-targets/target-B02-review-probe`、`target-B02-review-round2-probe`（未放 `/tmp` 构建）。日志 `B02-review-rework4-probe-round1.log`、`B02-review-rework4-probe-extended.log`、`B02-review-rework4-probe-extended13.log`、`B02-review-rework4-probe-failed-swap-{1,2}.log`。

**前 3 轮原探针复验（全绿）**
- 第 1 轮原探针：退出码 0，**3 通过 / 0 失败 / 0 忽略**（C1 崩溃窗口、P1 真实 FFmpeg 取消、P2 旧代次晚到）。
- 第 2/3 轮原探针（12 用例）：退出码 0，**12 通过 / 0 失败 / 0 忽略**；第 3 轮 `probe_stale_committed_backup_is_not_resurrected_after_preview_file_deleted` 由失败转绿，`inspect=Failed/preview_missing`、generator 调用 1 次、`Retried/gen2` 新字节安装，旧备份不复活；多 revision 正向探针保持通过。

**本轮新失败反例（1 项，复现 3/3：整组 13 用例 1 次 + 单用例精确复跑 2 次）**
- **`probe_failed_record_with_uncommitted_swap_backup_preserves_old_playable_bytes`**
  - **原始输入/状态**：临时 Store 新建项目/`v1`（160×90、25 fps、50 帧合成源）；受控 worker 先生成 `v1` 为 `Playable`（`preview.mp4=old-playable-movie`、`poster.jpg=old-poster`；任务 gen1 Playable）；用 `PreviewTaskCoordinator::submit/start` 创建 gen2 替换任务（持久化 `Generating`）；模拟替换窗口 1 崩溃前磁盘状态：写合法 `.preview-swap-<v1>.json` marker（`task_id`/`generation` 为 gen2、`destination_existed=true`），把 `revisions/<v1>` 改名为归属备份 `revisions/.preview-backup-<v1>`（目标缺失，旧字节仅在备份）；随后调用显式恢复原语 `PreviewTaskCoordinator::fail(gen2.handle(), PreviewError("manual_failure","显式失败恢复"))`，任务与 `previews` 原始记录变为 `Failed`，backup/marker 保留；重开 Store。
  - **操作与期望**：`recover_abandoned_previews` 只做对账（返回空 recovered，任务已 Failed）；期望旧可播字节仍被保留（恢复到 `revisions/<v1>/preview.mp4` 或至少备份不被删除，状态保持 Failed 不可播）；随后 `retry_with_generator` 注入 `render_failed` 后旧预览仍应可读。
  - **实际输出**：`recover_abandoned_previews` 因原始状态 `Failed` 走 `if !restore_uncommitted` 清理分支，删除 `revisions/.preview-backup-<v1>` 与 marker；`primary=None, backup=None`，旧可播字节被彻底删除。随后 `retry_with_generator` 失败返回 `Failed/render_failed`，`revision_dir(v1)/preview.mp4` 仍不存在，旧预览不可恢复。版本数/current/源片未改，未新增版本；但“失败保留旧可播产物”在该显式失败恢复组合下失效。
  - **首个失败点/根因**：第 4 轮改为按原始 `PreviewState` 分流时，把 `Failed` 与 `Playable/Saved` 一并放入“只清理、不恢复”分支；但 `Failed` 可合法地与未提交替换窗口的 marker+归属备份共存（显式 `fail` 是既有 `recovery_faults` 手动恢复流程使用的公开原语），此时归属备份是旧可播字节的唯一副本，清理分支直接 `remove_path(backup)` 造成数据丢失。未提交窗口 1/2 仍应恢复/保留旧备份；`Failed` 不应把旧备份恢复为 Playable，但必须保留/还原旧可播字节且保持 Failed 状态。
  - **最小修复方向**：在 `reconcile_swap_files` 中不要对 `Failed` 无条件删除可归属备份：若原始状态为 `Failed`（或更一般地存在 marker 指向未提交替换且 `destination_existed=true`），在目标缺失时把真实目录型归属/无歧义 legacy 备份恢复到目标（状态仍保持 Failed，绝不置 Playable），或至少保留备份不删并给出可解释诊断；随后 `retry` 失败必须仍保留旧字节，`retry` 成功再按正常安装替换。补测试：现有本探针场景（窗口 1 + 显式 fail + recover/retry 失败）、窗口 2（目标存在未提交新目录 + 显式 fail）以及 `Playable` 文件丢失仍不复活（保持第 4 轮行为）、`Saved` 无旧可播字节安全清理；保持 `pending/generating` 恢复与 legacy 规则、多 revision 不误删。

## 问题表（第 4 轮剩余）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（Failed 状态误删旧可播字节） | `src/preview_tasks.rs` `reconcile_preview_storage_locked`/`reconcile_swap_files`（`restore_uncommitted` 仅 `None/Pending/Generating`；`Failed` 走清理分支无条件 `remove_path` 归属备份/legacy） | 先让 `v1` 为 `Playable`（gen1 `old-playable-movie`）；`coordinator.submit/start` gen2 后模拟窗口 1：写 `destination_existed=true` marker 并把 `revisions/<v1>` 改名为 `.preview-backup-<v1>`；调用 `coordinator.fail(gen2.handle(), ...)` 使原始记录为 `Failed`；重开 Store，调 `recover_abandoned_previews` 与失败 `retry_with_generator`。见 `probe_failed_record_with_uncommitted_swap_backup_preserves_old_playable_bytes`（整组 1 次 + 精确复跑 2 次，3/3 失败）。 | 唯一旧可播 `preview.mp4` 字节（备份）被对账删除，`revisions/<v1>/preview.mp4` 缺失；失败重试后旧预览不可读。未增版/改 current/源片，但违反“失败保留旧可播产物”，且显式失败恢复流程会丢失旧预览。 | 区分“未提交替换待恢复”与“已记录 Playable 文件丢失”：`Pending/Generating`/缺记录与带 marker 的 `Failed` 未提交备份应恢复或保留旧字节（`Failed` 仍不可播）；`Playable` 文件丢失保持不复活；`Saved` 无旧字节可安全清理。补窗口 1/2 + 显式 `fail` 后 `recover`/失败 `retry` 保留旧字节测试，并保持其他用例通过。 | `preview_worker`（新增 Failed+marker 测试）、`preview_tasks`、`version_preview_lifecycle`、`recovery_faults`；第 1/2/3 轮原探针 3/3、10/10、12/12；本轮扩展 13/13（当前 12/13）。 |
| 观察（已修复项复核） | `src/preview_tasks.rs` `PreviewReconcileReport`、`preview_swap_artifacts_exist`；`src/preview_tasks/worker.rs` `recover_abandoned` | 本轮核对：`PreviewReconcileReport` 已加 `#[serde(default)]` 且 `{}` 反序列化测试通过；`preview_swap_artifacts_exist` 接收 known ids，忽略其他 revision 归属备份、仅单 revision 计入 legacy；`recover_abandoned` 传参正确，作者新增 `other_revision_attributed_backup_is_not_treated_as_current_revision_residue` 与独立第 2 轮正向探针通过。 | 已无本轮阻断；注释/报告声明与代码一致（`reconcile_preview_storage` 注释已更新）。低层协调器不取 revision 租约的既有边界仍文档冻结，B03/C05 必须走 worker。 | 保持既有交接约束；其余观察见前几轮残留（`Workspace::preview_status` 仍共享旧 `is_file()` 跟随链接、SIGKILL 遗留旧无归属暂存不 GC、跨平台/真实服务入口未测）。 | 后续 B03/C05 接入回归与卡片验证集。 |

## 独立运行命令、计数和环境缺项（第 4 轮）

环境：Linux；`cargo 1.100.1`、`rustc 1.100.1`、`ffmpeg/ffprobe n9.1`、`node v26.15.0`；`CARGO_BUILD_JOBS=3`，未放 `/tmp` 构建；主构建目标 `/home/k0/Code/.cutline-alpha-targets/target-B02-review-rework4`；探针副本目标 `target-B02-review-probe`、`target-B02-review-round2-probe`。均在隔离副本运行，主工作区未改产品/测试：

| 命令 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 日志 |
|---|---|---|---|
| `cargo test --locked --no-fail-fast --test preview_worker --test preview_tasks --test version_preview_lifecycle --test recovery_faults` | 0 | 总计 **65 / 0 / 2 / 0**；`preview_worker` 35/0/1（ignored helper）、`preview_tasks` 14/0/0、`recovery_faults` 6/0/1、`version_preview_lifecycle` 10/0/0 | `/home/k0/Code/.cutline-alpha-targets/B02-review-rework4-card-tests.log` |
| `cargo check --locked --tests` | 0 | 全部测试目标编译检查通过，0 错误 | `B02-review-rework4-check-tests.log` |
| `cargo test --locked --no-fail-fast --test regression_faults --test project_task_mcp --test mcp_stdio --test session_commit` | 0 | 总计 **41 / 0 / 0 / 0**（8 + 1 + 22 + 10） | `B02-review-rework4-related.log` |
| 连续 3 次 `cargo test --locked --test preview_worker`（默认并行） | 每次 0 | 3/3 次均 35 通过 / 0 失败 / 1 忽略 / 0 跳过 | `B02-review-rework4-preview-loop-{1..3}.log` |
| 第 1 轮原探针 3 用例（最新源码同步副本，独立目标） | 0 | **3 / 0 / 0 / 0** | `B02-review-rework4-probe-round1.log` |
| 第 2/3 轮原探针 12 用例（最新源码同步副本，独立目标） | 0 | **12 / 0 / 0 / 0** | `B02-review-rework4-probe-extended.log` |
| 扩展探针 13 用例（原 12 + 本轮 Failed+swap 备份探针） | 101 | **12 / 1 / 0 / 0**（失败为 Failed 状态误删旧可播字节） | `B02-review-rework4-probe-extended13.log` |
| 新失败探针精确复跑 2 次 | 101 / 101 | 每次 0 通过 / 1 失败 / 0 忽略 / 12 filtered（复现 3/3） | `B02-review-rework4-probe-failed-swap-{1,2}.log` |
| `git diff --check`；`git apply --check /home/k0/Code/.cutline-alpha-artifacts/B02/B02.patch`（当前主工作区） | 0 / 0 | 无空白错误；最终三文件补丁可应用 | 本轮终端与补丁核对 |

环境缺项与未测项：仅 Linux 实测；macOS/Windows 的符号链接/权限语义、`File::try_lock`、rename 与崩溃窗口未测；未运行全仓全部测试目标；真实 FCP/宿主/中文口播素材/前端/MCP/HTTP/Pi/桌面服务接线未测（属 B03/C05）；未调用真实 `audio::audition`/`trial_audio` 混音；替换窗口仍以等价崩溃磁盘状态+重开 Store 注入，未在真实进程两次 rename 指令间计时刻发 SIGKILL；作者声称连续 5 次 `preview_worker` 通过，本轮独立复跑 3 次通过；本轮新失败探针的“崩溃窗口 1 + 显式 `coordinator.fail`”为构造的合法恢复序列，确定性 3/3；TOCTOU 仅在外部并发改写工作区时理论存在，正常 Store 排他与 `preview_lock` 下未构造内部竞态失败。

## 是否允许下游接手，以及明确限制（第 4 轮）

- **当前仍不允许把候选作为已验收实现合并或解锁 B03/C05 正式签收**（本轮结论“返工”）。第 3 轮阻断问题已闭环，第 4 轮新增的 Playable 文件丢失、报告默认反序列化、其他 revision 备份过滤均已验证；剩余 1 个普通问题集中在 `Failed` 与未提交替换 marker/备份的组合处理，修复范围小且不改对外 worker 报告/错误码/租约接口。B03/C05 可继续按接口做本地适配与测试准备，合并/联调须等修复并在最新集成副本复验通过。
- **合并方式限制**：只应用修复后的 `B02.patch`（或等效三文件改动）到最新集成副本并重跑卡片验证集、`cargo check --locked --tests`、作者新增用例及第 1/2/3 轮原探针/扩展探针；不得用隔离副本整目录覆盖主区，避免回退主区后续 A04/B01/C01 等变更（当前 `B02.patch` 对主区 `git apply --check` 通过）。
- **接口/使用限制**：B03/C05 只能经 `preview_tasks::worker`/`PreviewWorker`/自由函数入口，不得直接调用低层 `PreviewTaskCoordinator::start/complete/run_task`；若使用低层显式 `fail` 恢复流程（既有 `recovery_faults` 行为），必须保证与 worker 对账配合时不丢旧可播字节（本轮问题修复后复验）；B03 只把已提交 `commit.revision_id` 交给 worker，纯工程导出不得调用 worker，`commit.preview_state` 以 `state` 为准；判断可播性/文件存在用 worker 报告/`inspect_preview`（不跟随符号链接），不依赖 `Workspace::preview_status`；C05 先 `ensure_preview` 确认 `playable`，失败按 `error` 展示并用 `retry_preview` 重试同一 UUID，试听源按默认/非默认 mix 取 `preview.mp4`/`original.m4a`；多 revision 旧版无归属备份继续保守保留人工处理；D01 改 `render.rs`/`reuse.rs` 必须同步复审 `stage_view` 并复跑 `preview_worker`/`version_preview_lifecycle`。
- **修复后最小复验集**：`preview_worker`、`preview_tasks`、`version_preview_lifecycle`、`recovery_faults`（当前 65/0/2）；`cargo check --locked --tests`；相关回归 41/0/0；作者 4 个新增用例；复核第 1 轮原探针 3 项、第 2/3 轮原探针 12 项、扩展探针 13 项（新增 Failed+swap 备份用例须转绿，预期 13/13）；仍须如实标注 macOS/Windows、真实 NLE/宿主与服务入口未测。

---

# B02　独立复核　第 5 轮（返工复核）

- 复核人及被复核候选身份　独立复核 subagent（第 5 轮）。被复核候选 `/home/k0/Code/.cutline-alpha-work/B02-review` 已与作者副本 `/home/k0/Code/.cutline-alpha-work/B02` 同步一致（`diff -qr` 无差异）；主工作区 `docs/evidence/alpha/B02.md` 已追加“第 5 轮（返工）”。三文件：`src/preview_tasks.rs`（1031 行，权限 755，相对基线 `+482/-38`）、`src/preview_tasks/worker.rs`（811 行，0644，相对第 4 轮未改）、`tests/preview_worker.rs`（3033 行，0644）。独立核对 SHA-256 为 `86422d14…3ebfa98` / `8d5d0e42…1928e5` / `316877a0…b0b4ab`，与作者报告及 `/home/k0/Code/.cutline-alpha-artifacts/B02/final/` 一致；`B02.patch`（4496 行，仅三文件）对当前主工作区 `git apply --check` 退出码 0；`rework-r5.patch` 522 行；`git diff --check` 退出码 0。主工作区复核期间只追加本复核报告，未改产品/测试/验收基准，未提交。
- 结论　**通过（附下方限制与观察项）**。第 4 轮剩余的 `Failed` 状态误删旧可播字节问题已修复并经独立复验闭环：第 1 轮原探针 **3/3**、第 2/3/4 轮原探针 **13/13**、本轮新增 3 个作者未写边界探针全部通过（扩展组 **16/16**）；`Failed` + 窗口 1/2 + 显式 `fail` 后 `recover`/失败 `retry` 保留旧字节且保持 `Failed` 不可播，`generate` 不自动重试/不调用生成器，成功 `retry` 递增 generation 并安装新字节。`ReconcileMode::{Uncommitted,Cleanup,FailedPreserve}` 对 `None/Pending/Generating`、`Playable/Saved`、`Failed` 全部分支覆盖，未再发现误恢复、误清理、状态覆盖、缓存假命中、代次错误或旧可播字节丢失；前四轮所有已通过行为及既有断言无回归。

## 独立推导的预期与本轮复核重点

1. **Failed + 未提交替换残留**　原始持久化记录为 `Failed` 时，可因显式恢复原语 `PreviewTaskCoordinator::fail` 与崩溃窗口 marker/归属备份共存。对账必须把唯一旧可播字节恢复或保留（目标缺失→恢复；目标存在未提交新目录→按 marker/归属丢弃新目录后恢复；无 marker/损坏 marker 仍安全处理），且状态仍为 `Failed`、`inspect.state=Failed`、`video_path=None`；`generate` 对 `Failed` 不自动重试、不调用生成器；`retry` 才递增 generation 并安装新字节。legacy 单 revision 在目标缺失或合法 marker `destination_existed=true` 时恢复，多 revision/歧义/目标存在且无 marker 时不猜测不删除；其他 revision 字节不变。
2. **其余原始状态分类**　`None/Pending/Generating` 走 `Uncommitted`（窗口 1/2、首次安装、legacy 规则同前）；`Playable` 文件/目录丢失走 `Cleanup` 不复活旧备份、保持 `preview_missing` 并重试生成新代次；`Saved` 只清理可归属残留、不创建/恢复预览；`Failed` 走 `FailedPreserve` 不清除唯一旧字节、不改变原始 Failed 状态。`ReconcileMode` 为私有枚举且对 `PreviewState` 五态穷举匹配，无遗漏分支。
3. **路径/安全/并发/兼容**　所有备份/marker/目标/preview 判定继续使用 `symlink_metadata` 真实目录/普通文件且非符号链接；清理统一 `remove_path` 不跟随符号链接；畸形目标备份（普通文件/符号链接）仅删自身条目；legacy 候选仅真实目录；其他 revision 归属备份不被当作当前残留；`preview_lock` 与 revision 租约/状态锁顺序无环；`PreviewReconcileReport` `#[serde(default)]`、注释、`preview_swap_artifacts_exist` known ids 过滤与 `recover_abandoned` 传参保持第 4 轮修复；纯工程导出不触发 worker、worker 不调用 `save_revision_only`/`Workspace::publish`、不新增 Revision/publish。

## 核对过的变更和未跟踪文件

- `src/preview_tasks.rs`（1031 行，相对第 4 轮 +64 行级修改）：通读全部；新增私有 `ReconcileMode::{Uncommitted,Cleanup,FailedPreserve}`；`reconcile_preview_storage_locked` 按 `snapshot.preview_record(revision_id).map(|s| s.state)` 分类：`None/Pending/Generating→Uncommitted`、`Playable/Saved→Cleanup`、`Failed→FailedPreserve`；`reconcile_swap_files` 按模式分流：`Cleanup` 继续删除归属备份/单 revision 唯一 legacy/marker/暂存且不碰目标；`FailedPreserve` 确认目标归属真实目录备份或单 revision 唯一真实 legacy 候选后，按 `!legacy || destination 缺失 || 合法 marker destination_existed` 恢复（先 `remove_path(destination)` 丢弃未提交目标），畸形目标备份 `remove_path` 清理，`marker destination_existed=false` 且无备份可恢复时丢弃首次未提交目录，删除 marker/暂存；`Uncommitted` 分支保持第 3/4 轮逻辑；文件类型判定/`remove_path`/准备目录拒绝非真实目录等安全实现保持；文档注释已同步 `FailedPreserve` 与 legacy 条件。未发现新的分类缺口或误清理路径。
- `src/preview_tasks/worker.rs`（811 行）：与第 4 轮一致，无本轮改动；`recover_abandoned` 快照 known ids、`preview_swap_artifacts_exist` 过滤、租约/200 ms 等待/`run_generation`/`stage_view`/报告与试听源 `is_regular_file` 判定保持；不调用 `save_revision_only`/`Workspace::publish`。
- `tests/preview_worker.rs`（3033 行，相对第 4 轮 +351 行）：新增 5 个 Failed/swap 组合用例（窗口 1 恢复且保持 Failed、窗口 2 覆盖未提交目录、无 marker/损坏 marker/目标存在变体、Saved 清理、多 revision 歧义保留且其他 revision 不变）及 `generate_controlled_playable` 用例内 helper；共 40 通过 +1 ignored helper；比对第 4 轮副本仅追加新测试/helper，旧断言未删除/弱化，无新增业务忽略/过滤/静默跳过。
- 未跟踪/范围：B02 补丁仍仅三文件；`B02.patch` 4496 行、`B02-round4.patch` 4081 行、`rework-r5.patch` 522 行、`final/`/`round4/` 与报告/副本一致；主区只追加本复核报告，未修改共享 `render.rs`/`reuse.rs`/`store.rs`/`project.rs` 或既有夹具。

## 作者未提供的反例、原始输入、实际输出、复现率

探针副本：第 1 轮原探针 `/tmp/opencode/B02-review-probe`（3 用例）、第 2/3/4 轮原探针 `/tmp/opencode/B02-review-round2-probe`（13 用例，另追加本轮 3 个作者未写边界探针为 16 用例），均已 rsync 同步到第 5 轮最新产品源码；`CARGO_BUILD_JOBS=3`，目标 `/home/k0/Code/.cutline-alpha-targets/target-B02-review-probe`、`target-B02-review-round2-probe`（未放 `/tmp` 构建）。日志 `B02-review-rework5-probe-round1.log`、`B02-review-rework5-probe-extended13.log`、`B02-review-rework5-probe-extended16.log`。

**前 4 轮原探针复验（全绿）**
- 第 1 轮原探针（3 用例）：退出码 0，**3 通过 / 0 失败 / 0 忽略**（C1 崩溃替换窗口、P1 真实 FFmpeg 取消、P2 旧代次晚到）。
- 第 2/3/4 轮原探针（13 用例）：退出码 0，**13 通过 / 0 失败 / 0 忽略**；第 4 轮 `probe_failed_record_with_uncommitted_swap_backup_preserves_old_playable_bytes` 由失败转绿：窗口 1 + 显式 fail 后 `recover_abandoned_previews` 恢复旧字节到 `revisions/<v1>/preview.mp4`，状态保持 `Failed`（`inspect.video_path=None`），失败重试保留旧字节；`Playable` 文件丢失不复活、`Saved` 清理、legacy/普通文件/符号链接/lease/并发/真实 FFmpeg 取消等 12 项保持通过。

**本轮新增作者未写边界探针（3 用例，均通过 1/1，合法反例输入无失败）**
1. **`probe_failed_preserve_legacy_backup_window1_window2_and_malformed_target`**（通过）
   - 输入/操作：分别构造 `v1` 先 `Playable`（旧字节）→ `coordinator.submit/start` gen2；窗口 1（目标改名 `.preview-backup-probe`、合法 marker `destination_existed=true`、`fail`）与窗口 2（目标存在未提交新目录、旧目录在本 legacy 备份、合法 marker、`fail`），重开 Store 调 `recover_abandoned_previews` 与失败 `retry`；另构造畸形目标普通文件 `.preview-backup-<v1>` + 合法 legacy 备份。
   - 实际：三种场景均把旧 legacy 字节恢复到 `revisions/<v1>/preview.mp4`，旧 legacy/marker/畸形目标文件均被安全清理，`inspect` 为 `Failed` 且 `video_path=None`，失败重试后旧字节仍在，版本数 1/current 不变。
2. **`probe_failed_preserve_corrupt_marker_idempotent_generate_and_retry_generation`**（通过）
   - 输入/操作：`v1` Playable（gen1）→ gen2 start + 损坏 marker + 目标改名为归属备份 + 显式 `fail`；重开 Store 连续两次 `recover_abandoned_previews`，再 `generate_with_generator`（注入 panic/计数）、最后 `retry_with_generator` 安装新字节。
   - 实际：首次恢复旧字节并清理 marker/备份，第二次 `recover` 返回空且无变化（幂等）；`inspect` 保持 `Failed`、错误码 `manual_failure`、`video_path=None`、generation 仍 gen2；`generate` 返回 `Failed/Failed`、生成器调用 **0** 次、旧字节与 generation 不变；`retry` 成功得到 `Playable/Retried`、generation=gen2+1、安装 `new-retry-movie`，版本数 1/current 不变。
3. **`probe_saved_single_revision_legacy_cleanup_and_multi_revision_preserve`**（通过）
   - 输入/操作：单 revision `Saved` + 真实目录 `.preview-backup-probe`；以及两 revision `Saved` + 同一 legacy 目录；分别重开 Store 调 `recover_abandoned_previews`。
   - 实际：单 revision 清理该 legacy 备份，不创建版本目录，`inspect=Saved/video_path=None`；多 revision 保留 legacy 备份字节与目录、不猜测不删除，两版本均无预览目录。
- 本轮扩展组（16 用例）整组退出码 0，**16 通过 / 0 失败 / 0 忽略**；未发现新的可复现失败反例。

## 问题表（第 5 轮剩余）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| （无阻断/高/普通问题） | — | 前四轮全部独立探针（3+10+13 合并覆盖 16 用例）与作者 40 个有效用例均已通过；`Failed` + 窗口 1/2 + 显式 fail、无 marker/损坏 marker/legacy 单与多 revision、`Playable` 丢失、`Saved` 清理、路径/符号链接、并发/租约、真实 FFmpeg 取消、纯工程导出均验证。 | 无遗留功能/恢复阻断问题。 | 后续只需保持现有验证集回归与交接限制。 | 卡片验证集 + 相关回归 + 第 1 轮探针 3 项 + 扩展探针 16 项。 |
| 观察（既有边界/环境限制） | `src/preview_tasks/worker.rs` 低层协调器入口、`src/preview_tasks.rs` `reconcile_swap_files` 中 legacy 多 revision 保守策略、`Workspace::preview_status`（共享 `store.rs` 未改）；`tests/preview_worker.rs` 未改旧断言 | 非本轮新问题：低层 `PreviewTaskCoordinator::start/complete/run_task` 仍不取 revision 租约（须由文档约束 B03/C05 只走 worker）；多 revision 旧版无归属备份及歧义候选继续保留人工处理；`Workspace::preview_status` 仍使用跟随符号链接的 `is_file()`（worker/report/reconcile 已改用不跟随判定）；marker 的 `task_id`/`generation` 字段在纯文件对账中仅作归属记录，不参与阻止同 revision 旧 marker（正常路径不产生跨代残留）；外部并发改写文件系统的 TOCTOU 未构造；macOS/Windows `File::try_lock`/符号链接/rename 崩溃未测；真实 FCP/宿主/中文素材/前端/MCP/HTTP/Pi/桌面接线未测。 | 不影响已冻结的 worker 接口与当前 Linux 验证结论；下游需遵守入口与可播性判定限制，跨平台与真实宿主需另行取证。 | 继续保持文档冻结与最小共享补丁建议（D01 改 `render.rs`/`reuse.rs` 须复审 `stage_view` 并复跑测试）；B03/C05 用 worker 报告/`inspect_preview` 判定；跨平台/真实宿主按各自卡补齐。 | 卡片验证集、相关回归、B03/C05 接入回归与 D01 共享渲染改动后的复跑。 |

## 独立运行命令、计数和环境缺项（第 5 轮）

环境：Linux；`cargo 1.100.1`、`rustc 1.100.1`、`ffmpeg/ffprobe n9.1`、`node v26.15.0`；`CARGO_BUILD_JOBS=3`，未放 `/tmp` 构建；主构建目标 `/home/k0/Code/.cutline-alpha-targets/target-B02-review-rework5`；探针副本目标 `target-B02-review-probe`、`target-B02-review-round2-probe`。均在隔离副本运行，主工作区未改产品/测试：

| 命令 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 日志 |
|---|---|---|---|
| `cargo test --locked --no-fail-fast --test preview_worker --test preview_tasks --test version_preview_lifecycle --test recovery_faults` | 0 | 总计 **70 / 0 / 2 / 0**；`preview_worker` 40/0/1（ignored helper）、`preview_tasks` 14/0/0、`recovery_faults` 6/0/1、`version_preview_lifecycle` 10/0/0 | `/home/k0/Code/.cutline-alpha-targets/B02-review-rework5-card-tests.log` |
| `cargo check --locked --tests` | 0 | 全部测试目标编译检查通过，0 错误 | `B02-review-rework5-check-tests.log` |
| `cargo test --locked --no-fail-fast --test regression_faults --test project_task_mcp --test mcp_stdio --test session_commit` | 0 | 总计 **41 / 0 / 0 / 0**（8 + 1 + 22 + 10） | `B02-review-rework5-related.log` |
| 连续 3 次 `cargo test --locked --test preview_worker`（默认并行） | 每次 0 | 3/3 次均 40 通过 / 0 失败 / 1 忽略 / 0 跳过 | `B02-review-rework5-preview-loop-{1..3}.log` |
| 第 1 轮原探针 3 用例（最新源码同步副本，独立目标） | 0 | **3 / 0 / 0 / 0** | `B02-review-rework5-probe-round1.log` |
| 第 2/3/4 轮原探针 13 用例（最新源码同步副本，独立目标） | 0 | **13 / 0 / 0 / 0**（覆盖原 10 项 + 第 3/4 轮新增 3 项） | `B02-review-rework5-probe-extended13.log` |
| 扩展探针 16 用例（原 13 + 本轮 3 个作者未写边界探针） | 0 | **16 / 0 / 0 / 0** | `B02-review-rework5-probe-extended16.log` |
| `git diff --check`；`git apply --check /home/k0/Code/.cutline-alpha-artifacts/B02/B02.patch`（当前主工作区） | 0 / 0 | 无空白错误；最终三文件补丁可应用 | 本轮终端与补丁核对 |

环境缺项与未测项：仅 Linux 实测；macOS/Windows 的符号链接/权限语义、`File::try_lock`、rename 与崩溃窗口未测；未运行全仓全部测试目标；真实 FCP/宿主/中文口播素材/前端/MCP/HTTP/Pi/桌面服务接线未测（属 B03/C05/D 卡）；未调用真实 `audio::audition`/`trial_audio` 混音；替换窗口仍以等价崩溃磁盘状态+重开 Store 注入，未在真实进程两次 rename 指令间计时刻发 SIGKILL；作者声称连续 5 次 `preview_worker` 通过，本轮独立复跑 3 次均通过；本轮新增 3 个探针为构造的合法边界状态，确定性通过；TOCTOU 仅在外部并发改写工作区时理论存在，正常 Store 排他与 `preview_lock` 下未构造内部竞态失败。

## 是否允许下游接手，以及明确限制（第 5 轮）

- **允许 B03/C05 按既有接口接手与正式联调**（本轮结论“通过”）。要求把最终 `B02.patch`（4496 行，三文件）应用到最新集成副本（当前 `git apply --check` 通过），不得用隔离副本整目录覆盖主区（会回退主区后续 A04/B01/C01 等变更），合入前重跑卡片验证集、`cargo check --locked --tests` 与相关回归。B02 对外接口、`PreviewReport` 五态/错误码/耗时字段、租约模型与纯工程导出边界保持冻结。
- **下游使用限制（须写入 B03/C05 交接）**：B03 只把已提交 `commit.revision_id` 交给 `preview_tasks::worker`/`PreviewWorker`/自由函数（`generate_preview`/`retry_preview`/`recover_abandoned_previews`），不得直接调用低层 `PreviewTaskCoordinator::start/complete/run_task` 绕过 revision 租约；若走低层显式 `fail` 恢复流程，必须与 worker 对账配合（本轮 `FailedPreserve` 已覆盖，仍需回归）；纯工程导出绝不调用 worker，不新增 Revision、不调用 `publish`/`save_revision_only`；`commit.preview_state` 以报告结构化 `state` 为准；可播性/文件存在判断用 worker 报告或 `inspect_preview`（`symlink_metadata` 不跟随链接），不要直接依赖共享 `Workspace::preview_status` 的旧 `is_file()`；`generate` 对既有 `Failed` 只返回失败报告、不自动重试，显式重试用 `retry_preview`；C05 先 `ensure_preview` 确认 `playable`，失败按 `error` 展示并用 `retry_preview` 重试同一 UUID，试听源按默认/非默认 mix 取 `preview.mp4`/`original.m4a`；多 revision 旧版无归属备份继续保守保留人工处理；D01 修改共享 `render.rs`/`reuse.rs` 必须同步复审 `stage_view` 读取契约并复跑 `preview_worker`/`version_preview_lifecycle`。
- **最小复验集**：`preview_worker`、`preview_tasks`、`version_preview_lifecycle`、`recovery_faults`（当前 70/0/2）；`cargo check --locked --tests`；`regression_faults`/`project_task_mcp`/`mcp_stdio`/`session_commit`（41/0/0）；作者第 5 轮 5 个 Failed/swap 组合用例；复核第 1 轮探针 3 项与扩展探针 16 项（当前均全绿）。跨平台（macOS/Windows）与真实宿主/NLE/服务入口接线仍如实标注为未测，由后续卡补齐。
