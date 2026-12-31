# Cutline · 跨对话进度表

[新对话入口](START_HERE.md) · [路线图](ROADMAP.md) · [验证命令](VERIFY.md)

## 当前交接

**2026-12-31 · 账号与外部插件**　功能扩展阶段仅构建 Linux。Cutline 可通过 Pi 发起 ChatGPT、Google AI Ultra、Anthropic 和 OpenRouter 的浏览器授权，也可连接 15 个 API 密钥入口或复用本机 Codex 的 ChatGPT 登录。独立的 [ChatGPT 桌面插件](../integrations/chatgpt/) 和 [agy 接入](../integrations/agy/) 共用 Cutline 的七个 MCP 工具。已核对本机模型目录、授权页域名和取消流程。下一步由账号持有人完成浏览器授权，分别试用套餐对话和宿主自主剪辑，观察选镜头、回看和多轮修改。真实订阅推理、ChatGPT 网页插件和 agy 登录会话尚未验收。

**2026-12-31 · [Vibe Cut 第一阶段](VIBE_CUT.md)**　Linux 桌面已能在同一窗口看素材、聊多个选区、回看建议和手剪建版。新版[首页](images/new-project.png)显示项目名和最近项目的缩略图，[工作台](images/vibe-cut-dark.png)用橙色播放头和青色选区标记时间线位置。下一步按[桌面复验](VERIFY.md#vibe-cut-桌面复验)试一段真实中文口播与一段录屏，再决定第二阶段的优先级。真实模型遵从性、Mac 图形界面、FCP 和 CuteCube 联调尚待验证。

**跨平台复验**　[Windows 原生测试](https://github.com/k0zino/Cutline/actions/runs/52894127777/job/163753078674)通过 759 项，另有 10 项忽略。[Linux AppImage](https://github.com/k0zino/Cutline/actions/runs/52894127777/job/163753079278) 已通过包内 GStreamer 解码和系统 FFmpeg 导入检查。在 Arch Linux 虚拟桌面用本机模拟模型，从空项目导入三段合成素材，按引用顺序剪出第 1 版，只改片名生成第 2 版，检查历史版保护和撤销重做，重启后导出 MP4、中文字幕和 FCPXML。Windows 和 macOS 的窗口交互仍需实机检查。

### 历史任务交接

- **本轮收尾状态**　全量 `cargo test --locked` **459 passed / 0 failed / 10 ignored**（使用隔离 `CARGO_TARGET_DIR`，因外置卷 `/Volumes/SANDISK ELE` 已被既有 `target/` 占满）。本波已完成并复核的核心增量：T29 应用层/Store 持久提交 + 本机 HTTP API、T13-B 三策略纯规划、T26-B 进程崩溃/素材/导出恢复测试、T30-B 离线局部变化索引核心、T20-B 交付发布/故障注入、T14-A 风险报告、T12-A 重叠窗口索引、T10-A 预览状态/变更摘要、T11-A 标注契约、T07-B Unix/Windows 静态、T09-B 只读 MCP+插件脚手架。下一步候选：T29 Pi/MCP 接入与真实索引、T30 工具接入（inspect_project/view_frames/cover_speech）与真实录屏 20 条评测、T10-B 接缝台、T14-B/T12-B/T13 真实执行与音频评测、T09-B 写/媒体工具迁移与真实 Codex 任务；真机缺口：T04-B/T16 FCP 13.0.1、T02/T03/T18/T19 原生工程、T07 Windows、T20 三目标重开。T01/T06/T08/T15 已验收；各卡片其余状态见下表。
- **本轮状态**　T30 进行中：A/B 离线核心均已复核可接受，接入/真实评测待做。T09 进行中：A 已复核，B 已实现部分复核可接受/help 文档同步完成，真实 Codex/写链路/FCP 未完成。T07 进行中：A 已复核，B macOS/Unix 已复核可接受、Windows 证据不足。T16 进行中：A 已复核，B 文件层已复核（可接受）/真机未验证。T29 进行中：A/B + Project/SpanMap + 应用层/Store 持久化 + 本机 HTTP API 均已复核可接受，Pi/MCP/UI/真实索引待做。T10 进行中：A 已复核可接受，B 待开始。T13 进行中：A/B 均已复核可接受，真实执行/评测/API 待做。T14 进行中：A 已复核可接受，B 待开始。T20 进行中：A/B 已复核可接受，真实三目标重开待验证。T11 进行中：A 已复核可接受。T12 进行中：A 已复核可接受，B 待开始。T26 进行中：A/B 已复核可接受，真实平台/软件验收待做。T04 进行中：A 已复核，B 待开始（真机导入）。T05 进行中：A 已复核，B 待开始（缺真实十分钟素材与宿主用量）。T17 进行中：A 已完成，B 待开始（依赖 T15-A/T03）。T08 已验收。T01/T06/T15 已验收。其余卡片状态未变；已有仓库代码可复用，不要按“待开始”推断功能不存在。
- **T01-A 字段约定**　序列额外含 `channels`（2 为立体声）；`assets[]` 含 `kind`、`duration_frames`、`has_audio`、`description`；`clips[]` 含 `linked_audio`；`overlays[]` 含 `track`（主轨 1、画中画 2）、`muted`、`mode`；`captions[]` 含 `editable`；`audio[]` 含 `gain_db`、`independent`、`role`；数组对象均有全局唯一 `id`，不记录本机绝对路径。详见测试文件顶部说明。
- **基线提示**　准备文档时 HEAD 为 `d925906`，工作区存在未提交内容。更换目录后先确认这些文档和源码都在。旧对话中的计划不授予发布或覆盖文件的权限。

## 怎么挑下一步

1. **开局**　T01-A → 独立复核 → T01-B/C。有素材和目标软件时，分别做 T02、T03、T04。同一阶段做 T05 基线。真实软件验证结果回来前，避免把假设写死进导出器。
2. **无素材也能做**　T05-A、T17-A、T06-A、T29-A、T30-A 和 T11-A 各有独立范围。先处理当前任务可完成的部分。没装 Pr 或剪映时先完成文件级验证，明确记录缺少的环境。
3. **核心路径**　T06-A → T07-A → T08-A。T29-A 可先定请求边界。T09-A 与 T15-A 可分别验证本机读取和快照。上述接口稳定后再合并写入、接缝恢复与真实导出。T26 随每个新增契约补回归。
4. **首个完整演示**　T09、T29、T15、T16 完成所需部分后，用 Codex 独立编辑并交付 FCP 工程。T21-A 验证 Claude Code 接手续改。T10、T11–T14、T30、T25 分别补齐审片、口播、录屏和性能。
5. **交付与发布**　依 T03 的结果选 T17-B 或 T18，按 T02 推进 T19。T20、T23、T24、T27 按目标逐个收证，T28 先准备本地候选。T21-B 和 T22-B 补足其他宿主。外部首发六格、完整十五格、原生 Pr 单列，内置 Pi 另验。

## 任务表

只更新本轮负责的那一行和当前交接。标记可以用“待开始、进行中、待复核、缺环境、已验收”。示例为“A 已复核，B 缺环境”。下一步写具体子任务号、证据路径和缺项。分工写“A 可独立”时，指第一步可以独立实现，后续仍按卡片复核。

| 任务卡 | 分工建议 | 开始条件 | 状态 | 下一步与证据 |
| --- | --- | --- | --- | --- |
| [Vibe Cut · 边看边聊](VIBE_CUT.md) | 桌面端优先 | 真实素材须允许分享给所选模型 | 进行中，Linux 本机回归已做 | [复验步骤](VERIFY.md#vibe-cut-桌面复验)；下一步用真实模型与素材试剪，Mac 检查拖放、回看及 FCP 续剪 |
| [T01 · 可复现的工程交接样片](tasks/T01.md) | A 可独立 | A 无依赖，B/C 需素材 | 已验收 | A 已复核（`handoff_fixture` 12 passed）；B 已复核（`handoff_media` 5 passed + 1 ignored）；C 已复核（`handoff_project` 2 passed + 1 ignored，低风险比较精度问题已加固）；证据 `docs/evidence/T01-{B,C}.md`。无真实软件导入，留给 T02–T04 |
| [T02 · 剪映草稿能否继续创作](tasks/T02.md) | 专业复核 | T01-A 可先做预检，实测用 T01-B/C | 待开始 | — |
| [T03 · Premiere 两条路径的选择](tasks/T03.md) | 专业复核 | T01-A 可先做数据映射，实测用 T01-B/C | 待开始 | — |
| [T04 · 现有 FCPXML 的真实差距](tasks/T04.md) | 专业复核 | T01-C，文件层可先用已有样例 | 进行中 | A 已复核（返工后复验可接受：`scripts/verify_fcpxml.py` 自检 26/26，T01-C 样例 XML/结构/引用/URI/Apple DTD 通过，7 项差异按时间码记录，含 --report 保护/--nonet/marker 上下文/多余 connected/重复 media-rep/URI 硬错误；证据 `docs/evidence/T04-A.md`）；B 待开始（Final Cut Pro 13.0.1 真机导入/保存重开） |
| [T05 · 性能、质量和模型费用基线](tasks/T05.md) | A 可独立 | 无，可独立于 M0 客户端验证 | 进行中 | A 已复核（独立复核可接受；`baseline_record` 8 passed）；B 待开始，需真实十分钟中文素材与宿主用量 |
| [T06 · 抽出首个不依赖 Pi 的应用操作](tasks/T06.md) | 专业复核 | 可先做，先记录现有接口基线 | 已验收 | A 已复核（`inspect_application` 4 passed，取消边界已注明）；B 已复核（`internal_tool_auth` 1 passed，隔离额外 3 项边界通过；`api.rs` 令牌/活动回合逻辑未改）；写工具留待 T07 |
| [T15 · 导出快照和时间换算](tasks/T15.md) | 专业复核 | T01-A，原生核验依赖 T01-C | 已验收 | A 已复核（`export_snapshot` 8 passed）；B 已复核（返工后复验可接受；`export_snapshot_b` 13 passed，含相对 external 拒绝、极端区间/speed 溢出安全、Rate checked、duration_seconds_exact/time_representable、不可对齐帧率 undelivered、零时长 cue、负帧告警、start_time+duration 溢出加固） |
| [T07 · 本机写入协调与恢复](tasks/T07.md) | 专业复核 | T06-A | 进行中 | A 已复核（二次复验可接受；`session_commit` 10 passed，隔离 14 项边界通过；含 pending journal 崩溃恢复、目录级锁、严格账本/journal、live turn 状态保留；残留：跨句柄非版本字段不合并/孤儿 pending/双文件同时丢失/目录 fsync/Windows 未测）；B macOS/Unix 复核主体可接受（5/6/3 + 各1 ignored、lib session 10、隔离 5 项反例 ×3 通过；lease/transport/publish 真实子进程测试）；**T07 整项证据不足**：Windows 分支未编译未实跑且静态缺陷（lease Busy.holder 强锁读取失败、transport 线程 join/超时/accept 错误、publish 无目录锁/属主/nlink、测试 file_mode cfg）需返工；Unix 低风险：accept 错误挂起、RpcError 按字符截断、重复 JSON 键、handler panic、reader panic/只读目录清理残留、自动 recover 误删目标 staging、0400 租约文件；macOS/Unix 复核可接受（小修后 `session_lease` 7+1、`session_publish` 9+1、`session_transport` 3+1 ignored、`session_commit` 10、lib 36 passed；大小写不敏感别名排除、500 错误截断、staging-like 目标保留/panic 清理等通过）；**T07 整项仍证据不足**：Windows 未编译/未实跑（命名管道 ACL/ERROR_NO_DATA/重试/PeekNamedPipe/目录锁/MoveFileExW/sidecar 静态审查）；残留：overwrite=false TOCTOU、只读目录清理失败、sidecar advisory/孤儿 tmp、Windows recover 删除窗口、Store `.lock` 独占 |
| [T08 · 先保存版本，再按需预览](tasks/T08.md) | 专业复核 | T06-A、T07-A | 已验收 | A 已复核（`version_preview_lifecycle` 10 passed）；B 已复核（返工复验可接受；`preview_tasks` 14 passed，含完成期失败/panic 落 Failed、已有目录原子 staging+备份回滚、重试清旧 preview 耗时、Playable 缺文件 retry、staged preview 普通文件校验；隔离 16 项复验通过）；真实异步 worker/默认策略切换单列后续 |
| [T09 · 独立 CLI、MCP 与 Codex 首轮](tasks/T09.md) | 专业复核 | T06-A 可开始只读，完整链路依赖 T07、T08、T29 | 进行中 | A 已复核可接受：`cli_json` 15 passed、`inspect_application` 4、`internal_tool_auth` 1、lib 27、`version_preview_lifecycle`/`preview_tasks`/`session_commit` 10/14/10 passed；复验损坏/ID 不一致/不可读兄弟项目静默、首尾空格 folder/--data 精确绑定、空白 `CUTLINE_DATA` 拒绝、锁冲突单行 JSON、并发 open 一成功一锁、伪造环境无 HTTP；残留：含媒体 `open` 时 `process.rs` 仍可能向 stderr 输出 ffprobe/ffmpeg 诊断、`~//path` 边角、Store `.lock` 独占（跨进程共用待 T09-B/T07）、running turn 恢复副作用；B 部分实现复验可接受：`mcp_stdio` 22 passed、lib 50、隔离协议 46/工具 43/wrapper 8/额外 7 passed；无 id 通知静默/旧版批量/EOF 取消/panic 收口/2MiB·32MiB·8MiB·64 任务限制/默认 stderr task-local 静默/插件 Read+Write 与安装态 CUTLINE_BIN/PATH 指引通过；后续增量（2026-12-26）新增 `project_task` 受限无 Shell 工作流 + 工作区内导入/导出/预览/异步任务 + 多宿主共享 wrapper（`project_task_mcp` 1 passed、`host_integrations` 4 passed、`mcp_stdio` 22 passed），但真实 Codex 模型任务、T01 全流程 FCP 真机交接未做，T09 整项未完成 |
| [T10 · 审片、锁定与局部反馈](tasks/T10.md) | 分步复核 | T08 的状态契约，接缝操作用 T29 | 进行中 | A 已复核可接受：`web/src/{previewState,revisionSummary}.ts`、`Preview.tsx`/`api.ts`/`preview.css`、`web/tests/previewState.test.ts`（31 passed，`npm --prefix web run build` 通过）；四状态/adapter/按 revision_id requestId 竞态/切版本防旧画面/轮询 3s/字幕时间来源摘要/脱敏（引号感知 Authorization/JSON 敏感键/路径/深层 JSON）/码点安全/`?reload=N` 缓存破坏；残留低风险仅启发式非标准输入；无真实浏览器 DOM/worker 实测；T10-B 接缝台/试听/锁定/改字/撤销/外部交替未做 |
| [T29 · 口播 Edit IR 与接缝恢复](tasks/T29.md) | 专业复核 | 可先写纯契约，接入需 T06、T07 | 进行中 | A/B、Project/SpanMap、应用层/Store 持久化与本机 HTTP 接入均已复核可接受；HTTP 已复核可接受：`speech_api` 8 passed（隔离 16 passed）、`speech_application` 18、`speech_edit_ir` 17、`speech_compile` 25、`speech_project_restore` 19、`internal_tool_auth` 1、`cli_json` 15、lib 52、cargo check 通过；三条路由严格 JSON/重复键、201/200 重放、错误状态映射/`$WORKSPACE` 脱敏、中间件、旧 `/edits`/`/internal/tool` 保持；残留低风险：超 2MiB/Path 提取纯文本 413/400、未强制 application/json、500 storage 错误链、注册不取 writer 锁/同步 I/O、脱敏仅 workspace 路径；未接 Pi/MCP/UI/CLI、真实索引/转写、Project 锁模型、临时 Turn 入 turns；T29 整项进行中 |
| [T11 · 中文口播标注集](tasks/T11.md) | 分步复核 | 无，使用有授权的素材 | 进行中 | A 已独立复核可接受：`tests/fixtures/speech/v1/`（schema/manifest `template_only` 0/30/留出 10/防泄漏、空 annotations、问卷预留、4 条匿名合成示例）+ `docs/evidence/T11-A.md` + `tests/speech_annotation.rs`（4 passed；隔离 16 个反例拦截通过；`cargo check --locked --tests` 通过）；残留：README/evidence 对 transcribe.rs 字段命名措辞需微调、隐私扫描未覆盖手机号/中文姓名/非法日历/重复键（T11-B 补强）；无真实授权素材，不能称语料齐；T11-B 待开始 |
| [T12 · 中文对齐与全片覆盖](tasks/T12.md) | 专业复核 | T11-A 可测边界，选型需已标注素材 | 进行中 | **A 已复核可接受**：`src/audio/windows.rs` + `tests/audio_windows.rs`（13 passed，原6+7；lib audio 2/lib 52、隔离 22 反例通过；`audio.rs` 仅 `pub mod windows;`）；601.5s/24 重叠窗/20 停顿/601s 末尾台词；opposite 双侧截短收紧/三窗链/同窗重复与边界冲突；摘要 8/240 必需 7 行含极值 u32::MAX 紧凑回退；Cf/Bidi/ZWJ 校验、无效查询空；非阻塞：ZWJ 复合 emoji 拒绝、理论 100k 极端组合未穷举、clip jitter 保守复核；T12-B 真实转写/强制对齐/模型缓存失效/授权评测/API·agent 未做 |
| [T13 · 中文口播取舍和接缝](tasks/T13.md) | 专业复核 | T12-A、T29-A，评测依赖 T11 | 进行中 | **A 已复核可接受**（`speech_candidates` 29 passed）；**B 纯策略已复核可接受**：`src/speech/rhythm.rs` + `tests/speech_rhythm.rs`（13 passed，原10+3；`speech/mod.rs` 仅追加导出）；Natural/Tight/PreserveOriginal 三策略、余量/round/slack 边界校准、clip 实例隔离变速复用、锁定/保护/演示/接缝二次防护、跨剪点字幕叠画/毫秒锚点 SpanMap 投影、计划输出 `execution_performed=false`；修复 ID 控制字符注入/兜底转义、Tight 理由码、slack=0 文档；残留低风险：U+2028/U+2029/零宽/双向格式未拒/转义、默认 slack=2 在 0.25x 下仍可因网格降 Review（注释需限定）、join left/right_source 未在控制字符检查；未执行真实编辑/音频评测/API/Pi/Store/30 段，T13 整项进行中 |
| [T14 · 自动检查与真人试听](tasks/T14.md) | 专业复核 | T13-A、T08、T29 的接缝记录 | 进行中 | **A 已复核可接受**：`src/review/{mod,seam_report}.rs` + `tests/seam_review.rs`（24 passed，原14+10；lib review 5/lib 52、隔离 10+4 反例通过）；确认版本缺失/保护区影响区间/breath/响度双向矛盾/部分置信度/音频时长窗口覆盖/接缝越界/Cf 清理等已修；非阻塞残留：mapping_complete=false 时仅保护词未纳入保守保护、ZWJ 表情拆分；T14-B 试听/投票/局部恢复/API·UI 未做 |
| [T30 · 录屏检索与 B-roll](tasks/T30.md) | 分步复核 | A 可独立，接入需 T06、T29 | 进行中 | **A 已复核可接受**；**B 离线索引核心已复核可接受**：`src/visual_index/index.rs` + `tests/visual_index_index.rs`（29 passed，原15+新14；`visual_index_offline` 10 passed；lib 52、隔离 24 反例通过）；增量重分析裁剪保留/平铺校验、多标签跨状态合并、完整 Cf/ZWJ 清理、OCR 执行原子校验+语言引擎 key 绑定、缓存/plan 校验、单帧动作降级、full+scope 静态补边界、max_frames 优先级+dropped_roles、provider panic 隔离；残留低风险：不同帧 Other 单帧动作保留、config_key 其余字段 canonical 未全验、skipped_static 区域口径、schema v1；**真实 10 分钟录屏/20 评测/真实 OCR/FFmpeg/inspect_project·view_frames·cover_speech 接入未做，T30 整项进行中** |
| [T15 · 导出快照和时间换算](tasks/T15.md) | 专业复核 | T01-A，原生核验依赖 T01-C | 待开始 | — |
| [T16 · Final Cut Pro 导出](tasks/T16.md) | 专业复核 | T15-A、T04 的文件层证据 | 进行中 | A 已复核；B 文件层复验可接受：`fcpxml_export` 11 passed + 3 ignored、lib 27、`handoff_project` 2 passed + 1 ignored；`<gap>` 修复缺失首段/非零起点时间篡改与同 lane 重叠；畸形速度/极端帧数无 panic；T01 verify exit 3/hard_errors=0/DTD pass/仅 3 marker_missing（m1/m2/m3），gap/变速样例 verify exit 0/DTD pass（gap 子级由独立槽位校验）；残留低风险：畸形 Revision 重叠 clip/超 frames、既有重叠 caption、verify 不解析 gap 子级；**真机 FCP 13.0.1 导入/改字/移动/拉长/重开未验证，整项未验收** |
| [T17 · Premiere XML 和 SRT 交接](tasks/T17.md) | A 可独立 | A 无依赖，B 需 T15-A、T03 路径证据 | 进行中 | A 已完成（`README.md`、`web/src/main.tsx`、`src/render.rs` 文案清理；`npm --prefix web run build` 通过）；B 待开始 |
| [T18 · Premiere 原生工程](tasks/T18.md) | 专业复核 | T03、T15，T17 不达标时优先 | 待开始 | — |
| [T19 · 剪映版本适配与新建草稿](tasks/T19.md) | 专业复核 | T02 已确认可行路径、T15-A | 待开始 | — |
| [T20 · 交付包、重连与故障恢复](tasks/T20.md) | 分步复核 | T15-A 起，按已完成导出器逐个跑 | 进行中 | **A 已复核可接受**；**B 已复核可接受**：`src/export/package.rs` + `tests/delivery_publish.rs`（18 passed +1 ignored；delivery_reconnect 12、lib export 3、既有导出回归 8/13/11/2 通过；包样例 verify exit0/DTD pass）；暂存发布/manifest+exports+media 流式校验/原子 rename/默认拒覆盖/replace BackupGuard panic 回滚/清理失败报告原子更新与 stale 标记/全部事件注入与重试/分目标状态/严格 XML 良构校验均已验证；残留低风险：XML 根外 NBSP、报告 JSON/TXT 部分重写失败无回滚、强杀窗口/临时文件恢复、Windows 静态、FCPXML URI 按原素材路径需手动重映射；**真实 FCP/Premiere/剪映重开未验证，T20 整项进行中** |
| [T21 · Claude Code 与 agy](tasks/T21.md) | 分步复核 | T09 的独立服务，真机验收按 T24 | 进行中 | A 进行中：新增 `integrations/claude-code/` 本地 marketplace + 插件清单 + `.mcp.json` + 共享 wrapper/Skill（`tests/host_integrations.rs` 4 passed 覆盖清单/Skill 同步/wrapper 默认共享数据目录）；真实 Claude Code 干净配置发现、续剪、撤销与交付未验证；agy 未开始 |
| [T22 · WorkBuddy、Qoder 和无 Shell 工作流](tasks/T22.md) | 分步复核 | T09 的请求结构即可先测，安装依赖独立服务 | 进行中 | A 协议/实现主体：MCP 新增受限 `project_task`（open/import/view_frames/transcribe/apply_edit/preview/export/job_status/job_cancel，严格 action 字段、工作区内路径、MCP 图片内容块、异步任务、无任意 Shell/直读工具）；`tests/project_task_mcp.rs` 1 passed（真实 ffmpeg 样片走通导入/看帧/剪辑/预览/异步 FCPXML 导出/SRT/MP4/路径逃逸拒绝/无 Shell 工具）；新增 `integrations/{workbuddy,qoder,opencode,dsh,claude-code}/` 包与共享 Skill/wrapper（`host_integrations` 4 passed）；B 真实 WorkBuddy Connector、Qoder IDE/CLI、OpenCode、DSH 客户端安装/发现/长任务/续接未验证，WorkBuddy 商店 npm launcher 未发布 |
| [T23 · 安装诊断、升级和移除](tasks/T23.md) | 分步复核 | T09 接口可用，分宿主跟进 | 待开始 | — |
| [T24 · 首发 6 格与完整 15 格](tasks/T24.md) | 专业复核 | T01-C、可用的宿主和导出器，按格执行 | 待开始 | — |
| [T25 · 分阶段索引和局部预览](tasks/T25.md) | 专业复核 | T05 有可重放基线，T08 已分离版本与渲染 | 待开始 | — |
| [T26 · 回归检查与故障注入](tasks/T26.md) | 分步复核 | 跟随各项实现，无需等待 M5 | 进行中 | **A 已复核可接受**（`tests/regression_faults.rs` 8 passed、隔离 10 mutation/9 反例通过）；**B 已复核可接受**：`tests/recovery_faults.rs`（6 passed +1 ignored）与 `docs/evidence/T26-B.md`；隔离 7+1 ignored、3 mutation、10 轮并行稳定；相关既有回归全通过；非阻塞残留：父测试 kill 前失败可能留 helper、快照后收集前同长变化不检/缺失快照需重建、AfterBackupMove 无手动恢复时孤儿 backup/staging 与 staging 报告 published=true、证据措辞；**真实 FCP/Premiere/剪映、Windows/Linux 实机与真实异步 worker 未验收，T26 整项进行中** |
| [T27 · 跨平台兼容表](tasks/T27.md) | 分步复核 | T07、T20、T24 按已完成的格收集证据 | 待开始 | — |
| [T28 · 首发交付包与复验说明](tasks/T28.md) | 专业复核 | T23、T24 首发范围、T25–T27 的证据 | 待开始 | — |

## 最近交接记录

每个执行对话追加一条简短记录，较长证据可保存到 `docs/evidence/`。以下仅为格式示意。

```text
日期 / 步骤 / 实际基线
改动文件与行为
实际命令与结果 / 失败反例 / 尚未验证
下一步编号与可直接粘贴的指令
```

### 2026-12-24 / T01-A

- **基线与原有差异**　HEAD `d925906`；工作区原有未提交改动（`src/`、`web/src/`、`extensions/` 等）和未跟踪文件全部保留，本轮未改产品代码。
- **改动文件**　新增 `tests/fixtures/handoff/v1/expected.json`、`tests/handoff_fixture.rs`；更新 `docs/PROGRESS.md`。
- **行为**　固定 1875 帧（75 秒、25 fps、48 kHz 立体声）交接期望：4 段主轨、3 个剪点、跨 875 剪点的 `ov1`、`cap1`/`cap2`、`music1` 与 3 个同步标记；校验器接收 JSON 值，结构或语义错误均返回带字段路径的 `ValidationError`。额外字段说明见 `tests/handoff_fixture.rs` 顶部。
- **验证**　`cargo test --locked --test handoff_fixture -- --nocapture`：12 passed（1 正例 + 11 项反例测试）。正例打印总帧数 1875（最后显示帧 1874）、75 秒、主轨 4、剪点 `[500, 875, 1375]`、`assets=3, clips=4, overlays=1, captions=2, audio=1, markers=3`。反例覆盖主轨错一帧、源越界、无效引用、重复 ID、叠画不再跨剪点、字幕被删、配乐长度改变、同步采样偏移，以及自洽但源区间平移一帧；另验证未知版本、缺字段、类型错误、额外字段和原始答案未被修改。`python3 -m json.tool` 通过。
- **未验证**　只证明参考数据与校验逻辑，尚无剪辑软件导入结果；T01-A 待独立只读复核。
- **下一步**　独立复核 T01-A；随后执行 T01-B（本机有 FFmpeg 9.1）或 T05-A。

### 2026-12-24 / T01-A 独立复核

- **结论**　可接受，无阻塞或一般性问题；未修改仓库文件。
- **验证**　`cargo test --locked --test handoff_fixture -- --nocapture`：12 passed；`python3 -m json.tool` 通过；`expected.json` 无绝对路径。隔离副本 `/private/var/folders/s5/yt18f5qs3n9fb18fv23zh4k00000gn/T/opencode/t01a-review-QAROIr` 追加 10 组实现者未列出的反例（标记源帧、叠画轨号/静音、字幕文字/可编辑、配乐增益、声道数、空/逆序区间、自洽错误时间线），全部返回 `Err` 且命中字段路径，1 passed。
- **下一步**　T01-B。

### 2026-12-24 / T01-B

- **改动文件**　新增 `tests/support/mod.rs`、`tests/support/handoff_media.rs`、`tests/handoff_media.rs`、`docs/evidence/T01-B.md`。未改产品逻辑，未提交媒体。
- **行为**　Rust 测试辅助模块调用本机 FFmpeg/FFprobe 在指定输出目录合成 `A.mov`/`B.mov`（1920×1080、25/1 fps、1500 帧、H.264、48 kHz 立体声 PCM；点阵标签含 A/B 与源帧号，标记源帧整帧闪白一帧；原声在标记源帧有恰好一帧的短音）与 `M.wav`（60 秒原创合成和弦）。仓库无既有授权音乐文件，已在证据中说明以原创合成测试信号替代。
- **验证**　`cargo test --locked --test handoff_media -- --nocapture --test-threads=1`：4 passed，1 ignored（手动导出测试）。探测确认分辨率 1920×1080、解码帧数 1500、25/1 fps、48000 Hz 2 声道、首帧/首采样偏移 0；抽检 A 帧 74/75/76、774/775/776 与 B 帧 1074/1075/1076，仅标记帧闪白且相邻帧不白；解码 PCM 脉冲起点 A 为 144000/1488000、B 为 2064000，恰好覆盖 1920 采样；映射回时间线采样 48000/1920000/3552000 与 T01-A 一致。重复运行复用已有文件不改写/不改 mtime，删除 M 后只补建缺失项；已有非法同名 `B.mov` 时拒绝覆盖并保持哨兵与邻居文件不变。隔离目录手动生成并人工查看联系表通过（`--ignored` 1 passed）。
- **未验证**　尚无任何剪辑软件导入结果（属 T02–T04）；未覆盖 AAC/MP4 转码偏差；无既有授权音乐素材。B 已通过独立复核，见下条。

### 2026-12-24 / T01-B 独立复核与加固

- **结论**　可接受；无阻塞项。复核独立探测 A/B 画面全帧仅 75/775/1075 白屏、PCM 脉冲位置与宽度、M.wav 全片非静音及标签像素还原；隔离目录测试 5 项边界（含空格路径、只读目录、目录/文件冲突、篡改标记）均符合保护要求。
- **低严重度问题与修复**　悬空同名符号链接原先被 `Path::exists()` 当作缺失并被替换；已改用 `symlink_metadata`，任何非普通文件（含悬空/有效符号链接）均拒绝覆盖，并新增 `refuses_dangling_symlink_and_preserves_it` 测试；`cargo test --locked --test handoff_media` 5 passed + 1 ignored。另补齐证据说明：校验器为抽查脚本，不是防任意篡改的全文件哈希。
- **下一步**　T01-C 独立复核。

### 2026-12-24 / T05-A

- **改动文件**　新增 `tests/fixtures/baseline/v1/template.json`、`example.json`、`README.md`、`tests/baseline_record.rs`。未改产品代码。
- **行为**　可重复填写的性能/质量/模型费用基线记录模板与示例；`null` 为未知、`0` 为实测零；缓存读取计入输入、总量按输入+输出；缺宿主用量全部显式未知；样本不足 30 不得填 P95 或宣称达标。
- **验证**　`cargo test --locked --test baseline_record -- --nocapture`：8 passed；覆盖 1200 含缓存 800 + 输出 100 = 1300（拒绝重复相加 2100）、零与未知区分、缺键、非法枚举、样本数 P95 门槛。两个 JSON `python3 -m json.tool` 通过。`handoff_fixture` 12 passed。
- **未验证**　示例为合成数据，无真实宿主/模型/费用测量；T05-B 未开始。A 待独立复核。

### 2026-12-24 / T05-A 独立复核

- **结论**　可接受；未发现阻塞或中高严重度问题。低风险观察：重复 JSON 键被 serde 静默覆盖、文档中脱敏/零宽空格约束未强制、部分 usage 字段可未知与已知并存、样本足够时 P95=0 仍可声明达标（属记录方真实性）。
- **验证**　仓库与隔离副本 `cargo test --locked --test baseline_record -- --nocapture` 均 8 passed；隔离副本额外反例（缓存已知但输入未知、总量 1400、样本 29 填 P95 声明、样本 30 只填达标声明、未知字段、部分 usage、负数/小数类型等）按预期拒绝或按观察通过。
- **下一步**　T05-B（需真实十分钟中文口播素材、宿主与模型用量）。

### 2026-12-24 / T01-C

- **改动文件**　新增 `tests/support/handoff_project.rs`、`tests/handoff_project.rs`、`docs/evidence/T01-C.md`；`tests/support/mod.rs` 注册模块。未改产品代码或导出器，未提交媒体/导出产物。
- **行为**　使用现有公开能力 `agent::import_video_staged`、`audio::import`、`project::plan`、`render::export_fcpxml`、`render::export_srt`，在空输出目录或临时目录建立隔离工作区与固定 v1（1875 帧 / 75 秒），写入 `handoff.fcpxml`、`handoff.srt` 与 `handoff-report.json`；非空输出目录拒绝且不触碰原文件。比较 T01-A 参考表并保留当前差异：`project.sequence.audio_format`、`project.markers`、FCPXML 中 ov1/cap1/cap2/music1 的 offset 偏移（均多加了父片段 `in_frame`）、FCPXML markers、规范化媒体引用映射，共 8 项差异。
- **验证**　`cargo test --locked --test handoff_project -- --nocapture --test-threads=1`：2 passed，1 ignored；手动输出到隔离目录 `--ignored` 1 passed，报告 25 项比较中 17 match / 5 mismatch / 3 unsupported，SRT 与四段主轨 FCPXML 逐帧匹配，差异列表 8 项与文档一致。非空目录保护测试通过。
- **未验证**　未在 Final Cut Pr / 剪映真机打开；无预览 MP4（仅用 `project::plan` 保存版本）；C 待独立复核。

### 2026-12-24 / T01-C 独立复核与比较精度加固

- **结论**　可接受；无阻塞项。独立复核确认项目时间线、媒体、SRT、FCPXML 与报告一致（2 passed + 1 ignored；隔离输出目录保护覆盖文件/悬空链接/只读/非空目录）。低风险建议：嵌套连接片段的相对/绝对帧语义混用、`crosses_cut_875` 未加父偏移、媒体与静音/增益/文本断言偏宽。
- **加固**　`tests/support/handoff_project.rs` 已把 ov1/cap1/cap2/music1 同时报告 `relative_offset_frames` 与 `absolute_timeline_start_frame`（父片段偏移明确），重算跨剪点；解析并校验 ov1 静音块、title 实际文本、音乐 lane=-1 与块内 `-12.0dB`；`media_resources` 同时核对资源逻辑名与媒体文件名；`project.media_files` 要求 A/B/M 三键齐全。`cargo test --locked --test handoff_project`：2 passed + 1 ignored。差异仍为 8 项，预期结果不变。
- **下一步**　T29-A 独立复核。

### 2026-12-24 / T29-A

- **改动文件**　新增 `src/speech/mod.rs`、`src/speech/edit_ir.rs`、`tests/speech_edit_ir.rs`；`src/lib.rs` 仅新增 `pub mod speech;`。未改 `project.rs`/`agent.rs`/API/Pi，未新增依赖，未接入现有手动编辑接口。
- **行为**　实现 `cutline.speech.v1` 严格解析与语义校验，支持 `remove_words`（clip + 首尾词 ID）、`restore_pause`（join + `one_breath`）、`cover_speech`（clip + sentence + shot）；拒绝手算时间/帧/偏移/底层操作字段、未知字段与坏类型、未知快照/项目/版本不匹配、未知或跨实例引用、词序与句归属错误、重复/重叠意图、锁定/保护区以及不可用/已消失/来源不匹配接缝；结构化错误含错误码/字段路径/消息/JSON 上下文，整批原子返回且不修改输入。
- **验证**　`cargo test --locked --test speech_edit_ir`：初始 14 passed；`cargo check --locked` 与 `cargo check --locked --tests` 通过。
- **独立复核与返工**　初检判断需返工，指出 2 个中严重度缺口：快照未做跨类别全局 ID 唯一检查；join 两侧来源为空/纯空白可通过相等比较。已修复：`SnapshotIndex::build` 增加全局 ID 注册并返回 `conflicting_kind`；新增 `validate_join_sources` 拒绝空/空白/首尾空白来源；请求与快照标识符拒绝首尾空白；补充手算字段别名分类。新增 3 项回归测试后 `speech_edit_ir` 17 passed。复验结论：可接受，旧反例均通过，未发现回归；重复 JSON 键与跨类型时间重叠等低风险项留待 T29-B/接入层。
- **未验证**　T29-B 区间编译、SpanMap 投影、持久化/幂等、真实项目与宿主接入；A 已复核，B 待开始。

### 2026-12-24 / T06-A

- **改动文件**　新增 `src/application/mod.rs`、`src/application/inspect.rs`、`tests/inspect_application.rs`；`src/lib.rs` 新增 `pub mod application;`；`src/agent.rs` 将 `InspectProjectRequest`/`inspect_project` 分支改为委托，并保留 `compact_project_digest`/`format_revision_digest`/`project_view` 同名兼容包装。未改存储格式、前端、内部 HTTP 路由或手动编辑接口。
- **行为**　新增显式 `ProjectContext { workspace, project }` 与 `inspect_project` / `inspect_project_value` 只读应用函数，返回摘要 + `CompactText`/`Json` 内容或结构化 `ApplicationError`；旧 `use_tool("inspect_project")` 委托到同一实现，错误文本与旧行为一致。固定空项目、有 v1 项目、缺素材项目、短 ID 紧凑摘要、JSON 视图、`compact+detail=json` 与非法参数行为；直接调用应用函数不需要活动 Pi 回合。
- **验证**　`cargo test --locked --test inspect_application -- --nocapture`：4 passed；逐项断言新旧入口摘要/文本/JSON 一致、项目快照前后不变、缺素材不创建文件；`cargo check --locked` 通过，`cargo test --locked --test speech_edit_ir` 17 passed。
- **独立复核**　可接受，无阻塞项；复核独立补测大型项目截断（30 文件/26 片/14 字幕/17 overlay）、仅 artwork/sound 无 revision、detail 边界、非法参数、空 transcript、只读与令牌边界，均通过。低风险项：同步只读函数取消边界未显式写入交接（已补充 `inspect_project` 文档注释：无取消点、无部分写入）；既有关联比较依赖委托实现、detail 未知值静默回退（保留旧行为）。
- **下一步**　T06-B（已完成待复核）。

### 2026-12-24 / T15-A

- **改动文件**　新增 `src/export/mod.rs`、`src/export/snapshot.rs`、`tests/export_snapshot.rs`；`src/lib.rs` 仅新增 `pub mod export;`。未改现有 `render.rs` 导出器、`project.rs`、`store.rs`、API/Pi/CLI 或其他 T01 文件。
- **行为**　只读导出快照显式绑定指定 revision（`build_export_snapshot` / `build_export_snapshot_for_revision`），不读取 `project.current`；固定项目/版本/actor/parent/focus、精确分数帧率与时长、已用视频/图像/音频素材及 workspace 路径、clips/overlays/captions/mix 的源与时间线区间、质量警告与快照构建警告；排序稳定，可 serde 往返。不外推不精确的毫秒→帧映射，记录 snapshot warning；缺失引用只记警告不伪造素材。
- **验证**　`cargo test --locked --test export_snapshot -- --nocapture`：初始 7 passed；`cargo check --locked --tests` 通过；`cargo test --locked --lib time::tests`、`handoff_fixture` 12 passed。测试用 T01 expected.json 独立比对 25fps 样例，验证版本隔离/只读/未用素材排除/警告透传/30000:1001 毫秒不可整除不伪造。
- **独立复核与加固**　可接受；隔离副本额外 7 项边界测试通过（缺失/错类别引用警告、重复素材/同名不同 ID/向量重排、overlay track/speed/muted、caption 字段与转写来源、跨界 cue 不截断、30000:1001 精确换算、空/零帧/外部路径）。复核低风险项已处理：`ms_to_frames_exact` 对非法帧率（num/den=0）返回 None 并记录序列帧率无效警告；`transcript_asset` 指向不存在素材时记录快照警告；新增回归测试后 `export_snapshot` 8 passed。残留限制：零帧 `last_frame=-1`、external_path 路径随文件存在变化、模型暂无 sample_rate/channels/markers（由 T15-B/T16 处理）。
- **未验证**　T15-B 分数帧率长序列绝对边界映射、非零起始时间、规范化映射、缺失资产状态与路径收集未实现；现有导出器尚未切到快照。B 待开始。

### 2026-12-24 / T04-A

- **改动文件**　新增 `scripts/verify_fcpxml.py`、`docs/evidence/T04-A.md`。未改 product 代码、导出器、T01 文件/测试或依赖；未复制 Apple DTD 到仓库；未提交样例/媒体。
- **行为**　独立只读校验 FCPXML 1.10：XML 语法、资源 ID/ref/format/lane、层级/主轨与连接锚点、本地 `file://` URI 编码/存在性、T01 expected 时间线对比、Apple FCPXMLv1_10 DTD（`xmllint --dtdvalid`，自动探测本机 Final Cut Pro 路径，支持 `--dtd`/`FCPXML_DTD`；缺 DTD 硬错误）；输出 JSON 报告与 `--self-test`。退出码 0 全过 / 1 硬错误 / 2 配置 / 3 文件层通过但有参考差异。
- **验证**　`python3 scripts/verify_fcpxml.py --self-test`：13/13；T01-C 样例：XML/结构/引用/URI/DTD 全通过（exit 0 with `--no-expected`；默认对照 7 项差异 exit 3）。7 项差异按期望时间码：m1 缺失、cap1 +50 帧、music1 +50 帧、ov1 +100 帧且推断不再跨 875、cap2 +100 帧、m2/m3 缺失。隔离反例覆盖语法错误、坏 ref、缺 text-style-def、坏时间、重复 ID、缺失/远程 URI、缺失 DTD、中文/空格/%/# URI 编码，均按预期失败并保留首个错误。
- **未验证**　未在 Final Cut Pro 13.0.1 真机导入/编辑/保存重开（T04-B）；未验证第 875 帧叠画/字幕、三个同步点、中文路径与独立声音；未在缺 xmllint 主机测试；DTD 与 XML 通过不替代原生验收。
- **独立复核与返工**　初检需返工（`--report` 可经大小写别名/硬链接覆盖输入、`xmllint` 未禁网、marker 上下文/多余 connected/重复 media-rep/URI 编码/自检漏报/`FILE://LOCALHOST` 误报）。返工后：realpath+samefile+原子写+写后哈希复核；拒绝外部 SYSTEM/PUBLIC DOCTYPE 与外部 ENTITY，`xmllint --nonet`；marker 按父片段/asset/时间线/源帧/sample/value 校验；遍历所有 connected overlay/audio 报 unexpected；重复 media-rep 与未编码空格/非 ASCII URI 升硬错误；自检真实断言 26/26；仓库外缺 expected exit 2。复验可接受，隔离反例（含本地 HTTP 0 请求、marker 错上下文/value、extra connected、重复 media-rep、未编码 URI 等）均按新语义处理，样例哈希未变。B 待真机导入。

### 2026-12-24 / T07-A

- **改动文件**　新增 `src/session/mod.rs`、`tests/session_commit.rs`；`src/lib.rs` 新增 `pub mod session;`。未改 `store.rs`/`api.rs`/Pi 入口，不新增依赖。
- **行为**　新增与传输无关的 `commit_revision(workspace, CommitRequest, build)`：在 workspace writer 锁内读取/写入 `commits.json` 去重账本；基于 `request_id` + canonical content（对象键排序）+ `expected_parent` 幂等，同号同内容重试返回原结果且不调用 planner，同号异内容/异父版本返回 `request_conflict`；父版本不等于当前版本返回 `parent_conflict` 且不运行 planner；只允许同一父版本一次成功；账本持久化并支持重新打开 Store/Workspace 后重启去重；corrupt ledger 返回 `corrupt_ledger` 不静默重置；writer 忙返回 `writer_busy`；结构化 `CommitError::code()`。
- **验证**　`cargo test --locked --test session_commit -- --nocapture`：初始 5 passed；升级后 9 passed；`cargo check --locked` 通过。
- **独立复核与返工**　初检需返工：`project.json` 与 `commits.json` 非原子（写失败/崩溃后重试不 replay）；两个 Workspace 句柄可并发同父提交并丢数据；账本缺字段/额外字段/悬空链接/ghost 记录处理过宽；重复/跳号 revision number 未拒。第一次返工引入 `commit-journal/<fnv128>.json` 每请求持久 journal（pending 先写、项目提交后 committed/索引 best-effort，重启/删索引时对账恢复并 promote）、目录级进程内 async 锁 + 从磁盘最新 `project.json` 校验父版本、严格账本/journal 校验与 ghost 检测、revision id/number 唯一连续校验。复验指出版本合并时 `*project = latest` 会丢失活跃回合实时 reply/usage/step 内存状态；已修复为只合并磁盘权威 `revisions`/`current` 并保留 in-memory live turn 字段，新增 `live_turn_state_survives_commit` 回归测试，同时补 journal 条目 symlink 分类与账本 request_id 合法性校验；`session_commit` 10 passed。二次复验结论：可接受；隔离 14 项边界测试全部通过（index/journal 写失败恢复、双句柄串行/相同请求 replay、live turn 状态保留、严格损坏/symlink/request_id、planner 编号规则等）。
- **残留低风险**　跨句柄仅合并版本字段，非版本 turns 等状态在极端双句柄并存下可能被陈旧句柄覆盖；陈旧句柄只读 snapshot 仍为旧内存版本；孤儿 pending journal 无清理；索引与 journal 同时被删除无法恢复映射；写文件后未 fsync 父目录；content 规范形式仅在正常路径保证；DIR_LOCKS 不回收；仅 macOS 运行，Windows 未测。
- **未验证**　T07-B 的 Unix 域套接字/Windows 命名管道/工作区租约/产物发布与跨进程恢复未实现；未接入现有 Store::publish/API 写路径；B 待开始。

### 2026-12-24 / T16-A

- **改动文件**　`src/render.rs`（重写 `export_fcpxml` 资源收集/源 format/同媒体去重/`file_uri` 百分号编码/XML 转义分离，新增 URI 单元测试）；新增 `tests/fcpxml_export.rs`（2 集成测试 + 1 ignored 手动样例）。未改 `scripts/verify_fcpxml.py`、T01 文件、project/store/api/time/export、文档、其他会话文件；未新增依赖。
- **行为**　`file_uri` 仅保留 RFC3986 unreserved 与 `/`，对 UTF-8 中文、空格、`%`、`#`、`?`、`&`、引号/尖括号等百分号编码，并区分后续 XML 属性转义（不双重错误）；Windows 盘符/UNC 由单测覆盖。只输出被时间线引用的 asset/artwork/sound，复用同物理媒体资源/format；序列用独立 `r1` 格式，每个视频/图片 asset 有独立源 format，纯音频省略 format；无字幕不输出未使用 `r_title`；保留主轨/连接片段/字幕/SRT 既有行为（锚点/marker 仍属 T16-B）。
- **验证**　`cargo test --locked --test fcpxml_export -- --nocapture`：2 passed + 1 ignored；`cargo test --locked --lib`：11 passed；`cargo check --locked --tests` 通过；`handoff_fixture` 12 passed、`handoff_project` 2 passed + 1 ignored（既有差异集合不变）、`version_preview_lifecycle` 8 passed；`verify_fcpxml.py --self-test` 26/26；中文/空格/%/#/?/& 特殊字符临时样例 `--no-expected --dtd Apple FCPXMLv1_10.dtd` exit 0、hard_errors=0、resources=9（format4/effect1/asset4）、refs 11/11。
- **未验证**　T16-B 连接画面/字幕/配乐锚点偏移、跨剪点连接、marker 输出；未在真实 Final Cut Pro 导入/改动/重开；未在 Windows 实机运行。
- **独立复核与返工**　初检需返工：Windows `\\?\C:\...`/`\\?\UNC\...` 生成坏 URI；POSIX 合法反斜杠文件名被当分隔符；单一 URI 去重跨视频/图片/音频误合并；XML 属性换行/制表被规范化；源 format 帧率仍取序列帧率（模型无源帧率，属限制说明）。返工修复：PathFlavor 区分平台语义、正确折叠扩展前缀/盘符相对路径、POSIX `\` 编码 `%5C` 且 `a:b.mov` 不当盘符；asset/artwork/sound 分表去重保留跨类别独立资源；xml_escape 输出 `&#10;`/`&#9;`/`&#13;`；`fcpxml_export` 3 passed + 1 ignored、lib 13 passed、特殊样例（真实 POSIX 反斜杠文件）`verify_fcpxml --no-expected --dtd` exit 0 无 local_path_missing/重复/悬空资源。复验可接受，隔离 6 项反例与双语义单测通过；残留限制：源 format frameDuration 仍继承序列帧率、跨类别同路径重复 media-rep 与 verify 工具规则冲突（仅边界）、稀有 Windows device namespace/根相对 UNC、XML 其他非法控制字符、缺失首片段跳过配乐/空时间线 T01 假设；B 待开始。

### 2026-12-24 / T08-B

- **改动文件**　新增 `src/preview_tasks.rs`、`tests/preview_tasks.rs`；`src/lib.rs` 新增 `pub mod preview_tasks;`；`src/project.rs` 新增可选持久化 `preview_tasks`/`timings` 及 `set_commit_elapsed_ms`/`set_preview_elapsed_ms`；`src/store.rs` 创建项目初始化新字段，`save_revision_only`/`publish` 用 Instant 实测提交耗时。未改 `render.rs`/`agent.rs`/`api.rs`/Pi/前端/依赖。
- **行为**　`PreviewTaskCoordinator` 显式绑定 `revision_id` 与任务 `task_id`/`generation`：submit(Pending)/start(Generating)/fail(Failed+结构化 error)/complete(Playable，安装 staged 文件)/retry(仅失败任务，代次递增不新增版本)；旧代次/过期任务结果返回 Stale 不改文件/current/状态；`run_task` 支持注入 fake generator，过期任务不调用生成器；`TaskClock` 可注入；`RevisionTiming { commit_elapsed_ms, preview_elapsed_ms }` 独立实测并持久化，旧项目缺字段兼容；v1 预览晚于 v2 完成不改 v2/current，v2 仍可下载；默认同步渲染/Pi 未切换。
- **验证**　`cargo test --locked --test preview_tasks --test version_preview_lifecycle`：7 + 10 passed；`cargo check --locked --tests` 通过；lib 13、inspect_application 4、internal_tool_auth 1、session_commit 10、export_snapshot 8、export_snapshot_b 13、fcpxml_export 3 + 1 ignored 通过。测试覆盖版本绑定、失败保留/重启、重试代次拒绝旧结果、v1 晚于 v2 不覆盖/下载、旧项目无新字段、fake generator 零 FFmpeg、脚本时钟独立计时、手动激活共存。
- **独立复核与返工**　初检需返工：`complete`/`run_task` 完成期失败（staged 缺 preview.mp4、安装 I/O 失败、generator panic）停留 Generating 无法 retry/submit；已有目录多文件 persist 中途失败部分覆盖旧文件且不回滚；重试/Pending 失败残留旧 preview_elapsed_ms；Playable 缺文件 preview_status=Failed 但 retry 拒绝。已修复：完成期失败/panic 经 apply_failure 落 Failed（结构化 error、finished_at_ms、preview_elapsed_ms）且过期 handle 错误不改新任务；已有目录改为锁外完整 staging 临时目录 + 锁内 rename 交换/备份回滚，失败旧 preview/poster/transcript/无关文件保持不变；enqueue/retry 清空旧 preview_elapsed_ms 保留 commit_elapsed_ms，Pending 失败耗时 None；Playable 但 preview.mp4 缺失允许 retry/submit 新代次恢复。新增 7 项回归测试，`preview_tasks` 14 passed、`version_preview_lifecycle` 10 passed。
- **未验证**　未接真实异步 FFmpeg runner/worker 或 HTTP/CLI/Pi 任务接口，未切默认策略，未做旧项目升级备份；进程崩溃在目录交换与 project.json 落盘之间的恢复未实现；Windows rename 语义未实测。
- **复验与加固**　返工复验可接受：`preview_tasks` 14 passed、`version_preview_lifecycle` 10 passed、隔离 16 项反例通过（含缺产物、安装冲突回滚、多文件成功保留无关文件、generator panic、过期 handle、并发完成/失败、耗时清理、缺失 Playable 重试、零/反向时钟、旧项目兼容）；零 FFmpeg 路径实跑日志 0 字节。复核指出低风险 staged `preview.mp4` 为符号链接会标 Playable 但未安装，已补 `symlink_metadata` 要求普通文件并重跑 14+10 项通过。残留：目录交换与 project.json 落盘间进程崩溃恢复未实现、极端双失败备份目录恢复结果忽略、同步复制可移入 spawn_blocking、Windows rename/真实 worker 未测。B 已复核。

### 2026-12-24 / T08-A

- **改动文件**　`src/project.rs` 新增 `PreviewState`（Saved/Pending/Generating/Playable/Failed）、`PreviewError`、`PreviewStatus`、`Project.previews` 与状态方法；`src/store.rs` 新增 `preview_status`/`set_preview_status`/`set_preview_state`/`mark_preview_failed`/`save_revision_only`，`publish` 记录 Playable；`src/api.rs` 新增 `GET /versions/{version}/preview`，无 preview.mp4 的 video/poster/timeline 返回明确 404，固定版本 SRT 仍按 revision_id；新增 `tests/version_preview_lifecycle.rs`。未改 `web/src/Preview.tsx`、Pi 工具结果、默认异步策略、`render.rs`。
- **行为**　无 MP4 版本可通过 `save_revision_only` 原子保存 current/revisions/turns/previews，重启可读，可撤销/切换 current；预览失败记录结构化错误且不丢版本；`Playable` 需存在 preview.mp4，旧项目缺 `previews` 字段时按既有 preview.mp4 兼容为 Playable/否则 Saved；缺失文件报 `preview_missing`；固定 revision SRT 在 current 为其他版本且目标无 MP4 时仍正确导出中文。
- **验证**　`cargo test --locked --test version_preview_lifecycle -- --nocapture`：初始 8 passed；返工加固后 10 passed；`cargo check --locked --tests` 通过；代理报告 `cargo test --locked` 全量通过（含 lib 8、baseline 8、export_snapshot 8、export_snapshot_b 7、handoff_fixture 12、handoff_media 5 + 1 ignored、handoff_project 2 + 1 ignored、inspect_application 4、internal_tool_auth 1、session_commit 10、speech_edit_ir 17、version_preview_lifecycle 8）。无 MP4 路径不调用 FFmpeg/不编码。
- **独立复核与返工**　初检需返工：`save_revision_only`/`publish` 未拒重复 revision id/number/跳号（重复 id 会覆盖预览状态）；预览状态与旧文件/媒体接口不一致（非 Playable 状态仍返回旧文件、无文件可写 Playable）。已修复：新增 `Project::validate_new_revision` 并在两条写入路径修改/rename 前校验；`Workspace::set_preview_status/state` 对 Playable 要求 preview.mp4 存在；`preview_status`/`set_preview_status` 规范化 error；API movie/poster/timeline 按解析后的 `is_playable` + 文件存在返回，旧项目无记录仍按文件兼容、显式非 Playable 记录权威；测试补重复 id/number/跳号、状态权威/旧文件不可用/Playable 缺文件/恢复等。复验可接受：`version_preview_lifecycle` 10 passed，隔离 8 项反例全部通过，原 8 项测试保留无放宽；残留低风险（TOCTOU 文件检查、publish 未校验暂存 preview 文件、纯 Project 层可写 Playable、GET project 原始 previews map 未规范化）留待 T08-B/后续。
- **未验证**　T08-B 异步预览任务与版本绑定、失败重试、v1 预览晚于 v2 返回不覆盖、提交与预览耗时分别记录未实现；前端未加状态文案；`save_revision_only` 暂无产品入口调用。A 已复核，B 待开始。

### 2026-12-24 / T15-B

- **改动文件**　扩展 `src/export/snapshot.rs`、`src/export/mod.rs`；新增 `tests/export_snapshot_b.rs`。未改 `render.rs`/`project.rs`/`store.rs`/`time.rs`，未改原有 `tests/export_snapshot.rs`，未新增依赖。
- **行为**　`SnapshotSequence` 新增 `start_time_ticks`（默认 0）及纯整数 ticks/秒绝对边界映射（`frame_ticks`/`absolute_frame_ticks`/`absolute_ticks_to_frame` 等），新增 `SnapshotOptions` 与 `build_export_snapshot_at`/`_with_options` 等入口；30000/1001 长序列按绝对边界精确换算无累计漂移。`SnapshotMaterial` 增加 `original_path`/`normalized_path`/`resolved_path`/`source_status`/`missing`/`missing_reason`/`delivery`；外部源缺失不回退规范化副本或低清代理，对象标 `undelivered`。新增 `SnapshotPathCollection`、`collect_material_paths`、`collect_missing_materials`。新增 `SnapshotDeliveryStatus`（`editable`/`external`/`partial_render`/`undelivered`）与 `SnapshotObjectDelivery` 并挂到 clip/overlay/caption/cue/material；标准对象可编、高亮字幕 external、变速/转场/透明度淡化等 partial_render、缺失/越界/无法整帧换算 undelivered。跨序列末尾/超源时长 cue 保留原精确区间并告警，不截断。
- **验证**　`cargo test --locked --test export_snapshot`：8 passed（未改）；`cargo test --locked --test export_snapshot_b`：7 passed；`cargo check --locked --tests` 通过。测试覆盖 T01 25fps、30000/1001 30000/30030 帧、非零起始 1h03m、规范化映射/缺失代理不回退、路径收集、状态分类、越界不截断、版本隔离与 serde 往返。
- **独立复核与返工**　初检需返工：相对 external_path 按 CWD 解析；极端区间/speed=0 在状态判定前溢出 panic；Rate::ticks i128 乘法溢出且 duration_seconds 超 i64 时静默伪造；非法/不可对齐帧率对象仍 editable；零时长 cue 误报越界；负 frames 无告警。已修复：相对 external_path 直接判 MissingExternal（relative_path）并告警、不读 CWD；snapshot 内 clip/overlay 源长度/时长/timeline/overlay 源改 checked/i128 + 速度有效性校验，非法 speed/极端区间不 panic 且 undelivered；`Rate::ticks/whole_frames` 改 checked_mul；新增 `duration_seconds_exact`/`time_representable`（serde 默认 false 兼容旧形状），不可精确表示用 0/0 哨兵 + 告警不 clamp；num/den=0 与 23/1 不可对齐帧率告警且对象不可交付；零时长 cue 原因改为时长为 0；负 frames 告警并保留零帧约定。复验可接受，新增测试后 `export_snapshot_b` 12 passed；随后主会话补 `start_time_ticks + duration_ticks` 溢出纳入 `time_representable`/告警并加回归测试，现 13 passed。
- **残留低风险**　零帧 `last_frame=-1`、external_path 路径随文件存在变化（但相对路径已拒绝）、模型暂无 sample_rate/channels/markers、旧形状 JSON 新布尔字段默认 false 偏保守；由后续导出器/T16/T17/T19 处理。
- **未验证**　现有 `render.rs` 导出器未迁移到快照（T16/T17/T19）；未做真实软件导入。B 已复核。

### 2026-12-24 / T06-B

- **改动文件**　新增 `tests/internal_tool_auth.rs`；`src/application/inspect.rs` 补充同步只读/不可取消边界说明。
- **行为**　测试在无活动 Pi 回合时直接调用 `inspect_project` 应用函数成功且不创建版本/不改会话令牌；通过 `api::routes` + `tower::ServiceExt` 验证旧 `/internal/tool`：缺令牌、伪造令牌、有效令牌但无活动回合/回合结束后均返回 403，只有运行中 Pi 回合 + 真实会话令牌返回 200 且只读、不产生新版本。未修改 `api.rs` 令牌校验或活动回合逻辑，其他工具未迁移，写操作仍待 T07。
- **验证**　`cargo test --locked --test internal_tool_auth -- --nocapture`：1 passed；`cargo test --locked --test inspect_application`：4 passed。
- **独立复核**　可接受；隔离副本额外 3 项测试通过（运行中手动 `model=None` 回合不授权令牌；取消/停止后 HTTP 返回 `操作已中止` 200、finish 后 403；非法参数/未知工具、Host/Origin/client 中间件、8 并发只读不改 project.json）。确认 `src/api.rs` 校验与 HEAD 一致，未新增依赖，其他工具未迁移。
- **未验证**　其他读写工具的应用层迁移、真实服务 S 级端到端与取消状态机优化留待后续。

### 2026-12-24 / T17-A

- **改动文件**　`README.md`、`web/src/main.tsx`、`src/render.rs`（各一处最小文案/注释修改，保留原有未提交改动与下载路由）。
- **行为**　移除 Premiere 直接使用现代 FCPXML 的错误表述；仅描述实际交付的 FCPXML 1.10 导出，不宣称 XML/XMEML 交接包或原生 `.prproj` 已上线。
- **验证**　`npm --prefix web run build` 通过；源码与构建产物搜索无 Premiere 直读 FCPXML 文案；`git diff --check` 通过。主会话核对了三处差异。
- **未验证**　未在 Premiere/Final Cut/Resolve 真机导入（不属 A）；T17-B/T18 未开始。

### 2026-12-24 / T30-A（已复核）

- **改动文件**　新增 `src/visual_index.rs`、`tests/visual_index_offline.rs`；`src/lib.rs` 仅追加 `pub mod visual_index;`。未改 `extensions/cutline.ts`、Pi 常驻四工具、`media.rs`/`workspace_sync.rs`/其他模块，未新增依赖。
- **行为**　显式 `VisualIndexSnapshot`（snapshot_id、shots、frame rate、可选 asset/revision）与 `VisualShot`/`OcrObservation` 固定离线数据；OCR 仅作数据（ActionText/Button/SingleFrameTitle/Other、区域、可见区间、置信度、keyframe、repeated、source）。`search_visual_index`/`_with_limit`/`_with_options` 只接受同一镜头内按时间严格递增覆盖全部查询步骤的 ActionText/Button 证据；单帧标题、重复按钮/重复标签、逆序、跨镜头分散、空/空白/纯标点/无匹配均返回空；默认/硬上限 3 候选；评分包含完整动作、顺序、时间覆盖（每观察封面 60 帧）、置信度与画面稳定性，确定性排序（分数→起始→结束→shot_id），返回紧凑可序列化候选/证据/理由，不返回整片 OCR。
- **验证**　`cargo test --locked --test visual_index_offline -- --nocapture`：10 passed；`cargo check --locked --tests` 通过；`export_snapshot` 8 passed。测试覆盖完整动作首选、逆序、重复按钮/单帧标题、边界区间、空/无关查询、规范化（空白/标点/全角/重复词/中英）、默认上限 3/较小 limit/0、同分稳定排序、分数因子、紧凑序列化与大跨度不扫描帧。
- **独立复核**　可接受；隔离 9 项反例通过（Other 不命中、同镜头重复标签、同 start 非严格递增、闭开边界/负倒置区间、单步/跨镜头、置信度越界、非法 rate/frame、不支持 schema、重复 shot_id、同分稳定/上限/超长查询、大跨度不溢出、输出不泄漏）。
- **残留低风险**　关键词 contains 会命中“不打开设置”等否定文本；查询“导出，选择导出”折叠为单步；重复 shot_id 未拒绝/去重；越界 region/confidence 原样透传（评分截断）；无空白混合标点/全角句点不作分隔符。留待 T30-B 索引构建/评测处理。
- **未验证**　真实 OCR/FFmpeg/录屏索引、T30-B 后台变化索引/按需 OCR 与 inspect_project/view_frames/cover_speech 接入、20 条真实录屏评测与用量统计。

### 2026-12-25 / T29-B（待复核）

- **改动文件**　新增 `src/speech/compile.rs`、`tests/speech_compile.rs`；修改 `src/speech/mod.rs`（导出编译模块并注明接入前编译/记录层）；`src/speech/edit_ir.rs` 仅在 `SpeechEditErrorCode` 追加编译层错误码（保留 T29-A 契约与错误路径）。未改 `tests/speech_edit_ir.rs`、Project/Store/API/agent/Pi/前端、其他会话文件；无新增依赖。
- **行为**　显式 `SpeechTimingSnapshot`/`SpeechClipTiming`/`SpeechJoinTiming`/`SpeechShotTiming` 提供时序，不从 Project 隐式抓取；`remove_words` 编译为 `project::Operation::RemoveRanges`（父时间线绝对坐标）并输出 `CompiledRemoveWords`/`SpeechSeamRecord`/`SpeechTimelineProjection`；不能精确往返的边界返回 `non_integral_frame`；`cover_speech` 编译 `CompiledCoverSpeech` 可转 `OverlayOp::Add` 并按同批操作投影；`restore_pause` 输出 `SpeechJoinRecord`（左右来源、可恢复与恢复源范围、映射、父版本、新接缝）与纯时间线投影；`SpeechCompileLedger` 内存幂等（同号同内容重放、同号异内容 `request_id_conflict`、失败批次零写入）。
- **模型缺口**　现有 `project::Operation` 无按源区间恢复/插入操作，`plan_base` 无法应用恢复；含恢复记录时 `CompiledSpeechPlan::to_project_edit()` 明确返回 `unsupported_compile`，不静默丢弃；后续需补恢复操作/SpanMap 投影/持久化与接入 Project/Store/API/Pi。
- **验证**　`cargo test --locked --test speech_edit_ir --test speech_compile -- --nocapture`：17 + 13 passed；`cargo test --locked --lib speech::` 通过；`cargo check --locked --tests` 通过。覆盖 T01 c4 删词、重复句按实例、2.0/1.5 变速与不可整除拒绝、无余量/无效速度、过期快照/版本/项目不一致、锁定/保护区整批拒绝、cover 编译/缺镜头、restore 可恢复范围与恢复不重剪其他片段、幂等/同号异内容、无效批次原子性、`Edit`/`OverlayOp` 映射。
- **未验证**　未接入 `Project::plan_base`/`SpanMap`/Store 持久化/API/agent/Pi 写入；未验证真实项目提交后的渲染/导出；ledger 仅内存态；真实资产存在性/总帧数/帧率与取整策略待接入验证。B 待独立复核。

### 2026-12-25 / T16-B 独立复核（需返工）

- **结论**　文件层需小幅返工（主路径可接受）；整项 T16 证据不足（真实 FCP 未验证）。
- **已验证**　`cargo test --locked --test fcpxml_export --test handoff_project -- --nocapture --test-threads=1`：7 + 2 passed（2/1 ignored）；T01 手动导出 `verify_fcpxml` exit 3、hard_errors=0、DTD PASS、仅 3 个 marker_missing；ov1 相对 c2 300f（绝对 800、跨 875 保留 150f）、cap1 100f、cap2 350f、music1 10000ms/250f(-1 lane/-12dB)，文本/SRT 一致；T04-A 7 项差异 4 项锚点已修复、3 marker 仍缺。变速 1.25x/2x/0.25x/4x/取整/NTSC 精确 timeMap 与 DTD 子元素顺序通过；T16-A URI/去重/format 保留；T01-C `extract_title_text` 与差异断言修正未放宽验收（保留 4 项真实差异）。
- **返工项（中）**　缺失首段/非零起点回退把首段前 overlay/caption/cue 夹到首片段起点（如首段缺失 [0,100)、次段 [100,200) 时 caption [20,40) 绝对时间变成 100；music 从 1s 变 4s），并导致同 lane 2 两条 title 重叠，`verify_fcpxml` hard error `connected lane collision`。需用 `<gap>` 占位并锚定到 gap 保留绝对时间（或等价无冲突方案），补独立校验回归。
- **低风险/既有**　`dur` 乘法在极端帧数/30000:1001 debug 溢出 panic；畸形 speed=0/负/NaN 或负 in_frame 产生巨大 duration/错误方向 timeMap/退化无 timeMap；空 timeline/全缺资产输出空 spine（校验器硬错误）、零时长输出 duration=0（正常 plan 校验路径不触发）。返工中一并加固/记录。
- **返工与复验**　已完成 gap 方案并复验可接受：`build_spine_slots` 生成有效 clip slot + 前置/缺失 clip/片段间/尾部 gap；overlay/caption/cue 按绝对时间命中 slot，不再 clamp 首片段；gap 子级输出 lane/样式/文本/增益/timeMap/资源引用，资源收集跟随 slot；空/畸形输入不 panic（畸形速度/无效区间/负 in_frame 跳过并保留 gap；空/全缺失输出空白 spine；零时长 caption/overlay 跳过、cue 保留）；`frames_time`/timeMap checked i128。独立复验收敛：`fcpxml_export` 11 passed + 3 ignored、lib 27 passed、`verify_fcpxml --self-test` 26/26；T01 手动 verify exit 3、hard_errors=0、DTD PASS、仅 3 marker_missing，ov1/cap1/cap2/music1 锚点/跨剪点/lane/文本/SRT 全 PASS；缺失首段/非零起点/缺失中间/尾部 4 个 gap 样例与变速样例 verify `--no-expected --dtd` exit 0、hard_errors=0、DTD PASS、仅预期 warnings（spine 含 gap、clip 数非 4）；独立脚本核验 gap 子级槽位连续/不重叠、cue lane 全局唯一、title style 本地有效、无悬空/未使用资源；额外边界：gap 内多条 caption/overlay/2x 变速与跨剪点、cue 边界/u32::MAX、连续缺失合并、乱序 clip、负 start clip、speed 0.25/4.0 边界与 0.2499/4.0001 拒绝、全缺失空白、NTSC 极端帧/溢出、重叠注入。低风险残留：畸形 Revision 主轨重叠与超 frames 原样输出、既有重叠 caption 原样输出、verify_fcpxml 不解析 gap 子级（独立校验覆盖但不改脚本）。
- **未验证**　真实 Final Cut Pro 13.0.1 导入、改字、移动叠画、拉长/修剪、重开；跨剪点连接真机行为、分数 retimed start/非整帧 offset 吸附、原生字幕轨/SRT 交付、媒体在线验证。文件层返工中。

### 2026-12-25 / T29-B 独立复核（需返工）

- **结论**　需返工；核心编译/投影/接缝记录/内存幂等主体成立（`speech_compile` 13 passed、`speech_edit_ir` 17 passed、lib speech 2 passed、`cargo check --locked --tests` 通过），但隔离 14 项反例确认缺陷。
- **问题**　(高) 恢复源区间到 `i64::MAX` 在 `compile.rs:2353` 溢出 panic；(中) 同一 clip 相邻两个 `remove_words` 合并后删空 10 帧时间线仍 `to_project_edit` Ok 而 `project::plan` 拒绝；(中) restore 1.1x 11 帧因 1e-9 容差误报 `NonIntegralFrame`；(中) join timing 未与相邻 clip 接缝/左右 `source_id`/source_out|in 边界校验，可恢复从未删除的源段；(中) `project_ms` 未保留 audio/mix 帧内余数（30000/1001、1000ms 插 30 帧得 1969 应 2001），高值 `as u32` 回绕；(中/低) cover track 33 编译通过而 project 拒绝，MAX_CLIPS/MAX_OVERLAYS/MAX_SECONDS 与 timing.rate 极值未在编译层校验；(低) 账本指纹对 edits 顺序敏感、无界需记录；`Rate` 嵌套未知字段仍忽略。
- **已验证正例**　重复句只删指定 clip 实例、remove→RemoveRanges 与 cover→OverlayOp 可被 `project::plan` 接受（有效请求）、速度 0.5/1.5/2 与边界拒绝、过期快照/锁定拒绝、restore 记录/投影/边界/删除+恢复组合、同号重放/异内容冲突/失败零写入、克隆隔离与 Send/Sync。
- **未验证**　Project/Store/API/Pi 接入、持久化幂等、真实渲染导出。返工中。

### 2026-12-25 / T09-A（实现完成，待独立复核）

- **改动文件**　新增 `src/application/locate.rs`、`tests/cli_json.rs`；改 `src/application/mod.rs`（仅加 `pub mod locate;`）、`src/cli.rs`（新增独立 CLI 子命令并保留旧 Pi shell helper）。未改 main/store/api/agent/project/lib，未新增依赖。
- **行为**　`cutline project open|locate <folder> [--data <dir>]` 与 `cutline inspect <folder> [--data <dir>] [--compact] [--detail json] [--project <uuid>]`。成功 stdout 单行 JSON（`ok/command/project/data_dir`，open 含 `created`，inspect 含 `summary/content`），stderr 空；失败 stdout 空、stderr 单行 `{"ok":false,"error":{"code","message"}}`，退出码 0/2 参数或目录未授权/3 not_found 或 mismatch/1 store locked 等。显式 folder 经 expand+canonical+validate，拒绝文件/根/不存在/数据目录及其子目录（含 symlink）；`--data` > 非空 `CUTLINE_DATA` > `./data`；locate/inspect 未知数据目录不创建；open 复用 Store/find/create + sync_workspace_locked 空目录建空项目且幂等；不依赖 CUTLINE_URL/TOKEN/PROJECT_ID，不启动 HTTP/Pi；旧内部校验与 helper 保留。
- **验证**　`cargo test --locked --test cli_json -- --nocapture`：12 passed；`inspect_application` 4、`internal_tool_auth` 1、`lib` 16 passed；`cargo check --locked --tests`、`cargo build --locked` 通过。覆盖 locate 未绑定/空项目 open 幂等/inspect 默认与 compact/detail/已有 v1 项目/目录未授权（data 自身/子目录/symlink/相对/根/文件/不存在）/参数错误/Store 锁冲突/伪造会话环境无 HTTP/旧 help 与工具缺环境报错。
- **限制/未验证**　Store `.lock` 独占导致不能与运行中桌面服务并发共用（T07-B/T09-B 跨进程传输待办）；`Store::open` 既有 running 回合恢复副作用；Windows、MCP stdio、真实 Codex、真实媒体导入/转写/导出未验证。
- **独立复核（返工前）**　需小范围返工：(1) 中：`Store::open` 的 eprintln 警告（损坏/ID 不一致兄弟项目）污染 CLI stderr；(2) 中：显式 folder/--data 被 trim，首尾空格目录静默绑定相邻目录。
- **返工与复验**　已修复并复验可接受：`Store::open_quiet` 仅静默兄弟项目告警（`Store::open` 原行为/锁/恢复不变）；`expand_cli_path` 保留原始首尾空格路径；`CUTLINE_DATA` 非空全空白结构化拒绝。复核实测损坏/ID 不一致/不可读兄弟项目下成功 stderr 0 字节、失败 stderr 恰一行 JSON；`padded` vs `padded ` 与 `--data "d "` 精确绑定后者；`CUTLINE_DATA=' '` 拒绝且不创建目录；`~`/`~/`/`~/sub`/`~\sub`/`. `/symlink/`data2` 前缀/并发 open 一成功一 store_locked/伪造 `CUTLINE_*` 无 HTTP/不泄露 session_token/旧 Pi 鉴权保留。新增 3 项测试（`cli_json` 15 passed）。非阻塞残留：含媒体工作区 `project open` 时 `process.rs` 仍可能向 stderr 输出 ffprobe/ffmpeg 诊断（stdout/退出码正确，真实媒体未测）；`~//path`/`~\/path` 解析到绝对路径（继承既有行为）；`locate`/`inspect` 可能创建 `.lock` 并恢复 running turn。

### 2026-12-25 / T07-B（实现完成，待独立复核）

- **改动文件**　新增 `src/session/lease.rs`、`src/session/transport.rs`、`src/session/publish.rs`；`src/session/mod.rs` 仅追加三个 `pub mod` 声明与顶部文档；新增 `tests/session_lease.rs`、`tests/session_transport.rs`、`tests/session_publish.rs`。未改 `commit_revision`/`tests/session_commit.rs`、store/api/preview_tasks/Cargo/前端/文档；无新增依赖。
- **WorkspaceLease**　`<workspace>/.cutline/workspace.lease`（目录 0700/文件 0600，拒绝符号链接/硬链接）；OS advisory lock（std File lock，Windows LockFileEx）保证跨进程互斥；同进程重入 Busy；drop 清记录但永不 unlink（避免等待者旧 inode 绕过）；崩溃由内核释放；`try_acquire/acquire/acquire_timeout/lease_path/owner/pid/lease_id/path` 与 `Busy{holder?}/Io` 结构化错误。
- **LocalTransport**　Unix 私有目录（拒绝 group/other 权限、符号链接等）`cutline.sock` 0600，目录锁串行化绑定；活跃端点 `EndpointBusy`，仅同 inode stale socket 清理，其他类型 `EndpointUnsafe` 不删；JSON-lines RPC（id string/u64、method、params；响应 id/ok/result 或 error{code,message}），内置 ping；处理分片/多行/CRLF/EOF 尾行/空行/非法 JSON/坏信封/超长行或响应/半关闭/断开/并发/优雅关闭/stale 重建；`TransportClient` 错误分类与超时；Windows 命名管道 cfg(windows) 适配（CreateNamedPipeW + 当前用户 SDDL）未编译/未实跑。
- **ArtifactPublisher**　`publish_bytes/_with/publish_file/publish_reader/recover/is_owned_staging_name/sha256_hex`；同父目录唯一 `.staging-<label>-<tag>-<uuid>.tmp`（O_EXCL、0600、独占锁），流式 SHA-256，flush/sync_all，回读校验长度/哈希，权限设置（默认 0644 可指定），原子 rename；失败清理暂存且旧目标不变；目标目录/只读/符号链接/特殊/overwrite=false 等结构化错误；recover 仅删除合法命名+普通文件+当前用户属主+nlink==1+可取得锁的暂存，报告 active/skipped；每次 publish 自动最佳努力 recover。
- **验证**　`cargo test --locked --test session_commit --test session_lease --test session_transport --test session_publish -- --nocapture`：10 + 5(+1 ignored) + 3(+1 ignored) + 6(+1 ignored) passed；`cargo check --locked --tests`、`cargo test --locked --lib session::`（10 passed）、`version_preview_lifecycle` 10、`preview_tasks` 14 passed。真实子进程覆盖：5 进程租约竞争唯一 winner、SIGKILL 释放、丢失响应后 commit 重放同 revision/同号异内容冲突/journal 重建/旧父版本冲突、4 客户端并发 transport/分片/多行/故障注入/SIGKILL stale socket 重建、2 发布者各 10 次替换期间 13371 次读取无撕裂、mid-write SIGKILL 保留旧目标与 recover/publish 清理。
- **残留/未验证**　Windows 命名管道/共享占用未编译未实跑（同步句柄无客户端超时、写半关闭 no-op）；Linux 未实跑；rename 后父目录 fsync 仅最佳努力；`overwrite=false` 理论 TOCTOU；不支持目录 flock 时降级为暂存文件锁；recover 归属仅命名+属主+普通文件+nlink==1+可锁；未接入 API/Pi/CLI/Store::publish；跨进程同父不同请求并发受 Store `.lock` 独占限制。B 待独立复核。

### 2026-12-25 / T29-B 二次返工复验（可接受）

- **结论**　可接受；上轮两项问题均修复，未发现新阻断/中高问题。
- **验证**　`cargo test --locked --test speech_edit_ir --test speech_compile -- --nocapture`：`speech_compile` 25 passed、`speech_edit_ir` 17 passed；`cargo test --locked --lib speech::`：2 passed；`cargo check --locked --tests` 通过；隔离副本 `tests/review_t29b_rework.rs` **21 passed**。
- **修复确认**　`rate` 谓词改为 gcd 约分匹配 `Rate::parse` 合法域（1..=120/1 与 24000|30000|60000|120000/1001）；实测全 1..=120+4 类 NTSC 通过，未约分等价（50/2、60000/2002 等）接受且 `project_ms` 一致，near-miss（120000/1002、30000/2001、1/1001、1/2、3/2、121/1、u32::MAX/1 等）拒绝 `InvalidTiming/timing.rate` 且账本零写。`validate_restore_overlaps` 拒绝同锚点重叠/重复恢复（`OverlappingIntent`、后一条 `$.edits[i]`、账本零写），不同锚点同源区间与同批 remove+多 join 投影正常；同 join 同号重放返回原计划，异内容冲突。
- **残留模型缺口/未验证**　Project/Store/API/Pi 接入、接缝记录持久化/SpanMap 写回与真实渲染导出未做；账本仅内存无界；现有 `Operation` 无恢复插入表达（含 restore 的 `to_project_edit` 返回 `unsupported_compile`）；资产存在性/真实总帧数/既有 overlay/caption 占用、`timing.rate` 缺省时 1800s 限制与 `Rate` 嵌套未知字段限制已文档化。T29-B 已复核，整项 T29 接入阶段待做。

### 2026-12-25 / T09-B 部分实现（待独立复核）

- **改动文件**　新增 `src/mcp/{mod,protocol,tools,jobs,server}.rs`、`tests/mcp_stdio.rs`、`integrations/codex/`（README、marketplace、plugin.json、.mcp.json、wrapper、SKILL.md）；修改 `src/lib.rs` 仅追加 `pub mod mcp;`，`src/cli.rs` 追加 `mcp` 子命令/help/serve 参数解析并保留 T09-A 与旧 Pi helper。未改 agent/api/pi/extensions/web/Store 锁恢复/Cargo*/docs；无新增依赖。
- **MCP 协议**　`cutline mcp serve [--data <dir>] [--verbose]`；stdin/stdout 每行 UTF-8 JSON-RPC 2.0；stdout 仅协议 JSON，默认 stderr 静默（verbose 才日志）；EOF 等待已接收请求完成、取消活动 job、退出 0。方法：initialize（协商 2025-06-18/2025-03-26/2024-11-05，未知回落最新，capabilities.tools/serverInfo/instructions）、notifications/initialized 无响应、ping、tools/list、tools/call、notifications/cancelled（取消在途 id 且不发响应）；错误 -32700/-32600/-32601/-32602；业务错误 tools/call `isError:true` + 结构化 `{"ok":false,"error":{"code","message"}}`。
- **工具（6 个真实可用，additionalProperties:false，不作为空壳）**　`project_open {folder}`（application::locate::open_project，复用绑定/空项目，不建版本）、`project_locate {folder}`、`inspect_project {folder, compact?, detail?="json", project_id?}`（显式 ProjectContext + application::inspect，project_id 匹配/不泄露 session_token）、`export_timeline {folder, format:"fcpxml"|"srt", version?="current"/latest/vN/UUID, project_id?, job?}`（只读 snapshot + render::export_fcpxml/export_srt，返回 content/version/note，不写文件/不建版本）、`job_status {job_id}`、`job_cancel {job_id}`（UUID v4 会话内隔离；queued/running/completed/failed/cancelled；取消幂等、已完成/失败不改、迟到结果丢弃；EOF jobs.shutdown）。数据目录启动时固定（--data > 非空 CUTLINE_DATA > ./data），工具不接受 data_dir；folder 经 locate 授权（缺失/文件/根/数据目录及子目录/符号链接 refused）；server 内 async gate 串行化 Store 访问避免自进程 `.lock`；不依赖 CUTLINE_URL/TOKEN/PROJECT_ID/HTTP/Pi turn。
- **Codex 插件脚手架**　`integrations/codex` marketplace `cutline-local` + `plugins/cutline`（`plugin.json` 声明 skills/mcpServers、`.mcp.json` command `./bin/cutline-mcp` args `mcp serve` env_vars、wrapper 按 CUTLINE_BIN→PATH→repo target/debug/release 查找、SKILL 说明 6 工具/只读边界/任务轮询/错误/FCPXML 不等于 FCP 导入、README）。未触碰真实 ~/.codex。
- **验证**　`cargo test --locked --test mcp_stdio -- --nocapture`：12 passed；`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`speech_edit_ir` 17、`speech_compile` 25、lib 36、`version_preview_lifecycle`/`preview_tasks`/`session_commit` 10/14/10 passed；`cargo check --locked --tests`、`cargo build --locked` 通过。真实 stdio 测试覆盖 initialize 多版本/未知版本、通知无响应、ping、tools/list schema、tools/call 参数校验、project_open/locate/inspect（空/v1/compact/detail/project_id mismatch/未授权/data 目录拒绝/损坏兄弟静默/伪环境无 HTTP）、export_timeline v1/v2 SRT/FCPXML 只读、job 提交/查询/失败/取消幂等/跨 server 隔离、并发/分片/CRLF/空行/EOF/verbose 仅 stderr。隔离 CODEX_HOME：marketplace add/plugin list/plugin add/mcp list --json 找到插件与 cutline stdio 配置；缓存 wrapper 设置 CUTLINE_BIN/CUTLINE_DATA 后真实 stdio initialize/tools/list 退出 0、2 行协议响应、stderr 0 字节。
- **未完成/未验证**　真实 Codex 模型任务（无登录/模型调用；仅本地插件发现/解析/wrapper 握手）；MCP 写/媒体工具（import/view_frames/transcribe/apply_edit/preview/cover/audio）未迁移到应用层，T01 全流程导入/转写/剪辑/预览/FCP 交接未通过 MCP 验证；FCPXML 仅文本输出未真机导入；Windows/无 Shell 宿主未验证；Store `.lock` 与桌面服务并发仍可能 `store_locked`；`Store::open_quiet` 既有 running turn 恢复副作用。**T09 整项仍进行中**，B 待独立复核。

### 2026-12-25 / 本轮复核收尾汇总

- **验证**　隔离 `CARGO_TARGET_DIR` 运行 `cargo test --locked` 全量通过：**459 passed / 0 failed / 10 ignored**；ignored 为需要手动环境/真实素材/子进程 helper 的既有用例（`handoff_media`、`handoff_project`、`fcpxml_export` 手测、`delivery_publish` 样例、`recovery_faults`/`session_lease`/`session_publish` helper 等），未计为通过。外置卷 `/Volumes/SANDISK ELE` 剩余 0B 的根因是既有 `target/` 占满（274G）；本轮未删仓库 target/既有改动，测试使用 `/private/var/folders/.../T/opencode/cutline-target`。
- **已复核可接受的新增交付**：
  - T29 应用层/Store 持久化（`src/application/speech.rs`，18 tests；隔离 11 反例）与本机 HTTP API（`src/api.rs` 三条路由，`tests/speech_api.rs` 8 passed；隔离 16）——绑定真实 Revision 几何/asset/join、T07 build closure 校验与重放跳过、严格侧车/递归重复键/重编译校验、错误脱敏与状态映射、旧 `/edits`/`/internal/tool` 保持；未接 Pi/MCP/UI/CLI/真实索引、无 Project 锁模型/临时 Turn 入 turns，schema/Windows/真实写 I/O retryable 等残留见上表。
  - T13-B 纯三节奏策略（`src/speech/rhythm.rs`，13 passed；隔离 7 新反例）——Natural/Tight/PreserveOriginal、说话人局部分布、余量/round/slack 校准、clip 实例隔离变速复用、保护/接缝二次防护、跨剪点字幕叠画/毫秒投影；残留 U+2028/U+2029/零宽/双向未拒、0.25x 默认 slack 网格 Review、join 来源控制字符未查；真实执行/音频评测未做。
  - T26-B（`tests/recovery_faults.rs` 6 passed +1 ignored、`docs/evidence/T26-B.md`；隔离 7+1 ignored/3 mutation、10 轮稳定）——真实子进程 SIGKILL Store/preview/交付/备份窗口、源消失/变更恢复、平台矩阵与缺口；残留 helper ChildGuard、快照后收集前同长变化不检、AfterBackupMove 无手动恢复的孤儿 backup/staging 等。
  - T30-B 离线局部变化索引核心（`src/visual_index/index.rs`，29 passed；隔离 24）——增量重分析保留、多标签跨状态合并、完整 Cf/ZWJ 清理、OCR 执行原子/语言引擎 key、缓存校验、单帧降级、full+scope 静态补边界、max_frames 优先级/dropped_roles、provider panic 隔离；真实 10 分钟录屏/20 评测/OCR/FFmpeg/工具接入未做。
  - T20-B（`src/export/package.rs`，18 passed +1 ignored；隔离 16 passed/2 low 边界）——暂存发布/流式校验/原子 rename、默认拒覆盖、replace BackupGuard panic 回滚、备份清理失败报告原子更新/stale 标记、全事件故障注入/重试、分目标状态、严格 XML 良构校验；低风险 XML 根外 NBSP/JSON/TXT 部分重写无回滚/强杀窗口/URI 未重映射；真实三目标重开未验证。
  - T14-A（`src/review/seam_report.rs`，24 passed；隔离 10+4）——接缝风险报告/缺失/阈值/锁定保护区/确认投票版本约束等；T10-A（`web/src/{previewState,revisionSummary}.ts` + Preview，31 passed/build）——四状态/竞态/摘要/脱敏/缓存破坏；T12-A（`src/audio/windows.rs`，13 passed；隔离 22）——重叠窗口索引/合并/摘要/校验；T11-A（`tests/fixtures/speech/v1/`，4 passed；16 反例）；T07-B（Unix 可接受、Windows 未实跑）；T09-B 只读 MCP 6 工具/job/插件（`mcp_stdio` 22 passed/隔离通过）；均见上表与对应验证。
- **未完成主线/下一步**：真机 Final Cut Pro/Premiere/剪映（T04-B/T16/T20）、T02/T03/T18/T19 需要真实软件/适配；T29 Pi/MCP/UI/真实索引与 Project 锁模型、T30 工具接入+真实 20 条评测、T10-B 接缝台、T14-B/T12-B/T13 真实执行与音频评测、T09-B 写/媒体工具与真实 Codex 模型任务、T07 Windows 实机、T25/T27/T28 等。所有既有未提交改动与 `._*` 文件保留，未提交/重置/清理。

### 2026-12-26 / 多宿主集成与受限 project_task（待复核）

- **基线**　HEAD `58c3086`；工作区原有未跟踪 `packaging/arch/*` 保留未动，本轮未提交/重置/清理。
- **改动文件**　`src/mcp/tools.rs`、`src/mcp/server.rs`、`src/cli.rs`；新增 `integrations/shared/{skills/cutline/SKILL.md,bin/cutline-mcp}`、`integrations/{dsh,claude-code,qoder,workbuddy,opencode}/`、`integrations/README.md`；更新 `integrations/codex/`、`README.md`、`docs/PROGRESS.md`；新增 `tests/project_task_mcp.rs`、`tests/host_integrations.rs`、`docs/evidence/T22-A.md`；更新 `tests/mcp_stdio.rs` 工具清单/help/Codex 插件断言。未改 Pi 四工具、旧 HTTP 内部鉴权或前端。
- **行为**　MCP 新增 `project_task {folder, action, input?, job?}`：action 限于 open/import/view_frames/transcribe/apply_edit/preview/export/job_status/job_cancel；严格 input 字段（未知字段/命令字段/action 返回 -32602）；import/export 路径 canonicalize 后必须在授权工作区内，拒绝 `..`、根前缀、符号链接逃逸与数据目录写入；`view_frames`/`apply_edit` 返回文本 + MCP 图片内容块；`import/apply_edit` 通过 MCP 自建 `mcp` 回合调用既有 `agent::use_tool`，无 Pi 令牌依赖；`job=true`（import/transcribe/apply_edit/export）走 JobManager + 取消 token，并在后台任务显式重入 quiet/verbose 诊断作用域。wrapper 安装态默认平台用户数据目录，使各宿主共享数据；未改变 `--data`/`CUTLINE_DATA` 优先级。
- **多宿主包**　Codex 本地 marketplace 更新；Claude Code 本地 marketplace + `.claude-plugin/plugin.json` + `.mcp.json`；Qoder `.qoder-plugin` marketplace/plugin + `.mcp.json` + IDE ZIP 说明 + CLI 命令；DSH `cordis.patch.yml` + Skill + README；WorkBuddy Connector `connector-meta.json`/`mcp.json`/icon/Skill + 独立 Skill marketplace frontmatter；OpenCode `opencode.jsonc` + Skill + wrapper。
- **验证**　`cargo test --locked --test project_task_mcp --test host_integrations --test mcp_stdio`：1 + 4 + 22 passed（详见 `docs/evidence/T22-A.md`）；PyYAML 成功解析 DSH patch。另尝试 `cargo test --locked` 全量，现有 `delivery_reconnect::special_characters_long_names_and_moved_roots_encode_uris_unambiguously` 在本机文件系统因 324 字节中文文件名触发 `InvalidFilename (File name too long)` 失败（与本轮改动无关，未修改该测试）；全量其余项未完整跑完。
- **未验证**　真实 Codex/Claude Code/Qoder/WorkBuddy/OpenCode/DSH 客户端安装、发现、模型任务与长任务续接；WorkBuddy 商店 npm launcher；FCP 真机导入；OpenCode 隔离 `mcp list`（端口被既有用户服务占用）；DSH `--dump-config`（本机依赖缺失）。T21/T22 整项仍进行中。
- **下一步**　在有客户端的隔离环境逐个跑真实安装/发现/续剪；补 `project_task` 转写与取消的真实媒体用例；WorkBuddy 发布 npm launcher。

### 2026-12-30 / Vibe Cut 边看边聊

- **基线与范围**　`8a1b280`，开发前工作区干净。`src/{project,api,agent}.rs` 支持每条消息按序引用最多 8 段，并在普通剪辑和 Pi 语义剪辑前检查历史版本。`extensions/conversation.md` 供两种运行时共用。先聊方向由模型提示引导。
- **界面**　[新项目](images/new-project.png)默认展开最近项目，居中显示输入框和导入入口。导入视频后进入[剪辑工作台](images/vibe-cut.png)，左侧保留草稿，可试看或引用整段；右侧常驻播放器，下方可切换时间线、台词、素材、版本与审片。用[三幅插画](images/reel.svg)制成测试片，Chromium 接本机模拟模型完成 11 秒剪辑。播放时引用另外两段素材，播放器保持播放；用 18 种视口尺寸检查原片及版本选区，主要控件无横向溢出。
- **操作确认**　`extensions/cutline.ts`、`src/{pi,store,api}.rs` 与 `Conversation.tsx`。Pi 扩展注册确认拦截器、四个剪辑工具可用后才发消息。Shell 和文件写入逐次确认，待处理请求只在实时快照中，5 分钟到期。读取免确认，获准命令有用户权限。直连 Responses 只调已声明工具。
- **桌面**　`src-tauri/src/main.rs` 接原生拖放，避免 Linux WebKit 的空 `FileList`。路径只由桌面壳暂存；`POST /api/projects/{id}/drop` 仅接收本机最新批次的单次令牌，30 秒内有效。虚拟桌面中运行 Tauri（1440×910、820×590），混合投递的中文视频、图片、声音各入库一次，无效 TXT 单独报错。GTK/WebKit 中切换面板仍是同一播放器，25 fps 片段 `[20,45)` 回看停在第 44 帧。使用隔离的 GStreamer 插件与虚拟音频输出。
- **导出**　`web/src/ExportMenu.tsx` 打开时检查目标版本的预览。Chromium 实测缺失预览时仅停用 MP4。Chromium 和 Linux Tauri（Xvfb，1280×800）均实际下载三种文件，MP4 与预览逐字节相同，SRT 和 FCPXML 1.10 中的中文字幕正确。Tauri 显示结果和可用的保存路径。复现 Wry 0.55.1 在 Linux 写入失败后误报后续下载失败，改为逐个监听 WebKit 下载结果。隔离目录中验证同名文件保留、只读报错及恢复权限后原窗口重试成功。
- **浏览器与集成**　前端构建及 Node 测试 69 项通过。Chromium 使用合成片、缓存台词和本机模拟模型，覆盖草稿恢复、跨项目、回看、手剪、字幕与三种导出，审片另过 79 项。真实 Pi 1.12.0 接本机模拟模型，覆盖拒绝与批准、停止、过期、刷新、取帧和剪辑。Studio 用模拟本地转写进程检查缓存，字幕脚本检查 272 条字幕与 900 帧 NTSC。
- **Rust 与 FilmCraft**　`cargo check --locked`、服务及桌面端构建通过。根仓库 `cargo test --locked --quiet --no-fail-fast -- --test-threads=1` 共 57 个测试目标，896 项通过、0 项失败、11 项忽略。并行测试曾遇到工作区锁冲突。`scripts/verify.py` 复测通过，含 FilmCraft 剪辑、离线手剪、混音、恢复干声、封面、导出、撤销、停止及重开。
- **混音**　FFmpeg 9.1 在自动压低配乐时会间歇丢掉短音轨尾部。`src/audio/mix.rs` 统一压缩器两路输入的采样块大小，`scripts/verify.py` 同时检查音频流一致性和第二声提示音。片中与片尾分别从原声版和混音版试混，合计 160 次，两个位置各自的输出一致，均保留第二声。
- **未验证**　真实中文素材、模型创作质量、真实本地语音识别、扬声器听感、macOS 桌面与 Final Cut Pro 导入重开。CuteCube 只核对本机 MCP 能力并用合成透明 MOV 验证叠画，未改其仓库或接入实际效果。

### 2026-12-30 / 桌面布局与项目切换

- **首页和剪辑工作台**　基线 `33359ed`。首页与对话共用输入框，工作区和「指令示例」放在下方。播放器顶部保留来源、版本操作和导出；下方的面板标签紧邻实际操作区域。网页和桌面使用同一播放标志，桌面图标生成方式见[复验说明](VERIFY.md#vibe-cut-桌面复验)。
- **导航**　`Ctrl/⌘ + K` 可按项目名、工作区文件夹名搜索，`Ctrl/⌘ + B` 可完全隐藏或展开侧栏。默认预览时自动收起。窗口宽度小于 820 像素，或预览开启且宽度小于 1220 像素时，改用临时抽屉。`/api/appearance` 保存主题和侧栏模式，兼容桌面服务每次启动更换端口。
- **验证**　前端测试 73 项通过。根仓库 Rust 串行测试 898 项通过、11 项忽略。Chromium 复验项目搜索、草稿、手剪、字幕、历史版、三种导出和 79 项审片检查。Linux Tauri 在 Xvfb 中使用隔离的 GStreamer 插件，两次重启分别恢复隐藏和展开；混合拖放、同名文件保留、只读报错后重试三种导出通过。示例使用合成素材和本机模拟模型。macOS 图形界面和 Final Cut Pro 导入待真机验证。
- **导出标记**　`c1b9eb4` 修复 Unix 清理过期标记时文件身份可能复用的问题，补充原地刷新保护。测试用 `File::set_modified` 修改时间，移除对 GNU `touch -d` 的依赖。
- **MCP 启动权限**　[构建 `41e80e5`](https://github.com/k0zino/Cutline/actions/runs/52759339610) 时，Linux `host_integrations` 发现六个 `cutline-mcp` 脚本在 Git 中缺少执行位。本地 `core.filemode=false`，工作区脚本本身可以执行。已将这六个文件的 Git 模式改为 `100755`，用 `git checkout-index` 在独立目录检出全部七个副本，逐一启动并完成 MCP `initialize`。`host_integrations` 和 `mcp_stdio` 共 36 项通过。

### 2026-12-31 / 跨平台工作区与导出复验

- **工作区**　[构建 `49bd4bb`](https://github.com/k0zino/Cutline/actions/runs/52820326899) 的三平台桌面包均构建成功。macOS 的 11 项 CLI 测试在打开工作区时报告 `workspace_lease_error`。原逻辑将 `/dev/fd/N` 作为目录拼接子路径，现改用 `rustix` 的 `openat`、`statat` 等操作直接访问已打开的目录。新增两项回归：工作区改名后仅清理原目录；启动回滚时即使 `.cutline` 被替换为符号链接，也只恢复原目录中的文件、权限和文件身份。
- **测试**　取消任务时通过 Unix 信号 0 检查子进程状态，兼容 macOS。Linux 暂存清理测试在模拟发布者结束时显式解锁，避免并发创建的子进程短暂持有文件锁。CI 使用 `cargo test --locked --no-fail-fast`，保留失败状态并跑完其余测试目标。
- **服务重启**　[构建 `7c71b7f`](https://github.com/k0zino/Cutline/actions/runs/52823574419) 的 Linux 暂存清理通过，两个服务重启测试发现本地套接字删除重建后可能复用 inode。本机 ext4 上 128 次全部复用，持有旧节点的 `O_PATH` 句柄后 128 次均未复用。测试保留新旧身份比较，另查旧节点的链接数已归零。正常关闭服务时，在监听器关闭前核对并清理自己的路径，新增回归确认其他监听器重用同一路径后仍可连接。
- **立即重开工作区**　子进程可能在 `exec` 前短暂继承工作区锁。`Store` 现在在关闭时显式解锁，新增 Unix 回归用复制的文件描述符模拟继承，检查重开前后的互斥。Linux ext4 上在仓库外创建独立临时目录，全量 `cargo test --locked --no-fail-fast` 通过 902 项，忽略 11 项。测试安装版 MCP 启动脚本时，临时目录需在仓库外，避免脚本向上查找到本地开发版程序。
- **桌面与 MCP 交替编辑**　[构建 `bb9a8c5`](https://github.com/k0zino/Cutline/actions/runs/52826269080) 的 Linux 测试在字幕修改还未结束时记录了 `project.json`，前后两份数据仅有桌面操作的状态从 `running` 变成 `done`。两项冲突测试改为等 `/edits` 返回的指定操作完成并核对当前版本，再比较冲突请求前后的文件字节。
- **macOS 路径**　[构建 `b7f82e8`](https://github.com/k0zino/Cutline/actions/runs/52829129285) 的 macOS 测试使用 `/var` 下的临时目录，实际路径经由 `/private/var`。在 Linux 上把 `TMPDIR` 指向符号链接，复现了 FCPXML 交付、预览路径、错误提示与工作区移走后的锁清理问题。交付测试现在使用解析后的临时目录，发布器继续拒绝含符号链接的目标。工作区移走后按原父目录的真实路径查找旧锁，仍通过原目录句柄释放。新增回归覆盖父目录为符号链接的情形。
- **本地通信**　Unix 客户端现在用 `rustix` 的 `poll` 在同一请求期限内等待读写，避免 macOS 在对端关闭后拒绝设置超时、导致最后一条回复无法读取。增加了对端不读数据和发完即断开的测试。测试用的本地服务显式恢复阻塞读取，超大回复被拒绝后先关闭客户端再等待写入线程。CI 的 Rust 核心检查、测试与发布构建步骤限时 30 分钟。

### 2026-12-31 / Material Design 风格的标志和主题

- **标志**　用三块纯色图形拼成带斜切口的 C。网页和桌面共用源文件，桌面另加浅紫圆角底板。重复生成的文件字节一致，已检查透明边缘、ICO 的 16 至 256 像素及 ICNS 的 32 至 1024 像素图层。
- **界面**　主操作和播放头使用蓝紫色，导入、片段回看与选区使用薄荷青，字幕轨用粉色。修复字幕、叠画选中时边框被轨道样式遮盖的问题。前端 73 项测试通过，Chromium 在 14 种窗口尺寸复验首页和工作台。截图来自实际界面，素材为合成插画，使用本地模拟模型。
- **桌面复验**　Linux Tauri 在 Xvfb 和隔离 GStreamer 插件下验证了 1440×910 的深浅主题、重启后恢复侧栏和主题、播放中切换面板、选中字幕、片段回看、820×590 的抽屉及三种导出。MP4 与预览字节相同（1280×720、25 fps、275 帧），SRT 和 FCPXML 1.10 含中文片名。Pi 1.12.0 配合模拟模型通过写入批准、拒绝与重放检查。

### 2026-12-31 / 场记板图标和项目导航

- **标志**　[场记板](../web/public/favicon.svg)的上盖倾斜 9°，两条白色竖线兼作暂停键和眼睛。网页和桌面共用浅色底板。重新生成两次的文件字节一致，已核对 16 至 1024 像素图层的透明角、橙色上盖和白色竖线。
- **项目切换与剪辑**　首页保留侧栏里的品牌入口，输入框上方显示当前项目名。最近项目和搜索结果共用封面或首段视频缩略图。按 `Ctrl + O`（Mac 用 `⌘ + O`）导入素材。对话和预览用细线分隔，片段时间码可直接点开回看。
- **复验**　前端 73 项测试通过，Chromium 在 14 种窗口尺寸检查首页和工作台，另测长项目名、切换项目、草稿恢复和快捷键导入。Linux Tauri 在虚拟显示器下通过原生拖放、播放、字幕选区、重启和 MP4、SRT、FCPXML 导出检查。对话使用本机模拟模型，演示视频使用[合成素材](images/reel.svg)。
