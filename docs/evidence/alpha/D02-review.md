# D02　独立复核　第 1 轮

- 复核人及被复核候选身份　作者 `subagent-D02`；本轮复核由协调人直接在独立副本 `/home/k0/Code/.cutline-alpha-work/D02-review` 执行（基于最新主线含 B08/C07/C06 与协调人 `src/cli.rs` 帮助修订，再覆盖 D02 声明的 14 个改动文件）。未修改候选产品/测试，未提交、未发布。
- 结论　**通过（附非阻断观察与限制）**。未发现阻断/高/普通级实现缺陷；D02 新增 `export format="package"` 与现有单文件导出/`export_timeline`/owner 恢复路径兼容，卡片验证集、相关回归与全量测试独立复跑与作者一致，作者反例探针与协调人新构造反例均通过。
- 范围核对　相对主线仅 14 个允许文件不同：`src/mcp/tools.rs`、`src/mcp/server.rs`、`README.md`、`integrations/README.md`、共享 Skill + 六宿主副本 + WorkBuddy 商店 Skill（8 个 SKILL.md）、`tests/host_integrations.rs`、新 `tests/mcp_delivery.rs`；`src/session/transport/owner.rs` 未改。`D02.patch` 对主工作区 `git apply --check` 退出 0；`git diff --check` 退出 0；未改旧测试断言/无新增 `#[ignore]`/无固定 sleep 掩盖。

## 核对过的关键点

1. **`export format="package"` 路径与保护**：新增 `TaskExportFormat::Package`，在单文件导出分支前分流；路径沿用 B04 规则（工作区内相对路径，拒绝 `..`/绝对/反斜杠/NUL/符号链接组件/非目录父组件/数据目录）；缺失父目录使用清理守卫，失败不残留本次创建目录；已有目标通过 D01 `validate_delivery_package_references` 校验，完整未修改同项目同固定版本复用 `reused_existing=true`，被修改/精修/额外文件/缺失/篡改/符号链接或不同项目拒绝覆盖（`output_conflict`/`unauthorized_path`）；不同固定版本仅显式 `overwrite=true` 且旧包完整一致时交 D01 备份交换。
2. **版本固定与异步**：`normalized_export_relative_path` 为 package 提供默认 `cutline-exports/cutline-vN-package`；`prepare_job` 既有固定版本逻辑覆盖 package（入队固定 current/default 到 UUID），后续版本推进不影响目标。
3. **owner/恢复/取消**：复用 B08 11 字段 marker schema 与严格校验；package 发布成功后 `preserve_evidence()` + `mark_published_with(total_bytes, manifest_sha256)`，写 marker 失败返回权威结构化错误且保留 evidence；`verify_export_attempt` 在 package 分支要求 marker `revision/relative/overwrite/bytes/sha` 与可信解析一致，`verify_published_package_attempt` 校验目标目录非符号链接/canonical/包完整可移植/项目与版本绑定/发布报告/manifest 哈希/总字节一致后重建同一结果信封；`preparing` 返回 Ambiguous，真正缺 marker 才 NotPublished。单文件 ledger 路径未改包不使用单文件 ledger。
4. **错误码与响应**：D01 失败类型完整映射并加入 owner 静态错误码白名单；错误 details 保留 retryable/relative/leftover/恢复步骤且走既有脱敏；成功结果包含实际 `path`/`format`/`version`/`bytes`/`manifest_sha256`/`published`/`reused_existing`/`replaced_existing`/`package.schema`/`paths`/`media`/`warnings`/`steps`/`targets`/`version_info`/`compatibility` 摘要；`server.rs` instructions 仅最小追加 package/边界说明并保持 4096 限额。
5. **文档/Skill/示例**：共享 Skill 与六宿主副本/商店 Skill 同步 `cutline.export.package.v1`、两个 `d02-example`、能力/路径/覆盖/重发/搬目录重连/未支持格式说明；README/README 集成明确 FCPXML 仅文件层、不是 Premiere 原生工程、MP4 只复制固定版本可播预览；未见夸大真机/客户端验证。
6. **旧入口与兼容**：七顶层工具、旧 `srt`/`fcpxml`/`mp4` 单文件导出、只读 `export_timeline`、B04 导出账本/路径/覆盖/预览门禁、B05 取消权威、B08 owner 路由/marker、C06 口播动作与 Skill 同步、C07 前端均保持；`src/cli.rs` 与 `tests/mcp_stdio.rs` 的协调人帮助修订未被 D02 覆盖。

## 验证结果

全部在 `/home/k0/Code/.cutline-alpha-work/D02-review` 执行，清空 `CUTLINE_URL/CUTLINE_INTERNAL_TOKEN/CUTLINE_PROJECT_ID/CUTLINE_DATA/CUTLINE_PORT/OPENAI_API_KEY`；为避免与并行 C08 复核共用 `target-C06` 造成旧二进制覆盖，本轮独立复核复用**主工作区既有** `CARGO_TARGET_DIR=/home/k0/Code/cutline/target`、`CARGO_BUILD_JOBS=3`，未新建/复制任何 target 目录，未用 `/tmp` 做构建目录。环境：Linux x86_64；cargo/rustc 1.101.0；FFmpeg/Probe n9.1。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略 | 证据 |
|---|---:|---|---|
| 卡片验证集：`cargo test --locked --no-fail-fast --test mcp_delivery --test project_task_mcp --test mcp_speech_flow --test mcp_job_lifecycle --test mcp_export_safety --test fcpxml_delivery --test host_integrations` | **0** | **88 通过 / 0 失败 / 0 忽略**（`mcp_delivery 6`、`project_task_mcp 1`、`mcp_speech_flow 5`、`mcp_job_lifecycle 31`、`mcp_export_safety 18`、`fcpxml_delivery 13`、`host_integrations 14`） | `/tmp/opencode/d02-review-card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_stdio --test cross_entry_edit --test mcp_edit_retry --test mcp_edit_contract --test mcp_media_boundaries --test session_transport --test store_owner --test cli_json --test session_publish --test delivery_publish --test delivery_reconnect` | **0** | **202 通过 / 0 失败 / 3 忽略**（既有忽略） | `/tmp/opencode/d02-review-related.log` |
| 全量：`cargo test --locked --no-fail-fast` | **0** | **861 通过 / 0 失败 / 11 忽略**（56 test-result 段；11 忽略均既有 helper/manual） | `/tmp/opencode/d02-review-full.log` |
| `cargo check --locked --tests` | **0** | 通过（0 warning） | 终端输出 |
| 作者反例探针：`python3 .../probes/counterexample_probe.py /home/k0/Code/cutline/target/debug/cutline` | **0** | `RESULT=PASS`：精修包默认/`overwrite=true` 拒绝零改动；`../` 与符号链接父目录拒绝且不建外部目录；缺媒体 `source_missing` 清理新父目录且旧包不变；完整包重发复用不变 | 终端输出 |
| 协调人新构造独立反例 `/tmp/opencode/d02_coord_probe.py`（真实 stdio、真实 FFmpeg 合成媒体、`D02-review` 构建二进制） | **0** | `COORD_D02_PROBE PASS`：既有包内新增指向包外 victim 的符号链接，默认与 `overwrite=true` 均 `output_conflict`，victim/包/链接不变；包内新增未登记普通文件两种模式均 `output_conflict`；目标目录为符号链接拒绝 `unauthorized_path`；工作区内符号链接父目录（指向工作区内真实目录）仍拒绝且不创建 `real/pkg`；默认路径 `cutline-exports/cutline-v1-package` 发布后，带 `./` 规范化等价路径重发 `reused_existing=true`/`published=false`、版本仍 v1、包树不变 | 终端输出 |

## 非阻断观察与限制

- `read_package_regular_file` 先 `symlink_metadata` 再 `fs::read`，存在本机同用户恶意并发替换的极小 TOCTOU 窗口（不跟随检查在读取前，不是 `O_NOFOLLOW` 打开）；属于本地工作区写权限信任边界，建议后续与 B08 读取方式统一加固。`package_total_bytes` 与恢复路径读取包体也会随包规模遍历/读取，超大包/大量对象内存与耗时未压测。
- package `verify_export_attempt` 恢复分支静态核对通过，且作者/复核均通过真实 owner 路由发布与 marker `published`、丢响应重发复用；但“owner 在 package 发布成功、返回响应前被杀，MCP 进入 uncertain recovery 调用 `verify_published_package_attempt`”的端到端故障注入仍未单独实跑（作者已在报告披露）。marker 写入收尾失败/真实 ENOSPC/只读/强杀包发布同样未端到端注入，沿用 D01/B08 观察项。
- 真实 Final Cut Pro/Apple DTD/Premiere/剪映/真实客户端 UI/macOS/Windows 均未测；本卡仅在 Linux 文件层/协议层/真实二进制 stdio/真实 owner 路由验证。FCPXML 仍为文件层且未在 FCP 真机导入验证；不生成 Premiere 原生工程；MP4 单文件导出仅复制固定版本可播预览。
- 现有既有 `edit_application`/Store 锁瞬时竞争 flakes 未在本次卡片/全量复跑出现；未改旧测试。

## 是否允许下游接手

**允许 G2 接手。** 最小复验集：上述卡片验证集 + 相关回归 + 全量；以及 `counterexample_probe.py` 与协调人新反例。D03/D04 真机步骤与命令按作者报告与 D01 接口执行，仍需在真实 macOS/FCP/客户端环境完成并不得用本报告替代真机验收。
