# B04　独立复核　第 1 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未修改产品、测试、验收标准，未提交）。被复核候选：`/home/k0/Code/.cutline-alpha-work/B04-review`，`HEAD=58c30868bca8336e0c599a65f6c88a4d0aec1001`，基于主工作区基线加 B04 作者 4 文件改动。文件 SHA-256：`src/mcp/tools.rs = 9da10e8796773dd13383de238dbcb327ffc64721ed54f39f009c6f24402d465b`；`src/mcp/tools/paths.rs = 6d8aec61f79c8f983336b67e15e461b363991a6a87109ea43e352f309529b2ed`（510 行，0644）；`tests/mcp_media_boundaries.rs = 8615255bc2b47527ab875f2cc399c1fb3bc4d04788cd0103aa7750c52b69ac2d`（1435 行，0644，与 A02 冻结文件逐字节一致）；`tests/mcp_export_safety.rs = 0e2761f30fc39026ffefb06453af0848c7cdd80e312ea2c049ac2a2def2ee2fa`（2005 行，0644）。`B04.patch` SHA-256 `e2d34b77d037b09d99fc10b894aee16ddf30760bafef7b05fc62348dc52052cb`。环境：Linux x86_64 uid 1000；cargo/rustc 1.101.0；FFmpeg/FFprobe n9.1；Node v26.15.0；`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review`、`CARGO_BUILD_JOBS=3`（未使用 `/tmp` 作为 target）。
- 结论　**返工**。A02 冻结文件测试原样接入、基线 6 通过/6 失败已独立复现、最终 12/12 与卡片验证集/相关回归全部通过，目录验证—目标选择—写入分离、保护源/别名/数据/非普通/越界/父目录链接、只读/占用/失败清理与重试、固定版本三格式、MP4 可播放可信预览复制、纯工程不触发 worker 与拒绝不建空目录均成立；但独立构造并实际运行了 2 个作者报告/测试未覆盖的问题：明确覆盖可删除同扩展名的任意普通用户文件（含绑定后新放入、尚未导入的用户原始 MP4），违背卡片第 2 步与 K3“合法覆盖只针对已知导出、禁止以覆盖开关放开任意普通文件”，且被拒绝 MP4 导出错误响应通过 `error.details.preview_path` 泄露数据目录绝对路径。两项均需修复或经协调人明确修订口径后复验，不能按“已验收 B04”转正。

## 独立推导的预期、与原卡的差异

从 `docs/alpha/README.md`、`CONTRACTS.md` K3/K4/K5、`VERIFY.md` R04/R05、`cards/B04.md`、A02 报告及 B03 第 4 轮复核独立推导：

1. **正常请求**：已绑定工作区内中文/空格/`#`/`%`/相对路径/新建子目录可导出 SRT、FCPXML、MP4；同一请求的产物、默认文件名与返回版本固定为同一版本 ID/编号；MP4 只逐字节复制该固定版本 `Playable` 且可信普通文件预览并标注来源；默认新目标只在全部校验、渲染、可信预览暂存及发布前取消检查通过后创建缺失父目录并原子发布。
2. **默认与覆盖**：未设 `overwrite` 的既有目标返回 `output_exists` 且旧字节不变；显式 `overwrite=true` 只允许替换“明确允许替换的已知导出”，不得覆盖源片、硬链接/符号链接别名、项目数据或子目录、当前输入、绑定素材、非普通文件、越界路径或父目录符号链接；只读/占用/写入失败的旧内容保持不变并可修复后重试；临时文件同父目录、fsync/回读完整性校验/原子 rename，失败只清理本次 owned 暂存和本次创建的目录。
3. **重开与共享入口**：MCP 多次重开、显式导入后重开、导出后删除源再重开，项目身份/素材清单稳定，导出 MP4 不得重新导入为原料；B03 共享 `workspace_sync` 缺陷须登记为独立问题而不是越界改范围外文件。
4. **保留 B03 行为**：7 个顶层工具、普通 `apply_edit` 无外层 Turn/writer 与唯一提交、`commit` 信封、预览状态权威（非 `Playable` 旧文件拒绝导出/读取）、安全暂存、参数 `-32602`/业务 `isError+code` 分层、脱敏、资源上限和 `job=true` 不回归；`tests/mcp_job_lifecycle.rs` 留给 B05，不得混入或削弱。
5. **A02 冻结测试**：`mcp_media_boundaries.rs` 必须逐字节原样接收，先实测基线 6 通过/6 预期失败，再 12/12 通过，断言未弱化。

与原卡/作者报告的差异：

- 卡片/契约要求“显式 overwrite 只针对已知导出、禁止放开任意普通文件”，作者实现按“同格式扩展名 + 非绑定媒体/数据 + 非只读 + Unix 单硬链接 + 非符号链接/目录/特殊文件”放行，作者报告将其列为残留；但残留不只是“未导入的 `.srt` 文档”，独立反例证明绑定后新放入工作区、尚未导入的原始 `.mp4` 也会被覆盖（见问题表）。A02 冻结用例要求覆盖既有未由本应用创建的 `既有交付/旧 字幕 #1 100%.srt`，与严格“历史导出白名单”存在口径冲突，必须由协调人明确修正测试冻结口径或由 B04 建账本，不能静默放宽。
- 作者报告/验证声称“所有错误不回显临时根/工作区/data 路径”，但其 `seven_tools_error_layers_and_error_redaction` 只覆盖了 `project_mismatch` 等矩阵，未包含 MP4 预览不可用/失败错误；B03 既有 `tests/mcp_edit_contract.rs` 又显式断言预览错误的 `details.preview_path` 为绝对路径，冲突需协调。
- B04 报告明确登记的共享 `workspace_sync` 残留（CLI 仍会把导出 MP4 导入为素材）已独立复现；符合“登记独立缺陷、不越界修改范围外文件”的卡片要求。

## 核对过的变更和未跟踪文件

- 与主工作区基线逐目录比对：`src/` 仅 `src/mcp/tools.rs`（+2825/-51）不同，并新增唯一文件 `src/mcp/tools/paths.rs`；`tests/` 仅新增 `tests/mcp_media_boundaries.rs` 与 `tests/mcp_export_safety.rs`。未修改 `src/workspace_sync.rs`、`src/mcp/server.rs`、`src/export/package.rs`、`src/session/publish.rs`、`src/store.rs`、`src/project.rs`、`src/mcp/jobs.rs` 及既有测试断言；基线副本中不存在 `tests/mcp_job_lifecycle.rs`，候选未混入该文件。
- `src/mcp/tools.rs` B04 相对基线的改动仅限：`mod paths;`、`project_open` 描述、`open_or_reuse_project`（已绑定项目重开不重扫）、`record_imported_workspace_binding`（显式导入后补记 `workspace_rel`）、`ProjectTaskAction::Export` 三阶段导出调用 `paths::ExportPlan`。未触碰普通 `apply_edit` 提交路径、预览五态检查和 `server.rs` 的 job/commit/图片省略封装。
- A02 冻结文件：`cmp`/SHA-256 与 `/home/k0/Code/.cutline-alpha-artifacts/A02/mcp_media_boundaries.rs` 完全一致；12 个测试名、断言、无忽略/过滤均未改动。基线隔离副本（主工作区源码 `src/mcp/tools.rs` SHA `40274a2c…` + A02 冻结测试）独立运行结果为 `6 passed; 6 failed; 0 ignored`（退出 101），失败项与作者基线日志一致；最终候选为 `12 passed; 0 failed; 0 ignored`（退出 0）。
- `B04.patch` 在基线隔离副本 `git apply --check --unsafe-paths` 通过，实际应用后 `cmp` 四文件与候选逐字节一致；`git diff --check` 退出 0。新增文件均 0644；`src/mcp/tools.rs` 文件系统权限为 755，与继承的主工作区基线一致，git 索引仍 100644，补丁未产生可执行位变更。
- 主工作区除本报告外未写入任何文件，未提交；隔离副本只生成构建产物与 `/tmp/opencode/B04-review/` 探针/日志，四文件内容哈希保持候选值。

## 作者未提供的反例、原始输入、实际输出、复现率

### 反例 1（高，严格合同口径为阻断）：显式 overwrite 覆盖非导出普通文件，含新放入但未绑定的用户原始 MP4

独立脚本：`/tmp/opencode/B04-review/probe_findings.py`（实际运行 3 次，3/3 稳定复现）；构建二进制 `/home/k0/Code/.cutline-alpha-targets/target-B04-review/debug/cutline`。准备：空工作区 `工作区 反例 #1 100%` 打开后复制并显式导入 `素材 #1/clip.mp4`，建立 v1（50 帧，字幕“第一句”），确认 `project.json` 素材列表只有 `["素材"]`；再在工作区写入未由应用导出的普通文件。

- 原始输入 A：`project_task {folder:"<workspace>", action:"export", input:{format:"srt", version:"v1", path:"用户 笔记 #1.srt", overwrite:true}}`，其中 `用户 笔记 #1.srt` 是手工写入的 `USER-NOT-AN-EXPORT-SRT-SENTINEL`（非项目数据、非素材、非历史导出）。
- 实际输出 A：`isError=false`，`error.code=null`，文件被替换为完整 v1 SRT；SHA-256 前 16 位 `db1ad6bbffe84626 → 1be27e76eae1b81b`，`bytes_changed=true`。
- 原始输入 B：在项目绑定后于工作区新建 `新 素材/未绑定 用户 视频 #1.mp4`（合成用户视频，未通过 MCP import/auto-sync 绑定，manifest 素材仍只有 `["素材"]`），调用 `project_task {folder:"<workspace>", action:"export", input:{format:"mp4", version:"v1", path:"新 素材/未绑定 用户 视频 #1.mp4", overwrite:true}}`。
- 实际输出 B：`isError=false`，`error.code=null`，`result.source.kind="preview_copy"`；文件 SHA-256 前 16 位 `e41f9ec7768ae367 → f567ef1c74affb73`，新放入的用户视频被固定版本预览覆盖，`bytes_changed=true`。根因：`src/mcp/tools/paths.rs::validate_overwrite_target` 只校验扩展名、readonly、`nlink==1` 和已绑定素材路径/规范路径/dev-ino，未校验“历史已知导出”，且 MCP 已绑定重开不再扫描，使新放入的 `.mp4` 尚未进入绑定集合即可被覆盖。
- 最小修复或证据要求：在 `paths.rs`/导出路径建立可核验的已知导出账本或受控导出目录白名单，覆盖前必须同时满足“本应用已记录/发布的导出”与现有保护检查；保留默认 `output_exists`、源/硬链接/符号链接/数据/只读/占用保护。因 A02 冻结用例预置了非应用创建的 `既有交付/旧 字幕 #1 100%.srt`，需协调人明确该冻结夹具是否作为迁移旧交付例外或同步修订 A02 冻结标准；不得以“同扩展名普通文件”无限放开。复验新增“非导出 `.srt`/新放入未绑定 `.mp4` 显式覆盖必须拒绝且字节不变”用例，并保持 A02 12 项通过（或经协调人批准的修订版本）。

### 反例 2（普通）：被拒绝 MP4 导出错误响应泄露数据目录绝对路径

独立脚本同上（3/3 稳定复现）。准备：v1 生成后停服，将 `project.json` 的 `previews[v1]` 置为 `{"state":"failed","error":{"code":"render_failed","message":"simulated"}}`，重启 MCP 并 `project_task action=open` 后调用：

- 原始输入：`project_task {folder:"<workspace>", action:"export", input:{format:"mp4", version:"v1"}}`。
- 实际输出：`isError=true`，`error.code="preview_failed"`，`error.retryable=true`，但 `error.details.preview_path` 为绝对路径 `<绝对数据目录>/projects/<project_id>/revisions/<revision_id>/preview.mp4`，整个响应字符串包含 `data_dir` 绝对路径（`contains_abs_data_dir=true`）；同时 `cutline-exports` 未创建（空目录观察项已闭合）。根因：`src/mcp/tools.rs::preview_unavailable_tool_error`（及 `preview_retry_worker_error`/`preview_failed_error` 同族）把绝对 `preview_path`/`data_dir` 写入 `details`/`extra`，由 `ToolError::envelope` 原样返回；B04 新导出失败路径复用该函数，而作者新测试 `seven_tools_error_layers_and_error_redaction` 未覆盖此错误分支。
- 最小修复或证据要求：至少在 B04 导出的 MP4 失败路径移除或相对化 `details.preview_path`，并加入 failed/saved/untrusted 预览下导出错误的脱敏断言；若统一清理所有预览错误中的绝对路径，需同时协调 B03 既有 `tests/mcp_edit_contract.rs` 中对 `preview_path == 绝对路径` 的显式断言（属跨卡验收标准协调，不应由复核人修改）。

### 其他独立验证（非缺陷）

- **写失败注入**：`/tmp/opencode/B04-review/probe_writefail.py` 用子进程 `RLIMIT_FSIZE=64` + 忽略 `SIGXFSZ` 对真实 MCP 服务器注入写失败（1/1 运行）。显式覆盖旧 `.srt` 返回 `action_failed`、`retryable=true`，旧目标字节与 mode 均保留；新建嵌套目录导出返回 `action_failed`，`新建 故障目录` 未残留；工作区树/清单不变、无 `.staging-*`；恢复普通服务器后同路径重试成功。补充了作者“MCP 未注入真实写中途失败”的缺口。
- **共享 CLI `workspace_sync` 残留**：`/tmp/opencode/B04-review/probe_cli_shared.py`（1/1）复现 MCP open→显式 import→v1→导出 `导出 成片 #1.mp4`→删除工作区源→`cutline project open --data`：manifest 素材从 `["素材"]` 变为 `["素材","导出 成片 #1.mp4"]`（+1），清单被改写、导出文件保留；作者已在 `docs/evidence/alpha/B04.md` 登记为独立缺陷，未越界修改 `src/workspace_sync.rs`，符合卡片登记要求，需协调人另开依赖。

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 高（严格 K3/card 口径为阻断） | `src/mcp/tools/paths.rs::validate_overwrite_target` / `ExportPlan::prepare`；`src/mcp/tools.rs::ProjectTaskAction::Export` | open→import→v1；手工写 `用户 笔记 #1.srt` 或绑定后新放未绑定用户 `.mp4`；`export overwrite=true` 指向它们 | 非已知导出的普通用户文件/新放入原始 MP4 被静默替换；违反“仅允许已知导出、禁止放开任意普通文件”，存在原片/文稿数据丢失面 | 建立已知导出账本或受控白名单；与协调人解决 A02 冻结既有旧交付夹具与严格白名单冲突；新增非导出 `.srt`/未绑定 `.mp4` 拒绝且字节不变断言 | `mcp_export_safety`、`mcp_media_boundaries`（A02 原样或批准修订）、`project_task_mcp`、共享 `workspace_sync` 回归；独立反例脚本复跑 |
| 普通 | `src/mcp/tools.rs::preview_unavailable_tool_error`（经 `stage_playable_preview` 导出分支返回）；同族 `preview_retry_worker_error`/`preview_failed_error` | v1 预览置 `failed` 后重启 MCP，`project_task export format=mp4` 默认路径 | 错误响应泄露数据目录绝对路径与项目/版本 UUID（本地路径信息泄露）；与 B04 报告“错误不回显 data 路径”及卡内错误脱敏要求不符 | B04 导出错误移除/相对化 `preview_path` 并加 failed/saved/untrusted 导出错误脱敏测试；全量统一需与 B03 `mcp_edit_contract.rs` 断言协调 | `mcp_export_safety::seven_tools...` 扩展、`mcp_media_boundaries::tools_list...`、`mcp_edit_contract`、独立 `probe_findings.py` |
| 观察 | `src/workspace_sync.rs::collect_workspace_files`/`sync_workspace_locked`（B04 未改） | MCP 导出 MP4 后 CLI `project open` 同一工作区/数据目录 | CLI/API/Pi/HTTP/桌面重开仍把导出 MP4 自动导入原料并改写清单；MCP 仅靠已绑定不重扫规避 | 已在 B04 报告登记独立缺陷；另开依赖在共享扫描层记录并忽略已发布导出产物，不得在 B04 范围外直接改 | 新增跨 CLI/API/Pi 重开素材清单用例；B04/B05/后续交付卡协调 |
| 观察 | `src/mcp/tools.rs::open_or_reuse_project` / `record_imported_workspace_binding`；`src/mcp/server.rs` INSTRUCTIONS（未改） | 首次 open 后向工作区放新素材，再 `project_open`/`project_task open` | MCP 已绑定重开不再自动扫描新素材，需显式 `import`；工具描述已更新但 `server.rs` 顶层 INSTRUCTIONS 仍写“同步工作区”，存在宿主文档/行为一致性风险 | B06 文档明确“已绑定重开不重扫、新增素材显式 import”；协调人决定是否允许改 `server.rs` 文案；不要回退成重扫导出物 | `mcp_export_safety::repeated_reopens...`、`mcp_stdio`、`host_integrations`；B06 文档复核 |
| 观察 | `src/mcp/server.rs` job 调度 + `src/mcp/tools.rs` Export 版本解析 | `job=true` 排队省略 `version`（默认 `current`）后建 v2 | 入队时不固定版本，实际版本在执行时才解析；作者已注明留给 B05，B04 未越界改 `server.rs`；静态检查确认 action 携带字符串 `current` 而非固定 UUID | B05 在提交点解析并固定 revision UUID，补“入队闩锁→建 v2→放行”和取消一致测试；B06 禁止宿主依赖排队 `current` | B05 新用例、`mcp_media_boundaries::r04_queued_v1...`、`mcp_export_safety::queued_v1...`、`mcp_edit_retry` |
| 观察 | `paths.rs` 本地并发写者 TOCTOU/平台限制；发布后取消窗口 | 校验后并发替换父路径/目标；发布同步段到达取消；macOS/Windows/真实磁盘满或强杀 | 作者已记录：非 Unix 无 `nlink`/dev-ino 等价检查、未用 `openat` 完全封闭校验→rename 竞态、B05 取消临界窗口未闭合；本机 Linux 已用写失败注入验证失败清理，但未做真实进程 kill/并发路径互换 | 接受为已记录限制前需协调人确认安全边界；B05 继续以原子出现为权威处理取消；后续平台测试单独补证据 | Linux 核心回归 + B05 取消/恢复集；平台实机另测 |

## 独立运行命令、计数和环境缺项

以下均在 `/home/k0/Code/.cutline-alpha-work/B04-review`（基线副本为 `/tmp/opencode/B04-review/baseline`）执行，清理 `CUTLINE_URL CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_DATA CUTLINE_PORT OPENAI_API_KEY`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review`、`CARGO_BUILD_JOBS=3`；日志保存在 `/tmp/opencode/B04-review/`。

| 命令/场景 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| 基线副本（主工作区基线源码 + A02 冻结 `mcp_media_boundaries.rs`）：`cargo test --locked --no-fail-fast --test mcp_media_boundaries` | 101 | `6 passed; 6 failed; 0 ignored`；失败项为绑定源覆盖、硬链接别名、只读目标、越界父目录、显式导入重复、导出 MP4 重开重复 | `/tmp/opencode/B04-review/baseline.log` |
| 最终候选卡片验证集：`cargo test --locked --no-fail-fast --test mcp_media_boundaries --test mcp_export_safety --test project_task_mcp --test delivery_publish --test session_publish` | 0 | 合计 **47 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`delivery_publish` 18/0/1（既有手动样本）、`mcp_export_safety` 7/0/0、`mcp_media_boundaries` 12/0/0、`project_task_mcp` 1/0/0、`session_publish` 9/0/1（既有 `subprocess_helper`）；复跑一致 | `/tmp/opencode/B04-review/card.log`、`card-final.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_edit_retry --test mcp_edit_contract --test mcp_stdio --test preview_worker --test host_integrations` | 0 | 合计 **88 通过 / 0 失败 / 1 忽略 / 0 内部跳过**：`host_integrations` 4、`mcp_edit_contract` 14、`mcp_edit_retry` 8、`mcp_stdio` 22、`preview_worker` 40（1 既有 B02 helper 忽略） | `/tmp/opencode/B04-review/related.log` |
| `cargo check --locked --tests` | 0 | 编译检查通过 | `/tmp/opencode/B04-review/check.log` |
| `git diff --check -- src/mcp/tools.rs tests/mcp_export_safety.rs tests/mcp_media_boundaries.rs`；`git apply --check` + 应用 `B04.patch` 后 `cmp` 四文件 | 0 | 无空白错误；补丁可应用且四文件逐字节一致 | 终端输出；`/tmp/opencode/B04-review/baseline` |
| `python3 probe_findings.py <target>/debug/cutline`（3 次） | 每次 0 | 反例 1/2 均 3/3 稳定复现 | `/tmp/opencode/B04-review/finding-run-{1..3}.json` |
| `python3 probe_writefail.py <target>/debug/cutline` | 0 | 1/1：写失败保留旧目标/旧 mode、清理新建目录与暂存、可重试 | `/tmp/opencode/B04-review/probe_writefail.out` |
| `python3 probe_cli_shared.py <target>/debug/cutline` | 0 | 1/1：CLI 共享扫描将导出 MP4 导入为第 2 个素材（清单变化） | `/tmp/opencode/B04-review/probe_cli_shared.py` 输出 |

环境缺项：仅 Linux uid 1000 本机；未运行前端构建/测试和全仓全部 Rust 目标（本卡未改前端）；未验证 macOS/Windows 的符号链接、只读位、`nlink`/dev-ino、路径前缀/大小写和原子 rename 语义；未使用真实授权中文素材、真实转写模型、真实 Codex/Claude Code/桌面/Pi/HTTP 宿主或 Final Cut Pro 真机；未注入真实 ENOSPC/进程强杀（仅以 `RLIMIT_FSIZE` 模拟写失败）；真实取消临界窗口、EOF/断线和 B05 六窗口未测；并发本地写者替换路径的 TOCTOU 未确定性命中（作者已记录边界）。`server.rs` 的 INSTRUCTIONS 文案仍为旧同步语义，未在本次合并范围外修改。

## 是否允许下游接手，以及明确限制

- **不允许按“已验收 B04”转正或合并发布**。请 B04 作者先闭合两项：① 非导出同扩展名普通文件/未绑定新 MP4 的显式覆盖保护（同时与协调人解决 A02 冻结旧交付夹具与“已知导出”白名单的冲突）；② 被拒绝 MP4 导出错误的绝对路径脱敏（并协调 B03 预览错误 `preview_path` 断言）。修复后按本报告“复验集合”重跑卡片 5 目标、相关 5 目标、`cargo check --locked --tests`，并复跑独立反例脚本与 A02 冻结测试哈希核对。
- **B05**：可在独立隔离副本继续取消/固定版本/恢复工作，但不得把当前 B04 导出覆盖策略或错误响应视为冻结验收接口；应保留 B04 三阶段导出边界（准备/渲染或私有预览暂存/同步原子发布），在提交点固定排队 `current` 版本，并在发布临界窗口按原子出现的实际产物决定终态。`tests/mcp_job_lifecycle.rs` 仍需 B05 单独接收并保留 A02 原断言。
- **B06**：可准备宿主指南更新，但必须禁止承诺 `overwrite=true` 可安全覆盖任意同扩展名文件，明确“已绑定 MCP 重开不重扫，新增素材用显式 `project_task action=import`”，并注意 `src/mcp/server.rs` INSTRUCTIONS 仍写旧同步语法的文档缺口；等待 B04 最终覆盖/脱敏口径后再冻结宿主文案。
- **D01/C04**：可继续各自独立范围（`src/export/package.rs` 等未被 B04 修改），但不得依赖 B04 当前的非导出覆盖行为、错误详情字段或把 `workspace_sync` 重扫导出物当作已解决；需保留固定版本身份、`result.version`/`source` 来源字段、纯工程导出不触发 preview worker 的约束；共享 `workspace_sync` 导出忽略作为独立依赖交协调人分派。
- **总体限制**：在两项返工完成前，下游若仅做离线准备或接口预研，可明确标注“基于未验收 B04 候选”；任何合并、真实宿主交付或依赖 B04 验收的集成测试必须等复验通过。本报告仅得出只读复核结论，未修改任何产品/测试/验收标准。

---

# B04　独立复核　第 2 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未修改产品、测试、验收标准，未提交）。被复核候选：`/home/k0/Code/.cutline-alpha-work/B04-review`（已同步第 2 轮最新 5 文件），`HEAD=58c30868bca8336e0c599a65f6c88a4d0aec1001`；主工作区仅阅读 `docs/evidence/alpha/B04.md` 第 2 轮与 `STATUS.md` 两条 2026-12-27 协调决定，仅追加本复核报告。候选文件 SHA-256：`src/mcp/tools.rs = 258e9d06314f0f102620f79285701ee2e47ec54e72c51653fd4f9b48f247cea1`（3648 行）；`src/mcp/tools/paths.rs = 03dc82df0d0cbcee2864d81d51e6e5208a0de494dd46c4c99b87d83a51027218`（938 行）；`tests/mcp_media_boundaries.rs = 714521e39896d651178100aa223c4b5ad0874c9d3307d4354097784648fb5525`（1549 行，A02 批准修订版）；`tests/mcp_export_safety.rs = 49e7dd3a6ff1302f3542861eaa30c44bac753cd56a71a4dd46f4f13e49a0c3be`（2749 行）；`tests/mcp_edit_contract.rs = 79fc0d2562bb4265700ef561fb7fe532f31c3bf217c710c030159873c351e9d5`（3112 行）。5 文件与 `/home/k0/Code/.cutline-alpha-artifacts/B04/files/` 逐字节一致；`B04.patch` SHA `1a7d90f8…` 在当前主工作区 `git apply --check --unsafe-paths` 退出 0；`rework.patch` SHA `90c2c453…`、`a02-revision.diff` SHA `afec6d0a…`。工具链/系统：Linux x86_64 uid 1000；cargo/rustc 1.101.0；FFmpeg/FFprobe n9.1；Node v26.15.0；构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework2`、`CARGO_BUILD_JOBS=3`。
- 结论　**返工（范围已大幅收窄）**。第 1 轮两项问题已闭合：非导出 `.srt`/未绑定新 `.mp4` 的 `overwrite=true` 现均拒绝且字节/树/账本不变；failed/saved/untrusted 预览的 MP4 导出/预览查询错误已相对化 `preview_path` 且不含数据根绝对路径；A02 修订严格限于协调批准单测试、`mcp_edit_contract.rs` 仅改一处脱敏断言，卡片验证集 51/0/2 与相关回归 88/0/1 全部通过，账本主路径（位置/原子写入/损坏 fail-closed/同大小修改拒绝/并发重复/重启/写失败清理）成立。独立构造并实际运行 2 个作者未写的新反例仍发现：① 脱敏仅替换 `preview_path` 前缀链，未递归清除任意绝对宿主路径/`workspace_dir`/token 文本，损坏或含路径的已存 `preview_error.message` 会在查询与导出错误中原样返回；② Unix 上导出路径中的字面反斜杠被 `relative_path` 归一成 `/`，导致响应相对路径与实际文件不符、账本键与真实路径错位，并可让未记录的同内容嵌套路径副本通过 `overwrite=true`。两处均为普通级代码缺陷（需修后复验），故本轮不能签收；另确认账本无防伪造/跨项目绑定（本地数据目录写权限信任边界，列观察）。

## 第 1 轮问题与协调决定核对

| 项目 | 本轮核对结果 | 结论 |
|---|---|---|
| 严格导出账本（第 1 轮高项） | `paths.rs` 新增 `<data>/projects/<id>/export_ledger.json`（`read_export_ledger`/`validate_export_ledger`/`PendingExportLedger`/`sha256_file`），不进入 `project.json`/工作区/`workspace_sync`；显式覆盖按路径+格式+大小+流式 SHA-256 与源/别名/数据/只读/硬链接/符号链接/越界检查；独立复跑第 1 轮 `probe_findings.py` 1/1：手工 `.srt` 与未绑定新 `.mp4` 均 `unauthorized_path`、SHA 前后不变、`manifest_asset_names=["素材"]`、`bytes_changed=false`、无 `cutline-exports`/账本创建 | 第 1 轮反例已闭合 |
| 预览错误脱敏（第 1 轮普通项） | `tools.rs` 新增 `relative_preview_locator`/`sanitize_preview_text`/`sanitize_preview_error`/`sanitize_preview_json`；failed/saved/untrusted 的 MP4 导出与 preview query/retry 的 `details.preview_path` 均为 `revisions/<uuid>/preview.mp4`，整响应不含 data 根/preview 绝对路径，拒绝不创建 `cutline-exports`、不改 manifest/preview/账本；`preview_failed_error` 移除 `extra.data_dir` 与 `project.workspace_dir`，真实删除素材触发 post-commit preview_failed 的独立探针（1/1）也无绝对路径泄漏 | 数据根/preview 绝对路径已闭合；仍有下述任意路径脱敏缺口 |
| A02 冻结测试协调修订 | `a02-actual.diff` 与 `a02-revision.diff` 两个 hunk 内容一致（仅文件名/时间戳头差异）；仅改 `r04_relative_paths_special_chars_export_default_conflict_and_explicit_overwrite`：预置旧交付 `overwrite=true` 拒绝/字节树不变，正例改用已记录导出，并在同一测试加入独立子项目 v2 覆盖正例；其余 11 个测试与断言逐字节未改；无忽略/过滤；12 个测试实际全部通过 | 符合批准的最小修订，未弱化断言 |
| B03 `mcp_edit_contract.rs` 授权修改 | 相对主工作区基线仅 1 个 hunk（原 1992–1997 行断言绝对 `preview_path` 改为 `revisions/<v2_id>/preview.mp4` + 不含 data 根/preview 绝对路径断言）；其余 14 项契约测试/断言未改；独立运行 14/14 通过；成功 `preview` 查询仍返回实际绝对 `video_path`，状态权威/暂存/图片省略/重试/取消行为无回归 | 符合协调授权，未削弱 |
| 账本写入/损坏/并发/重启 | 独立验证：损坏/畸形账本失败前不触及工作区，原账本逐字节保留；用户改已记录导出（同大小 1 字节变化）触发摘要不匹配 `unauthorized_path`，字节/账本不变；并发/重复/重启覆盖保持单路径单记录；`RLIMIT_FSIZE` 写失败注入（见下）中账本临时清理、旧账本不变、恢复后重试成功；`B04.patch` 应用检查、`git diff --check` 退出 0 | 主路径成立，详见观察项 |

## 作者未提供的反例、原始输入、实际输出、复现率

独立探针均在 `/tmp/opencode/B04-review/`，二进制为 `/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework2/debug/cutline`，脚本输出存于 `/tmp/opencode/B04-review/r2/`。

### 新反例 1（普通）：预览错误脱敏非递归，已存错误文本中的任意绝对路径/token 原样泄露

脚本 `/tmp/opencode/B04-review/probe_r2_new.py`（2/2 稳定复现，`r2/probe_r2_new-run-{1,2}.json`）。准备：工作区放在 `/tmp/opencode/...`，数据目录放在 `/home/k0/Code/.cutline-alpha-targets/...`（两者除根外无共同祖先，避免数据祖先替换掩盖泄露）；v1 后停服把 `project.json` 的 `previews[v1]` 设为：

```json
{"state":"failed","error":{"code":"render_failed","message":"worker failed at <workspace_abs>/素材/clip.mp4; other /etc/passwd; token SECRET_TOKEN_R2_PROBE_7f3c"}}
```

- 原始输入：重启 MCP 后 `project_task {folder:"<workspace>", action:"preview", input:{version:"v1"}}` 与 `project_task {folder:"<workspace>", action:"export", input:{format:"mp4", version:"v1"}}`。
- 实际输出：两次均 `isError=true`、`details.preview_path="revisions/<uuid>/preview.mp4"`、不含 data 根；但 `error.details.preview_error.message` 原样含工作区绝对路径、`/etc/passwd` 与注入的 `SECRET_TOKEN_R2_PROBE_7f3c`（`leaks_workspace_abs_in_query/export=true`、`leaks_etc_passwd_in_query/export=true`、`leaks_injected_secret_in_query/export=true`）。根因：`sanitize_preview_text` 只对 `preview_path` 及其祖先目录字符串做替换（且祖先替换仅处理 `is_absolute` 的路径），未对 `workspace_dir` 或任意绝对宿主路径/秘密做通用清洗；`preview_failed_error` 仅移除 JSON 字段而非清洗已存错误文本。作者测试的临时目录同时包住 data 与 workspace，祖先替换会把 workspace 路径也改写成 `<data>/...`，掩盖了该缺口；`tests/mcp_edit_contract.rs` 只断言 `preview_path` 精确值与 data/preview 子串。
- 说明：非篡改的真实预览失败（删除零拷贝原片）独立探针 1/1 只返回 `ffmpeg 执行失败`，当前不泄露路径；但协调决定/复核要求“错误响应详情不得包含绝对宿主路径或数据目录绝对路径”且需递归清理所有 JSON，任何损坏/遗留/未来 worker 路径文本都会泄露。最小修复：对错误 message/`preview_error`/details/extra 递归采用通用绝对路径脱敏（至少覆盖 `workspace_dir`、`preview_path` 祖先、任意以 `/` 开头的绝对路径及已配置 token/秘密），或停止回显原始 worker message 仅返回 code+受控相对定位；测试加入 workspace 与 data 不同祖先、注入任意绝对路径/秘密的用例。

### 新反例 2（普通）：Unix 反斜杠文件名使 `relative_path`/账本键与真实路径错位，并可放行未记录的嵌套副本覆盖

脚本同上（2/2 复现，`probe_r2_new-run-{1,2}.json`）。准备：已导出并记录 SRT 的项目 v1 工作区，`overwrite=true` 场景。

- 原始输入：`project_task {folder:"<ws>", action:"export", input:{format:"srt", version:"v1", path:"反斜杠\\字幕.srt"}}`（`\` 为 Unix 文件名中的字面反斜杠）。
- 实际输出：`isError=false`，工作区实际创建文件名为 `反斜杠\字幕.srt`；但 `result.relative_path="反斜杠/字幕.srt"`，`workspace.join(relative_path)` 不存在（`workspace_join_reported_exists_before_copy=false`）；账本条目记录 `relative_path="反斜杠/字幕.srt"`。随后把该导出文件复制到实际嵌套路径 `反斜杠/字幕.srt`（此前从未在此路径导出），调用 `export ... path:"反斜杠/字幕.srt", overwrite:true`，实际 `isError=false`（`unrecorded_nested_path_copy_overwrite_allowed=true`）。根因：`src/mcp/tools/paths.rs::ExportPlan::prepare` 用 `components.join("/").replace('\\', "/")` 生成 `relative_path`，同时作为响应字段与账本键；而 `target` 用原始组件构造，导致 Unix 字面反斜杠路径与嵌套路径在账本/响应中冲突，账本白名单不再绑定真实路径。最小修复：Unix 拒绝导出路径中的字面反斜杠（或仅 Windows 归一；`valid_ledger_relative_path` 已拒绝账本内反斜杠），并让 `relative_path`/账本键由实际目标组件一致生成；补反斜杠路径响应与账本覆盖拒绝测试。

### 新反例 3（观察/信任边界）：伪造合法账本条目与跨项目复制

同在 `probe_r2_new.py`（2/2 复现）。手工向 `<data>/projects/<id>/export_ledger.json` 追加合法 JSON 条目 `{relative_path:"伪造 记录 #1.srt", format:"srt", source:{}, bytes:108000, sha256:<该手写文件真实 SHA>}`（工作区文件为手写哨兵，未由应用导出），MCP 调用 `export srt overwrite=true path:"伪造 记录 #1.srt"` 实际 `isError=false`，108000 字节文件被替换（`forged_source_empty_object_accepted=true`、`forged_target_replaced=true`），账本随后写入新摘要。代码层面 `validate_export_ledger` 只校验 `source` 是对象，不验证 `source.kind/format/revision` 与实际修订/项目绑定，账本无签名/HMAC；复制账本到另一项目同理，只要目标路径/格式/大小/SHA 匹配即可通过。该路径需要本地数据目录写权限（同一权限已可改 `project.json`/版本/预览），MCP 自身不暴露写账本入口，故列观察/信任边界；若希望账本抗伪造，需校验 source schema 与项目/修订存在性并考虑项目级认证标记；B06 文档应说明仅防误覆盖/宿主越权，不防本地同权限篡改。该探针同时独立验证：`sha256_file` 对 108000 字节（>64KB，多块流式）摘要与 Python SHA-256 一致（否则覆盖会被拒绝）；同大小 1 字节修改的已记录导出被 `unauthorized_path` 拒绝且账本不变；恢复原字节后覆盖成功（`probe2`）。

### 其他独立验证

- 第 1 轮原反例探针 `probe_findings.py`（1/1）：非导出 `.srt`/未绑定 `.mp4` 均 `unauthorized_path`、SHA 不变、`cutline_exports_exists=false`、`details.preview_path="revisions/<uuid>/preview.mp4"`、`contains_abs_data_dir=false`；转绿。
- 第 2 轮写失败注入 `probe_writefail_r2.py`（`RLIMIT_FSIZE=1024` + 忽略 `SIGXFSZ`，1/1）：先把 v1 导出到已记录 `已记录 写失败 #1.srt`（>1024 字节），受限服务器下覆盖该记录目标返回 `action_failed`/`retryable=true`，旧字节与 mode 保留、工作区树/manifest/账本字节不变、无 `.staging-*` 与 `.export-ledger-*`；新建嵌套目录导出返回 `action_failed` 且目录未创建；恢复普通服务器后覆盖已记录目标与新建嵌套路径重试均成功，账本最终 2 条无临时；重启可读账本得到验证。
- 共享 CLI `workspace_sync` 残留 `probe_cli_shared.py`（1/1）：仍将导出 MP4 在 CLI 重开时导入为第 2 个素材（`assets 1→2`、清单变化），作者已登记独立缺陷，未越界改 `workspace_sync.rs`。
- `tests/host_integrations.rs`：候选副本为 B06 合入前的 4 用例版本（主工作区 04:58 后已是 B06 新版），本轮相关回归按候选副本跑得 4/4；不影响 B04 结论，但下游集成需用当前主线重跑。

## 剩余问题（按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通 | `src/mcp/tools.rs::sanitize_preview_text` / `sanitize_preview_error` / `sanitize_preview_json` / `preview_failed_error` | 设 `previews[v1].error.message` 含 `workspace_dir` 绝对路径 + `/etc/passwd` + token；重启后调用 preview 查询或 MP4 导出；读错误 `details.preview_error.message`/extra | 错误响应仍可能泄露任意绝对宿主路径、工作区路径、token；不符协调决定“任意错误 message/details/extra/JSON 不含绝对宿主路径/token”；`preview_path` 本身已相对 | 通用递归脱敏绝对路径/workspace_dir/秘密或不再回显原始 worker 文本；新增 data/workspace 不同祖先及任意绝对路径/token 断言；保留相对 `preview_path` 与成功 `video_path` 契约 | `mcp_export_safety`（扩展脱敏用例）、`mcp_edit_contract`、`mcp_media_boundaries`、`probe_r2_new.py` 复跑 |
| 普通 | `src/mcp/tools/paths.rs::ExportPlan::prepare`（`relative_path` 生成/账本键） | Unix 下 `export path:"反斜杠\\字幕.srt"`；核对 `result.relative_path` 与工作区实际文件；复制导出文件到 `反斜杠/字幕.srt` 后 `overwrite=true` | 响应相对路径指向不存在位置；账本键与真实路径不一致；可放行未记录的实际嵌套路径副本覆盖 | 拒绝 Unix 字面反斜杠路径或按真实组件一致生成相对路径/账本键（不把文件名中 `\` 当分隔符）；补响应路径与账本覆盖拒绝测试 | 新增路径安全测试、`mcp_export_safety`、`mcp_media_boundaries`、`probe_r2_new.py` |
| 观察 | `src/mcp/tools/paths.rs::validate_export_ledger` / `PendingExportLedger` | 直接编辑数据目录 `export_ledger.json` 追加 `source:{}` + 真实 SHA 条目；`overwrite=true` 成功替换手写文件；复制账本跨项目同理 | 本地同权限写者可伪造账本授权（无签名、不校验 source/项目绑定）；MCP 不暴露写账本入口，属本地写信任边界 | 记录限制并告知 B06；如需抗篡改，校验 source schema/项目/修订存在性并加项目级认证；不要声称账本防本地篡改 | B04 文档/B06 文案；可选账本 hardening 测试 |
| 观察 | `src/workspace_sync.rs`、`src/mcp/server.rs`、`jobs.rs`、`paths.rs` 极端窗口、平台/TOCTOU | 见第 1 轮与作者第 2 轮残留 | 共享 `workspace_sync` CLI/API/Pi 仍导入导出 MP4；排队 `current` 未在入队固定、发布后取消临界窗口归 B05；`server.rs` INSTRUCTIONS 仍为旧同步文案；账本 4 MiB 上限、发布成功后账本 `persist` 极端失败留下未记录目标；旧无账本导出不可覆盖；非 Unix/TOCTOU 未实测 | 均按作者/协调交接保留；B05 固定版本与取消边界、B06 文案与 `workspace_sync` 另开依赖；D01/C04 不改账本格式不越界 | B05 取消/固定版本集、B06 文档复核、跨 CLI/API/Pi 新用例、平台实机测试 |

## 独立运行命令、计数和环境缺项

均在 `/home/k0/Code/.cutline-alpha-work/B04-review` 执行，清理 `CUTLINE_URL CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_DATA CUTLINE_PORT OPENAI_API_KEY`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework2`、`CARGO_BUILD_JOBS=3`；日志 `/tmp/opencode/B04-review/r2/`。

| 命令/场景 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| 卡片验证集：`cargo test --locked --no-fail-fast --test mcp_media_boundaries --test mcp_export_safety --test project_task_mcp --test delivery_publish --test session_publish` | 0 | 合计 **51 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`delivery_publish` 18/0/1（既有样本）、`mcp_export_safety` 11/0/0、`mcp_media_boundaries` 12/0/0、`project_task_mcp` 1/0/0、`session_publish` 9/0/1（既有 helper） | `/tmp/opencode/B04-review/r2/card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_edit_retry --test mcp_edit_contract --test mcp_stdio --test preview_worker --test host_integrations` | 0 | 合计 **88 通过 / 0 失败 / 1 忽略 / 0 内部跳过**：`host_integrations` 4、`mcp_edit_contract` 14、`mcp_edit_retry` 8、`mcp_stdio` 22、`preview_worker` 40（1 既有 helper 忽略） | `/tmp/opencode/B04-review/r2/related.log` |
| `cargo check --locked --tests` | 0 | 编译检查通过 | `/tmp/opencode/B04-review/r2/check.log` |
| A02 修订差异核对：`diff -u A02原件 tests/mcp_media_boundaries.rs` 对比 `a02-revision.diff`；`git apply --check --unsafe-paths B04.patch`；`git diff --check` | 0 | 两个 hunk 与批准差异一致（仅文件头路径/时间戳差）；补丁可应用；无空白错误；5 文件与 artifacts 逐字节一致 | 终端输出；`/tmp/opencode/B04-review/a02-actual.diff` |
| `probe_findings.py <target>/debug/cutline` | 0 | 1/1：第 1 轮反例 1/2 转绿（拒绝/字节树不变/相对 preview_path/无 data 路径/无空目录） | `/tmp/opencode/B04-review/r2/finding-run-1.json` |
| `probe_r2_new.py <target>/debug/cutline`（2 次） | 每次 0 | 2/2：新反例 1（任意路径/token 泄露）与新反例 2（反斜杠路径/账本键错位）稳定复现；探针 2 同大小修改拒绝、恢复覆盖成功；探针 3 伪造账本成功且 108000 字节流式 SHA 匹配；探针 4 未记录嵌套副本覆盖成功 | `/tmp/opencode/B04-review/r2/probe_r2_new-run-{1,2}.json` |
| `probe_writefail_r2.py <target>/debug/cutline` | 0 | 1/1：已记录目标与新建嵌套目录写失败均 `action_failed`，旧字节/mode/manifest/账本/树不变，临时清理；普通服务器重试成功且账本 2 条；重启可读 | `/tmp/opencode/B04-review/r2/probe_writefail_r2.out` |
| `probe_cli_shared.py <target>/debug/cutline` | 0 | 1/1：CLI 共享扫描仍导入导出 MP4（assets 1→2）；作者已登记独立缺陷 | `/tmp/opencode/B04-review/r2/cli-shared.out` |
| `probe_real_previewfail.py <target>/debug/cutline` | 0 | 1/1：真实删除零拷贝原片触发 post-commit preview_failed，错误只含 `ffmpeg 执行失败`，无 workspace/data 绝对路径（当前真实错误无泄漏） | 终端输出 |

环境缺项：仅 Linux uid 1000 本机；未运行前端构建/测试与全仓全部 Rust 目标；未验证 macOS/Windows 的符号链接、只读位、`nlink`/dev-ino、大小写/路径分隔（反斜杠）和原子 rename 语义；未使用真实授权中文素材、真实转写模型、真实 Codex/Claude Code/桌面/Pi/HTTP 宿主或 Final Cut Pro 真机；未注入真实 ENOSPC/进程强杀（使用 `RLIMIT_FSIZE` 模拟写失败）；B05 取消六窗口/EOF/断线未测；跨进程并发导出未独立压测（同会话并发由测试覆盖，跨进程依赖现有 Store 排他锁）；本地并发写者 TOCTOU 未确定性命中；候选副本 `tests/host_integrations.rs` 为 B06 合入前旧副本（4 用例），主工作区最新 B06 版本未在此候选副本重跑。

## 是否允许下游接手，以及明确限制

- **当前候选不支持“已验收 B04”转正/合并发布**：核心账本与保护行为已成立，但新反例 1（任意绝对路径/token 脱敏缺口）违反协调决定，新反例 2（Unix 反斜杠路径与账本键错位）违反路径安全/严格按路径白名单；两项均为小范围代码修复，修后按本报告复验集合重跑通过即可签收。
- **B05**：可在隔离副本继续取消/固定版本/恢复工作，但不得将当前候选错误响应或账本路径规范化视为最终冻结接口；继续保留 B04 三阶段边界（准备/渲染/可信预览私有暂存→取消检查→准备账本临时→创建目录/同父目录 staging/原子发布/最终位置校验→提交账本）；必须在提交点固定排队 `current` 版本，并在发布临界窗口以磁盘原子产物为权威处理取消终态；`tests/mcp_job_lifecycle.rs` 仍由 B05 接收并保留 A02 原断言。
- **B06**：可继续宿主文档，但必须按账本严格口径说明 `overwrite=true` 仅允许已记录且大小/SHA 未变的导出，未记录旧交付（含无账本旧工程）/手写同扩展名文件/未绑定新素材/修改过的导出拒绝，损坏账本 `corrupt_ledger` 保留原件；错误仅承诺相对 `preview_path`、不承诺错误含 `data_dir`/绝对路径；继续登记共享 `workspace_sync` 残留并提醒 `server.rs` INSTRUCTIONS 旧同步文案；不要声称 MCP 已绑定重开会自动发现新素材。
- **D01/C04**：可继续各自独立范围（`src/export/package.rs` 等未改），但不得写入/迁移 `export_ledger.json`、不得修改 B04 账本格式或绕过白名单；继续保留固定版本 `result.version`/MP4 `source`、纯工程导出不触发 preview worker、三阶段边界；共享 `workspace_sync` 导出忽略与旧交付账本迁移作为独立依赖交协调人另开。
- **总体限制**：返工期间下游只可做明确标注“基于未验收 B04 第 2 轮候选”的离线准备/接口预研；合并、真实宿主交付或依赖 B04 验收的集成测试须等两项普通缺陷闭合后复验。本报告仅追加复核记录，未修改任何产品/测试/验收标准。

---

# B04　独立复核　第 3 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未修改产品、测试、验收标准，未提交）。候选 `/home/k0/Code/.cutline-alpha-work/B04-review`（已同步第 3 轮 5 文件），`HEAD=58c30868bca8336e0c599a65f6c88a4d0aec1001`；主工作区仅阅读更新后的 `docs/evidence/alpha/B04.md` 第 3 轮与 `STATUS.md`，仅追加本报告。文件 SHA-256：`src/mcp/tools.rs = 27b2ce33e85451a24410956532c0f9e26b9c88a994a3ae66ea6aca7d148776a0`（4110 行）；`src/mcp/tools/paths.rs = 8a6a6e7c3781d6f73a3f848d5224e1912b9a60983e3545a5ece901ee41c58c55`（1029 行）；`tests/mcp_media_boundaries.rs = 714521e39896d651178100aa223c4b5ad0874c9d3307d4354097784648fb5525`（与第 2 轮协调批准哈希一致，1549 行）；`tests/mcp_export_safety.rs = 0ba3833a8b9377360411b5f28e185aba47a00bcba345eb2ed9bbcca0a7746f93`（3367 行）；`tests/mcp_edit_contract.rs = 79fc0d2562bb4265700ef561fb7fe532f31c3bf217c710c030159873c351e9d5`（与第 2 轮授权哈希一致，3112 行）。5 文件与 `/home/k0/Code/.cutline-alpha-artifacts/B04/files/` 逐字节一致；`B04.patch` SHA `9043047d…` 在当前主工作区 `git apply --check --unsafe-paths` 退出 0；`rework-r3.patch` SHA `d5eb6481…`。环境：Linux x86_64 uid 1000；cargo/rustc 1.101.0；FFmpeg/FFprobe n9.1；Node v26.15.0；构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework3`、`CARGO_BUILD_JOBS=3`。
- 结论　**返工（核心导出/账本/路径行为已通过，通用脱敏仍有明确遗漏）**。第 2 轮两项问题主体已修复并验证：Unix 反斜杠导出路径现拒绝且不落盘/不记账，`relative_path`/实际路径/账本 key 对正向、`.`/`//`、尾随空格点、NFC/NFD、副本/大小写/改名变体保持正确一致；账本 schema v2 绑定 `project_id`、严格 `source` 结构与当前修订 `(id,number)`，`source:{}`/错误版本/跨项目复制均 `corrupt_ledger` 并保留原件；通用脱敏已能清除常规空白/标点前的 Unix/Windows/UNC 路径、标准 URL 凭据、带标签普通 token/secret 与空格分隔的内部 token 字符串。但独立构造并实际运行的新反例（2/2 稳定）证明脱敏器仍遗漏多种明确要求的形式：反引号/中文字符紧邻的 Unix 绝对路径、中文字符紧邻的 Windows 盘符路径、Windows 单反斜杠根路径、密码含未编码 `@` 的 URL 残余、`X-Api-Key` 头部值、`CUTLINE_INTERNAL_TOKEN` 前缀后随机十六进制内部 token，均在 preview query 与 MP4 export 错误 `preview_error.message` 中原样泄露。该缺口命中协调要求与第 3 轮复核重点，需修复后复验，故不能签收。

## 第 2 轮问题与协调行为核对

| 项目 | 本轮核对结果 | 结论 |
|---|---|---|
| 递归脱敏（第 2 轮普通项） | 新增 `redact_error_text`/`redact_error_json` 接入 `ToolError::new`/`envelope`；常规作者测试与第 2 轮探针 `probe_r2_new.py` 中 workspace 路径/`/etc/passwd`/常规 Windows/UNC/URL 凭据/`SECRET_TOKEN_*`/含 token 词的内部 token 字符串均不再泄露（`leaks_*` 全 false），`preview_path` 保持相对、错误码与 retry 字段正常、成功 `preview.result.video_path` 仍为可访问绝对路径，拒绝无 `cutline-exports`/账本副作用；但独立新探针发现下述多种遗漏形式 | 常规形态闭合；脱敏要求仍有普通级漏洞 |
| Unix 反斜杠/路径键（第 2 轮普通项） | 非 Windows 平台拒绝任何含 `\` 的导出路径（`unauthorized_path`，不创建文件/目录/账本）；`relative_path` 去掉了 `.replace('\\','/')`，由实际组件统一生成；独立 `probe_r2_new.py` 第 4 段确认反斜杠请求拒绝、`actual_file_exists_with_backslash=false`；作者测试覆盖 5 种反斜杠变体、正斜杠同名、`.`/`//`、尾随空格点、NFC/NFD、副本/大小写/改名并全部通过 | 已闭合（Windows/macOS 文件系统规则仍属未测平台限制） |
| 账本 schema v2 加固（第 2 轮观察项） | `ExportLedgerFile` 增 `project_id`，`validate_ledger_source` 严格校验 `revision_export`（srt/fcpxml、format 一致、恰 4 字段）与 `preview_copy`（mp4、playable/reencoded=false/new_version=false/revision_count_unchanged、恰 7 字段），并要求 `(revision_id,revision_number)` 存在于当前项目快照；`source:{}`、坏 `revision_number`、跨项目复制均 `corrupt_ledger` 且原件/目标/树/清单不变（作者测试与 `probe_r2_new.py` 复跑确认）；格式权威改由账本 `format` 校验，去掉文件名扩展依赖 | 已加固；本地数据目录写权限仍可信边界（见下） |
| A02 批准修订 / B03 契约断言 | `tests/mcp_media_boundaries.rs` 哈希 `714521e3…` 与第 2 轮批准版完全相同；`a02-actual.diff` 仍只有批准单测试两 hunk，其余 11 测试未改；`tests/mcp_edit_contract.rs` 哈希 `79fc0d25…` 与第 2 轮授权版完全相同，仅原一处绝对 `preview_path` 断言最小修订；无新增弱化/跳过/过滤 | 保持原样，无额外改动 |
| 前几轮行为回归 | 卡片与相关回归全部通过；导出三阶段、源/别名/数据/链接/越界保护、默认 `output_exists`、显式覆盖摘要/大小/账本、MP4 可播可信预览、纯工程无 preview worker、固定版本/重启/并发、写失败清理与重试、B03 状态权威/暂存/图片省略/7 工具均无回归；第 1/2 轮探针 `probe_findings.py` 与 `probe_r2_new.py` 均转绿 | 无回归 |

## 作者未提供的反例、原始输入、实际输出、复现率

脚本与输出存 `/tmp/opencode/B04-review/` 与 `/tmp/opencode/B04-review/r3/`，运行二进制 `/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework3/debug/cutline`。

### 新反例（普通，脱敏遗漏格式，含凭据/内部 token 形态）：2/2 稳定复现

脚本 `/tmp/opencode/B04-review/probe_r3_new.py`，输出 `r3/probe_r3_new-run-{1,2}.json`。准备：工作区与数据目录置于不同祖先临时目录；v1 后停服将 `previews[v1]` 设为：

```json
{"state":"failed","error":{"code":"render_failed","message":"backtick `/etc/passwd` chinese位于/opt/r3data/file.txt chinese位于C:\\Users\\alice\\clip.mp4 rooted \\Users\\bob\\clip.mp4 url https://user:p@55word@example.test/private X-Api-Key: a1b2c3d4e5f6 CUTLINE_INTERNAL_TOKEN: 0123456789abcdef0123456789abcdef normalurl https://alice:pa55word-r3@example.test/private token CONTROL_SECRET_R3_9a4f"}}
```

- 原始输入：重启 MCP 后 `project_task {folder:"<ws>", action:"preview", input:{version:"v1"}}` 与 `project_task {folder:"<ws>", action:"export", input:{format:"mp4", version:"v1"}}`。
- 实际输出（query 与 export 相同）：错误码均为 `preview_failed`，`details.preview_path="revisions/<uuid>/preview.mp4"`，常规对照项（`normalurl` 的 `alice:pa55word-r3`、`token CONTROL_SECRET_R3_9a4f`）正确变为 `<redacted>`，无 `cutline-exports`；但解析后的 `details.preview_error.message` 为：

```text
backtick `/etc/passwd` chinese位于/opt/r3data/file.txt chinese位于C:\Users\alice\clip.mp4 rooted \Users\bob\clip.mp4 url https://<redacted>@55word@example.test/private X-Api-Key: a1b2c3d4e5f6 <redacted>: 0123456789abcdef0123456789abcdef normalurl https://<redacted>@example.test/private token <redacted>
```

- 仍泄露的具体项（2/2）：① 反引号后的 Unix 绝对路径 `/etc/passwd`；② 中文字符紧邻的 `/opt/r3data/file.txt`；③ 中文字符紧邻的 Windows 盘符路径 `C:\Users\alice\clip.mp4`；④ Windows 单反斜杠根路径 `\Users\bob\clip.mp4`；⑤ 密码含未编码 `@` 的 URL 残余 `55word`；⑥ 常见 `X-Api-Key:` 头部值 `a1b2c3d4e5f6`；⑦ `CUTLINE_INTERNAL_TOKEN:` 后的随机十六进制内部 token `0123456789abcdef0123456789abcdef`（标签词被过度替换成 `<redacted>`，值反而原样保留）。根因：`redact_error_paths` 只在前一字符属于有限 ASCII 空白/标点或固定中文标点集合时启动，不识别反引号、中文普通字词后紧邻、Windows 单 `\` 根前缀；`redact_error_urls` 遇到第一个 `@` 即截断；`ERROR_SENSITIVE_LABELS` 只含下划线 `api_key` 不含连字符 `api-key`，且 `CUTLINE_INTERNAL_TOKEN` 中 `_` 前缀导致标签匹配被跳过，后续随机十六进制值又无标记/前缀被 token 启发式放过。`preview retry`（untrusted 叶子）走通用错误未包含该持久化消息，故该入口本例未泄露；但同一脱敏器用于所有 `ToolError` 的 message/details/extra，同类文本进入任意错误字段同样会泄露。
- 最小修复：脱敏边界改为“非路径字符即可启动”或基于完整 token/扫描器识别，覆盖反引号、中文无标点相邻、Windows 单 `\` 根路径/盘符大小写；URL 认证段按 authority 中最后一个 `@` 处理或整体清洗 userinfo；敏感标签支持 `-`/`_`/环境变量式前缀（如 `x-api-key`、`cutline_internal_token`）且标签匹配不被前导 `_` 阻断，或在标签后同时剥离标签与值；补充上述每种形式的恶意 `preview_error.message` 在 query/export/proof 错误 envelope 的断言。复核探针应保持普通错误码/相对 `preview_path`/retry 字段与成功 `video_path` 不变。

### 观察验证：账本 v2 对“有效 source schema”的本地伪造仍属信任边界

`/tmp/opencode/B04-review/probe_ledger_forge_v2.py`（1/1，`r3/ledger-forge-v2.json`）：正常导出取得合法 v2 账本（含真实 `project_id` 与 v1 UUID/编号），手工向 `export_ledger.json` 追加条目 `relative_path="本地伪造 v2 #1.srt"`、`format:"srt"`、`source:{kind:"revision_export",format:"srt",revision_id:<真实v1>,revision_number:1}`、手写文件真实 `bytes/sha256`，重启/调用 `export overwrite=true` 实际成功并替换该手写文件（`forged_valid_source_accepted=true`、`target_replaced=true`）。这符合作者第 3 轮已记录限制：schema v2 只阻止空 source/错误版本/跨项目错配，不能防同权限本地数据目录写者伪造完整合法绑定；账本无签名/HMAC，MCP 不暴露写账本路径。建议 B06 明确“仅防误覆盖/未授权宿主覆盖，不防本地数据目录篡改”，若需抗篡改另开认证/密钥设计。该结果不构成本轮阻断，但应在交接限制中保留。

### 其他独立验证（全部通过/保持登记）

- `probe_findings.py`（1/1）：第 1 轮两反例转绿（未导出 `.srt`/未绑定 `.mp4` 均 `unauthorized_path`、SHA 不变、无 `cutline-exports`；data 路径与 preview 绝对路径不泄露）。
- `probe_r2_new.py`（1/1）：第 2 轮反例转绿：workspace/`/etc/passwd`/secret 脱敏；账本 `source:{}` 返回 `corrupt_ledger` 且目标未替换；反斜杠请求拒绝且不落盘；同大小修改拒绝、恢复后覆盖成功（`probe2`）；108000 字节伪造已被 schema v2 拒绝（不再作为流式 SHA 正向证据，流式 SHA/同大小修改由作者测试与 probe2 覆盖）。
- `probe_writefail_r2.py`（`RLIMIT_FSIZE=1024`，1/1）：已记录目标覆盖写失败返回 `action_failed`/`retryable=true`，旧字节/mode/树/账本/manifest 不变、无 `.staging-*`/`.export-ledger-*`；新建嵌套目录写失败不建目录；普通服务器重试覆盖与新建目录均成功、账本 2 条、重启可读。
- `probe_real_previewfail.py`（1/1）：真实删除零拷贝原片触发 post-commit `preview_failed`，仅返回 `ffmpeg 执行失败`，无 workspace/data 绝对路径。
- `probe_cli_shared.py`（1/1）：共享 CLI `workspace_sync` 仍把导出 MP4 在重开时导入（assets 1→2、清单改写），作者保持登记独立缺陷、未越界修改 `workspace_sync.rs`。

## 剩余问题（按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（凭据/内部 token 形态泄露时升级关注） | `src/mcp/tools.rs::redact_error_paths` / `redact_error_urls` / `redact_error_labeled_values` / `redact_error_token_heuristics` | 设持久化 `previews[v1].error.message` 含反引号/中文相邻 Unix 路径、中文相邻 Windows 盘符、单 `\` 根路径、含未编码 `@` 密码 URL、`X-Api-Key` 头、`CUTLINE_INTERNAL_TOKEN: <随机hex>`；调用 preview query 或 MP4 export | query/export 错误 `details.preview_error.message` 泄露上述绝对路径、URL 凭据残余、API key 与内部 token 值；违反协调脱敏要求与第 3 轮复核重点（虽需异常/持久化错误文本触发，但与作者已接受测试前提相同） | 扩展路径启动边界/Windows 单反斜杠/URL 完整 authority 清洗/`-` 与 `_` 环境变量式标签及随机值脱敏；避免只替换标签词而漏值；新增 7 类恶意 message 用例（保留错误码/相对 `preview_path`/retry/成功 `video_path`） | `mcp_export_safety` 扩展脱敏用例、`mcp_edit_contract`、`mcp_media_boundaries`、`probe_r3_new.py` 2/2 全不泄露 |
| 观察 | `src/mcp/tools/paths.rs::validate_export_ledger` / `validate_ledger_source` | 本地数据目录写者追加完整合法 `project_id` + `source` + 真实修订绑定的手写条目并覆盖手写等摘要文件（`probe_ledger_forge_v2.py`） | 本地同权限写者可伪造完整账本条目，绕过“仅本应用导出”审计语义；MCP 本身不暴露账本写入口，属数据目录本地写权限信任边界 | 在 B04/B06 文档明确不防本地同权限篡改；如需抗伪造另开 HMAC/密钥或外部可信账本设计；不要宣称账本可抵御本地篡改 | 文档复核；可选账本认证设计卡 |
| 观察 | schema v1 → v2 兼容；`src/workspace_sync.rs`、`src/mcp/server.rs`、`jobs.rs`、错位脱敏/平台限制 | 旧 v1/无 `project_id` 账本（第 2 轮候选产生）被 `corrupt_ledger` fail-closed 保留原件，无自动迁移/前向兼容；共享 CLI 重开仍导入导出 MP4；排队 `current` 与发布后取消临界窗口归 B05；`server.rs` INSTRUCTIONS 旧同步文案、JSON-RPC 参数层直接返回 `RpcError` 未走 `ToolError` 脱敏；非 Unix/Windows 大小写/NFC/权限/链接未真机验证；本地写者校验→rename TOCTOU 未封闭；账本 4 MiB、发布成功后 `persist` 极端失败窗口 | 均为已记录限制或范围外交接；schema 升级发生在未发布候选内部，但若已有第 2 轮数据目录需人工移走/修复旧账本 | 保持作者第 3 轮登记与交接；B05 固定版本/取消、B06 旧同步文案与脱敏边界说明、共享 `workspace_sync` 另开依赖；后续迁移/平台/TOCTOU 另测 | B05/B06 交接复核；旧 schema/失败注入回归；平台实机后续 |

## 独立运行命令、计数和环境缺项

均在 `/home/k0/Code/.cutline-alpha-work/B04-review` 执行，清理 `CUTLINE_URL CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_DATA CUTLINE_PORT OPENAI_API_KEY`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework3`、`CARGO_BUILD_JOBS=3`；日志 `/tmp/opencode/B04-review/r3/`。

| 命令/场景 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| 卡片验证集：`cargo test --locked --no-fail-fast --test mcp_media_boundaries --test mcp_export_safety --test project_task_mcp --test delivery_publish --test session_publish` | 0 | 合计 **54 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`delivery_publish` 18/0/1、`mcp_export_safety` 14/0/0、`mcp_media_boundaries` 12/0/0、`project_task_mcp` 1/0/0、`session_publish` 9/0/1 | `/tmp/opencode/B04-review/r3/card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_edit_retry --test mcp_edit_contract --test mcp_stdio --test preview_worker --test host_integrations` | 0 | 合计 **88 通过 / 0 失败 / 1 忽略 / 0 内部跳过**：`host_integrations` 4、`mcp_edit_contract` 14、`mcp_edit_retry` 8、`mcp_stdio` 22、`preview_worker` 40（1 既有 helper 忽略） | `/tmp/opencode/B04-review/r3/related.log` |
| `cargo check --locked --tests` | 0 | 编译检查通过 | `/tmp/opencode/B04-review/r3/check.log` |
| 文件/补丁/A02/B03 核对：5 文件与 artifacts `cmp`；`git apply --check --unsafe-paths B04.patch`；`git diff --check`；A02 哈希 `714521e3…`、`mcp_edit_contract.rs` 哈希 `79fc0d25…` 与第 2 轮一致 | 0 | 5 文件逐字节一致；补丁可应用；无空白错误；A02 仅批准单测试差异；B03 仅原授权一处断言；无忽略/过滤 | 终端输出；`/tmp/opencode/B04-review/tools-r3.diff`、`paths-r3.diff` |
| `probe_findings.py <target>/debug/cutline` | 0 | 1/1：第 1 轮两反例转绿 | `/tmp/opencode/B04-review/r3/findings.json` |
| `probe_r2_new.py <target>/debug/cutline` | 0 | 1/1：第 2 轮脱敏/反斜杠/伪造账本反例转绿；同大小修改拒绝、恢复成功；账本 v2 拒绝旧伪造 | `/tmp/opencode/B04-review/r3/probe_r2_new.out` |
| `probe_writefail_r2.py <target>/debug/cutline` | 0 | 1/1：写失败保留旧目标/mode/树/账本/manifest，无临时；重试成功、账本 2 条、重启可读 | `/tmp/opencode/B04-review/r3/writefail.out` |
| `probe_real_previewfail.py <target>/debug/cutline` | 0 | 1/1：真实 post-commit preview_failed 无路径泄露 | `/tmp/opencode/B04-review/r3/realpf.out` |
| `probe_cli_shared.py <target>/debug/cutline` | 0 | 1/1：共享 CLI 仍导入导出 MP4（assets 1→2，已登记） | `/tmp/opencode/B04-review/r3/cli-shared.out` |
| `probe_r3_new.py <target>/debug/cutline`（2 次） | 每次 0 | 2/2：7 类脱敏遗漏稳定复现；常规 URL/token 对照均正确脱敏；错误码/相对 preview_path/成功 video_path 正常；无 `cutline-exports` | `/tmp/opencode/B04-review/r3/probe_r3_new-run-{1,2}.json` |
| `probe_ledger_forge_v2.py <target>/debug/cutline` | 0 | 1/1：完整合法 source schema 的本地伪造账本仍被接受（数据目录写权限信任边界） | `/tmp/opencode/B04-review/r3/ledger-forge-v2.json` |

环境缺项：仅 Linux uid 1000 本机；未运行前端构建/测试与全仓全部 Rust 目标；未验证 macOS/Windows 的盘符/UNC/大小写、NFC/NFD、权限/链接和原子 rename 语义；未使用真实授权中文素材、真实转写模型、真实 Codex/Claude Code/桌面/Pi/HTTP 宿主或 Final Cut Pro 真机；未注入真实 ENOSPC/进程强杀（使用 `RLIMIT_FSIZE` 模拟写失败）；B05 取消六窗口/EOF/断线未测；跨进程并发导出、本地写者校验→rename TOCTOU 未独立压测；候选副本 `tests/host_integrations.rs` 仍为 B06 合入前 4 用例旧副本（主工作区最新 B06 版本未在当前候选副本重跑）；旧 v1 账本迁移与 JSON-RPC 参数层脱敏属范围外/后续协调。

## 是否允许下游接手，以及明确限制

- **当前候选不支持按“已验收 B04”转正/合并发布**。核心账本 v2、路径键一致性、源/目录/只读/固定版本/MP4 可信预览与三阶段发布行为已通过；需 B04 作者先修复脱敏遗漏的 7 类格式（尤其内部 token/API key/URL 凭据与反引号/中文相邻路径），按本报告复验集合和 `probe_r3_new.py` 2/2 全不泄露后重新冻结哈希再复核。
- **B05**：可继续隔离副本的取消/固定版本/恢复工作，但不得依赖当前错误响应脱敏细节为最终接口；保持 B04 三阶段与账本 v2 提交边界（准备/渲染暂存→取消检查→账本临时→目录/staging/原子发布/最终校验→提交账本），发布为同步无 await 段、发布后按实际产物终态；在提交点固定排队 `current` 版本；`tests/mcp_job_lifecycle.rs` 仍归 B05。
- **B06**：可继续宿主文档，但必须按账本 v2 严格口径说明：`overwrite=true` 仅允许路径/格式/大小/SHA-256/项目绑定/来源修订全部匹配且通过源/别名/数据/只读/链接/越界保护的既有导出；未记录旧交付、手写同扩展名文件、未绑定新素材、修改过的导出、硬/符号链接别名、跨项目复制账本均拒绝；Unix 禁止反斜杠路径；账本不防本地同权限数据目录写者；错误响应脱敏不承诺任何持久化/未来错误文本绝对路径与 token，且 JSON-RPC 参数层脱敏仍待协调/JSON-RPC 层处理；继续登记共享 `workspace_sync` 残留与 `server.rs` INSTRUCTIONS 旧同步文案，并说明旧 v1 账本无自动迁移。
- **D01/C04**：不得修改/绕过账本 v2 schema 与白名单，不得写入 `export_ledger.json` 或把未脱敏绝对路径/token 放回错误 details/extra；保持固定版本 `result.version`/MP4 `source`、纯工程导出不触发 preview worker、三阶段边界与成功 `video_path` 契约；B03 `mcp_edit_contract.rs` 仍保持第 2 轮授权的一处断言，C04/C06 不要恢复绝对 `preview_path`；共享 `workspace_sync`/旧账本迁移另开依赖。
- **总体限制**：在脱敏遗漏修复并复验前，下游只可做标注“基于未验收 B04 第 3 轮候选”的离线准备/接口预研；合并、真实宿主交付或依赖 B04 验收的集成测试须等复验通过。本报告仅追加复核记录，未修改任何产品/测试/验收标准。

---

# B04　独立复核　第 4 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未修改产品、测试、验收标准，未提交）。候选 `/home/k0/Code/.cutline-alpha-work/B04-review`（已同步第 4 轮 5 文件），`HEAD=58c30868bca8336e0c599a65f6c88a4d0aec1001`；主工作区仅阅读 `docs/evidence/alpha/B04.md` 第 4 轮与 `STATUS.md`，仅追加本报告。文件 SHA-256：`src/mcp/tools.rs = 0bedbe65db0efbafd53381788de7f5d8f67017762554b527aa307d04c39e19e0`（4345 行）；`src/mcp/tools/paths.rs = 8a6a6e7c3781d6f73a3f848d5224e1912b9a60983e3545a5ece901ee41c58c55`（与第 3 轮一致）；`tests/mcp_media_boundaries.rs = 714521e39896d651178100aa223c4b5ad0874c9d3307d4354097784648fb5525`（与第 2 轮批准哈希一致）；`tests/mcp_export_safety.rs = 3c493caf67e43e6bf0b9400c603f8de3247fe81fb74942ca83ce3d2f27a72207`（3692 行）；`tests/mcp_edit_contract.rs = 79fc0d2562bb4265700ef561fb7fe532f31c3bf217c710c030159873c351e9d5`（与第 2 轮授权哈希一致）。5 文件与 `/home/k0/Code/.cutline-alpha-artifacts/B04/files/` 逐字节一致；`B04.patch` SHA `daca97bd…` 在当前主工作区 `git apply --check --unsafe-paths` 退出 0；`rework-r4.patch` SHA `7a572637…`；`paths.rs`/A02/`mcp_edit_contract.rs` 相对第 3 轮 `diff` 均为 0 行，无额外弱化/跳过。环境：Linux x86_64 uid 1000；cargo/rustc 1.101.0；FFmpeg/FFprobe n9.1；Node v26.15.0；构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework4`、`CARGO_BUILD_JOBS=3`。
- 结论　**返工（第 3 轮 7 类遗漏已闭合，但重写脱敏器仍有多类可复现泄露）**。第 3 轮 7 类遗漏（反引号后 Unix 路径、中文紧邻 `/opt` 与 `C:\Users`、单反斜杠根 `\Users`、密码含未编码 `@` 的 URL、`X-Api-Key:` 值、`CUTLINE_INTERNAL_TOKEN:` 十六进制值）经作者 15 用例与独立 `probe_r3_new.py`（2/2）验证在 preview query/export/retry 等错误出口均不再泄露；历史反例、写失败注入、真实预览失败、账本 v2/路径规则/A02 批准修订/B03 最小断言均无回归；卡片验证集 55/0/2、相关回归 88/0/1 通过。但独立构造并实际运行的新反例 `probe_r4_new.py`（2/2 稳定）发现当前脱敏器仍泄露：① 含空格/中文标点的绝对路径尾部（当前应用工作区/文件名常含空格，输出保留 `空格 路径 #1 100%`、`Smith\My Report.txt`、`，报告.txt` 等）；② 凭据 URL 为 IPv6 主机时残留 `]:8443/private/data`；③ `Cookie`/`Set-Cookie` 多分号 cookie 的后续值；④ 错误文本中的 JSON 对象/转义 JSON（`{"password":"abc123","token":"xyz789"}`、`{\"password\":\"qqq111\"}`）的短值仍原样泄露。上述均命中第 4 轮复核重点（空格路径、IPv6/端口 URL、Cookie/Set-Cookie、JSON 转义/嵌套键值、路径/凭据/token 全出口），故不能签收。

## 第 3 轮问题与前轮回归核对

| 项目 | 本轮核对结果 | 结论 |
|---|---|---|
| 第 3 轮 7 类脱敏遗漏 | 独立 `probe_r3_new.py`（2/2，`r4/probe_r3_new-run-{1,2}.json`）：反引号 `/etc/passwd`、中文紧邻 `/opt/r3data/file.txt` 与 `C:\Users\alice\clip.mp4`、根 `\Users\bob\clip.mp4`、未编码 `@` 密码 URL、`X-Api-Key:`、`CUTLINE_INTERNAL_TOKEN:` 十六进制、`SECRET_TOKEN`/control token 在 query/export 解析 message 与整响应均无泄漏，retry 无泄漏；错误码 `preview_failed`、相对 `preview_path` 保留，成功 `video_path` 绝对且存在，无 `cutline-exports`。作者新增 15 用例测试覆盖 query/export/proof replay/apply_edit job/export job/untrusted retry，全部通过 | 7 类遗漏闭合；仍有新形态见下 |
| 账本 v2/路径/A02/B03 回归 | `paths.rs` 哈希与第 3 轮一致（`8a6a6e7c…`），`diff` 0 行；`tests/mcp_media_boundaries.rs` 与 `tests/mcp_edit_contract.rs` 哈希仍 `714521e3…`/`79fc0d25…`，差异 0 行；账本 `source:{}`/跨项目/坏版本仍 `corrupt_ledger`，反斜杠路径拒绝，同大小修改拒绝，写失败保留旧目标/账本/树并可重试；固定版本/MP4 可信/源保护/B03 状态权威/暂存/图片省略/7 工具回归通过 | 无回归 |
| 账本本地写权限信任边界 | `probe_ledger_forge_v2.py` 1/1 仍复现：本地数据目录写者追加完整合法 `project_id`+`source`+真实修订绑定条目可覆盖手写同摘要文件（`forged_valid_source_accepted=true`、`target_replaced=true`）；作者继续按已记录观察交接，不阻塞本轮（但红/脱敏问题仍须修） | 观察保持 |
| 共享 `workspace_sync` / 排队 `current` / 取消 / JSON-RPC 层 / 旧 schema / 平台 | `probe_cli_shared.py` 1/1 仍 assets 1→2 导入导出 MP4（已登记独立缺陷）；排队 `current`、发布后取消窗口归 B05；`server.rs` INSTRUCTIONS 与 `RpcError` 参数层未走本轮脱敏器；旧 v1 账本仍 fail-closed 无自动迁移；非 Unix/TOCTOU 未实测；均按前轮记录 | 保持交接/限制 |

## 作者未提供的反例、原始输入、实际输出、复现率

### 新反例（高，脱敏器多形态遗漏，含凭据/JSON 短值）：2/2 稳定复现

脚本 `/tmp/opencode/B04-review/probe_r4_new.py`（输出 `r4/probe_r4_new-run-{1,2}.json`），运行二进制 `/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework4/debug/cutline`。准备：工作区 `工作区 空格 路径 #1 100%` 与数据目录 `data 空格 目录` 置于不同祖先；v1 后停服设置 `previews[v1]={state:"failed",error:{code:"render_failed",message:<injected>}}`。注入原文（简化展示，实际含真实 workspace 绝对路径）：

```text
A <workspace_abs>/素材 目录 #1 100%/clip 素材 #1 100%.mp4;
B /home/alice/客户 名单/报告.txt;
C C:\Users\Alice Smith\My Report.txt;
D /home/alice/项目，报告.txt;
E https://user:pa55word@[2001:db8::1]:8443/private/data;
Cookie: sid=abc123def456; session=ghijkl7890;
Set-Cookie: a=111222333; b=444555666;
F {"password":"abc123","token":"xyz789"};
G {\"password\":\"qqq111\"};
H 中文\\server\share\file.txt; I 中文\Users\bob\file.txt;
Proxy-Authorization: Basic dXNlcjpwYXNz; token CONTROL_SECRET_R4_9a4f;
J https://public.example.test/safe/path
```

- 原始输入：preview 查询 `project_task {folder:"<ws>",action:"preview",input:{version:"v1"}}` 与 MP4 导出 `project_task {folder:"<ws>",action:"export",input:{format:"mp4",version:"v1"}}`。
- 实际输出（query 与 export 相同，错误码均 `preview_failed`，`preview_path="revisions/<uuid>/preview.mp4"`，无 `cutline-exports`，stderr 空）：

```text
A <redacted-path> 空格 路径 #1 100%<redacted-path> 目录 #1 100%<redacted-path> 素材 #1 100%.mp4;
B <data><redacted-path> 名单<redacted-path>;
C <redacted-path> Smith\My Report.txt;
D <data><redacted-path>，报告.txt;
E <redacted>]:8443/private/data;
Cookie: <redacted>; session=ghijkl7890;
<redacted>: <redacted>; b=444555666;
F {"<redacted>"<redacted>"abc123","token"<redacted>"xyz789"};
G {\"<redacted><redacted>":\"qqq111\"};
H 中文<redacted-path>; I 中文<redacted-path>;
<redacted>: <redacted>; token <redacted>;
J https://public.example.test/safe/path
```

- 仍泄露（2/2）：① 含空格的真实工作区路径尾部 `空格 路径 #1 100%`、`/素材/目录/素材 #1 100%.mp4`（输出 `<redacted-path> 空格 路径 #1 100%<redacted-path> 目录 #1 100%<redacted-path> 素材 #1 100%.mp4`），以及 `/home/alice/客户 名单/报告.txt` 的 `名单`、`C:\Users\Alice Smith\My Report.txt` 的 `Smith\My Report.txt`、中文逗号路径 `/home/alice/项目，报告.txt` 的 `，报告.txt`；② IPv6 凭据 URL 残留 `]:8443/private/data`（密码已清但整个 URL 未替换）；③ `Cookie:`/`Set-Cookie:` 多分号头的后续 cookie 值 `ghijkl7890`、`444555666` 原样保留（`Set-Cookie` 标签词也被替换成 `<redacted>`）；④ 纯 JSON 文本 `{"password":"abc123","token":"xyz789"}` 中 `abc123`/`xyz789` 泄露，转义 JSON `{\"password\":\"qqq111\"}` 中 `qqq111` 泄露。对照项：背引号/中文相邻 UNC 与单反斜杠根、普通无凭据 URL、`CONTROL_SECRET_R4_9a4f`、`Basic dXNlcjpwYXNz` 均正确处理；错误码、相对 `preview_path` 与成功 `video_path` 契约保持。
- 根因：`redact_error_paths`/`consume_error_path` 把空白和中文标点当作路径终止符（白名单分割），遇到含空格/中文标点路径只清洗前缀、保留真实尾部；`redact_error_urls` 的 authority/全 URL 扫描以 `]` 为分隔符，IPv6 `[::1]` 在 `]` 处提前截断；`redact_error_labeled_values` 对无引号值在 `;` 截止，未覆盖 cookie 多分号后续键值；标签后遇到 JSON 键值的 `":` 结构把引号/冒号误当值起点，且 `redact_error_json` 不利用父键语义脱敏短值，导致 JSON 键值的短密码/短 token 泄露。
- 最小修复：① 路径扫描不得将路径内空格/中文标点直接当终止（至少在引号/已识别的绝对路径前缀/workspace/data 真实路径上完整吞掉，或对已知环境/项目根路径做最长前缀替换）；修复前用 `probe_r4_new.py` 所有 `leaks` 必须全 false 且保留正常无路径文本；② IPv6 凭据 URL 的整段清洗需跨越 `[`...`]` 及端口/路径，不因 `]` 提前停止；③ `Cookie`/`Set-Cookie` 等头值脱敏覆盖至下一个头/结尾（含分号多 cookie），保留错误码/正常消息；④ 处理 JSON 键值文本与对象时，若键名含 token/password/secret/cookie/authorization 等，必须无论值长度/格式脱敏其值（含引号/转义/嵌套对象键名）；⑤ 递归测试新增上述含空格路径、中文逗号、IPv6、多 cookie、纯/转义 JSON、嵌套对象键名、Unicode 转义等用例外加在 query/export/proof/job 全出口；⑥ 环境真实值读取目前仅固定 7 个键（`CUTLINE_INTERNAL_TOKEN` 等），建议按 `CUTLINE_*TOKEN/SECRET/PASSWORD` 模式补充（至少固定实际会出现的键）并避免泛化短值误伤正常消息。

### 独立探针与验证汇总

- 第 1/2/3 轮探针全部转绿：`probe_findings.py`（1/1：非导出 `.srt`/未绑定 `.mp4` 拒绝、字节不变、无空目录、脱敏无 data 路径）；`probe_r2_new.py`（1/1：反斜杠拒绝、账本伪造 corrupt_ledger、同大小修改拒绝/恢复成功；注意其 preview message 显示路径尾 `工作区 #1 100%` 残留，印证新反例）；`probe_writefail_r2.py`（1/1：写失败保留旧字节/mode/树/账本/manifest、无临时、重试成功账本 2 条）；`probe_real_previewfail.py`（1/1：真实 post-commit preview_failed 仅 `ffmpeg 执行失败` 无路径）；`probe_cli_shared.py`（1/1：CLI 仍导入导出 MP4，assets 1→2）；`probe_ledger_forge_v2.py`（1/1：有效 source 本地伪造仍接受，信任边界）。
- 过度脱敏/契约：现有测试中错误码、相对 `preview_path`、UUID/版本号、retry 字段、正常中文/英文文本与无凭据 URL、成功 `video_path`（绝对可访问）均通过；独立探针输出显示部分安全标签词（如 `Set-Cookie:`）本身被替换为 `<redacted>`，普通消息中简单标签（`key`/`basic`/`secret` 等）可能吞掉后续词，属可接受/需记录的过度脱敏边界；未发现 panic、JSON 类型改变或非确定性（2 次输出一致）。成功响应 `path`/`video_path`/`workspace_dir` 未受脱敏影响。
- 潜在未直接触发的脱敏边界（代码审查观察）：`redact_error_json` 的 `parent_key` 仅用于抑制长随机 token 误伤，不用于按敏感键名脱敏短值；当前错误 envelope 的嵌套对象键多为固定 schema，但新增任意对象/header map 错误时应补上 key 语义脱敏；`redact_error_text` 读取环境变量每次调用重建固定列表，无日志输出真实值。

## 剩余问题（按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 高 | `src/mcp/tools.rs::redact_error_paths`（当前实现 `consume_error_path`/`error_path_delimiter_char`）、`redact_error_urls`、`redact_error_labeled_values`、`redact_error_json` | 持久化 `preview_error.message` 含 `probe_r4_new.py` 的含空格/中文标点路径、IPv6 凭据 URL、多 cookie 头、JSON/转义 JSON 短密码/token；调用 preview query 或 MP4 export | 绝对路径尾部、IPv6 URL 端口/路径、Cookie 第二值、JSON `password`/`token` 短值仍泄露到错误响应；违反协调脱敏要求与第 4 轮复核重点；异常/持久化错误文本前提与作者已有测试相同 | 按上文五点修脱敏器：路径空格/中文标点完整吞噬或真实根路径最长前缀替换、IPv6/端口整段 URL、cookie 多值、JSON 键值与父键值语义脱敏、补齐环境变量模式；新增全出口用例并保留错误码/相对 preview_path/UUID/retry/正常 URL/成功 video_path | `probe_r4_new.py` 2/2 全 leak=false；`probe_r3_new.py` 2/2；`mcp_export_safety`（新增用例）、`mcp_media_boundaries`、`mcp_edit_contract`、`mcp_media_boundaries`/相关回归、`cargo check --locked --tests` |
| 观察 | `src/mcp/tools.rs::error_sensitive_env_values` | 仅读取固定 7 个环境键；若部署存在其他 `CUTLINE_*TOKEN/SECRET/PASSWORD` 且其值短/无标记出现在错误文本中，未按值脱敏 | 依赖固定键列表，遗漏其他命名环境凭据可能泄露；实际 repo 仅使用 `CUTLINE_INTERNAL_TOKEN`/`CUTLINE_SESSION_TOKEN`，影响有限 | 按 `CUTLINE_*TOKEN/SECRET/PASSWORD` 模式收集环境敏感值（仅非空、限制长度/替换）或记录明确允许键；不要打印值 | 新增环境变量命名/裸值错误用例；检查错误响应/日志无 env 原值 |
| 观察 | `src/mcp/tools/paths.rs::validate_export_ledger` / `validate_ledger_source` | 本地数据目录写者伪造完整合法 `project_id/source/修订` 条目覆盖手写文件（`probe_ledger_forge_v2.py`） | 本地同权限数据目录写者仍可绕过账本审计；MCP 不暴露写账本入口，属信任边界 | B06/文档继续明确不防本地同权限篡改；如需抗伪造另开 HMAC/密钥/外部账本设计 | 文档复核；可选认证设计卡 |
| 观察 | schema v1→v2、共享 `workspace_sync`、排队 `current`/取消、JSON-RPC 参数层、平台/TOCTOU | 旧 v1 账本 fail-closed 保留原件无自动迁移；共享 CLI 重开仍导入导出 MP4；排队 `current`/取消临界窗口归 B05；`server.rs` INSTRUCTIONS 与 `RpcError` 参数层未走 `ToolError` 脱敏；非 Unix/Windows 盘符/UNC/大小写语义、本地写者校验→rename TOCTOU、账本 4 MiB/发布成功后 `persist` 极端失败窗口未测/保留 | 均为已记录限制或范围外交接；参数层错误可能直接回显客户端输入字符串；平台/TOCTOU 尚未真机验证 | 保持作者交接与协调另开依赖；B05 固定版本/取消、B06 文档与 JSON-RPC 层协调、共享 `workspace_sync` 另开；平台/TOCTOU 后续实测 | B05/B06 交接复核、跨入口/平台/恢复测试 |

## 独立运行命令、计数和环境缺项

均在 `/home/k0/Code/.cutline-alpha-work/B04-review` 执行，清理 `CUTLINE_URL CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_DATA CUTLINE_PORT OPENAI_API_KEY`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework4`、`CARGO_BUILD_JOBS=3`；日志 `/tmp/opencode/B04-review/r4/`。

| 命令/场景 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| 卡片验证集：`cargo test --locked --no-fail-fast --test mcp_media_boundaries --test mcp_export_safety --test project_task_mcp --test delivery_publish --test session_publish` | 0 | 合计 **55 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`delivery_publish` 18/0/1、`mcp_export_safety` 15/0/0、`mcp_media_boundaries` 12/0/0、`project_task_mcp` 1/0/0、`session_publish` 9/0/1 | `/tmp/opencode/B04-review/r4/card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_edit_retry --test mcp_edit_contract --test mcp_stdio --test preview_worker --test host_integrations` | 0 | 合计 **88 通过 / 0 失败 / 1 忽略 / 0 内部跳过**：`host_integrations` 4、`mcp_edit_contract` 14、`mcp_edit_retry` 8、`mcp_stdio` 22、`preview_worker` 40（1 既有 helper 忽略） | `/tmp/opencode/B04-review/r4/related.log` |
| `cargo check --locked --tests` | 0 | 编译检查通过 | `/tmp/opencode/B04-review/r4/check.log` |
| 文件/补丁/无额外改动：5 文件与 artifacts `cmp`；`git apply --check --unsafe-paths B04.patch`；`git diff --check`；`paths.rs`/A02/B03 与第 3 轮 `diff` 0 行 | 0 | 5 文件逐字节一致；补丁可应用；无空白错误；无弱化/跳过；`mcp_export_safety` 15 个 `#[test]` | 终端输出；`r4/` 日志 |
| `probe_findings.py <target>/debug/cutline` | 0 | 1/1：第 1 轮反例转绿 | `/tmp/opencode/B04-review/r4/findings.json` |
| `probe_r2_new.py <target>/debug/cutline` | 0 | 1/1：第 2 轮反例转绿（同大小修改/伪造账本/反斜杠）；消息路径尾部仍有残留见新反例 | `/tmp/opencode/B04-review/r4/probe_r2_new.out` |
| `probe_writefail_r2.py <target>/debug/cutline` | 0 | 1/1：写失败保留旧字节/mode/树/账本/manifest，无临时；重试成功、账本 2 条、重启可读 | `/tmp/opencode/B04-review/r4/writefail.out` |
| `probe_real_previewfail.py <target>/debug/cutline` | 0 | 1/1：真实 post-commit preview_failed 无路径泄露 | `/tmp/opencode/B04-review/r4/realpf.out` |
| `probe_cli_shared.py <target>/debug/cutline` | 0 | 1/1：共享 CLI 仍导入导出 MP4（assets 1→2，已登记） | `/tmp/opencode/B04-review/r4/cli-shared.out` |
| `probe_ledger_forge_v2.py <target>/debug/cutline` | 0 | 1/1：完整合法 source 本地伪造仍被接受（信任边界观察） | `/tmp/opencode/B04-review/r4/ledger-forge-v2.out` |
| `probe_r3_new.py <target>/debug/cutline`（2 次） | 每次 0 | 2/2：第 3 轮 7 类遗漏全部不再泄露，错误码/相对 preview_path/成功 video_path 保持 | `/tmp/opencode/B04-review/r4/probe_r3_new-run-{1,2}.json` |
| `probe_r4_new.py <target>/debug/cutline`（2 次） | 每次 0 | 2/2：空格/中文标点路径尾部、IPv6 凭据 URL 残余、Cookie/Set-Cookie 后续值、JSON/转义 JSON 短密码/token 泄露稳定复现；对照项正确 | `/tmp/opencode/B04-review/r4/probe_r4_new-run-{1,2}.json` |

环境缺项：仅 Linux uid 1000 本机；未运行前端构建/测试与全仓全部 Rust 目标；未验证 macOS/Windows 的盘符/UNC/单反斜杠/大小写/Unicode 归一与原子 rename；未使用真实授权中文素材、真实转写模型、真实 Codex/Claude Code/桌面/Pi/HTTP 宿主或 Final Cut Pro 真机；未做真实 ENOSPC/进程强杀（使用 `RLIMIT_FSIZE` 模拟写失败）；B05 取消六窗口/EOF/断线未测；跨进程并发导出、本地写者校验→rename TOCTOU 未独立压测；未做全 Unicode/超长畸形文本 fuzz；候选副本 `tests/host_integrations.rs` 仍为 B06 合入前 4 用例旧副本；旧 v1 账本迁移、JSON-RPC 参数层脱敏、共享 `workspace_sync` 残留属范围外/后续交接。

## 是否允许下游接手，以及明确限制

- **当前候选不支持按“已验收 B04”转正/合并发布**。第 3 轮 7 类遗漏已闭合，但新反例证明空格/中文标点路径、IPv6 凭据 URL、多 cookie、JSON/转义 JSON 短密钥仍泄露；请 B04 作者先修复脱敏器（含路径完整吞噬、IPv6/端口 URL、cookie 多值、JSON key/value 语义与可选环境模式），按最小复验集和 `probe_r4_new.py` 2/2 全不泄露后重新冻结哈希再复核。
- **B05**：可继续隔离副本的取消/固定版本/恢复工作，但不得依赖当前错误脱敏细节或错误文本字段为最终接口；保持 B04 三阶段导出/账本 v2 边界（准备/渲染暂存→取消检查→账本临时→目录/staging/原子发布/最终校验→提交账本），发布同步无 await 段、发布后按实际产物定终态；在提交点固定排队 `current` 版本；`tests/mcp_job_lifecycle.rs` 仍归 B05；新错误出口若复用 `ToolError` 才享有本轮脱敏，直接返回错误需自行接入。
- **B06**：可继续宿主文档，但必须按账本 v2 严格口径说明已知导出覆盖、Unix 禁止反斜杠路径、账本不防本地同权限数据目录篡改、旧 v1 无迁移；错误响应不得承诺任何绝对路径/凭据/token（当前脱敏仍有空格路径、IPv6 URL、多 cookie、JSON 短值缺口，需等 B04 修后冻结文案）；继续登记共享 `workspace_sync` 残留、`server.rs` INSTRUCTIONS 旧同步文案、JSON-RPC 参数层 `RpcError` 未走脱敏器，并说明不要依赖错误中任何绝对宿主路径或凭据。
- **D01/C04**：不得修改/绕过账本 v2 schema/白名单或写入 `export_ledger.json`；保持固定版本 `result.version`/MP4 `source`、纯工程导出不触发 preview worker、三阶段边界与成功 `video_path` 契约；新错误出口复用 `ToolError::new`/`envelope`，不得绕过脱敏器；B03/A02 协调批准测试哈希保持；共享 `workspace_sync`/旧账本迁移另开依赖。
- **总体限制**：脱敏新形态修复并复验前，下游只可做标注“基于未验收 B04 第 4 轮候选”的离线准备/接口预研；合并、真实宿主交付或依赖 B04 验收的集成测试须等复验通过。本报告仅追加复核记录，未修改任何产品/测试/验收标准。

---

# B04　独立复核　第 5 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未修改产品、测试、验收标准，未提交）。候选 `/home/k0/Code/.cutline-alpha-work/B04-review`（已同步第 5 轮 5 文件），`HEAD=58c30868bca8336e0c599a65f6c88a4d0aec1001`；主工作区仅阅读 `docs/evidence/alpha/B04.md` 第 5 轮与 `STATUS.md`，仅追加本报告。文件 SHA-256：`src/mcp/tools.rs = 493d60072daa2583d0e1f26ffa2b7f73c0a81193642613841c8053b01e674aef`（4493 行）；`src/mcp/tools/paths.rs = 8a6a6e7c3781d6f73a3f848d5224e1912b9a60983e3545a5ece901ee41c58c55`（与第 3 轮一致）；`tests/mcp_media_boundaries.rs = 714521e39896d651178100aa223c4b5ad0874c9d3307d4354097784648fb5525`（与批准哈希一致）；`tests/mcp_export_safety.rs = e8facd49a23f31a42909f475bee00b8769a0f924e6017bf032eecdba30ec5a72`（3981 行）；`tests/mcp_edit_contract.rs = 79fc0d2562bb4265700ef561fb7fe532f31c3bf217c710c030159873c351e9d5`（与授权哈希一致）。5 文件与 `/home/k0/Code/.cutline-alpha-artifacts/B04/files/` 逐字节一致；`B04.patch` SHA `784b92b7…` 在当前主工作区 `git apply --check --unsafe-paths` 退出 0；`rework-r5.patch` SHA `03dc36bc…`；`paths.rs`、`tests/mcp_media_boundaries.rs`、`tests/mcp_edit_contract.rs` 相对第 4 轮 `diff` 均为 0 行。环境：Linux x86_64 uid 1000；cargo/rustc 1.101.0；FFmpeg/FFprobe n9.1；Node v26.15.0；构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework5`、`CARGO_BUILD_JOBS=3`。
- 结论　**返工（结构化固定模板方向正确，第 4 轮泄露已闭合，但仍有 3 处模板未闭合）**。作者已把 PreviewError/预失败输出改为固定安全消息并补齐纵深脱敏；独立 `probe_r4_new.py` 2/2 及作者 16 用例验证第 4 轮空格/中文标点路径、IPv6 凭据 URL、多 Cookie、JSON/转义 JSON 短值、全部 `CUTLINE_*` 环境值均不再泄露，消息变为固定“预览渲染失败”，错误码/相对 `preview_path`/commit/retry/成功 `video_path` 正常；前 4 轮账本/路径/A02/B03/写失败/固定版本等回归全部通过。但独立新反例 `probe_r5_new.py`（3/3 稳定）发现结构性固定模板仍有遗漏：① `safe_preview_error_code` 未按已知 code 白名单限制，任意可被篡改持久化的 `previews[v].error.code`（如小写 hex `deadbeef0123456789abcdef`）在 query/export/proof 的 `preview_error.code` / `commit.preview_error.code` 原样回显；② `run_tool_action` 非 Turn 分支仍用 `error.to_string()` 构造 `action_failed`，`view_frames`/`transcribe` source 动作把用户 `id` 自由文本拼入错误 message；③ `map_edit_error` 透传 B01 `error.details`，`apply_edit` 未知 `expected_revision` 的自由文本原样出现在 `error.details.expected_revision`。此外 `server.rs` 协议层 `Method not found: <method>` 仍回显任意方法文本（作者已声明范围外）。这些都直接命中第 5 轮“固定安全消息按 code 映射、不拼接原始内容，details/extra/result 不夹带任意字符串”的复核重点，故不能签收。

## 第 4 轮问题与前轮回归核对

| 项目 | 本轮核对结果 | 结论 |
|---|---|---|
| 第 4 轮泄露（空格路径/IPv6 URL/多 Cookie/JSON/环境值） | 作者新增固定模板测试和 16 个 `mcp_export_safety` 用例通过；独立 `probe_r4_new.py`（2/2，`r5/probe_r4_new.out`）中 query/export 的 `preview_error.message` 均为固定“预览渲染失败”，`leak_checks` 全 false；`probe_r3_new.py`（2/2）7 类 marker/retry leak 全 false；正常错误码/相对 `preview_path`/成功 `video_path`/无 `cutline-exports` 保持 | 第 4 轮泄露闭合 |
| 结构性固定模板（本轮重点） | PreviewError 的持久化 `message`/worker `error_text` 不再回显（`sanitize_preview_error` 固定映射）；`preview_failed_error` 的 `project.name` 固定为“项目”、`result` 改为固定状态对象，篡改项目名/消息的探针未泄露；`tools.rs` 内 `rpc_invalid_params` 参数错误改为固定模板且不含动态字段；`export_timeline` 版本错误固定；但 `preview_error.code` 任意小写格式、`run_tool_action` 非 Turn 的 `error.to_string()`、`map_edit_error` 原始 details 三处仍带自由文本（见新反例） | 主体成立；3 处未闭合 |
| 第 1–4 轮行为回归 | 账本 schema2/反斜杠拒绝/路径键一致性未改；A02 批准修订与 B03 最小脱敏断言哈希一致；`probe_findings.py`、`probe_r2_new.py`、`probe_writefail_r2.py`、`probe_real_previewfail.py`、`probe_cli_shared.py`、`probe_ledger_forge_v2.py` 均按预期；写失败注入保留旧目标/mode/树/账本/manifest、无临时、重试成功账本 2 条；共享 CLI 仍导入导出 MP4（已登记）；账本本地写者伪造仍为信任边界观察 | 无回归 |
| 测试真实性/未放宽 | `mcp_export_safety` 从 15→16 用例，仅将旧断言中因固定模板不再存在的 `<redacted>`/原文保留断言改为精确固定“预览渲染失败”并保留全部 marker/契约/副作用断言；新增对抗测试覆盖 r4 形态全出口；A02/B03 测试未改、无忽略/过滤 | 未削弱安全要求 |

## 作者未提供的反例、原始输入、实际输出、复现率

### 新反例（普通，结构性固定模板 3 处遗漏）：3/3 稳定复现

脚本 `/tmp/opencode/B04-review/probe_r5_new.py`（输出 `r5/probe_r5_new-run-{1,2,3}.json`），二进制 `/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework5/debug/cutline`。准备：工作区 `工作区 R5 结构 #1 100%`，v1 带 `request_id="r5-struct-proof"`、`proof="changed"`；停服篡改 `project.json`：

```json
{
  "name": "PROJECT_NAME_MARKER_R5",
  "previews": { "<v1>": { "state": "failed", "error": {
    "code": "deadbeef0123456789abcdef",
    "message": "PERSISTED_MESSAGE_MARKER_R5"
  }}}
}
```

- ① 原始输入：重启后 `project_task preview version=v1`、`export format=mp4 version=v1`、同 `request_id` 的 `apply_edit` 重放。实际输出：`preview_failed` 与成功固定消息“预览不可用”，项目名固定“项目”，`PERSISTED_MESSAGE_MARKER_R5`/`PROJECT_NAME_MARKER_R5` 均未出现；但 `details.preview_error.code`、`commit.preview_error.code` 均为 `deadbeef0123456789abcdef`（`code_marker_in_query/export/proof=true`）。根因：`safe_preview_error_code` 只校验长度/字符集 `[a-z0-9_-]≤64`，未按已知安全 code 白名单映射，篡改的持久化 code 被当作“安全 code”回显，且 envelope 对 `code` 键跳过长随机启发式。
- ② 原始输入：`project_task {action:"view_frames", input:{target:"source", id:"USER_INPUT_FREE_TEXT_R5_MARKER", frames:[0]}}`，以及同 id 的 `transcribe` source 动作。实际输出：两次均 `isError=true,error.code="action_failed"`，`error.message` 为 `找不到视频素材「USER_INPUT_FREE_TEXT_R5_MARKER」（可用 a1..a1 或完整 UUID）`（`user_input_marker_in_view_frames/transcribe=true`）。根因：`run_tool_action` 的 `create_turn=false` 分支（view_frames/transcribe source）仍 `map_err(|error| ToolError::new(ERR_ACTION_FAILED, error.to_string()))`；通用脱敏无法识别任意普通自由文本；`transcribe` 云端/provider 错误文本同理可能进入 message。
- ③ 原始输入：`project_task {action:"apply_edit", input:{expected_revision:"USER_INPUT_FREE_TEXT_R5_MARKER", operations:[remove_range 0..1], proof:"none", compact:true}}`。实际输出：`error.code="revision_not_found"`、`error.message="找不到指定版本"`（固定），但 `error.details={"reason":"revision_not_found","expected_revision":"USER_INPUT_FREE_TEXT_R5_MARKER"}` 原样回显用户自由文本（`user_input_marker_in_edit_details=true`）。根因：`map_edit_error` 直接 `tool.with_details(error.details.clone())` 透传 B01 原始 details（含 `expected_revision`、`request_id` 等字段），未按安全字段白名单裁剪或固定化。
- 对照项：`tools.rs` 参数层 RPC 错误（未知工具/action/未知字段/坏类型）均固定模板不含 marker；`export_timeline` 未知版本固定 `无法定位/无法导出指定版本` 不含 marker；`manifest` 未被改写、无 `cutline-exports`、stderr 空。
- 另测 `server.rs` 协议级错误：发送未知方法 `SERVER_METHOD_FREE_TEXT_R5_MARKER` 返回 `{"code":-32601,"message":"Method not found: SERVER_METHOD_FREE_TEXT_R5_MARKER"}`（作者第 5 轮已声明 `server.rs` 协议级错误范围外；仍属“服务器包装不回显自由文本”的剩余项，需 B05/协调处理）。
- 最小修复：① `safe_preview_error_code` 改为已知 code 白名单（`render_failed`/`preview_missing`/`preview_not_playable`/`preview_permission_error`/`preview_io_error`/`preview_staging_changed`/`preview_worker_terminated`/`preview_failed`/`untrusted_preview_path` 等）映射，任何未知/超长/含非法字符一律 `preview_failed`；② `run_tool_action` `create_turn=false` 分支按 action 返回固定错误（如 `"查看画面失败"`/`"语音转写失败"`），不得拼接底层 `error.to_string()`；③ `map_edit_error` 只保留安全结构化字段（reason、项目/父版 UUID、版本号、必要的 commit 凭据），移除/替换 `expected_revision` 等原始自由文本；④ 若本轮范围允许，协调修补 `server.rs::method_not_found`/协议包装固定模板，否则由 B06/B05 明确记录并在后续依赖处理。复验新增上述三输入在 query/export/proof/apply_edit/job/transcribe/view_frames/RPC 全出口无 marker，并保留错误码/相对 `preview_path`/retry/成功 `video_path`。

### 独立验证汇总

- 第 1–4 轮全部探针：`probe_findings.py`（1/1，第 1 轮反例转绿）、`probe_r2_new.py`（1/1，第 2 轮反例转绿）、`probe_r3_new.py`（2/2，7 类 marker/retry leak 全空、固定消息“预览渲染失败”）、`probe_r4_new.py`（2/2，R4 形态全 leak false、固定“预览渲染失败”、成功 `video_path` 存在、无 `cutline-exports`）、`probe_writefail_r2.py`（1/1，写失败保留旧字节/mode/树/账本/manifest、无临时、重试成功账本 2 条）、`probe_real_previewfail.py`（1/1，真实 post-commit preview_failed 返回“预览渲染失败”无路径）、`probe_cli_shared.py`（1/1，CLI 仍导入导出 MP4，assets 1→2）、`probe_ledger_forge_v2.py`（1/1，完整合法 source 本地伪造仍接受，信任边界）。
- 过/欠脱敏及契约：现有测试中错误码、相对 `preview_path`、UUID/版本号、retry、commit、images_omitted/retrieval、正常固定中文错误（如未知版本）、成功 `video_path`/导出路径均保持；固定模板丢弃原始错误文本（`preview_error.message`/worker 文本）是经协调的结构性取舍，诊断信息减少但安全目标满足；通用路径扫描为避免空格路径泄露改为吞到硬分隔符，可能对普通含斜杠/路径样式错误文本产生较大片段占位替换（安全优先，记录观察）；未发现 panic/非确定性（3 次输出一致），JSON 类型保持；未做全 Unicode/超长文本 fuzz。

## 剩余问题（按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通 | `src/mcp/tools.rs::safe_preview_error_code` / `safe_preview_message_for_code` / `sanitize_preview_error` | 停服篡改 `previews[v].error.code="deadbeef0123456789abcdef"`，调用 preview query / MP4 export / proof 重放 | 任意可篡改持久化 code（≤64 小写 `[a-z0-9_-]`，可含小写 hex 秘密）在 `details/commit.preview_error.code` 原样回显，未按已知 code 白名单；违反固定安全模板要求 | 使用显式已知 code 白名单映射，未知/非法 code 归一 `preview_failed` 并固定消息；新增篡改 code 用例断言仅固定值 | `mcp_export_safety`（新增）、`probe_r5_new.py`、`probe_r4_new.py`、`mcp_edit_contract` |
| 普通 | `src/mcp/tools.rs::run_tool_action`（`create_turn=false` 分支） | `project_task view_frames/transcribe` 的 source 目标传入 `id="USER_INPUT_FREE_TEXT_R5_MARKER"` | 错误 message 拼接底层 `error.to_string()`，回显用户输入自由文本；云端/provider 错误文本也可能进入 message；违反“不拼接原始内容” | 非 Turn 分支按 action 返回固定错误消息（不拼 `error.to_string()`）；补 view_frames/transcribe source 错误自由文本用例 | `probe_r5_new.py`、`mcp_export_safety`、`project_task_mcp`、`mcp_edit_contract` |
| 普通 | `src/mcp/tools.rs::map_edit_error`（透传 `error.details`） | `project_task apply_edit` 传非法自定义 `expected_revision="USER_INPUT_FREE_TEXT_R5_MARKER"` | B01 原始 details 含 `expected_revision` 用户自由文本原样回显到 `error.details`；其他 B01 details 字段亦未白名单化 | 仅透传安全结构化字段（reason/固定 ID/UUID/版本号/必要 commit），移除或替换原始用户输入详情；补详情自由文本用例 | `probe_r5_new.py`、`mcp_edit_contract`、`mcp_edit_retry`、`mcp_export_safety` |
| 观察 | `src/mcp/server.rs::dispatch_request`/`RpcError::method_not_found`（范围外） | 发送 JSON-RPC 未知方法名 `SERVER_METHOD_FREE_TEXT_R5_MARKER` | 协议级错误回显任意方法字符串；作者第 5 轮声明 server.rs 未改；不属于 `ToolError` 路径 | 由 B05/协调在协议层统一固定模板或脱敏；B06 不承诺协议错误不含客户端输入；补协议层用例 | B05/JSON-RPC 层协议回归、`mcp_stdio` |
| 观察 | 账本本地信任边界/旧 schema/共享 `workspace_sync`/排队 `current`/取消/平台/TOCTOU | `probe_ledger_forge_v2.py` 仍接受完整合法 source 本地伪造；其余同前轮 | 本地同权限数据目录写者仍可伪造；旧 v1 无迁移；共享 CLI 重开导入导出 MP4；排队 `current`/取消归 B05；非 Unix/Windows/TOCTOU/4 MiB/`persist` 极端窗口未真机验证；协议层模板与 `server.rs` INSTRUCTIONS 旧文案待协调 | 按前轮记录交接，不越界修改；B06 文档保持信任边界说明，B05 固定版本/取消，独立依赖另开 | 文档/交接复核；后续平台/迁移测试 |

## 独立运行命令、计数和环境缺项

均在 `/home/k0/Code/.cutline-alpha-work/B04-review` 执行，清理 `CUTLINE_URL CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_DATA CUTLINE_PORT OPENAI_API_KEY`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework5`、`CARGO_BUILD_JOBS=3`；日志 `/tmp/opencode/B04-review/r5/`。

| 命令/场景 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| 卡片验证集：`cargo test --locked --no-fail-fast --test mcp_media_boundaries --test mcp_export_safety --test project_task_mcp --test delivery_publish --test session_publish` | 0 | 合计 **56 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`delivery_publish` 18/0/1、`mcp_export_safety` 16/0/0、`mcp_media_boundaries` 12/0/0、`project_task_mcp` 1/0/0、`session_publish` 9/0/1 | `/tmp/opencode/B04-review/r5/card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_edit_retry --test mcp_edit_contract --test mcp_stdio --test preview_worker --test host_integrations` | 0 | 合计 **88 通过 / 0 失败 / 1 忽略 / 0 内部跳过**：`host_integrations` 4、`mcp_edit_contract` 14、`mcp_edit_retry` 8、`mcp_stdio` 22、`preview_worker` 40（1 既有 helper 忽略） | `/tmp/opencode/B04-review/r5/related.log` |
| `cargo check --locked --tests` | 0 | 编译检查通过 | `/tmp/opencode/B04-review/r5/check.log` |
| 文件/补丁/无额外改动：5 文件与 artifacts `cmp`；`git apply --check --unsafe-paths B04.patch`；`git diff --check`；`paths.rs`/A02/B03 与第 4 轮 `diff` 0 行 | 0 | 5 文件逐字节一致；补丁可应用；无空白错误；无弱化/跳过；`mcp_export_safety` 16 个测试 | 终端输出；`/tmp/opencode/B04-review/tools-r5.diff`、`exportsafety-r5.diff` |
| `probe_findings.py`、`probe_r2_new.py`、`probe_writefail_r2.py`、`probe_real_previewfail.py`、`probe_cli_shared.py`、`probe_ledger_forge_v2.py` | 每次 0 | 前轮反例/写失败/真实失败/共享扫描/账本观察全部保持预期 | `/tmp/opencode/B04-review/r5/probe_*.out` |
| `probe_r3_new.py <target>/debug/cutline`（2 次） | 每次 0 | 2/2：7 类 marker 全不泄露，错误码/相对 `preview_path`/成功 `video_path` 保持，message 为固定模板 | `/tmp/opencode/B04-review/r5/probe_r3_new-run-{1,2}.json` |
| `probe_r4_new.py <target>/debug/cutline`（2 次） | 每次 0 | 2/2：`leak_checks` 全 false，query/export message 均“预览渲染失败”，无 `cutline-exports`，stderr 空 | `/tmp/opencode/B04-review/r5/probe_r4_new-run-{1,2}.json` |
| `probe_r5_new.py <target>/debug/cutline`（3 次） | 每次 0 | 3/3：篡改持久化 `preview_error.code`、view_frames/transcribe source 自由 id、apply_edit 原始 details `expected_revision` 泄露稳定复现；`preview_error.message`/项目名固定模板及 RPC 工具参数/export_timeline 固定模板正常 | `/tmp/opencode/B04-review/r5/probe_r5_new-run-{1,2,3}.json` |
| 协议层未知方法探针（`server.rs`） | 0 | 返回 `Method not found: SERVER_METHOD_FREE_TEXT_R5_MARKER`（范围外观察） | 终端输出 |

环境缺项：仅 Linux uid 1000 本机；未运行前端构建/测试与全仓全部 Rust 目标；未验证 macOS/Windows 的盘符/UNC/大小写/Unicode 归一与原子 rename；未使用真实授权中文素材、真实转写模型、真实 Codex/Claude Code/桌面/Pi/HTTP 宿主或 Final Cut Pro 真机；未做真实 ENOSPC/进程强杀（使用 `RLIMIT_FSIZE` 模拟写失败）；B05 取消六窗口/EOF/断线未测；跨进程并发导出、本地写者校验→rename TOCTOU 未独立压测；未做全 Unicode/超长畸形文本 fuzz；候选副本 `tests/host_integrations.rs` 仍为 B06 合入前 4 用例旧副本；旧 v1 账本迁移、共享 `workspace_sync` 残留属范围外/后续交接。

## 是否允许下游接手，以及明确限制

- **当前候选不支持按“已验收 B04”转正/合并发布**。第 4 轮泄露已闭合，但仍有三处固定模板遗漏：`preview_error.code` 未白名单、`view_frames`/`transcribe` source 错误拼接原始自由文本、`apply_edit` error.details 透传原始 `expected_revision`；请 B04 作者按最小修复建议改动后按复验集与 `probe_r5_new.py` 3/3 无泄露再复核。
- **B05**：可继续隔离副本的取消/固定版本/恢复工作，但不得把当前错误模板/自由文本视为最终已验收；保持 B04 三阶段导出/账本 v2/取消前发布后边界，在提交点固定排队 `current`；新错误出口必须复用 `ToolError::new`/`envelope` 或固定模板，不要直接 `error.to_string()`；`server.rs` 协议级错误脱敏由 B05/协调处理；`tests/mcp_job_lifecycle.rs` 仍归 B05。
- **B06**：文档说明错误输出为固定安全模板（`preview_error.message`/多数工具错误不再回显持久化/worker/用户文本），依赖 `error.code`、相对 `preview_path`、UUID/版本号、retry、`commit`、`images_omitted`/`retrieval` 等结构化字段；当前仍有上述三处及 `server.rs` 协议错误自由文本边界，需 B04/协调修复后再冻结文案；账本仅防误覆盖/未授权宿主覆盖，不防本地同权限数据目录篡改；Unix 禁反斜杠、旧 v1 无迁移、共享 `workspace_sync` 残留与 `server.rs` INSTRUCTIONS 旧同步文案保持限制。
- **D01/C04**：不得修改/绕过账本 v2 schema/白名单，不得写入 `export_ledger.json`；保持固定版本 `result.version`/MP4 `source`、纯工程导出不触发 preview worker、三阶段边界与成功 `video_path`/导出路径契约；新错误出口复用 `ToolError`/固定模板，不拼接原始 worker/用户文本或任意 details；B03/A02 协调批准测试哈希保持。
- **总体限制**：三处模板遗漏修复并复验前，下游只可做标注“基于未验收 B04 第 5 轮候选”的离线准备/接口预研；合并、真实宿主交付或依赖 B04 验收的集成测试须等复验通过。本报告仅追加复核记录，未修改任何产品/测试/验收标准。

---

# B04　独立复核　第 6 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未修改产品、测试、验收标准，未提交）。候选 `/home/k0/Code/.cutline-alpha-work/B04-review`（已同步第 6 轮 5 文件），`HEAD=58c30868bca8336e0c599a65f6c88a4d0aec1001`；主工作区仅阅读 `docs/evidence/alpha/B04.md` 第 6 轮与 `STATUS.md`，仅追加本报告。文件 SHA-256：`src/mcp/tools.rs = 5c61cc8b6e66d9c4b09619a27b1ae1582876e6b3eab1124b67f8a3138a518171`（4628 行）；`src/mcp/tools/paths.rs = 8a6a6e7c3781d6f73a3f848d5224e1912b9a60983e3545a5ece901ee41c58c55`（与第 3 轮一致）；`tests/mcp_media_boundaries.rs = 714521e39896d651178100aa223c4b5ad0874c9d3307d4354097784648fb5525`（与批准哈希一致）；`tests/mcp_export_safety.rs = 93bc4e1768dc57d0f2b1c81f1cea5cbb84d694622914abef1cf5b8bb27069d46`（4642 行）；`tests/mcp_edit_contract.rs = 79fc0d2562bb4265700ef561fb7fe532f31c3bf217c710c030159873c351e9d5`（与授权哈希一致）。5 文件与 `/home/k0/Code/.cutline-alpha-artifacts/B04/files/` 逐字节一致；`B04.patch` SHA `0c64916e…` 在当前主工作区 `git apply --check --unsafe-paths` 退出 0；`rework-r6.patch` SHA `24eff97c…`；`paths.rs`、`tests/mcp_media_boundaries.rs`、`tests/mcp_edit_contract.rs` 相对第 5 轮 `diff` 均 0 行；`src/mcp/server.rs` 与主工作区当前文件逐字节一致（B04 未越界修改）。环境：Linux x86_64 uid 1000；cargo/rustc 1.101.0；FFmpeg/FFprobe n9.1；Node v26.15.0；构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework6`、`CARGO_BUILD_JOBS=3`。
- 结论　**返工（第 5 轮三处固定模板遗漏全部闭合，但发现 1 个新的非 UTF-8 环境变量反例）**。作者本轮：PreviewError code 已改为 15 项显式白名单（核对 `src` 全部 `PreviewError::new`/常量 code 均被覆盖），未知/路径/token/控制字符均归一 `preview_failed`；`run_tool_action` Turn/非 Turn 两分支按 action 固定消息；`map_edit_error` details 改安全白名单并丢弃 `expected_revision`/`request_id`/未知字段，`commit` 凭据按契约保留；第 5 轮反例 `probe_r5_new.py` 3/3 泄漏全 false，前 1–4 轮探针、写失败注入、A02/B03 批准测试哈希、账本 v2/路径规则/固定版本/状态权威/暂存/图片省略/7 工具等均无回归，卡片验证集 57/0/2、相关回归 88/0/1 通过。但独立构造的新反例 `probe_r6_nonutf8.py`（2/2 稳定）发现：只要进程环境中存在任意非 UTF-8 环境变量，`error_sensitive_env_values` 的 `std::env::vars()` 会 panic（`library/std/src/env.rs:170 called Result::unwrap() on Err`），所有 `ToolError` 错误响应退化为 JSON-RPC `-32603 Internal error: 请求处理发生内部错误`（丢失原业务错误码如 `unauthorized_directory`），且 panic stderr 原样打印无效环境变量的值（实测含 `SECRET_TOKEN_NONUTF8_` 前缀）；作者报告称“非 UTF-8 值不纳入替换、属记录限制”，与实现实际 panic/打印值不符。该问题命中第 6 轮“非 UTF-8/non-UTF8、panic/不泄露真实环境 token 到日志、错误码不回归”的复核重点，需修复后复验，故不能签收。

## 第 5 轮问题与前轮回归核对

| 项目 | 本轮核对结果 | 结论 |
|---|---|---|
| `safe_preview_error_code` 白名单 | `KNOWN_PREVIEW_ERROR_CODES` 15 项逐项核对覆盖 `src/application/edit.rs`（`preview_state_failed`/`preview_render_failed`/`preview_install_failed`）、`src/preview_tasks.rs`（`preview_install_failed`/`preview_output_missing`/`preview_generator_panicked`）、`src/preview_tasks/worker.rs`（`render_failed`/`preview_cancelled`/`preview_worker_terminated`）、`src/project.rs`/`store.rs`（`preview_failed`/`preview_missing`）及 `tools.rs`（`preview_not_playable`/`preview_permission_error`/`preview_io_error`/`preview_staging_changed`/`untrusted_preview_path`）；未知 code/path/token/控制字符均收敛 `preview_failed`+固定消息；`probe_r5_new.py` 3/3 `code_marker_in_query/export/proof=false`；preview retry 失败/报告/成功 status、proof/commit preview_error 均经白名单；作者 21 种 code 变体测试通过 | 已闭合 |
| `run_tool_action` 非 Turn/Turn 固定模板 | `safe_action_failure_message` 按 `view_frames`/`transcribe`/`import`/其他映射固定中文；Turn 与非 Turn 都丢弃底层 `error.to_string()`；`probe_r5_new.py` 3/3 `view_frames`/`transcribe` 自由 id marker 均 false；作者 marker 矩阵覆盖 source/timeline/provider；`transcribe`/provider 配置固定“模型服务配置无效”无 marker | 已闭合 |
| `map_edit_error` details/commit | `sanitize_edit_error_details` 仅保留固定 reason 枚举、UUID/null、数字/布尔、白名单 preview_error code+固定消息；丢弃 `expected_revision`/`request_id`/未知字段；`safe_edit_commit_value` 仅清洗 commit.preview_error，保留契约字段 `request_id`/revision/UUID/replayed/preview_state；`probe_r5_new.py` 3/3 edit details 仅 `reason=revision_not_found`、无 marker；错误 project_id 仍返回安全 UUID details；`preview_failed_error` details 已移除 request_id、commit 保留 request_id 凭据 | 已闭合 |
| 前 5 轮行为与测试 | 卡片 57/0/2（`mcp_export_safety` 17/0、`mcp_media_boundaries` 12/0、`project_task_mcp` 1/0、`delivery_publish` 18/1 忽略、`session_publish` 9/1 忽略）；相关 88/0/1；`cargo check --locked --tests` 退出 0；`probe_r4_new.py`/`probe_r3_new.py`/`probe_r2_new.py`/`probe_findings.py`/`probe_writefail_r2.py`/`probe_real_previewfail.py` 全部通过；`paths.rs`/A02/B03 哈希与批准版本一致，无弱化/跳过；`probe_cli_shared.py` 仍 CLI 重开导入导出 MP4（已登记），`probe_ledger_forge_v2.py` 仍本地完整 source 伪造可接受（信任边界观察）；`server.rs` 未改，未知方法协议回显按 B05 交接 | 无回归 |

## 作者未提供的反例、原始输入、实际输出、复现率

### 新反例（普通，非 UTF-8 环境变量导致脱敏 panic、错误码退化并打印环境值）：2/2 稳定复现

脚本 `/tmp/opencode/B04-review/probe_r6_nonutf8.py`（输出 `r6/nonutf8-run-{1,2}.json`），二进制 `/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework6/debug/cutline`。准备：以 Unix 字节环境启动 MCP，设置 `CUTLINE_INTERNAL_TOKEN = b"SECRET_TOKEN_NONUTF8_\xff"`（任意其他非 UTF-8 环境变量同样触发；initialize 成功）。

- 原始输入：`tools/call project_open {folder:"<不存在目录>"}`（预期业务 `isError=true,error.code=unauthorized_directory` 固定中文消息、stderr 空）。
- 实际输出（2/2）：JSON-RPC 响应变为 `{"error":{"code":-32603,"message":"Internal error: 请求处理发生内部错误"},"id":2,...}`（`expected_unauthorized_error_lost=true`）；进程 stderr 输出：

```text
thread 'tokio-rt-worker' (… ) panicked at library/std/src/env.rs:170:83:
called `Result::unwrap()` on an `Err` value: "SECRET_TOKEN_NONUTF8_\xFF"
```

`panic_in_stderr=true`、`env_value_leaked_in_stderr=true`。
- 根因：`src/mcp/tools.rs::error_sensitive_env_values` 遍历 `std::env::vars()`；Rust 标准库 `vars()` 对非 Unicode 名称/值执行 `into_string().unwrap()`，在任意 `redact_error_env_values`/`ToolError::new` 调用时 panic（本机实测 `library/std/src/env.rs:170:83`）。`server.rs` 捕获 panic 转为内部错误，丢失原业务错误码/模板，并把 `Err` 的 OsString debug 值写入 stderr（含真实敏感值前缀）。作者报告第 5/6 轮声称“非 UTF-8 值不纳入替换，属记录限制”，但实现并非跳过而是 panic 并打印。
- 最小修复：改用 `std::env::vars_os()`，仅对 `key.to_str()` 与 `value.to_str()` 均为 `Some` 的项做名称匹配/值收集，非 UTF-8 名称或值直接跳过且绝不 `unwrap`/打印；Unix 如需按字节匹配须避免日志输出值；补非 UTF-8 环境变量子进程测试（`OsString::from_vec`/`Command::env`），断言 `project_open` 等错误仍返回原业务码/固定消息、stderr 空、响应与 stderr 均无环境值 marker。复验 `probe_r6_nonutf8.py` 2/2 无 panic/无 marker/原错误码保留。

### 新 marker 探针（作者未写，1/1；B04 范围无泄漏）

脚本 `/tmp/opencode/B04-review/probe_r6_new.py`（输出 `r6/probe_r6_new-run-1.json`）：新增 marker（`R6_NEW_FREE_MARKER_4c9e` 等）注入：篡改 manifest 的 `name`/asset name/`preview_error.code`/`preview_error.message`；preview query/export/proof、`view_frames`/`transcribe` source marker id、`apply_edit` invalid expected_revision + marker request_id、valid wrong project UUID + marker request_id、async apply_edit job invalid expected_revision、bad preview/export version、import marker path、corrupt ledger 字段、missing folder open/locate/inspect、RPC 参数 unknown tool、invalid provider URL（`CUTLINE_RESPONSES_URL` marker）、playable 状态夹带恶意 error 的 preview query/retry 成功报告。结果：`leaks_error_paths` 全 false，`success_preview_error_markers` 全 false（成功 `video_path`/project.name 成功契约保留），ledger 原件保留、无 `cutline-exports`；仅 `server.rs` 未知方法 `R6_NEW_FREE_MARKER_4c9e` 返回 `Method not found: R6_NEW_FREE_MARKER_4c9e`（范围外 B05 交接，作者已记录）。
- 其他独立探针：`probe_r5_new.py` 3/3 第 5 轮 3 处全 false；`probe_r4_new.py` 2/2、`probe_r3_new.py` 2/2 全部无泄露且固定消息；`probe_findings.py`、`probe_r2_new.py`、`probe_writefail_r2.py`、`probe_real_previewfail.py`、`probe_cli_shared.py`、`probe_ledger_forge_v2.py` 均符合预期；写失败保留旧目标/mode/树/账本/正常 manifest、无临时、重试成功账本 2 条；真实预览失败无路径；共享 CLI 仍导入导出 MP4（已登记）；本地完整 source 伪账本仍为信任边界观察。

## 剩余问题（按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 普通（日志泄露环境值/错误码退化时升级关注） | `src/mcp/tools.rs::error_sensitive_env_values`（`std::env::vars()`） | 以 Unix 环境变量 `CUTLINE_INTERNAL_TOKEN=b"SECRET_TOKEN_NONUTF8_\xff"`（或任意非 UTF-8 env）启动 MCP，调用 `project_open` 缺失目录等任意错误 | 脱敏器在 `std::env::vars()` `unwrap` 处 panic；所有错误变 `-32603 Internal error`，原业务码/固定模板丢失；stderr 原样打印非 UTF-8 环境值，可能泄露真实 token | 改用 `std::env::vars_os()` 并仅处理 `to_str()` 均成功的项，非 UTF-8 跳过且不 panic/不打印；补 Unix 子进程非 UTF-8 env 测试（错误码保留、stderr 空、无 marker）；禁止在日志/debug 输出环境值 | `probe_r6_nonutf8.py` 2/2 无 panic/无泄漏/原错误码保留；`mcp_export_safety` 新用例；`mcp_stdio`、`project_task_mcp`、`mcp_media_boundaries`、相关回归/`cargo check --locked --tests` |
| 观察 | `src/mcp/server.rs::dispatch_request`/`RpcError::method_not_found`（范围外） | 发送 JSON-RPC 未知方法 `R6_NEW_FREE_MARKER_4c9e` | 协议级错误回显原始方法名；`server.rs` 未由 B04 修改（与主工作区逐字节一致）；作者第 6 轮已明确交接 B05 | B05 在协议层统一固定模板/脱敏未知方法/解析/批处理/request id；B06 不承诺协议级错误不含客户端输入；补 `mcp_stdio` 协议回归 | B05 协议层实现与回归；B04 不再越界修改 server.rs |
| 观察 | 账本本地同权限写者信任边界/旧 schema/共享 `workspace_sync`/排队 `current`/取消/TOCTOU/平台 | 前轮探针保持 | `probe_ledger_forge_v2.py` 仍接受完整合法 source 本地伪造；旧 v1 账本 fail-closed 无迁移；共享 CLI 重开仍导入导出 MP4；排队 `current`/取消归 B05；非 Unix/Windows/TOCTOU/4 MiB/`persist` 极端窗口未真机验证 | 保持作者/前轮交接与独立依赖，不越界修改；B05 固定版本/取消与协议层、B06 文档/INSTRUCTIONS、共享 `workspace_sync` 另开 | 交接复核；平台/迁移/恢复后续测试 |

## 独立运行命令、计数和环境缺项

均在 `/home/k0/Code/.cutline-alpha-work/B04-review` 执行，清理 `CUTLINE_URL CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_DATA CUTLINE_PORT OPENAI_API_KEY`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework6`、`CARGO_BUILD_JOBS=3`；日志 `/tmp/opencode/B04-review/r6/`。

| 命令/场景 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| 卡片验证集：`cargo test --locked --no-fail-fast --test mcp_media_boundaries --test mcp_export_safety --test project_task_mcp --test delivery_publish --test session_publish` | 0 | 合计 **57 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`delivery_publish` 18/0/1、`mcp_export_safety` 17/0/0、`mcp_media_boundaries` 12/0/0、`project_task_mcp` 1/0/0、`session_publish` 9/0/1 | `/tmp/opencode/B04-review/r6/card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_edit_retry --test mcp_edit_contract --test mcp_stdio --test preview_worker --test host_integrations` | 0 | 合计 **88 通过 / 0 失败 / 1 忽略 / 0 内部跳过**：`host_integrations` 4、`mcp_edit_contract` 14、`mcp_edit_retry` 8、`mcp_stdio` 22、`preview_worker` 40（1 既有 helper 忽略） | `/tmp/opencode/B04-review/r6/related.log` |
| `cargo check --locked --tests` | 0 | 编译检查通过 | `/tmp/opencode/B04-review/r6/check.log` |
| 文件/补丁/无额外改动：5 文件与 artifacts `cmp`；`git apply --check --unsafe-paths B04.patch`；`git diff --check`；`paths.rs`/A02/B03 与第 5 轮 `diff` 0 行；`server.rs` 与主工作区一致 | 0 | 5 文件逐字节一致；补丁可应用；无空白错误；无弱化/跳过；`mcp_export_safety` 17 个测试 | 终端输出；`r6/` 日志 |
| `probe_r5_new.py`（3 次）、`probe_r4_new.py`（2 次）、`probe_r3_new.py`（2 次）、`probe_findings.py`、`probe_r2_new.py`、`probe_writefail_r2.py`、`probe_real_previewfail.py`、`probe_cli_shared.py`、`probe_ledger_forge_v2.py` | 每次 0 | 第 5 轮三处泄漏全 false；第 4/3 轮全无泄露固定模板；前 1/2 轮反例/写失败/真实失败保持通过；共享 CLI/本地伪造观察保持 | `/tmp/opencode/B04-review/r6/probe_*.out` 及 `r6/` 日志 |
| `probe_r6_new.py`（作者未写新 marker 矩阵探针） | 0 | 1/1：B04 范围错误/成功 preview 恢复报告 marker 全 false，ledger 保留、无空目录；仅 server.rs 未知方法回显 marker（B05 交接） | `/tmp/opencode/B04-review/r6/probe_r6_new-run-1.json` |
| `probe_r6_nonutf8.py`（2 次） | 每次 0 | 2/2：非 UTF-8 环境变量下 `std::env::vars()` panic，错误退化 `-32603`、原业务码丢失、stderr 打印 `SECRET_TOKEN_NONUTF8_\xFF` | `/tmp/opencode/B04-review/r6/nonutf8-run-{1,2}.json` |

环境缺项：仅 Linux uid 1000 本机；未运行前端构建/测试与全仓全部 Rust 目标；未验证 macOS/Windows 盘符/UNC/大小写/Unicode 归一/原子 rename；未使用真实授权中文素材、真实转写模型、真实 Codex/Claude Code/桌面/Pi/HTTP 宿主或 Final Cut Pro 真机；未做真实 ENOSPC/进程强杀（用 `RLIMIT_FSIZE` 模拟写失败）；B05 取消六窗口/EOF/断线未测；跨进程并发导出、本地写者校验→rename TOCTOU 未独立压测；未做全 Unicode/超长畸形文本 fuzz；未测试其它非 UTF-8 环境变量名/值组合（已用敏感 env 值复现）；候选副本 `tests/host_integrations.rs` 仍为 B06 合入前 4 用例旧副本；旧 v1 账本迁移、共享 `workspace_sync` 残留属范围外/后续交接。

## 是否允许下游接手，以及明确限制

- **当前候选不支持按“已验收 B04”转正/合并发布**。第 5 轮三处模板遗漏已闭合，剩余 1 个普通缺陷：`std::env::vars()` 在非 UTF-8 环境变量下 panic、破坏错误分层并在 stderr 打印环境值；修复改用 `vars_os` 跳过非 UTF-8且不打印，按复验集和 `probe_r6_nonutf8.py` 2/2 复验通过后可签收。
- **B05**：请继续在写入范围 `src/mcp/server.rs` 处理协议级自由文本回显（未知方法名、request id/key、解析/批处理/参数错误固定模板或脱敏）并补协议回归；保持 B04 三阶段导出/账本 v2/取消前发布后边界，在提交点固定排队 `current`；新错误出口复用 `ToolError::new`/`envelope` 或固定模板，不得 `error.to_string()`/`{error:#}`/provider/worker/用户文本；非 UTF-8 环境的 `vars_os` 修复由 B04 完成后 B05 沿用；`tests/mcp_job_lifecycle.rs` 仍归 B05。
- **B06**：错误响应现为固定安全模板/白名单 details；`preview_error.code` 仅 15 项白名单（未知统一 `preview_failed`）；`preview_failed_error` details 不再含 request_id，`commit` 凭据保留 request_id；协议级 `server.rs` 错误仍回显客户端输入，B05 处理后冻结文案；非 UTF-8 env 缺陷修复前不要承诺任意环境均正常；账本本地同权限信任边界/旧 v1 无迁移/共享 `workspace_sync` 残留/INSTRUCTIONS 旧同步文案保持限制。
- **D01/C04**：所有新错误出口复用 `ToolError::new`/`envelope` 或同等固定模板/白名单 details；新增 PreviewError code 必须同步 B04 白名单与固定消息；不得把用户输入/路径/provider/worker/账本字段直接拼入 `details`/`extra`/`result`；保持账本 v2 schema/白名单、固定版本 `result.version`/MP4 `source`、纯工程导出不触发 preview worker、三阶段边界及成功 `video_path`/导出 `path` 契约；B03/A02 批准测试哈希保持。
- **总体限制**：非 UTF-8 环境变量缺陷修复并复验前，下游只可做标注“基于未验收 B04 第 6 轮候选”的离线准备/接口预研；合并、真实宿主交付或依赖 B04 验收的集成测试须等复验通过。本报告仅追加复核记录，未修改任何产品/测试/验收标准。

---

# B04　独立复核　第 7 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；未修改产品、测试、验收标准，未提交）。候选 `/home/k0/Code/.cutline-alpha-work/B04-review`（已同步第 7 轮 5 文件），`HEAD=58c30868bca8336e0c599a65f6c88a4d0aec1001`；主工作区仅阅读 `docs/evidence/alpha/B04.md` 第 7 轮与 `STATUS.md`，仅追加本报告。文件 SHA-256：`src/mcp/tools.rs = a715bb843d6529e8fc36c7aa58088cde5a82e30c3c4df2bda6a0edc279408e98`（4637 行）；`src/mcp/tools/paths.rs = 8a6a6e7c3781d6f73a3f848d5224e1912b9a60983e3545a5ece901ee41c58c55`（与第 3 轮一致）；`tests/mcp_media_boundaries.rs = 714521e39896d651178100aa223c4b5ad0874c9d3307d4354097784648fb5525`（与批准哈希一致）；`tests/mcp_export_safety.rs = 54aa70852a408a76d6d3c171becf5fa4ee69af5fb8f6601799508cc507c0b1c6`（4857 行）；`tests/mcp_edit_contract.rs = 79fc0d2562bb4265700ef561fb7fe532f31c3bf217c710c030159873c351e9d5`（与授权哈希一致）。5 文件与 `/home/k0/Code/.cutline-alpha-artifacts/B04/files/` 逐字节一致；`B04.patch` SHA `e181046b…` 在当前主工作区 `git apply --check --unsafe-paths` 退出 0；`rework-r7.patch` SHA `8cf3b746…`；`paths.rs`、`tests/mcp_media_boundaries.rs`、`tests/mcp_edit_contract.rs` 相对第 6 轮 `diff` 均为 0 行；`src/mcp/server.rs` 与主工作区逐字节一致（B04 未越界修改）。环境：Linux x86_64 uid 1000；cargo/rustc 1.101.0；FFmpeg/FFprobe n9.1；Node v26.15.0；构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework7`、`CARGO_BUILD_JOBS=3`。
- 结论　**通过（B04 卡范围内无阻断/高/普通遗留问题；观察项明确记录并交接）**。第 6 轮非 UTF-8 环境变量缺陷已闭合：`error_sensitive_env_values` 改用 `std::env::vars_os()`，名称与值均 `to_str()` 守卫后跳过非 UTF-8 项，不 panic、不打印；独立 `probe_r6_nonutf8.py` 2/2 通过（原业务 `unauthorized_directory`/固定消息保留、stderr 空、无 `-32603`/marker）；新增独立 `probe_r7_new_nonutf8.py` 2/2 覆盖更多非 UTF-8 键/值/敏感 env 组合与更多 MCP 错误入口均无泄漏/无 panic，且与有效 UTF-8 敏感环境值共存时值替换仍生效。前 1–6 轮全部探针/反例、写失败注入、真实预览失败、共享 CLI/账本观察预期保持；卡片验证集 58/0/2、相关回归 88/0/1、`cargo check --locked --tests`、以及额外全仓 `cargo test --locked --no-fail-fast`（**607 通过 / 0 失败 / 11 忽略**，46 个测试目标）全部退出 0。`server.rs` 协议级未知方法回显已清晰交接 B05，未越界修改；账本本地同权限写者伪造信任边界、共享 `workspace_sync` 残留、排队 `current`/取消、非 Unix/TOCTOU 等继续如实记录为观察/下游限制。

## 第 6 轮问题与前轮回归核对

| 项目 | 本轮核对结果 | 结论 |
|---|---|---|
| 非 UTF-8 环境变量 panic/打印（第 6 轮普通项） | `tools-r7.diff` 仅 `error_sensitive_env_values` 改为 `std::env::vars_os()` + `name.to_str()`/`value.to_str()` 跳过；`probe_r6_nonutf8.py` 2/2：`project_open` 缺失目录返回 `isError=true,error.code=unauthorized_directory,error.message="工作区目录不存在或无法访问"`，`stderr=""`、`exit_code=0`、`panic_in_stderr=false`、`env_value_leaked_in_stderr=false`、`expected_unauthorized_error_lost=false`；作者新增 `#[cfg(unix)] non_utf8_environment_variables_do_not_panic_degrade_errors_or_leak_bytes`（真实子进程，覆盖非 UTF-8 敏感/普通值、非 UTF-8 普通/敏感键名、`project_open`/`project_locate`/`inspect_project` 缺失目录、stdout/stderr 与 marker 字节检查），`mcp_export_safety` 18/0 | 已闭合 |
| 其它环境变量读取审计 | 全仓 `env::vars()` 已无调用（仅注释）；`error_sensitive_env_values` 用 `vars_os`+`to_str`；其余 `var_os`（platform/locate/main CUTLINE_DATA）按 `OsString` 安全处理，`env::var`（agent/transcribe/render/reuse/cover/api/pi/main/cli）均返回 `Result` 且 `.ok()`/`map_err`/固定 context，无 `unwrap`/无原始值打印；`to_string_lossy` 未用于 env 值；本轮无越界修改其它文件 | 无同类 panic/泄漏路径 |
| 第 5 轮三处结构模板与前 1–4 轮 | `probe_r5_new.py` 3/3 泄漏全 false；`probe_r6_new.py` 2/2 B04 错误/成功 preview 报告 marker 全 false；`probe_r4_new.py` 2/2、`probe_r3_new.py` 2/2 固定“预览渲染失败”无泄漏；`probe_r2_new.py`/`probe_findings.py`/`probe_writefail_r2.py`/`probe_real_previewfail.py`/`probe_cli_shared.py`/`probe_ledger_forge_v2.py` 均保持预期；固定白名单 15 项覆盖全部产品 PreviewError code；无回归 | 无回归 |
| 测试与批准哈希 | `tests/mcp_export_safety.rs` 17→18 仅新增 Unix 非 UTF-8 子进程测试，无删除/弱化旧安全断言/无忽略；`paths.rs`/`tests/mcp_media_boundaries.rs`/`tests/mcp_edit_contract.rs` 哈希与第 6/第 2 轮批准一致，`diff` 0 行；`B04.patch` 可应用，`git diff --check` 退出 0；`server.rs` 未改 | 一致，无弱化/跳过 |

## 独立新反例/边界探针（作者未写）

### 新探针 1：非 UTF-8 多键/多值/多入口组合 + 有效 UTF-8 敏感值共存：2/2 通过（无缺陷）

脚本 `/tmp/opencode/B04-review/probe_r7_new_nonutf8.py`（输出 `r7/probe_r7_new_run-{1,2}.json`），二进制 `/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework7/debug/cutline`。以 Unix 字节环境启动 MCP，同时注入：

- 非 UTF-8 值：`CUTLINE_INTERNAL_TOKEN=b"R7_NONUTF8_TOKEN_\xff"`、`OPENAI_API_KEY=b"R7_NONUTF8_OPENAI_\xfe"`、`CUTLINE_RESPONSES_URL=b"ftp://R7_NONUTF8_URL_\xfd"`、`CUTLINE_R7_LOGIN_PASSWORD=b"R7_NONUTF8_PASSWORD_\xfc"`；
- 非 UTF-8 键名带 UTF-8 值：`b"CUTLINE_R7_HIDDEN_\xfc"=b"R7_HIDDEN_KEY_VALUE_9b"`、`b"R7_ORD_KEY_\xfa"=b"R7_ORD_VAL_\xf9"`；
- 有效 UTF-8 敏感值：`CUTLINE_R7_PLAIN_SECRET=b"R7_VALID_ENV_SECRET_7c2a"`（与 `request_id` 相同以检验有效值替换仍生效）。

实际执行：`project_open`/`project_locate`/`inspect_project`/`project_task open` 缺失目录，`export_timeline`/`preview` 坏版本，`export` 路径逃逸，`view_frames` source 自由 id，`apply_edit` 非法 `expected_revision`，`job_status` 坏 UUID，以及篡改 preview state failed 后重放 `apply_edit` 产生 `preview_failed` 错误（commit 携带同值 `request_id`）。结果（2/2）：所有业务错误保持正确 `error.code`（`unauthorized_directory`/`revision_not_found`/`unauthorized_path`/`action_failed`/`preview_failed`）与固定模板，无 `-32603`/`Internal error`/`panicked at`；`error_responses_are_business=true`；`commit.request_id` 被有效 UTF-8 敏感 env 扫描替换为 `<redacted>`（`valid_env_secret_leaked_in_proof=false`）、`commit.revision_id`/固定预览错误/相对路径保留；所有非 UTF-8 值/键 marker 在响应、stdout/stderr 均 false；两次 stderr 均为空、无 panic。

### 其他探针

- `probe_r6_nonutf8.py`（作者未写原反例）：2/2 通过（见上）。
- `probe_r6_new.py`（本报告第 6 轮新增 marker 探针）：2/2 B04 范围 `leaks_error_paths`/`success_preview_error_markers` 全 false、ledger 保留、无 `cutline-exports`；`server.rs` 未知方法 `Method not found: <marker>` 为已交接 B05 观察。
- `probe_r5_new.py` 3/3、`probe_r4_new.py` 2/2、`probe_r3_new.py` 2/2、`probe_r2_new.py`、`probe_findings.py`、`probe_writefail_r2.py`、`probe_real_previewfail.py`、`probe_cli_shared.py`、`probe_ledger_forge_v2.py`：全部按预期；写失败保留旧目标/mode/树/账本/正常 manifest、无临时、重试成功账本 2 条；真实预览失败固定 `preview_failed`/`render_failed`/“预览渲染失败”无路径；CLI 仍导入导出 MP4（assets 1→2）；本地完整 source 账本伪造仍 `forged_valid_source_accepted=true`（信任边界观察）。

## 剩余问题（按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 观察 | `src/mcp/server.rs::dispatch_request`/`RpcError::method_not_found`（范围外，交 B05） | 发送 JSON-RPC 未知方法 `R7...` / 重复 request id 等协议错误 | 协议级错误回显原始方法/请求 key；`server.rs` 未被 B04 修改（与主工作区一致）；作者报告已明确记载并交接 B05 | B05 在 `server.rs` 协议层统一固定模板/脱敏未知方法/解析/批处理/request id 并补 `mcp_stdio` 协议回归；B06 不承诺协议级错误不含客户端输入 | B05 协议层实现与 `mcp_stdio`/协议回归 |
| 观察 | 账本本地同权限写者信任边界 | `probe_ledger_forge_v2.py`：本地数据目录写者追加完整合法 source/项目绑定条目 | 无签名/HMAC，完整合法伪造仍可覆盖手写同摘要文件；MCP 不暴露写账本入口 | 按报告交接：B06 仅声明防误覆盖/未授权宿主覆盖，不防本地同权限篡改；如需抗伪造另开认证设计卡 | 文档复核；可选认证设计 |
| 观察 | 共享 `workspace_sync`、排队 `current`/发布后取消、旧 v1 账本、平台/TOCTOU/极端故障 | `probe_cli_shared.py` 仍 CLI 重开导入导出 MP4（assets delta 1）；其余见前轮 | 共享 CLI/API/Pi/HTTP/桌面重开仍污染清单；排队 `current` 与取消窗口归 B05；旧 v1 账本 fail-closed 无迁移；4 MiB/`persist` 极端窗口、非 Unix/Windows/Unicode/TOCTOU 未真机验证；真实 ENOSPC/强杀未注入（`RLIMIT_FSIZE` 代替） | 保持前轮登记与交接：共享 `workspace_sync` 另开依赖、B05 固定版本/取消、旧账本迁移/认证另开、平台/故障专项后续测；不越界修改 | 后续依赖/专项测试 |

## 独立运行命令、计数和环境缺项

均在 `/home/k0/Code/.cutline-alpha-work/B04-review` 执行，清理 `CUTLINE_URL CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_DATA CUTLINE_PORT OPENAI_API_KEY`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B04-review-rework7`、`CARGO_BUILD_JOBS=3`；日志 `/tmp/opencode/B04-review/r7/`。

| 命令/场景 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| 卡片验证集：`cargo test --locked --no-fail-fast --test mcp_media_boundaries --test mcp_export_safety --test project_task_mcp --test delivery_publish --test session_publish` | 0 | 合计 **58 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`delivery_publish` 18/0/1、`mcp_export_safety` 18/0/0、`mcp_media_boundaries` 12/0/0、`project_task_mcp` 1/0/0、`session_publish` 9/0/1 | `/tmp/opencode/B04-review/r7/card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_edit_retry --test mcp_edit_contract --test mcp_stdio --test preview_worker --test host_integrations` | 0 | 合计 **88 通过 / 0 失败 / 1 忽略 / 0 内部跳过**：`host_integrations` 4、`mcp_edit_contract` 14、`mcp_edit_retry` 8、`mcp_stdio` 22、`preview_worker` 40（1 既有 helper 忽略） | `/tmp/opencode/B04-review/r7/related.log` |
| `cargo check --locked --tests` | 0 | 编译检查通过 | `/tmp/opencode/B04-review/r7/check.log` |
| 全仓额外回归：`cargo test --locked --no-fail-fast` | 0 | 46 个测试目标/汇总 **607 通过 / 0 失败 / 11 忽略**（各目标均为 ok） | `/tmp/opencode/B04-review/r7/full.log` |
| 文件/补丁/无额外改动：5 文件与 artifacts `cmp`；`git apply --check --unsafe-paths B04.patch`；`git diff --check`；`paths.rs`/A02/B03 与第 6 轮 `diff` 0 行；`server.rs` 与主工作区一致 | 0 | 5 文件逐字节一致；补丁可应用；无空白错误；无弱化/跳过；`mcp_export_safety` 18 个测试（含新增 Unix 非 UTF-8 子进程测试） | 终端输出；`/tmp/opencode/B04-review/tools-r7.diff`、`exportsafety-r7.diff` |
| `probe_r6_nonutf8.py`（2 次） | 每次 0 | 2/2：原业务错误码/固定消息保留、stderr 空、无 panic/泄漏 | `/tmp/opencode/B04-review/r7/r6_nonutf8.out` |
| `probe_r7_new_nonutf8.py`（2 次，新独立反例/边界探针） | 每次 0 | 2/2：多非 UTF-8 键/值/敏感 env + 有效 UTF-8 敏感 env 共存，全 MCP 错误入口业务码保留、stderr/stdout/响应无 marker、无 panic；commit request_id 有效 env 值被脱敏、UUID 保留 | `/tmp/opencode/B04-review/r7/probe_r7_new_run-{1,2}.json` |
| `probe_r6_new.py`/`probe_r5_new.py`/`probe_r4_new.py`/`probe_r3_new.py`/`probe_r2_new.py`/`probe_findings.py`/`probe_writefail_r2.py`/`probe_real_previewfail.py`/`probe_cli_shared.py`/`probe_ledger_forge_v2.py` | 每次 0 | 全部符合前轮预期：无泄漏/固定模板/写失败清理重试/真实预览失败无路径/CLI 残留/本地账本伪造观察保持 | `/tmp/opencode/B04-review/r7/probe_*.out` 及 `r7/` 日志 |

环境缺项：仅 Linux uid 1000 本机；未运行前端构建/测试（未改前端）；未验证 macOS/Windows 的非 UTF-8 环境变量（`#[cfg(unix)]` 测试在非 Unix 不运行）、盘符/UNC/大小写/Unicode 归一/原子 rename；未使用真实授权中文素材、真实转写模型、真实 Codex/Claude Code/桌面/Pi/HTTP 宿主或 Final Cut Pro 真机；未注入真实 ENOSPC/进程强杀（使用 `RLIMIT_FSIZE` 模拟写失败）；B05 取消六窗口/EOF/断线未测；跨进程并发导出、本地写者校验→rename TOCTOU 未独立压测；未做全 Unicode/超长畸形文本 fuzz；候选副本 `tests/host_integrations.rs` 仍为 B06 合入前 4 用例旧副本（本轮相关回归 4/4，主工作区最新 B06 版本未在该副本重跑）；旧 v1 账本迁移、共享 `workspace_sync` 残留、`server.rs` 协议层脱敏属范围外/后续交接。

## 是否允许下游接手，以及明确限制

- **允许 B04 通过并按“已验收 B04”转交下游**。B04 卡范围（文件保护、导出账本 v2/路径规则、A02 批准修订、B03 最小断言、固定安全模板/脱敏、写失败清理、固定版本/MP4 可信预览、状态权威/暂存/图片省略/7 工具等）均已独立验证；无遗留阻断/高/普通问题，剩余均为已记录观察或范围外交接。
- **B05**：继续在写入范围 `src/mcp/server.rs` 处理协议级自由文本回显（未知方法、解析/批处理/request id 等固定模板或脱敏）并补 `mcp_stdio`/协议回归；保持 B04 三阶段导出/账本 v2/取消前发布后边界，在提交点固定排队 `current`；新错误出口复用 `ToolError::new`/`envelope` 或固定模板，继续使用 `vars_os`/`to_str` 安全跳过非 UTF-8 环境变量，不得 `error.to_string()`/`{error:#}`/provider/worker/用户文本；`tests/mcp_job_lifecycle.rs` 仍归 B05。
- **B06**：可基于本候选冻结宿主文档：错误响应为固定安全模板 + 15 项 PreviewError 白名单 + 白名单 details，`preview_failed_error` details 不再含 request_id（`commit` 凭据保留 request_id）；非 UTF-8 环境变量安全跳过不 panic/不打印（Windows 未实测）；`server.rs` 协议级错误仍回显客户端输入，由 B05 处理后补文档；账本不防本地同权限数据目录篡改；Unix 禁止反斜杠路径；旧 v1 账本无自动迁移；共享 `workspace_sync` CLI/API/桌面重开残留与 INSTRUCTIONS 旧同步文案继续说明；切勿文档化任何持久化/worker/provider 原文。
- **D01/C04**：所有新错误出口复用 `ToolError::new`/`ToolError::envelope` 或同等固定模板/白名单 details；新增 PreviewError code 必须同步 B04 白名单/固定消息；环境变量读取使用 `var_os`/`vars_os` 或安全 `.ok()`，禁止 `env::vars()`/`unwrap`/打印原始值；保持账本 v2 schema/白名单、固定版本 `result.version`/MP4 `source`、纯工程导出不触发 preview worker、三阶段边界及成功 `video_path`/导出 `path` 契约；B03/A02 批准测试哈希保持；共享 `workspace_sync`/旧账本迁移另开依赖。
- **总体限制**：仅在 Linux 本机验证；真实宿主/FCP/转写模型、Windows/macOS、真实 ENOSPC/强杀、B05 取消窗口、跨进程并发/TOCTOU 等未测项保持明确未验；任何后续改动仍须按最小复验集重跑。本报告仅追加复核记录，未修改任何产品/测试/验收标准。
