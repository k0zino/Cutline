# D01　独立复核　第 1 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；主工作区仅新增本报告，未改任何产品/测试/验收基准，未提交）。被复核候选为隔离副本 `/home/k0/Code/.cutline-alpha-work/D01-review`；HEAD `58c30868bca8336e0c599a65f6c88a4d0aec1001`，继承主工作区开工时全部未提交差异及已验收 A03/A04/B01–B06/C01/C02/G1 改动。本卡范围相对 HEAD 仅 4 个文件：`src/export/mod.rs`（SHA-256 `cfcad69f…`，`+14`）、`src/export/package.rs`（`cb4bf0b3…`，`+185/−…`）、新增 `src/export/bundle.rs`（`3befb33e…`，2434 行，0644）、新增 `tests/fcpxml_delivery.rs`（`d3bfdf58…`，1648 行，0644）；与作者报告及 `/home/k0/Code/.cutline-alpha-artifacts/D01/copies/` 逐字节一致。`src/render.rs` 与 `reuse.rs` 无改动（`src/render.rs` SHA-256 `e22fcfa7…`，与 A05 基线一致）；`scripts/verify_fcpxml.py`（`8d447451…`）与 `tests/fixtures/handoff/v1/expected.json`（`0dccd252…`）未改；既有测试未改断言、未跳过。工具链：Linux x86_64；`cargo 1.101.0` / `rustc 1.101.0`；Python 3.14.10；FFmpeg/FFprobe n9.1；Node v26.15.0。构建统一 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-D01-review`、`CARGO_BUILD_JOBS=3`。
- 结论　**返工**。固定版本整合、T01 几何/采样/缺失 marker 说明、UTF-8 SRT、纯工程不触发 FFmpeg/worker/不增版、搬移后未 relink 明确报不可移植、缺源/改写阻断 relink、旧入口与 B02 预览回归均经独立运行确认。但独立构造并确定性复现 2 个作者未覆盖的高危目标保护反例（`replace_existing=true` 时目标指向绑定的用户素材目录或同 Store 另一个项目的数据目录，守卫漏检并实际删除旧目录全部内容），以及 1 个 relink 后报告哈希与包内真实字节不一致的新反例；复跑全部 2/2 复现。需先修复目标守卫与 relink 报告一致性并补回归测试，再允许 D02 正式接手。

## 独立推导的预期、与原卡的差异

1. **正常请求预期**　按实际 `revision_id` 取只读快照（不读 `project.current`），复用 `render_delivery_package_exports`/`export_fcpxml`/`export_srt`、`collect_delivery_plan_from_snapshot` 与 `publish_delivery_package_with`，不建第二套导出模型；同一次交付写出 FCPXML、UTF-8 SRT、manifest、版本信息与逐对象兼容性报告；FCPXML 每条 `media-rep` 解析到包内实际文件并校验哈希；T01 固定 v1 在当前为 v2 时仍导出 1920×1080/25fps/48kHz 双声道/1875 帧/75 秒、主轨源区间 `[50,550)/[100,475)/[650,1150)/[600,1100)`、时间线 `[0,500)/[500,875)/[875,1375)/[1375,1875)`、剪点 500/875/1375、画中画 `B[1125,1275)` 时间线 `[800,950)` 跨 875 静音、两条可编辑文本 `[100,175)/[850,925)`、独立音乐 `M[0,1500)` 时间线 `[250,1750)` −12 dB、同步投影 25/1000/1850 与采样 48000/1920000/3552000；3 条 XML marker 缺失只作元数据缺口并声明不等同音画失步；DTD 未校验如实报告；纯工程导出不调用 FFmpeg/预览 worker、不增版本/预览/任务、不改 `project.json`/current。
2. **失败请求预期与必须保持不变的状态**　固定版本不存在返回 `revision_not_found`（不回落 current）；缺源/悬空暂存前失败；默认目标已存在 `output_conflict`；注入失败清理本次 owned 暂存并保留旧目标/旧包/源/项目数据逐字节不变；搬目录未 relink 必须报未解决/包外、不得标便携完成；relink 只在 manifest 与全部 XML 引用校验通过后重写，缺源/改写阻断且不改旧 FCPXML；**K3 文件保护：显式覆盖只能针对明确允许的已知导出，目标不得与任何用户源素材目录、绑定素材目录、当前/其他项目数据重叠**；不因覆盖开关放开任意用户目录。
3. **旧入口或旧项目兼容预期**　`DeliveryPackageOptions.extra_files` 为空时旧包布局/`report_files`/步骤/错误不变；既有 `DeliveryPackageExports::from_revision`、`render::export_fcpxml/export_srt`、`publish_delivery_package(_with)` 与历史测试不回归；`render.rs` 未改保持 B02 `stage_view`/preview worker 行为。
4. **与原卡的差异**　(a) 作者把目标守卫实现为“当前 `workspace.dir` + 本次快照直接解析到的源文件”；独立推导按卡片“保留用户已有导出和源文件 / 目标与项目数据重叠安全”及 K3，要求同时覆盖 `project.workspace_dir` 绑定的用户素材根与同 data 目录下其他项目的数据目录，现有实现漏掉二者并造成真实删除。(b) 作者宣称 relink “更新 compat/reconnect/version/publish 报告”，实际只更新部分字段，包内 `publish-report.files` 与 `compatibility/reconnect-report.targets.file_checks` 在 relink 后仍记录旧哈希/大小，而自身 `validate_delivery_package_references` 仍返回 `portable_after_relocation=true`。

## 核对过的变更和未跟踪文件

- `src/export/mod.rs`：仅新增 `pub mod bundle;` 与重导出；未改既有导出。
- `src/export/package.rs`：通读相对 HEAD 全部增量。新增 `DeliveryExtraFile`/`extra_files`（仅允许 `compatibility/` 下安全相对路径、禁覆盖内置四报告、禁重复、写前校验、排序并回读）、`DeliveryPublishFailureKind::RevisionNotFound`（不可重试，专用恢复步骤）、`DeliveryPublishedFileRole::CompatibilityReport`、`preflight_delivery_error`、`summarize_reconnect` 可见性。`extra_files` 为空时保留旧 12 步/旧报告列表/旧错误码；未发现放宽既有断言或改变旧路径语义。
- `src/export/bundle.rs`：通读全部 2434 行。核对固定快照/收集/manifest/渲染/重写/兼容报告/发布调用链，未调用 FFmpeg 或 preview worker、未写 Workspace/project.json；XML 扫描/转义/URI 映射与 `decode_delivery_file_uri` 复用；relink 与包引用校验逻辑见问题表。
- `tests/fcpxml_delivery.rs`：通读全部 1648 行，9 个集成用例 + 自助校验；无 `#[ignore]`、无静默跳过、无自证式放宽 expected；仅新增测试，不改旧测试/基准/校验器。测试数据为合成字节载荷（作者已说明，真实媒体与 FCP 留 D04）。
- 未跟踪/继承差异：`docs/alpha/*`、`docs/evidence/alpha/*`、宿主集成、`packaging/`、其他已验收卡源码等为该副本基线继承，不在 D01 范围；`git diff --check`、`git diff --cached --check` 退出 0；本卡文件可执行位与作者报告一致（`mod.rs/package.rs` 原 755，新文件 644，`verify_fcpxml.py` 755）。主工作区仅写本复核报告。

## 作者未提供的反例、原始输入、实际输出、复现率

隔离探针副本 `/tmp/opencode/D01-review-probe`（从 D01-review 完整复制，只新增 `tests/probe_d01_review.rs`；构建仍用 `target-D01-review`，`CARGO_BUILD_JOBS=3`；未改产品/测试/验收基准）。整组独立运行 2 次均 **0 通过 / 4 失败 / 0 忽略，退出码 101**（确定性磁盘状态，逐项复现率 2/2；日志 `/tmp/opencode/D01-probe.log`、`/tmp/opencode/D01-probe-rerun.log`）：

1. **高危·新反例：目标 = 绑定用户素材目录（`project.workspace_dir`），`replace_existing=true` 实际删除原始素材**
   - 输入/状态：隔离 `Store` 建项目，`project.workspace_dir=Some(<用户 素材目录 原始>)`，素材 `workspace_rel=Some("珍贵原始素材.mov")`，项目媒体为工作区规范化副本，绑定目录内预置 `珍贵原始素材.mov`（内容 `USER-ORIGINAL-SOURCE-MUST-SURVIVE`），机器内存在合法固定 v1；以 `publish_fixed_delivery_package(..., target=<绑定目录>, FixedDeliveryPackageOptions::new().with_replace_existing(true))` 发布。
   - 预期：`InvalidTarget`，绑定目录、原始素材逐字节不变（绑定目录是用户源素材根，不是已知导出）。
   - 实际：`OK(published)`，`precious_survives=false`；旧目录被移动到隐藏备份后随成功发布删除，用户原始素材消失。
   - 首个失败点/影响：`bundle.rs::validate_fixed_target_against_workspace` 只比较 `workspace.dir` 与 `plan.sources`（规范化副本），不包含 `project.workspace_dir`/`material.original_path`；`package.rs::publish_step` 在 `replace_existing=true` 下成功发布后删除旧目录备份。属于用户源素材不可恢复删除。
2. **高危·新反例：目标 = 同 Store 另一个项目的数据目录，`replace_existing=true` 实际删除兄弟项目**
   - 输入/状态：`Store::open` 于临时 `data`，创建 `current`、`sibling` 两个项目；保存 `sibling` 的 `data/projects/<uuid>/project.json` 字节；对 `current` 的固定 v1 发布到 `sibling` 的 `data/projects/<uuid>`，`replace_existing=true`。
   - 预期：`InvalidTarget`，`sibling` 的 `project.json` 与目录树不变。
   - 实际：`OK(published)`，`sibling_project_survives=false`、`project_json_exists=false`；`sibling` 项目目录被整个替换为交付包。
   - 首个失败点/影响：同一守卫只保护当前 `workspace.dir`，未保护 `workspace.dir` 所属 `projects/` 下其他项目目录；发布成功会删除旧备份，导致另一项目数据永久丢失。
3. **普通·新反例：relink 后报告记录的哈希/大小与包内真实字节不一致**
   - 输入/状态：合成 v1 发布到 `orig-package`，`fs::rename` 搬到 `moved-package`，调用 `relink_delivery_package_fcpxml(&moved)` 成功（`succeeded=true`），再按 `publish-report.json` 的 `files[]` 与 `compatibility/reconnect-report.json` 的 `targets[].file_checks[]` 逐项重新计算实际文件 SHA-256/大小。
   - 预期：所有已更新报告中的文件大小与 SHA-256 等于包内实际字节；`report_files`/自校验反映新文件。
   - 实际（两轮均命中，具体哈希随临时根长度变化）：
     - `publish.files stale compatibility/compatibility-report.json`：记录 size=4188/旧 SHA，实际 size=4199/新 SHA；
     - `publish.files stale compatibility/compatibility-report.txt`：记录 3529/旧 SHA，实际 3537/新 SHA；
     - `publish.files stale compatibility/version.json`：记录 size=1318/旧 SHA，实际同大小但新 SHA（`exports.fcpxml_sha256` 已更新，但 publish 清单里的该文件条目未更新）；
     - `reconnect.targets stale exports/handoff.fcpxml`：记录 size=1493/旧 SHA，实际 size=1494/新 SHA（`targets[].file_checks` 仍记录重写前 FCPXML）；
     - 同时 `validate_delivery_package_references(&moved)` 仍返回 `portable_after_relocation=true`、`issues=[]`。
   - 首个失败点/影响：`relink_delivery_package_fcpxml` 只更新 FCPXML、`version.exports.fcpxml_sha256`、publish 的 FCPXML 条目/`export_checks`；未更新 publish 的其余 `files` 条目、`report_files`（且未纳入 `compatibility/relink-report.*`）及 reconnect 报告的 `targets[].file_checks`。包内报告自相矛盾，下游/D04 按报告校验会被误导。
4. **普通/作者已登记残差·独立确认：硬链接别名合并成一个 manifest 条目但 FCPXML 输出重复 `media-rep src`，自校验通过、外部校验器硬错误**
   - 输入/状态：两素材 A.mov/B.mov 的规范化文件为同一 inode 硬链接；固定版本引用二者发布。
   - 实际：manifest 合并为 1 条物理条目（`manifest_entries=1`），FCPXML 有 2 条 `media-rep`（`xml_refs=2`）且重写后指向同一包内路径；本卡 `validate_delivery_package_references` 返回 `portable=true`、`issues=[]`；`python3 scripts/verify_fcpxml.py <包>/exports/handoff.fcpxml --no-expected --report …` 退出码 1、`hard_errors=2`（除环境 DTD 缺失外另含 `duplicate media-rep src` 硬错误）。作者报告“已知残留 2”已披露；独立确认该残差会使本卡自校验与验收校验器结论分叉，建议修复或在交接/D04 前明确阻断。

## 问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **阻断/高（数据保护）** | `src/export/bundle.rs::validate_fixed_target_against_workspace`；`publish_fixed_delivery_package`；配合 `src/export/package.rs::publish_step` | 见反例 1、2：固定 v1，目标指向 `project.workspace_dir` 绑定的用户素材目录或同 `data/projects/` 下另一项目数据目录，`with_replace_existing(true)` 发布。实际均 `OK(published)`，用户原素材/兄弟项目 `project.json` 被替换删除；2/2 复现。 | 违反 K3/D01“保留用户已有导出和源文件 / 目标与项目数据重叠安全、不覆盖源/项目数据”。一个错误目标参数即可永久删除用户原始素材或另一项目全部数据。 | 发布前守卫同时纳入 `project.workspace_dir`（存在时等于/包含/位于其内均拒绝）、`plan.sources` 的原逻辑路径/`original_path`、以及同 Store `data/projects/` 下其他项目数据（或明确拒绝 `workspace.dir.parent()` 下非本项目的 `project.json` 所在目录）；更稳妥：`replace_existing=true` 仅在目标是此前由本应用记录/可校验的交付包（同项目/同 revision 的已知导出）时允许，禁止对任意既有目录覆盖。新增两条回归断言目标/原素材/兄弟项目逐字节不变、无备份残留。 | `fcpxml_delivery`（新增守卫回归）、`delivery_publish`、`delivery_reconnect`、`mcp_export_safety`；探针 1/2 转绿 + `cargo check --locked --tests` |
| **普通** | `src/export/bundle.rs::relink_delivery_package_fcpxml`、`validate_delivery_package_references` | 见反例 3：发布→`fs::rename` 搬移→`relink_delivery_package_fcpxml`；对比 `publish-report.json` `files[]`、`reconnect-report.json` `targets[].file_checks[]` 与实际文件 SHA-256/大小。2/2 复现，`portable_after_relocation=true` 同时存在 4 处 stale 记录。 | 交付包发布/兼容性报告与真实包字节不一致；下游或真机验收按报告哈希核对会失败或被旧哈希误导；relink 报告文件列表不完整。 | relink 在写入前用最终字节重算并同步：publish `files[]`（含 version/compat 报告，必要时加入 relink 报告；内置报告文件口径保持一致）、`report_files`、`export_checks`、`targets`/`file_checks`；将 reconcile 纳入包引用校验或至少对包内所有可解析 JSON 报告做哈希对账。新增“relink 后所有报告哈希==实际字节”回归断言；损坏/缺失报告不应静默跳过。 | `fcpxml_delivery`（搬移/relink 用例加强）、`delivery_reconnect`、`delivery_publish`；探针 3 转绿 |
| **普通** | `src/export/bundle.rs::build_source_to_entry_map`/`rewrite_fcpxml_media_refs`；与 `src/render.rs` 资源去重配合 | 见反例 4：两逻辑素材指向同一 inode 硬链接，发布后 manifest 1 条、FCPXML 2 条相同 `src`；自校验 portable=true，`verify_fcpxml.py` 报 `duplicate media-rep src` 硬错误。2/2 复现（作者报告已列残差 2）。 | 本卡自校验与 `verify_fcpxml.py`/可能的 FCP 导入对同一包结论冲突；别名素材场景不可作为可信文件层通过。 | 在收集/重写阶段对物理别名去重为单一资源引用（复用同一 `ref`）或对无法无损去重的别名明确拒绝为 `invalid_export` 并报告对象；`validate_delivery_package_references` 同步检测重复 `media-rep src`/重复映射，不得只依赖 manifest 条目集合。补硬链接/符号链接别名用例及外部校验器对照。 | `fcpxml_delivery`（别名回归）、`fcpxml_export`、`delivery_reconnect`；探针 4（或改为期望拒绝） |
| 观察 | `src/export/bundle.rs::replace_package_files`、`publish_fixed_delivery_package` 发布后校验 | 代码审阅：relink 逐文件 `rename` 覆盖多个报告/FCPXML，只在错误返回时内存备份回滚，进程在两次 rename 间退出会留下半更新包；`publish_fixed_delivery_package` 在 `publish_delivery_package_with` 成功后才做 `validate_delivery_package_references`，若后校验失败会返回错误但已发布目录仍存在且报告可能不完整。本轮未构造故障注入/崩溃窗口实测。 | 崩溃窗口下包报告/XML 可能混用新旧版本；后校验失败可能留下“返回失败但目标已存在”的状态。 | relink 改为临时文件全部准备后同目录目录级/可恢复交换并留下崩溃对账标记与测试；发布后校验失败要明确清理或记录已发布补救状态，不能返回与磁盘矛盾的未发布报告。 | relink/发布故障注入用例、`fcpxml_delivery`、`recovery_faults`、`delivery_publish` |
| 观察 | `src/export/delivery.rs::collect_delivery_plan_from_snapshot`、`src/export/bundle.rs` 内存报告 | 代码审阅：manifest 收集对每个媒体 `fs::read` 整体读取后算 SHA-256（大文件内存峰值），`compatibility-report`/publish report 随对象数线性增长；未设显式媒体大小/条目上限。D01 新增路径未扩大为流式或限额。 | 极大媒体或海量对象可能导致内存/响应体积压力；非当前 Linux 测试样本范围。 | D02 接入 MCP/异步任务前明确媒体大小、对象数、报告体积上限并流式哈希；超限结构化拒绝且不改旧目标。 | `mcp_export_safety`、`mcp_media_boundaries`、`fcpxml_delivery` 上限用例 |
| 观察 | `src/render.rs`（未改）共享契约 | 当前 `export_fcpxml` 只用传入 revision/project 与 `workspace.source_path/sound_path`，不读 `project.current`；B02 `stage_view` 仍按其假设工作。 | 本轮 D01 未破坏 B02；后续若再改 `render.rs`/`reuse.rs` 读取契约，会同时影响 preview worker 与 D01 映射。 | 维持 B02 交接约束：任何 `render.rs`/`reuse.rs` 改动必须同批复跑 `preview_worker`、`version_preview_lifecycle`、D01 包测试与 `fcpxml_delivery`。 | `preview_worker`、`preview_tasks`、`version_preview_lifecycle`、`fcpxml_delivery` |
| 观察 | 平台与真机缺项 | 无 Mac/Final Cut Pro/Apple `FCPXMLv1_10.dtd`，仅 Linux 文件层；未运行 Windows/macOS，未在 FCP 执行导入、1875 帧/剪点核对、四项修改保存重开、跨点短片导出、搬移重连与原生标题/独立 SRT 对照。 | F02/D04 全部未测；Linux 通过不能外推其他平台或真机可续剪。 | 按作者交接给 D04 的操作单在最终候选 Mac 上用 Apple DTD 重跑 `verify_fcpxml.py`（如实记录 DTD 与 3 条 `marker_missing`）并完成真机导入/四项修改/重开/短片导出/重连；Windows 文件权限/rename/URI 另测。 | 仅对应平台实机与 D04 记录，不以 Linux 结果替代 |

## 独立运行命令、计数和环境缺项

所有命令在隔离副本 `/home/k0/Code/.cutline-alpha-work/D01-review` 执行；探针在 `/tmp/opencode/D01-review-probe`（仅新增 `tests/probe_d01_review.rs`）；构建目标统一 `/home/k0/Code/.cutline-alpha-targets/target-D01-review`、`CARGO_BUILD_JOBS=3`。主工作区未构建、未改文件（本报告除外），未提交。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据摘要 |
|---|---|---|---|
| `git rev-parse HEAD`、`git status --short --untracked-files=all`、`git diff --stat`、`git diff --check`、`git diff --cached --check`、`sha256sum` | 0 | — | HEAD `58c30868…`；本卡 4 文件哈希与作者副本一致；`render.rs`/校验器/expected 未改；文件权限与作者一致 |
| `CARGO_TARGET_DIR=… CARGO_BUILD_JOBS=3 cargo check --locked --tests` | **0** | 编译检查全通过（0 错误/警告） | `/tmp/opencode/D01-check.log` |
| 卡片验证集：`cargo test --locked --no-fail-fast --test fcpxml_delivery --test fcpxml_export --test handoff_project --test export_snapshot --test export_snapshot_b --test delivery_reconnect --test delivery_publish` | **0** | **76 通过 / 0 失败 / 5 忽略 / 0 跳过**：`delivery_publish` 18+1i、`delivery_reconnect` 15、`export_snapshot` 8、`export_snapshot_b` 13、`fcpxml_delivery` 9、`fcpxml_export` 11+3i、`handoff_project` 2+1i | `/tmp/opencode/D01-card-tests.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test preview_worker --test preview_tasks --test version_preview_lifecycle --test recovery_faults --test mcp_export_safety --test mcp_media_boundaries --test mcp_edit_contract --test mcp_edit_retry --test mcp_job_lifecycle --test project_task_mcp --test host_integrations --test session_commit` | **0** | **176 通过 / 0 失败 / 2 忽略 / 0 跳过**：`preview_worker` 40+1i（helper）、`preview_tasks` 14、`version_preview_lifecycle` 10、`recovery_faults` 6+1i（helper）、`mcp_export_safety` 18、`mcp_media_boundaries` 12、`mcp_edit_contract` 14、`mcp_edit_retry` 8、`mcp_job_lifecycle` 31、`project_task_mcp` 1、`host_integrations` 12、`session_commit` 10 | `/tmp/opencode/D01-related-tests.log` |
| Rust 全量：`cargo test --locked --no-fail-fast` | **0** | **656 通过 / 0 失败 / 11 忽略**（含 lib 单测 54，其中 `export::bundle::tests` 1 项）；无内部 SKIP 行；忽略为既有手工/子进程 helper 入口（与作者/G1 清单一致） | `/tmp/opencode/D01-full-tests.log` |
| `python3 scripts/verify_fcpxml.py --self-test` | **0** | **26 通过 / 0 失败**，`SELF-TEST SUMMARY: passed=26 failed=0` | 独立终端与作者日志一致 |
| 独立 T01 对照：`python3 scripts/verify_fcpxml.py /home/k0/Code/.cutline-alpha-artifacts/D01/sample/exports/handoff.fcpxml --expected tests/fixtures/handoff/v1/expected.json --report /tmp/opencode/D01-t01-expected-verify.json` | **1** | XML 语法/层级/格式/资源/媒体引用 3/3 全通过；`main 4/4`、`ov1/cap1/cap2/music1` 全 PASS、`deltas=0`、`unexpected=0`；reference findings 仅 3 条 `marker_missing:m1/m2/m3`（00:00:01:00 帧25、00:00:40:00 帧1000、00:01:14:00 帧1850）；`hard_errors=1` 唯一为 `dtd=missing`（环境无 Apple DTD，未伪报通过）；未改 expected | `/tmp/opencode/D01-t01-expected-verify.log` |
| 探针整组：`cargo test --locked --no-fail-fast --test probe_d01_review -- --nocapture`（隔离副本新增 4 个反例，独立运行 2 次） | **101 / 101** | **0 通过 / 4 失败 / 0 忽略**（两次相同，逐项 2/2 确定复现；反例 1/2/3 为新发现，反例 4 为作者已登记残差的独立确认） | `/tmp/opencode/D01-probe.log`、`/tmp/opencode/D01-probe-rerun.log` |
| T01 expected/DTD/marker 对照 | 1 | 3 条 marker 缺失按元数据缺口报告；兼容性报告 `model_supports_markers=false`、`xml_markers_emitted=0`、含“不等同…音画失步”；`dtd.checked=false`、status `unverified_*`；`file_layer_only=true`、`real_final_cut_pro_verified=false`；未针对 T01 写死 marker | `tests/fcpxml_delivery.rs` 断言、样本 `compatibility/*` 与独立 verify 报告 |

环境缺项与未测项：本机 Linux 无 Mac/Final Cut Pro/Apple `FCPXMLv1_10.dtd`，F02 真机导入、1875 帧与剪点实播、同步点脉冲播放偏差、画中画跨 875、标题改字、音乐 −12→−18 dB、四项修改保存重开、跨点短片导出、FCP 搬移/Relink Files、原生字幕/独立 SRT 对照全部未测；Windows/macOS 的 URI/权限/rename/符号链接语义未测；D02 异步排队/取消与真实 MCP 交付入口尚未接线（本卡仅同步 package/bundle API）；未测试真实大文件/磁盘满 ENOSPC（仅作者注入 DiskFull 与本次代码审阅）；未测试真实 Codex/Claude/桌面/前端（本轮无前端改动）。以上均未计为通过。

## 是否允许下游接手，以及明确限制

- **当前不允许把本候选作为已验收实现合并或解锁 D02 正式交付**（结论“返工”；按协作约定“卡片未验收不解锁依赖它的实施工作”）。D02 可据本报告与接口说明做本地适配设计，但在高危目标守卫与 relink 报告一致性修复并复验前，不得合入候选或对外宣称固定版本交付通过。
- **必须修复后复验的最小集合**：问题表第 1、2 项（数据保护）与第 3 项（报告哈希一致）修复，并补齐对应回归用例；第 4 项硬链接别名需修复或在 D02/D04 前明确拒绝/阻断。复验须在同一隔离方式重跑卡片验证集、相关回归、`cargo check --locked --tests`、`python3 scripts/verify_fcpxml.py --self-test`，以及本报告 4 个探针转绿；任何 `src/render.rs`/`reuse.rs` 改动须额外复跑 `preview_worker`/`preview_tasks`/`version_preview_lifecycle`/`fcpxml_delivery`。
- **合并方式限制**：只应用作者 `D01.patch`（或等价 4 文件改动）到最新集成副本，不得整目录覆盖主工作区；保留既有 B02/A03/A04 等已合入改动。修复后须由原作者在隔离副本完成，再交独立复核确认，不允许在复核中改验收基准/expected/校验器掩盖差异。
- **仍保留的接口与范围限制**：固定版本入口只接受显式 `revision_id`，不得回退 current；纯工程导出不调用 preview worker/FFmpeg、不增版本；包内 FCPXML 为同机绝对 `file://` URI，搬移必须先校验再 relink，报告哈希一致性修复前不得把 relink 后报告当作可信审计清单；硬链接/别名场景按上述问题处理前不能当文件层通过；无 Apple DTD/Mac/FCP 环境，D04 真机记录仍全为未测，必须单独补证。

# D01　独立复核　第 2 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；主工作区仅追加本报告，未改任何产品/测试/验收基准，未提交）。被复核候选为 `/home/k0/Code/.cutline-alpha-work/D01-review`：HEAD `58c30868bca8336e0c599a65f6c88a4d0aec1001`；`src/export/mod.rs`（`cfcad69f…`）与 `src/export/package.rs`（`cb4bf0b3…`）与第 1 轮一致未再改；`src/export/bundle.rs` 更新为 3773 行（SHA-256 `7706ecd4…`）、`tests/fcpxml_delivery.rs` 更新为 2441 行（`36db0ea6…`）；`src/render.rs`（`e22fcfa7…`）、`scripts/verify_fcpxml.py`（`8d447451…`）、`tests/fixtures/handoff/v1/expected.json`（`0dccd252…`）仍与基线/第 1 轮一致。哈希与作者第 2 轮报告及 `<D01_ART>/logs/sha256.txt` 一致。工具链同第 1 轮：Linux x86_64；cargo/rustc 1.101.0；Python 3.14.10；FFmpeg/FFprobe n9.1。构建统一 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-D01-review-rework2`、`CARGO_BUILD_JOBS=3`。
- 结论　**返工（仅剩 1 个普通级 relink 旧包完整性预检缺口）**。第 1 轮 3 项问题已独立确认闭合：目标保护（绑定素材根/兄弟项目/祖先/符号链接/硬链接别名/未归属既有目录）全部拒绝且零改动、owned 旧包替换与授权子目录正例通过；relink 后全部报告哈希/大小与最终字节一致且校验器重算并覆盖未登记/旧哈希/缺文件/额外文件/重复引用；硬链接/符号链接别名已去重为单一资源/`media-rep src`，独立同内容文件保持独立，自校验与 `verify_fcpxml.py` 一致。第 1 轮 4 个独立探针全部转绿、二次 relink 字节幂等、第三目录再搬移重连通过。但独立构造新的反例显示：`relink_delivery_package_fcpxml` 不校验旧包实际文件是否均已登记，会把 `compatibility/` 下未登记额外文件静默收编进新 `publish-report.files/report_files` 并返回 `portable_after_relocation=true`，违反“额外文件/篡改旧包判不可移植、relink 仅在校验通过后重写”。修复很小，需补回归并复验后允许 D02 正式接手。

## 独立推导的预期、与原卡的差异

1. **正常请求预期**　第 1 轮正常行为全部保持：固定 revision（当前 v2 仍导出 v1）不读 `current`；T01 几何/剪点/画中画跨 875/两条可编辑文本/独立音乐/同步投影与 3 条 marker 元数据缺口说明；UTF-8 SRT 逐字节一致；纯工程 0 FFmpeg/不触发 preview worker/不增版本不改 `project.json`；搬移后未 relink 报不可移植，合法 relink 后 `portable_after_relocation=true` 且 `verify_fcpxml.py` 除环境 DTD/3 条 marker 外无硬错；授权 `project.workspace_dir` 安全子目录仍可正常导出新包；owned 旧包显式替换可用且严格校验通过。
2. **失败/篡改预期**　按第 2 轮复核重点，目标等于/包含/祖先/覆盖绑定素材根、项目数据（data、projects、当前/兄弟项目目录）、绑定源文件/目录/别名，含 `..`、symlink 组件/目标、已有未归属用户文件/硬链接别名、跨项目/未知布局旧包，即使 `replace_existing=true` 也必须 `invalid_target` 且零写入/零残留；`validate_delivery_package_references` 对缺文件、旧哈希、篡改字节、重复引用、未登记额外文件（含 `compatibility/` 下任何文件）一律 `portable_after_relocation=false`；relink 作为修复入口也必须先确认旧包清单/报告/实际文件集合合法一致，不得把损坏或带未登记文件的旧包“修复”为可移植成功。
3. **与原卡的差异/本卡遗留**　(a) 目标保护与 relink 报告一致性、别名去重符合本轮要求，未发现绕过或放宽；(b) 新发现的缺口位于 `relink_delivery_package_fcpxml` 的前置信任：它只核对旧报告记录与已列文件，不把 `actual_old` 全部文件集合与旧 `publish-report.files/report_files`/允许布局对账，随后 `rebuild_publish_file_entries` 把任意 `compatibility/` 文件归为 `CompatibilityReport` 并写入最终报告，末尾自校验因文件已被“合法登记”而通过。作者测试的额外文件仅覆盖 `exports/unowned-extra.txt`，未覆盖 `compatibility/`。

## 核对过的变更和未跟踪文件

- `src/export/bundle.rs`（2434→3773 行）：通读新增/修改的 `ProtectedTargets`、`resolve_target_path_for_guard`（拒绝 `..`、逐组件 symlink、canonical 解析）、`validate_owned_delivery_package`（同项目、manifest schema、published 报告、允许布局、拒绝未归属文件）、`validate_fixed_target_against_data`、`deduplicate_fcpxml_media_resources`/`apply_xml_edits`（同 `src` 资源合并、`ref` 重写、孤立 format 清理）、`validate_report_consistency`（重算所有实际字节并核对 manifest/version/compat detail/reconnect/publish/relink、report_files/files 覆盖）、`relink_delivery_package_fcpxml`（preflight、按最终字节重建顺序、自校验失败尽力恢复）。核心修复路径成立；发现 relink preflight 未拒绝未登记 `compatibility/` 额外文件（见下）。
- `tests/fcpxml_delivery.rs`（1648→2441 行）：9→12 个集成用例，新增目标保护、relink 报告一致/篡改/缺文件/二次幂等、硬链接/符号链接别名/独立同内容三类用例。与第 1 轮文件比对：除导入常量调整与样本 verify 报告改存样本目录外均为新增，无删除/弱化旧断言；无 `#[ignore]`、无静默跳过；测试仍仅用临时合成数据。新增 `assert_reports_match_actual_bytes`/`read_package_file_map` 为独立强断言。
- `src/export/mod.rs`、`src/export/package.rs`、`src/render.rs`、`scripts/verify_fcpxml.py`、`tests/fixtures/handoff/v1/expected.json` 与第 1 轮一致，`git diff --check`/`git diff --cached --check` 退出 0。未跟踪/继承差异（`docs/alpha/*`、其他卡源码、宿主包等）为基线继承，不在 D01 范围；主工作区仅本复核报告有变化。

## 作者未提供的反例、原始输入、实际输出、复现率（第 2 轮）

隔离探针副本 `/tmp/opencode/D01-review-rework2-probe`（更新后 D01-review 完整副本，仅新增 `tests/probe_d01_review.rs`；构建使用 `target-D01-review-rework2`、`CARGO_BUILD_JOBS=3`；未改产品/测试/基准）。共 6 个探针，独立运行 2 次均 **5 通过 / 1 失败 / 0 忽略，退出码 101**（成功项与失败项均 2/2 稳定；日志 `/tmp/opencode/D01-r2-probe.log`、`/tmp/opencode/D01-r2-probe-rerun.log`）：

- **第 1 轮旧探针 1（绑定 `project.workspace_dir` 目标）**：`ERR(InvalidTarget)`，`precious_survives=true`，原素材/目录不变。转绿 2/2。
- **第 1 轮旧探针 2（兄弟项目数据目录目标）**：`ERR(InvalidTarget)`，`sibling_project_survives=true`、`project_json_exists=true`。转绿 2/2。
- **第 1 轮旧探针 3（搬移后 relink 报告哈希与真实字节）**：逐项核对 `publish.files` 与 `reconnect-report.targets[].file_checks` 与实际 SHA-256/大小，全部一致，`portable_after_relocation=true`。转绿 2/2。
- **第 1 轮旧探针 4（硬链接别名）**：`manifest_entries=1`、去重后 `xml_refs=1`、`portable=true`；`verify_fcpxml.py --no-expected` 退出 1 仅因环境 `dtd=missing`（`hard_errors=1`），`duplicate_media_srcs` 为空。转绿 2/2。
- **探针 6（新，幂等/二次搬移）**：发布→搬移→relink 得到包树快照；再次 relink 后全包文件字节完全相同（`first_eq_second=true`）；再搬移到第三目录，校验先不可移植，再 relink 后 `portable_after_relocation=true`、`issues=[]`。通过 2/2。
- **探针 5（新反例，确定性失败 2/2）：未登记 `compatibility/` 额外文件被 relink 静默收编**
  - **原始输入/状态**：临时项目固定 v1 发布到 `orig-package`；`fs::rename` 搬移到 `moved-package`；在包内新增 `compatibility/unowned-extra.txt`（内容 `UNREGISTERED-EXTRA-MUST-NOT-BE-ADOPTED`，未登记在 manifest、`publish-report.files` 或 `report_files`）。
  - **先校验结果**：`validate_delivery_package_references(&moved)` 正确返回 `portable_after_relocation=false`，`issues` 含 `compatibility/unowned-extra.txt` 未登记问题（说明校验器本身正确）。
  - **操作与预期**：调用 `relink_delivery_package_fcpxml(&moved)`。按卡片/本轮要求，旧包含未登记额外文件/被篡改，relink 应拒绝且旧包、额外文件逐字节保留，不写成功 `relink-report`，`portable_after_relocation` 保持 false。
  - **实际输出**：`relink` 返回 `Ok(succeeded=true, portable_after_relocation=true)`；额外文件仍在包内，且被写入 `publish-report.json.files`（`listed_in_files=true`）与 `report_files`（`listed_in_reports=true`）；随后 `validate_delivery_package_references(&moved)` 返回 `portable_after_relocation=true`、`issues=[]`。两轮复现一致（2/2）。
  - **首个失败点/影响**：`relink_delivery_package_fcpxml` preflight 只解析旧报告、检查旧 `publish_report.files` 中已列条目及 `reconnect_compat.targets` 哈希，未将 `actual_old` 的全部文件集合与旧 `publish-report.files`/`report_files`/已知布局对账；随后 `rebuild_publish_file_entries` 将任意 `compatibility/*` 归为 `CompatibilityReport` 并纳入 `files`/`report_files`，使最终自校验通过。结果：搬移后校验已判不可移植的含未登记文件旧包，按工具恢复步骤运行 relink 后被“洗白”为 portable 成功，未登记文件被纳入交付报告；违反“额外文件/篡改判不可移植、relink 仅在全部校验通过后写入、不得隐藏/掩盖差异”。

## 问题表（第 2 轮）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **普通（relink 旧包完整性预检）** | `src/export/bundle.rs::relink_delivery_package_fcpxml`（preflight 段）、`rebuild_publish_file_entries`、`validate_report_consistency` | 见探针 5：发布→搬移→在 `compatibility/` 放入未登记额外文件；`validate_delivery_package_references` 先判 `portable=false` 并报未登记；随后 `relink_delivery_package_fcpxml` 实际返回 `Ok/portable=true`，把该文件纳入 `publish-report.files/report_files`，再校验 `portable=true, issues=[]`。2/2 复现。 | 含未登记/篡改旧包在搬移后被 relink 静默合法化并携带额外文件标为可移植成功，校验器与 relink 结论分叉，破坏“额外文件不得判可移植/relink 前必须验证旧包”的安全边界，可被用于向“已校验”包夹带未登记文件。 | relink 写入前增加旧包完整性预检：将 `actual_old` 全部文件与旧 `publish-report.files` + `report_files` + 已知固定包布局对账，对未登记/不属于允许布局的实际文件（含 `compatibility/` 下任意未知文件、重复/缺失报告记录、报告摘要/文本不一致）返回结构化失败且不写任何文件/不创建 relink 报告；`rebuild_publish_file_entries` 不应为未在旧允许集合内的未知 `compatibility/` 文件授予 `CompatibilityReport` 角色。新增回归：搬移+未登记 `compatibility/extra.txt` 时 `validate=false`、`relink=Err`、额外文件/旧报告/旧 FCPXML 逐字节不变、无成功 relink 文件；移除额外文件后 relink 才成功且 `verify_fcpxml` 一致。 | `fcpxml_delivery`（新增/加强搬移 relink 篡改/额外文件用例）、`delivery_publish`、`delivery_reconnect`、`probe_d01_review` 探针 5 转绿及旧 5 探针保持；`cargo check --locked --tests` |
| 观察（第 1 轮遗留，未要求本轮闭合） | `src/export/bundle.rs::replace_package_files`、`publish_fixed_delivery_package` 发布后校验 | 代码审阅：relink 仍逐文件 temp+rename，进程在两次 rename 间崩溃可半更新（普通错误/自校验失败尽力回滚，未做崩溃注入/目录级交换）；发布后严格校验若内部异常返回失败时目标已存在（未测注入）。 | 崩溃窗口/极端异常下的原子性与报告状态仍需 D02/后续加固。 | 后续按目录级交换+崩溃对账或明确运维限制；发布后校验失败路径补故障注入测试。 | relink/发布故障注入、`recovery_faults`、`fcpxml_delivery` |
| 观察 | `src/export/delivery.rs::collect_delivery_plan_from_snapshot`、大媒体/报告 | 整文件读入内存算哈希、无显式媒体大小/对象数量/报告体积上限；D02 异步入口前仍需核定。 | 极大媒体/海量对象内存与响应体积压力。 | D02 接入前明确限额并流式哈希/结构化拒绝超限。 | `mcp_export_safety`、`mcp_media_boundaries`、`fcpxml_delivery` 上限用例 |
| 观察 | `src/render.rs`/`reuse.rs`（仍未改） | 当前 `export_fcpxml` 只用传入 revision/project 与 workspace 源路径，不读 `project.current`；`stage_view` 假设保持。 | 后续若改共享渲染读取契约须同步复验 B02/D01。 | 任何 `render.rs`/`reuse.rs` 改动同批复跑 `preview_worker`、`preview_tasks`、`version_preview_lifecycle`、`fcpxml_delivery`。 | 对应回归集合 |
| 观察（环境缺项） | Mac/Apple DTD/Final Cut Pro/Windows `/` 未测 | 无 Mac、FCP、Apple `FCPXMLv1_10.dtd`；T01 样本 verify 退出 1 仅 DTD missing、3 条 marker 缺；合成媒体样本未重跑真实媒体脉冲解码。 | F02 真机全部未测，Linux 文件层结论不外推。 | 按 D04 操作单在 Mac 上完成 DTD 校验（如实记录）与真机导入/四项修改/重开/短片导出/搬移 Relink；Windows/macOS 路径/权限另测。 | D04 实机证据，不能以本文件层通过替代 |

## 独立运行命令、计数和环境缺项（第 2 轮）

均在第 2 轮隔离副本 `/home/k0/Code/.cutline-alpha-work/D01-review` 运行；探针在 `/tmp/opencode/D01-review-rework2-probe`（仅新增 `tests/probe_d01_review.rs`）；构建统一 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-D01-review-rework2`、`CARGO_BUILD_JOBS=3`。主工作区未构建、未改文件（本报告除外），未提交。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据摘要 |
|---|---|---|---|
| `sha256sum`、`git status`、`git diff --check`、`git diff --cached --check` | 0 | — | `bundle.rs 7706ecd4…`、`tests/fcpxml_delivery.rs 36db0ea6…`；`mod.rs/package.rs` 与第 1 轮一致；`render.rs`/校验器/expected 未改；测试 diff 仅新增与样本报告路径调整 |
| `CARGO_TARGET_DIR=… CARGO_BUILD_JOBS=3 cargo check --locked --tests` | **0** | 编译检查全通过（0 错误/警告） | `/tmp/opencode/D01-r2-check.log` |
| 卡片验证集：`cargo test --locked --no-fail-fast --test fcpxml_delivery --test fcpxml_export --test handoff_project --test export_snapshot --test export_snapshot_b --test delivery_reconnect --test delivery_publish` | **0** | **79 通过 / 0 失败 / 5 忽略 / 0 跳过**：`delivery_publish` 18+1i、`delivery_reconnect` 15、`export_snapshot` 8、`export_snapshot_b` 13、`fcpxml_delivery` **12**、`fcpxml_export` 11+3i、`handoff_project` 2+1i | `/tmp/opencode/D01-r2-card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test preview_worker --test preview_tasks --test version_preview_lifecycle --test recovery_faults --test mcp_export_safety --test mcp_media_boundaries --test mcp_edit_contract --test mcp_edit_retry --test mcp_job_lifecycle --test project_task_mcp --test host_integrations --test session_commit` | **0** | **176 通过 / 0 失败 / 2 忽略 / 0 跳过**（各目标计数与第 1 轮一致：preview_worker 40+1i、preview_tasks 14、version_preview_lifecycle 10、recovery_faults 6+1i、mcp_export_safety 18、mcp_media_boundaries 12、mcp_edit_contract 14、mcp_edit_retry 8、mcp_job_lifecycle 31、project_task_mcp 1、host_integrations 12、session_commit 10） | `/tmp/opencode/D01-r2-related.log` |
| Rust 全量：`cargo test --locked --no-fail-fast` | **0** | **659 通过 / 0 失败 / 11 忽略**（48 个测试结果段；含 `fcpxml_delivery` 12 与 `export::bundle::tests` 1） | `/tmp/opencode/D01-r2-full.log` |
| `python3 scripts/verify_fcpxml.py --self-test` | **0** | **26 通过 / 0 失败**，`SELF-TEST SUMMARY: passed=26 failed=0` | `/tmp/opencode/D01-r2-selftest.log` |
| 独立 T01 对照：`python3 scripts/verify_fcpxml.py /home/k0/Code/.cutline-alpha-artifacts/D01/sample-r2/exports/handoff.fcpxml --expected tests/fixtures/handoff/v1/expected.json --report /tmp/opencode/D01-r2-expected.json` | **1** | XML 语法/层级/格式/资源/媒体引用全通过；`main_track` 4/4、`ov1/cap1/cap2/music1` 全 match/deltas 0；reference findings 仅 3 条 `marker_missing:m1/m2/m3`（00:00:01:00/00:00:40:00/00:01:14:00）；`hard_errors=1` 唯一为环境 `dtd=missing`；未改 expected | `/tmp/opencode/D01-r2-expected.log`、`/tmp/opencode/D01-r2-expected.json` |
| 独立探针组：`cargo test --locked --no-fail-fast --test probe_d01_review -- --nocapture`（6 探针，独立运行 2 次） | **101 / 101** | **5 通过 / 1 失败 / 0 忽略**（两次相同：旧 4 探针转绿、探针 6 幂等/第三目录通过；探针 5 未登记 `compatibility/` 额外文件被 relink 收编失败 2/2） | `/tmp/opencode/D01-r2-probe.log`、`/tmp/opencode/D01-r2-probe-rerun.log` |
| T01 expected/DTD/marker 与文件层边界 | 1 | 3 条 marker 缺失仍只作元数据缺口（`model_supports_markers=false`、`xml_markers_emitted=0`、说明不等同音画失步）；`dtd.checked=false`、`unverified_*`；`file_layer_only=true`、`real_final_cut_pro_verified=false`；无 T01 写死 marker/改基准 | 样本 `compatibility/*`、测试与独立 verify 报告 |

环境缺项与未测项（保持如实）：本机 Linux 无 Mac/Final Cut Pro/Apple `FCPXMLv1_10.dtd`；F02 真机导入、1875 帧/剪点/跨 875 画中画/两条标题/音乐 −12→−18 dB/四项修改保存重开/跨点短片导出/搬目录 FCP Relink 与独立 SRT/原生字幕对照全部未测；Windows/macOS 路径/大小写/符号链接/rename/权限语义未测；D02 异步排队/取消/真实 MCP 交付入口未接线；真实大文件/ENOSPC/崩溃窗口未注入测试；未运行前端（无前端改动）。以上均未计为通过。

## 是否允许下游接手，以及明确限制（第 2 轮）

- **当前不允许把本候选作为已验收实现合入或解锁 D02 正式交付**（结论“返工”；按协作约定卡片未验收不解锁依赖的实施工作）。第 1 轮 3 项及旧 4 探针已闭合，但上表普通级 relink 未登记 `compatibility/` 文件被收编问题必须先修复并复验；D02 可继续阅读接口/做本地适配准备，不能宣称固定版本交付已验收。
- **最小修复与复验集合**：按问题表修复 `relink_delivery_package_fcpxml` 旧包完整性预检（拒绝未登记/布局外实际文件且不写任何新文件/不产生 relink 报告；移除额外文件后才允许 relink），补对应回归断言；复验 `fcpxml_delivery`（12+新增）、本报告探针 5 转绿并保持旧 4+幂等探针、卡片验证集、相关回归、`cargo check --locked --tests`、`python3 scripts/verify_fcpxml.py --self-test`，以及如环境允许全量 `cargo test --locked --no-fail-fast`。任何 `render.rs`/`reuse.rs` 改动仍同批复跑 B02 预览回归；不得改 expected/校验器掩盖问题。
- **合并方式限制**：只应用作者更新后的累积 `D01.patch`（4 文件，主工作区 `git apply --check` 通过）到最新集成副本，不得整目录覆盖；未修复 relink 问题前仅可保留候选隔离副本，不得视作最终可交接版本。修复后需再复核，再允许 D02 正式接手；F02 真机、Apple DTD、真实媒体脉冲播放与异步取消等未测项仍按 D02/D04 单独补证。

# D01　独立复核　第 3 轮

- 复核人及被复核候选身份　独立复核 subagent（只读复核；主工作区仅追加本报告，未改任何产品/测试/验收基准，未提交）。被复核候选为 `/home/k0/Code/.cutline-alpha-work/D01-review`：HEAD `58c30868bca8336e0c599a65f6c88a4d0aec1001`；`src/export/mod.rs`（`cfcad69f…`）、`src/export/package.rs`（`cb4bf0b3…`）与第 1/2 轮字节一致；`src/export/bundle.rs` 更新为 4095 行（SHA-256 `49d797f5…`）、`tests/fcpxml_delivery.rs` 更新为 2645 行（`53e9b319…`），与作者第 3 轮报告及 `/home/k0/Code/.cutline-alpha-artifacts/D01/copies/` 逐字节一致；`src/render.rs`（`e22fcfa7…`）、`scripts/verify_fcpxml.py`（`8d447451…`）、`tests/fixtures/handoff/v1/expected.json`（`0dccd252…`）仍未改。累积 `D01.patch` 对主工作区 `git apply --check` 退出 0。工具链：Linux x86_64；cargo/rustc 1.101.0；Python 3.14.10；FFmpeg/FFprobe n9.1；Node v26.15.0。构建统一 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-D01-review-rework3`、`CARGO_BUILD_JOBS=3`。
- 结论　**通过（仅限 Linux 文件层已独立验证范围；真机/平台缺项与观察限制如实保留）**。第 2 轮唯一普通级问题已闭合：`validate_package_layout` 与 `relink_delivery_package_fcpxml` 预检对旧包实际文件集合/固定布局/已知 9 个 compatibility 报告名/`publish-report.files`/`report_files`/manifest/version/compat/reconnect/publish/可选 relink 报告/哈希大小/文本与 JSON/媒体一一对应执行完整对账；未登记 `compatibility/` 额外文件、根/exports 额外文件、空目录、嵌套目录、symlink、反斜杠混淆、缺失报告、篡改旧报告/白名单/哈希、已知报告名大小写变体、半套 relink 报告均在任何写入前拒绝，旧包所有文件字节与目录树不变、无 relink 报告/临时残留、`validate→relink(fail)→validate` 问题集合不变；合法搬移 relink、二次幂等、第三目录再搬移、移除非法文件后恢复均通过。前两轮全部行为独立回归通过；未发现新的阻断/高/普通问题。

## 独立推导的预期、与原卡差异及复核重点

1. **正常请求预期**　第 1/2 轮正常路径保持：固定 revision（`current=v2` 仍导出 `v1`，不读 current）同一次交付 FCPXML/UTF-8 SRT/manifest/version/逐对象兼容性报告；FCPXML 每条 `media-rep` 解析包内实际文件且哈希匹配；T01 1920×1080/25fps/48kHz 双声道/1875 帧/75s、主轨/时间线/剪点、跨 875 画中画、两条可编辑文本、独立音乐 −12 dB、同步投影与 3 条 marker 元数据缺口说明不变；纯工程导出不调用 FFmpeg/preview worker、不增版本/预览/任务、不改 `project.json`；合法搬移后未 relink 不可移植，合法 relink 后全报告哈希/大小/文本/覆盖与最终字节一致、`portable_after_relocation=true`、`verify_fcpxml.py` 除环境 DTD/3 条既有 `marker_missing` 外无硬错；二次 relink 字节幂等、第三目录再次搬移先判不可移植再 relink 恢复；目标保护与 owned 旧包替换规则保持。
2. **失败/篡改预期**　旧包任何布局/文件/报告/哈希/tamper 必须在写入前被 `validate` 与 `relink` 共同拒绝：根目录只允许 `manifest.json` 与固定目录 `compatibility/exports/media/sounds/artwork`；允许目录只能含规范文件（`compatibility` 仅 9 个已知报告名且必须按状态成对/登记覆盖；`exports` 仅 `handoff.fcpxml`/`.srt`；媒体目录与实际 manifest 媒体一一对应）；拒绝额外根/目录/嵌套文件、空目录、symlink/特殊文件、路径穿越/反斜杠/大小写变体、缺媒体/缺报告、旧报告或文本/哈希/摘要不一致、试图把未知文件加入白名单；失败零写入/零残留、旧字节/树不变、validate 问题集合前后不变。合法包变体（含硬链接别名、无媒体/仅部分媒体类别、第三目录搬移）不应误拒。
3. **与原卡的差异**　无剩余实现偏差；独立推导中额外构造了作者未写的边界探针（权限失败回滚、已知报告硬链接写隔离 + 大小写变体、嵌套目录 + 半套 relink 报告），均按预期通过。第 1/2 轮观察项（relink 多文件替换崩溃窗口/目录级原子交换、发布后内部校验失败状态、大媒体/海量对象内存与限额、macOS/Windows 与 FCP/Apple DTD 真机）未在本轮要求闭合，继续作为限制保留，不声明已测。

## 核对过的变更和未跟踪文件

- `src/export/bundle.rs`（3773→4095 行）：通读第 3 轮增量。新增 `KNOWN_COMPATIBILITY_REPORT_FILES`（9 个实际生成路径：reconnect/publish/version/compatibility/relink 的 json/txt 集合，与实际交付包一致）；`validate_package_layout` 检查根目录允许名、固定目录直接子项（拒绝嵌套目录/空目录/符号链接/特殊文件/根或 exports 或 compatibility 未登记文件，媒体目录文件须与 manifest 条目一一对应，manifest 路径安全且实际存在）；`preflight_old_xml_summary` 在写入前按旧 FCPXML 逻辑映射 manifest 媒体并重算实际哈希/重复 `media-rep src`/引用集合一致；`relink_delivery_package_fcpxml` 在解析旧报告并核对身份/摘要/哈希后调用 `validate_package_layout`、`preflight_old_xml_summary` 与完整 `validate_report_consistency`，任何问题合并在写入前返回 `DeliveryRelinkError`，零写入/不产生 relink 报告；`rebuild_publish_file_entries` 对未知 compatibility 文件明确返回错误不再授予 `CompatibilityReport` 角色。写后仍做最终 `validate_delivery_package_references` 并在不通过时尽力恢复旧文件。未发现可绕过路径/布局/哈希预检的逻辑。
- `tests/fcpxml_delivery.rs`（2441→2645 行）：9→13 个测试（新增 `relink_rejects_unregistered_extra_files_and_tampered_layout_without_mutation`，覆盖 compatibility/根/exports 额外文件、空目录、symlink、反斜杠、缺报告、篡改旧 publish report、篡改白名单登记额外文件，均断言 validate false/relink Err/旧树不变/无 relink 报告/validate issue 集合前后相等；清理后合法 relink 成功；并在合法搬移用例补第三目录搬移）。与第 2 轮文件 diff 仅新增用例与 1 处 import 调整，无删除/弱化旧断言；无 `#[ignore]`、无静默跳过；测试仍用临时合成数据。`src/export/mod.rs`、`package.rs`、`render.rs`、`verify_fcpxml.py`、`expected.json` 与第 1/2 轮一致；`git diff --check`、`git diff --cached --check` 退出 0。未跟踪/继承差异为基线已有，不在 D01 范围；主工作区仅本复核报告有变化。

## 作者未提供的新反例/探针、原始输入、实际输出、复现率（第 3 轮）

隔离探针副本 `/tmp/opencode/D01-review-rework3-probe`（更新后 D01-review 完整副本，仅新增 `tests/probe_d01_review.rs`；构建使用 `target-D01-review-rework3`、`CARGO_BUILD_JOBS=3`；未改产品/测试/基准）。共 9 个探针，独立运行 2 次均 **9 通过 / 0 失败 / 0 忽略，退出码 0**（日志 `/tmp/opencode/D01-r3-probe.log`、`/tmp/opencode/D01-r3-probe-rerun.log`）：

- **旧探针 1/2（绑定素材目录 / 兄弟项目数据目录，`replace_existing=true`）**：分别返回 `ERR(InvalidTarget)`，`precious_survives=true`、`sibling_project_survives=true`、`project_json_exists=true`，源/兄弟项目字节未变。通过 2/2。
- **旧探针 3（搬移 relink 全报告哈希与实际字节）**：`publish.files`/`reconnect-report.targets[].file_checks`/version 等与实际字节逐项一致，`portable_after_relocation=true`。通过 2/2。
- **旧探针 4（硬链接别名）**：`manifest_entries=1`、去重后 `xml_refs=1`、`portable=true`；`verify_fcpxml --no-expected` 退出 1 仅环境 `dtd=missing`（`hard_errors=1`），`duplicate_media_srcs` 为空。通过 2/2。
- **旧探针 5（第 2 轮失败反例：搬移后 `compatibility/unowned-extra.txt`）**：`validate` 报未登记且 `portable=false`；`relink` 返回 `Err`，`listed_in_files=false`、`listed_in_reports=false`、`after_portable=false`；额外文件/旧包保留，不再被收编。转绿 2/2。
- **旧探针 6（幂等/第三目录）**：首次 relink 后再次 relink 后全包字节相同（`first_eq_second=true`）；再搬第三目录先不可移植、relink 后 `portable=true`、`issues=[]`。通过 2/2。
- **新探针 7（权限失败 rollback，作者未写）**：合法发布→搬移→把 `compatibility/` 设为 0555→relink 返回失败；恢复权限后比较全包文件字节：`result_ok=false`、`bytes_unchanged=true`、`leftovers=[]`（无 `.relink-*.tmp`）；恢复 0755 后合法 relink 成功。通过 2/2。证明写入前预检之外，真实写权限失败也能回滚旧 FCPXML/报告且无临时残留。
- **新探针 8（已知报告硬链接写隔离 + 大小写变体拒绝，作者未写）**：把 `compatibility/version.json` 替换为指向外部副本的硬链接后 relink：`relink_ok=true`、`external_untouched=true`、`in_package_updated=true`（原子替换目录项，不写穿外部 inode）；随后删除/重搬并加入 `compatibility/Version.json`（大小写变体已知名）：`validate_false=true`、`relink_err=true`、`unchanged=true`、`issues_equal=true`。通过 2/2。
- **新探针 9（半套 relink 报告 / 嵌套目录，作者未写）**：搬移后仅写 `compatibility/relink-report.json`（缺 `.txt`）以及 `compatibility/nested/version.json` 嵌套目录：均 `validate_false=true`、`relink_err=true`、`unchanged=true`、`issues_equal=true`，嵌套文件保留未删改。通过 2/2。

## 问题表（第 3 轮）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 无阻断/高/普通剩余问题 | — | 第 2 轮探针 5 与新增 7–9 均通过；旧探针 1–6 全部通过 | 本轮未发现需返工的功能/安全/报告一致性问题 | 保持现有入口/守卫/布局预检与报告重算，不削弱测试/不放宽基准 | 见下方最小复验集合 |
| 观察（前轮遗留） | `src/export/bundle.rs::replace_package_files`、`publish_fixed_delivery_package` 发布后校验 | 代码审阅：relink 仍逐文件 temp+rename，进程在两次 rename 间崩溃可半更新（普通错误/权限失败/自校验失败有回滚，探针 7 覆盖权限失败；未做 SIGKILL/目录级交换）；发布后严格校验若内部异常返回失败时目标可能已存在（未注入）。 | 极端崩溃/内部异常下原子性需后续加固；当前不改变本卡文件层通过结论。 | 后续按目录级交换+崩溃对账或明确运维恢复步骤；故障注入覆盖发布后校验失败。 | `recovery_faults`、`fcpxml_delivery` 及后续故障注入测试 |
| 观察（前轮遗留） | `src/export/delivery.rs::collect_delivery_plan_from_snapshot`、报告序列化 | 代码审阅：媒体/报告仍整文件读入内存算哈希，无显式媒体大小/对象数/报告体积上限；大文件压力未测。 | 极大素材/海量对象可能造成内存/响应体积压力；需 D02 接入前定限额。 | 流式哈希与明确上限/结构化拒绝；超限不改旧目标。 | `mcp_export_safety`、`mcp_media_boundaries`、`fcpxml_delivery` 上限用例 |
| 观察（范围/未测） | FCP/Apple DTD/Windows/macOS/异步 D02 | 无 Mac / Final Cut Pro / Apple `FCPXMLv1_10.dtd`；T01 样本 verify 退出 1 仅 `DTD missing` + 3 条既有 `marker_missing`（主轨 4/4、ov1/cap1/cap2/music1 deltas 0）；样本媒体为合成载荷；无 D02 异步取消/终态与真实 MCP 交付入口；Windows/macOS 路径/大小写/符号链接/rename/权限未测。 | F02 真机导入、四项修改保存重开、跨点短片导出、搬移 FCP Relink、原生标题/字幕/SRT 对照与真实媒体脉冲播放全部未测；不能以文件层通过宣称真机可续剪。 | 按 D04 Mac 操作单在最终候选上用 Apple DTD 重跑 `verify_fcpxml.py`（如实记录 DTD 与 3 条 marker_missing 的 exit 3 预期）并完成真机导入/修改/重开/短片导出/重连；D02 另测异步取消与真实 MCP 入口；Windows/macOS 平台另测。 | D04 真机记录、D02 交付测试、跨平台构建运行 |

## 独立运行命令、计数和环境缺项（第 3 轮）

均在第 3 轮隔离副本 `/home/k0/Code/.cutline-alpha-work/D01-review` 运行；探针在 `/tmp/opencode/D01-review-rework3-probe`（仅新增 `tests/probe_d01_review.rs`）；构建统一 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-D01-review-rework3`、`CARGO_BUILD_JOBS=3`。主工作区未构建、未改文件（本报告除外），未提交。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据摘要 |
|---|---|---|---|
| `sha256sum`、`git status`、`git diff --check`、`git diff --cached --check`、`git apply --check D01.patch` | 0 | — | `bundle.rs 49d797f5…`、`tests/fcpxml_delivery.rs 53e9b319…`、`mod/package` 与第 1/2 轮一致；`render.rs`/校验器/expected 未改；测试 diff 仅新增用例/import 调整；累积 4 文件补丁可应用 |
| `CARGO_TARGET_DIR=… CARGO_BUILD_JOBS=3 cargo check --locked --tests` | **0** | 编译检查全通过（0 错误/警告） | `/tmp/opencode/D01-r3-check.log` |
| 卡片验证集：`cargo test --locked --no-fail-fast --test fcpxml_delivery --test fcpxml_export --test handoff_project --test export_snapshot --test export_snapshot_b --test delivery_reconnect --test delivery_publish` | **0** | **80 通过 / 0 失败 / 5 忽略 / 0 跳过**：`delivery_publish` 18+1i、`delivery_reconnect` 15、`export_snapshot` 8、`export_snapshot_b` 13、`fcpxml_delivery` **13**、`fcpxml_export` 11+3i、`handoff_project` 2+1i | `/tmp/opencode/D01-r3-card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test preview_worker --test preview_tasks --test version_preview_lifecycle --test recovery_faults --test mcp_export_safety --test mcp_media_boundaries --test mcp_edit_contract --test mcp_edit_retry --test mcp_job_lifecycle --test project_task_mcp --test host_integrations --test session_commit` | **0** | **176 通过 / 0 失败 / 2 忽略 / 0 跳过**（preview_worker 40+1i、preview_tasks 14、version_preview_lifecycle 10、recovery_faults 6+1i、mcp_export_safety 18、mcp_media_boundaries 12、mcp_edit_contract 14、mcp_edit_retry 8、mcp_job_lifecycle 31、project_task_mcp 1、host_integrations 12、session_commit 10） | `/tmp/opencode/D01-r3-related.log` |
| Rust 全量：`cargo test --locked --no-fail-fast` | **0** | **660 通过 / 0 失败 / 11 忽略**（48 个测试结果段；含 `fcpxml_delivery` 13 与 `export::bundle::tests` 1） | `/tmp/opencode/D01-r3-full.log` |
| `python3 scripts/verify_fcpxml.py --self-test` | **0** | **26 通过 / 0 失败**，`SELF-TEST SUMMARY: passed=26 failed=0` | `/tmp/opencode/D01-r3-selftest.log` |
| 独立 T01 对照：`python3 scripts/verify_fcpxml.py /home/k0/Code/.cutline-alpha-artifacts/D01/sample-r3/exports/handoff.fcpxml --expected tests/fixtures/handoff/v1/expected.json --report /tmp/opencode/D01-r3-expected.json` | **1** | XML 语法/层级/格式/资源/媒体引用全通过；`main_track` 4/4、`ov1/cap1/cap2/music1` 全 match/deltas 0；findings 仅 3 条 `marker_missing:m1/m2/m3`（00:00:01:00/00:00:40:00/00:01:14:00）；`hard_errors=1` 唯一为环境 `dtd=missing`；未改 expected | `/tmp/opencode/D01-r3-expected.log`、`/tmp/opencode/D01-r3-expected.json` |
| 独立探针组：`cargo test --locked --no-fail-fast --test probe_d01_review -- --nocapture`（9 探针，独立运行 2 次） | **0 / 0** | **9 通过 / 0 失败 / 0 忽略**（旧 6 探针 + 新权限回滚/硬链接与大小写变体/嵌套与半套报告 3 探针均 2/2 通过） | `/tmp/opencode/D01-r3-probe.log`、`/tmp/opencode/D01-r3-probe-rerun.log` |
| T01 expected/DTD/marker 与文件层边界 | 1 | 3 条 marker 缺失仍只作元数据缺口（`model_supports_markers=false`、`xml_markers_emitted=0`、说明不等同音画失步）；`dtd.checked=false`、`unverified_*`；`file_layer_only=true`、`real_final_cut_pro_verified=false`；无 T01 写死 marker/改基准 | 样本 `compatibility/*`、测试与独立 verify 报告 |

环境缺项与未测项（保持如实）：本机 Linux 无 Mac/Final Cut Pro/Apple `FCPXMLv1_10.dtd`；F02 真机导入、1875 帧/剪点/跨 875 画中画/两条标题/音乐 −12→−18 dB/四项修改保存重开/跨点短片导出/搬目录 FCP Relink 与独立 SRT/原生字幕对照全部未测；Windows/macOS 路径/大小写/符号链接/rename/权限语义未测；D02 异步排队/取消/真实 MCP 交付入口未接线；真实大文件/ENOSPC/进程崩溃窗口未注入测试；未运行前端（无前端改动）。以上均未计为通过。

## 是否允许下游接手，以及明确限制（第 3 轮）

- **允许下游 D02 按文件层已验收候选接手推进**（结论“通过”，仅限 Linux 文件层；实现层面无阻断/高/普通剩余问题）。D02 可应用累积 `D01.patch`（4 文件，勿整目录覆盖主工作区）并基于冻结接口实现异步交付/MCP 入口；**不得**把本文件层通过扩展到 FCP 真机可续剪、Apple DTD 通过、Windows/macOS 或真实媒体播放通过。
- **必须保留的接口/限制**：
  - 固定版本入口只接受显式 `revision_id`，不跟随 `current`；纯工程导出不调用 FFmpeg/preview worker、不增版本/预览/任务、不改 `project.json`；`package.rs`/`mod.rs`/`render.rs` 未改，旧发布入口与 B02 `stage_view` 契约保持。
  - 目标策略：默认新目录；`replace_existing=true` 仅允许同项目、有效 manifest/published 报告、固定布局且无未归属文件的旧交付包；拒绝 workspace 绑定目录及祖先、data/projects/任意兄弟项目目录、全部绑定素材源路径/目录/别名、`..`/symlink/未归属既有目录；`project.workspace_dir` 内授权安全子目录仍允许。
  - relink 不是任意坏包清洗器：只接受布局完整、实际文件与报告/名单/manifest/version/compat/reconnect/publish/可选 relink 报告全部自洽、仅旧 XML 绝对 URI 过期的合法包；任何额外/缺失/篡改/路径或 symlink/空目录/大小写变体/半套报告拒绝且旧包零改动。D02 必须先 `validate_delivery_package_references`，仅在合法且仅需搬移重连时调用 `relink_delivery_package_fcpxml` 并复验；错误不得包装成成功。
  - 包内文件/hash/自引用规则沿用第 2/3 轮（publish-report 自身只列 report_files；其余按最终字节登记在 files/report_files/checks/targets/version）；硬链接/符号链接别名去重与独立同内容文件保持独立；T01 缺 3 个 XML marker 仅元数据缺口，不得写成音画失步或改 expected。
- **后续必须补证/观察**：D04 在 Mac 上用最终候选与 Apple DTD 重跑 `verify_fcpxml.py`（如实记录 DTD 状态与 3 条 `marker_missing` 的预期 exit 3，以实测为准）并完成 FCP 真机导入/四项修改保存重开/跨点短片导出/搬移 Relink/标题 vs 原生字幕 vs 独立 SRT 对照；D02 接入后测异步取消/终态与真实 MCP 交付；观察项（relink 多文件替换崩溃原子窗口、发布后内部校验失败状态、媒体/报告大小上限）在合入最终候选前明确操作限制或后续加固；任何 `render.rs`/`reuse.rs` 改动须同批复跑 B02 预览回归。最小复验集：卡片验证集（80/0/5）、相关回归（176/0/2）、`cargo check --locked --tests`、`verify_fcpxml.py --self-test`（26/0）、T01 expected 对照、本报告探针 1–9；若有改动再跑全量 `cargo test --locked --no-fail-fast`（当前 660/0/11）。
