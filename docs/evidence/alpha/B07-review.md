# B07　独立复核　第 1 轮

- 复核人及被复核候选身份　独立复核人 `subagent-B07-review`（只读复核；未参与 B07 实现）。基线 HEAD `58c30868bca8336e0c599a65f6c88a4d0aec1001`；隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致。候选五文件 SHA-256 与作者报告、`/home/k0/Code/.cutline-alpha-artifacts/B07/hashes.txt` 一致：
  - `src/lib.rs e352c2cb67bf412f79314ca2984e9afe7dc3bd32ac8de3e2a7bcc6db0c338953`
  - `src/application/locate.rs 0bf7731d16b40dbbd8526a1e3eaee8300df96749d0d0e01fbe7a6601f7f6905d`
  - `src/session/transport.rs dbee7b2ab46f3a9b3c9411192bbc08b687713da4f8bcc58bdaa7097775a644f2`
  - `src/session/transport/owner.rs 9cfe5526e7dc3b77aaad881705ef3a44cf9ce073223e35d8734ed0e131623767`
  - `tests/store_owner.rs 458437d45bb72295081b5a5d74e0adc0ad40ebb5d15a6320276187d769e058a1`
- 结论　**返工**（数据目录单 Store/owner、只读 locate/inspect、无 Turn 恢复、协议/身份校验、占用与 stale 处理、停机清理等主体实现与 18 项新测均通过；但发现 2 项高优先级要求缺口：连接/总时限存在可无限挂起路径，以及不同 data dir 可同时为同一 workspace 持有两个独立 Store/owner。另有 1 项普通错误码映射缺口及若干观察项。允许确认部分行为，不允许以当前候选签发 B07 通过或作为 B08 已验收基线。）
- 复核方式与环境　Linux x86_64 CachyOS；`cargo/rustc 1.101.0`、Node `v26.15.0`、FFmpeg/FFprobe `n9.1`。分支/工作区构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review`、`CARGO_BUILD_JOBS=3`；构建测试均清空 `CUTLINE_*`/`OPENAI_API_KEY`。临时脚本与数据仅在本机 `/tmp/opencode/B07-review/`，未触碰主工作区 `data/` 或真实素材；主工作区仅新增本报告，未改产品/测试/验收基准，未提交。

## 独立推导的预期、与原卡的差异

1. **正常请求预期**　同一 data dir 只存在一个持有 Store/Workspace 的 owner；外部进程通过只读本机通道（Unix 私有 socket/受限命名管道）连接同一 canonical data dir，所有请求校验协议版本、canonical data dir 绑定、端点目录/ socket 属主、类型、权限、身份与连接/读/写超时；`owner.ping`/`project.locate`/`inspect` 返回与独立读取一致的项目 ID、工作区、版本数、当前版本 UUID，复用服务内已有 Store 句柄，不再次 `Store::open`、不递归路由、不触发持久化 `Running` Turn 恢复、不写入项目/版本/Turn；不新增对外 TCP；同步 transport 回调经有界队列/固定非运行时 worker 线程桥接，不阻塞主 Tokio 运行时，也不因同步回调自锁。
2. **失败请求预期与保持不变状态**　锁被占用且无可信可达 owner 时，短时有界重发现后返回旧结构化 `store_locked`；端点被符号链接/普通文件/目录/非私有权限/错误身份/错误协议版本/错误数据目录占用时明确结构化失败，不删除、抢占或修改占用物、`.lock`、项目、版本、素材或哨兵；不杀用户服务；超时、断开、半关闭、队列满、响应超限、worker 取消与服务关闭均不挂死、不泄漏端点/线程/临时文件。停机仅释放自身绑定的 socket/空目录，保留其他实例文件/端点。
3. **旧入口兼容预期**　无 owner 时独立 CLI/MCP/库 `locate`/`inspect` 输出顺序、JSON 字段、退出码、错误码、鉴权语义不变；启动失败释放 Store 锁；现有 `.lock` 排他语义、旧项目与既有测试断言不变；Windows 仅静态未实测不得声明通过。
4. **与原卡/作者解释的差异**　卡片执行顺序要求“同一工作区只出现一个所有者”，K4 要求“避免并发打开两份带独立内存游标的 Store”，本次复核按“同一 data **或** workspace 唯一所有者”核对；作者把唯一性限定在同 data dir 的 `.lock`，并在残留第 6 点承认不同 data dir 可同时绑定同一 workspace。本报告将跨 data dir 同 workspace 判为要求缺口并实测复现。另，作者报告将 600 ms 描述为有界重发现总时限、将 `OwnerClient::connect_with_timeout` 描述为连接/读/写超时，但实际只覆盖 `connect` 成功后的 per-read/per-write 超时，未覆盖阻塞 `connect` 或慢滴流总量的墙钟时限（见反例）。

## 核对过的变更和未跟踪文件

| 路径 | 核对结果 |
|---|---|
| `src/lib.rs`（M，+47/-2） | 仅 `start_server` 接入 `OwnerServer::start`、失败时关闭 Pi 并释放 Store 锁/端口、`RunningServer.owner_endpoint()`；关闭 future 触发 owner shutdown，`spawn_blocking` join owner。签名/既有字段未变。 |
| `src/application/locate.rs`（M，+366/-58） | 新增 `locate_project_with_store`/`inspect_project_with_store`/`open_project_with_store`、`ProjectSummary`/`RevisionSummary`/`ProjectLocation` Deserialize、`open_read_access` 短时有界重发现、错误映射。旧独立函数保留；`open_project` 仍独立不路由。 |
| `src/session/transport.rs`（M，+2/-0） | 仅新增 `pub mod owner;`，未改既有传输实现/测试断言。 |
| `src/session/transport/owner.rs`（新增，1112 行，0644） | 冻结 owner 协议 v1、Unix socket/长路径 fallback/Windows 静态分支、端点权限与身份校验、有界队列与独立 worker runtime、停机清理。 |
| `tests/store_owner.rs`（新增，1678 行，0644，Unix-gated） | 18 项新集成测试；无 `#[ignore]`；未修改任何既有测试断言/过滤/忽略。 |
| 其他未跟踪文件 | `docs/alpha/`、`docs/evidence/alpha/`、`integrations/*`、`packaging/`、其他 B 组测试等为开工前基线已有文件，非本次 B07 五文件变更。已核对 `git diff --check` 与 `git diff --cached --check` 均退出 0；五文件可执行位未异常（仅既有三个跟踪文件保持原 0755，新增两文件 0644）。 |

## 作者未提供的反例、原始输入、实际输出、复现率

临时复核脚本：`/tmp/opencode/B07-review/probe_timeout.py`（驱动隔离副本构建出的真实 `target-B07-review/debug/cutline`，全部使用临时合成 `ws`/`data`，未触碰主工作区）。

### 反例 1（高）：慢滴流响应使有界重发现/超时完全失效，CLI 无限挂起

- **输入**：临时 `ws/` 与 `data/projects/`；独立进程用 `flock` 持有 `data/.lock`（与 `Store::try_lock` 在 Linux 的排他锁一致）；`data/owner/` 为 0700 普通目录，`cutline.sock` 为 0600 真实 Unix socket；假 owner `accept` 后读取一行请求，然后每 80 ms 发送 1 个空格字节、不发换行、持续 10 s（低于 300 ms 单次读超时，远低于 1 MiB 响应上限）。运行真实 CLI：`cutline project locate <ws> --data <data>`。
- **期望**：`open_read_access` 在约 600 ms 总时限内返回结构化失败（例如 `timeout`/旧 `store_locked`），进程退出码非 0、stderr 单行 JSON。
- **实际**（`python3 /tmp/opencode/B07-review/probe_timeout.py drip`，连续 3 次）：每次 `accepted=true`、`cli_still_running_after_2.5s=true`、`elapsed_s≈2.504–2.505`、stdout/stderr 为空；由探针 `kill` 才终止。未到 600 ms 截止就卡在 `OwnerClient::ping` 的读取循环中。复现率 **3/3**。
- **对照**：同锁/无端点（移除假 socket）运行同一 CLI：退出码 1、0.605 s、stderr 为旧结构化 `store_locked`，证明锁确实生效且正常无端点路径是有界的。
- **根因定位**：`src/session/transport/owner.rs::OwnerClient::connect_with_timeout` 只把 `timeout` 交给 `TransportClient` 设置 `SO_RCVTIMEO/SO_SNDTIMEO`；`src/session/transport.rs::TransportClient::read_line` 每次 `read` 重新计时、无总 deadline；`src/application/locate.rs::open_read_access` 的 600 ms deadline 只在循环外层检查，无法中断一次内部阻塞的 `ping()`。慢滴流下每次读取都小于单次读超时，直到 1 MiB 满才报错，实际可挂起数小时。

### 反例 2（高）：监听队列满时 `connect_with_timeout` 阻塞，忽略连接超时

- **输入**：同上临时 `ws`/`data/projects`、`data/.lock` 由 `flock` 持有、`data/owner` 0700、`cutline.sock` 0600 为真实 `listen(1)` 的监听 socket；探针先建立 2 个不读取的连接填满内核 backlog，再运行 `cutline project locate <ws> --data <data>`。
- **期望**：`OwnerClient::connect_with_timeout` 的 300 ms 上限生效，CLI 在有界时间内返回结构化失败。
- **实际**（`python3 /tmp/opencode/B07-review/probe_timeout.py backlog`，连续 3 次）：每次 `filled=2`、`cli_still_running_after_2.5s=true`、`elapsed_s≈2.504–2.506`、stdout/stderr 为空；探针 `kill` 后才结束。复现率 **3/3**。
- **根因定位**：`src/session/transport.rs::unix_backend::connect_stream`（被 `owner.rs::OwnerClient::connect_with_timeout` 调用）先执行阻塞 `UnixStream::connect(endpoint)`，之后才设置读写超时；当对端（同用户伪端点、被挂起/停止的真实服务等）accept 队列满时，`connect` 无限阻塞，配置的 timeout 不生效。

### 反例 3（高）：不同 data dir 的两个真实服务同时成为同一 workspace 的 owner

- **输入**：同一空 `ws/`，两个全新 data dir `data-a` 与 `data-b`；先分别 `cutline project open <ws> --data <data-a|data-b>`，再同时以 `CUTLINE_DATA=<data-a|data-b>` 启动两个真实 `cutline --desktop` 子进程。
- **期望**：按“同一 data/workspace 唯一所有者”及 K4 避免两份独立 Store 游标，第二个服务应因 workspace 已被占用而明确失败，或仅有一个 owner 可服务该 workspace。
- **实际**（`python3 /tmp/opencode/B07-review/probe_timeout.py workspace`）：两服务均打印 `Cutline: http://127.0.0.1:<port>` 就绪行并保持运行（`both_servers_running=true`），两个 owner 端点均存在；分别 `cutline project locate <ws> --data <data-a|data-b>` 均成功，返回 `workspace_dir` 相同但 `project.id` 不同（本次 `271e3f29-…` 与 `7290bd65-…`）；随后两服务均在 stdin EOF 后退出 0。复现率 **1/1**（确定性步骤，无竞态依赖）。
- **根因定位**：`src/lib.rs::start_server` 只通过 data dir 的 `.lock` 排他；`OwnerServer` 绑定派生自 data dir；已有 `src/session/lease.rs::WorkspaceLease` 在当前 `src/` 产品路径中无调用方（仅测试使用），workspace 级唯一性未接入。作者报告残留第 6 点已承认此旧模式，但未按卡片“同一工作区只出现一个所有者”闭环，且跨 data dir 写入将在 B08 形成两个独立游标/Store 对同一 workspace。

### 静态发现（作者未列测试）

- **普通｜错误码映射丢失 owner 网关码**：`src/application/locate.rs::static_owner_code`（约 363–394 行）未包含 `owner_busy`、`owner_shutdown`、`owner_unavailable`（仅 `owner_timeout` 专门列出），这些 `OwnerError::Remote` 经 `map_owner_error` 均落到 `_ => ERR_OWNER`（`owner_error`）。`owner_discovery_failure` 也只把 `ServerUnavailable`/`Disconnected` 映射回 `store_locked`，因此 owner 明确返回的 `owner_busy`/`owner_shutdown`/`owner_unavailable` 在 CLI/MCP 面无法按码区分；与作者报告的网关错误码列表及“结构化失败”预期不一致。未构造运行时复现（静态路径可确定），建议补映射与假 owner 返回这些码的 CLI/库用例。
- **观察｜worker panic/连接线程资源**：`src/session/transport/owner.rs::worker_loop` 未对 `context.dispatch`/`runtime.block_on` 做 `catch_unwind`；若 worker 内 panic，该固定 worker 线程死亡、请求 `reply` 断开只会得到 `owner_unavailable`/`owner_error`，worker 池永久缩小且 `shutdown_and_join` 会报线程异常。能由只读 application 触发的 panic 路径本次未找到，属健壮性观察，但 prompt 要求的“Worker 线程 panic/积压/关停泄漏”没有测试覆盖。另每条连接仍由既有 `LocalTransport` 起一个 OS 线程（无连接上限），队列有界不等于连接/线程有界；同用户本机信任范围内不阻断，但属可记录的资源边界。
- **观察｜shutdown 慢客户端/启动错误路径**：连接线程向不读响应的客户端写大响应最多受 5 s 写超时约束，`serve_until` 会 join 它，优雅停机可能被拖至约 5 s（未用测试覆盖）；`start_with_config` 在某些错误分支（如 transport 配置无效、serve 线程 spawn 失败）可能留下刚创建的空 `data/owner` 目录；长路径 fallback 只删 hash 子目录，共享父目录 `/tmp/cutline-owner-<euid>` 保留（作者已记录）。
- **观察｜测试质量与覆盖缺口**：`tests/store_owner.rs` 18 项为真实进程/真实 socket 且未改旧测试，但若干阶段协调使用 `thread::sleep(30/60/80/150ms)` 等定时（队列占位、启动延迟、故障后等待），并非全部事件/屏障驱动，负载高时有偶发风险；`RealServer` 的 Drop 会杀/等子进程，假服务线程多数 join 于成功路径，但若客户端未按预期连接，`fake` 线程可能永久阻塞在 `accept()` 导致 `join` 挂起。未覆盖：慢滴流/满 backlog 超时、fallback 路径的权限/符号链接/占用/哨兵、channel 目录非 0700、socket 符号链接/错误属主、worker panic、MCP stdio 在线只读、跨 data dir 同 workspace、Windows/macOS 编译运行、真实 Tauri/Pi/SSE。作者已如实声明 Windows/macOS 未测、没有放宽旧断言。

## 问题表

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高** | `src/session/transport.rs::unix_backend::connect_stream`、`TransportClient::read_line`；`src/session/transport/owner.rs::OwnerClient::{connect_with_timeout,ping,request_owner}`；`src/application/locate.rs::open_read_access` | 持有 `data/.lock` 且放置合法 0700/0600 假 owner socket：①每 80 ms 滴 1 字节日志/响应不发换行；②`listen(1)` 后填满 backlog 再运行；执行 `cutline project locate <ws> --data <data>` | 锁被占用且端点挂起/伪服务/排队满时 CLI/MCP 只读进程超出 600 ms 有界发现与“连接/读写超时”承诺，可无限挂起；违反有界重发现、端点不可达明确失败与超时契约（反例 1/2 各 3/3） | 对 `connect` 使用非阻塞+poll 或受控超时连接，并给单次 `OwnerClient` 请求/发现全过程加绝对墙钟 deadline（含慢滴流跨多次 read）；在 `open_read_access` 将剩余 deadline 传入 connect+ping；补慢滴流与满 backlog 的自动化测试，断言 ≤约 1 s 返回结构化失败且不遗留连接/线程 | `store_owner`、`session_transport`、`cli_json`、`inspect_application`、`internal_tool_auth`、`session_lease` + 新慢滴流/backlog 测试；Linux 实测后复核 |
| **高** | `src/lib.rs::start_server`；`src/application/locate.rs::open_project_with_store`；`src/session/lease.rs::WorkspaceLease`（未接入）；`owner.rs::OwnerServer::start_with_config` | 对同一 `ws/` 分别用 `data-a`/`data-b` `project open`，同时启动两个 `CUTLINE_DATA` 不同的真实 `cutline --desktop`；分别 CLI locate 均成功返回不同 project ID | 同一 workspace 存在两个独立 Store/owner 与独立项目游标，违反卡片“同一工作区只出现一个所有者”及 K4 避免并发两份独立内存 Store；B08 写入时可在同一 workspace 产生双写/覆盖风险 | 明确唯一性范围并落地：接入 `WorkspaceLease`（在绑定/写入/owner 启动实际 workspace 时按既有锁序取得并释放）阻止第二 data dir 绑定同一 workspace；若协调人决定本卡只保证 data dir 唯一，需正式修订卡片/K4 并把 workspace 排他作为 B08 必须项，同时保留跨 data dir 负向测试 | `store_owner`（新增双真实服务同 workspace 用例）、`session_lease`、`cli_json`；B08 跨入口写入回归 |
| **普通** | `src/application/locate.rs::static_owner_code`、`owner_discovery_failure`、`map_owner_error` | owner 响应 `owner_busy`/`owner_shutdown`/`owner_unavailable`（例如队列满/关闭中伪造 owner）时走 CLI/库 locate/inspect | 这些明确网关码被折叠为通用 `owner_error`，CLI/MCP 调用方无法按结构化 code 区分忙碌/关闭/不可用；与报告列出的错误码不一致 | 在 `static_owner_code` 补齐 `owner_busy`/`owner_shutdown`/`owner_unavailable` 等映射并加假 owner 响应测试 | `store_owner`、`cli_json`、`mcp_stdio` |
| **观察** | `src/session/transport/owner.rs::worker_loop`、`RequestGateway`、`LocalTransport::serve_until` | 注入/触发 worker panic、大量并发连接、慢读客户端停机 | 无 `catch_unwind` 时 worker 线程永久减少且异常退化为 unavailable/线程 join 错误；每连接 OS 线程无上限；慢读客户端可延迟停机上界约 5 s（均未由本卡测试覆盖，只读业务未发现可达 panic 输入） | 为 worker 任务加 panic 边界并返回结构化 `internal`/保持池容量；评估连接线程/停机上限并记录可接受性；补 panic/慢读停机测试或明确登记为限制 | `store_owner`、`session_transport` |
| **观察** | `tests/store_owner.rs` 阶段协调与覆盖；`src/session/transport/owner.rs` 错误清理/fallback 父目录 | 阅读测试与错误分支；高负载重复跑；mock 端点不连接 | 部分测试依赖固定 sleep 猜阶段/队列占位，假服务 `accept` 无超时可能卡 join；若干端点/fallback/Windows 边界未测；启动错误可残留空 `data/owner`；fallback 父目录保留 | 用通道/计数/可观测状态替代 sleep（或用带超时的轮询等待断言），假服务 accept 设超时；补 fallback 不安全/占用/哨兵与错误清理测试；Windows/macOS 单独标注未测，不扩大通过范围 | `store_owner` 默认与高负载重跑、`session_transport`、`session_lease` |

## 独立运行命令、计数和环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review` 执行，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志位于 `/tmp/opencode/B07-review/`。无构建/测试目标写入主工作区。

| 命令/步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据与备注 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误/0 警告 | `/tmp/opencode/B07-review/check.log`（35.72 s，新增 owner/测试编译通过） |
| 卡片验证集：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **48 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 18/0/0、`cli_json` 15/0/0、`inspect_application` 4/0/0、`internal_tool_auth` 1/0/0、`session_lease` 7/0/1、`session_transport` 3/0/1（后两项 ignored 为既有 helper，未改断言） | `/tmp/opencode/B07-review/card.log`；与作者报告基础计数一致 |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker` | **0** | **153 通过 / 0 失败 / 1 忽略 / 0 内部跳过**：`edit_application` 15、`host_integrations` 12、`mcp_edit_contract` 14、`mcp_edit_retry` 8、`mcp_job_lifecycle` 31、`mcp_stdio` 22、`preview_worker` 40+1 ignored、`project_task_mcp` 1、`session_commit` 10 | `/tmp/opencode/B07-review/related.log` |
| 全量：`cargo test --locked --no-fail-fast` | **0** | **664 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（含本卡 `store_owner` 18；忽略项均为既有 manual/helper，与作者/G1 清单一致） | `/tmp/opencode/B07-review/full.log`；独立复算见汇总 |
| 独立反例探针：`python3 /tmp/opencode/B07-review/probe_timeout.py`（drip/backlog/workspace；含 3 次重复与无端点对照） | 探针自身 0（驱动子进程被超时终止） | 慢滴流挂起 3/3；满 backlog 挂起 3/3；跨 data dir 同 workspace 双 owner 1/1；无端点对照 0.605 s 返回 `store_locked` | 见上文反例与 `/tmp/opencode/B07-review/probe-work/`；仅访问临时目录 |
| `git diff --check`、`git diff --cached --check` | **0 / 0** | 无空白错误 | 本轮终端；未改主工作区除本报告 |

**环境缺项（不扩大通过）**：
- 仅 Linux x86_64 实测；**macOS 未运行/未编译**（103 字节 fallback、`/tmp` 路径、`geteuid` 未实测）。
- **Windows 仅静态阅读，未编译、未运行**：本机无 `rustup`、sysroot 仅 `x86_64-unknown-linux-gnu`，无法交叉编译 Windows 目标；`owner.rs`/`transport.rs` 的命名管道 SDDL、first-instance、ACL、路径/并发/关闭/长路径均未算通过。
- 无真实 Tauri/桌面壳窗口、真实浏览器 SSE、真实 Pi 活动回合进程内跨入口验证；无真实 Codex/Claude Code/Qoder/DSH/OpenCode/WorkBuddy 客户端；无 FCP/FCPXML 真机、真实媒体听感；B07 未做写入/取消/导出/预览大载荷跨进程，相关由 B08 后置。未运行前端构建/前端测试（本卡未改前端）。
- 探针的慢滴流/backlog 使用同用户合法权限伪端点与真实 CLI；不代表跨用户攻击，但直接验证了卡片承诺的有界超时与不可达/挂起端点结构化失败。

## 是否允许下游接手及明确限制

- **当前不允许将 B07 候选签发为通过，也不允许 B08 把该候选当作已验收基线直接接入写入。** 需先修复两项高优先级问题（或对唯一性范围取得协调人正式修订并落到 B08 必做约束）并复跑卡片验证集、全量回归、慢滴流/满 backlog 新测与跨 data dir 同 workspace 负向测试；普通错误码映射建议同轮补齐。B08 可先基于 `owner.rs` 协议 v1 与 `application::locate::*_with_store` 做离线接口设计/草稿测试，但不得在旧候选上声称跨入口唯一 Store/owner 或超时安全已通过。
- **可在限制下复用的已验证结论**：仅限本机 Linux、当前候选五文件哈希下，数据目录唯一 `.lock`、真实服务外部只读 locate/inspect 与独立路径一致、复用已有 Store 且不恢复 Running Turn、强占/不安全/错误身份/协议版本/数据目录校验结构化失败且不改占用物、长路径 fallback、stale/SIGKILL 重启回收、停机仅释放自身端点/子进程、无新增 TCP、旧测试无放宽；**不得扩大**为 macOS/Windows、跨 data dir 同 workspace 唯一、任意挂起端点超时有界、真实桌面/Pi/SSE/宿主/FCP 通过。
- **明确限制**：同用户信任边界（无每请求令牌/对端凭据，socket 校验到 connect 间存在同用户 TOCTOU）；`OwnerClient`/`OwnerServer` 当前未验证 B08 写入的取消/提交临界点、大响应/1 MiB 上限一致性、T07 锁序与跨进程提交；`WorkspaceLease` 未接入；Windows 分支仅静态；观察项中的 worker panic、连接线程无上限、慢读客户端停机延迟、fallback 父目录保留与错误清理需在后续轮次补测或正式登记。

---

# B07　独立复核　第 2 轮

- 复核人及被复核候选身份　仍为独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 2 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 2 轮五文件 SHA-256 与作者报告一致：
  - `src/lib.rs 18a22229adee763cc8e99f24dff394025df1aaac4c2439a2c07b9695a8e4d68c`
  - `src/application/locate.rs 96741f783d46ae7ba909e7bc7c55ccdcd65a1bd4acb05d28d7ace8e5516c9eed`
  - `src/session/transport.rs b140fbbadbf9faad22701d74ce453f6f67ffc2779b030ab22d188ae329ce27c6`
  - `src/session/transport/owner.rs a79c6874b249b9ccbb65c9a9ca2a4da950912dd2fcc9dc4c1d04ffcac0c4a812`
  - `tests/store_owner.rs 3890a30153efadf71f8af550510048ade37ea75dbaf82d41fe034deeed9e305f`
- 结论　**返工**（第 1 轮 2 项高优先级与 1 项普通错误码映射已确认闭合：慢滴流/满 backlog 真实 CLI 约 0.603–0.606 s 返回结构化 `timeout`；跨 data dir 同 workspace 经启动/CLI 路径已拒绝且不破坏文件；owner 网关码保留。但仍未完全闭合：**HTTP API 正常绑定路径绕过 `WorkspaceOwners`/`WorkspaceLease`，两个真实服务仍可为同一 workspace 各自持有项目**；另有连接上限 64 + 无空闲超时引入的合法请求 `timeout`、`project open` 在锁冲突时产生 `.cutline` 副作用并改变旧错误码、macOS 非阻塞 connect 静态布局/常量错误。当前候选不得签发 B07 通过，不允许 B08 作为已验收基线接入写入。）
- 复核方式与环境　Linux x86_64 CachyOS；`cargo/rustc 1.101.0`、Node `v26.15.0`、FFmpeg/FFprobe `n9.1`。构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework2`、`CARGO_BUILD_JOBS=3`；清空 `CUTLINE_*`/`OPENAI_API_KEY`。临时探针/数据在 `/tmp/opencode/B07-review-r2/`，未触碰主工作区 `data/` 或真实素材；主工作区仅追加本复核报告，未提交。

## 第 1 轮问题独立复验

| 第 1 轮问题 | 本轮独立证据 | 结论 |
|---|---|---|
| 高｜慢滴流/满 backlog 超时挂起 | 用第 1 轮同款脚本（仅改二进制到 `target-B07-review-rework2`）重跑：慢滴流（80 ms/字节无换行）3/3 均退出 1、0.605–0.606 s、stderr 单行 `{"ok":false,"error":{"code":"timeout",...}}`；`listen(1)` + 2 连接填满 backlog 3/3 均退出 1、0.603–0.604 s、同结构化 `timeout`；无端点对照仍约 0.605 s 返回旧 `store_locked`。代码核对：`unix_backend::connect_stream` 改为 `socket` + `FD_CLOEXEC` + 非阻塞 connect + `EAGAIN/EINTR` 有界重试 + `EINPROGRESS` `poll(POLLOUT)`/`SO_ERROR`，`TransportClient` 使用绝对 deadline 贯穿分片写、flush、逐行读；`OwnerClient::set_timeout` + `open_read_access` 将同一 deadline 传入 ping/后续请求；`UnixStream::from_raw_fd` 负责所有错误路径关闭。新测试 `owner_client_deadline_bounds_slow_drip_and_full_backlog` 通过。 | **已闭合（Linux）**；macOS 见下文静态问题 |
| 高｜跨 data dir 同 workspace，WorkspaceLease 未接入 | 独立重跑两真实 `cutline --desktop`（data-a/data-b 各自绑定同 ws）：仅一个成功就绪，另一退出 1，CLI 与库返回 `workspace_busy`；作者新增 `workspace_owner_rejects_second_data_dir_and_preserves_files`、`workspace_lease_single_owner_real_services_release_crash_and_retry` 均通过。`OwnerServer::start_with_config` 枚举已有绑定 workspace 并取得 `WorkspaceLease`；`RunningServer::bind_startup_workspace`、`locate::open_project`、`open_project_with_store` 接入；独立只读对既有 lease 做不写盘探测。 | **启动/CLI/独立 open 路径已闭合**；HTTP API 绑定路径仍未闭合（第 2 轮反例 1） |
| 普通｜`owner_busy`/`owner_shutdown`/`owner_unavailable` 折叠 | `locate.rs::static_owner_code` 已补 `ERR_OWNER_BUSY`/`ERR_OWNER_SHUTDOWN`/`ERR_OWNER_UNAVAILABLE`/`ERR_OWNER_TIMEOUT`/`workspace_lease_error`；`map_owner_error` 保留 `WorkspaceBusy`/`WorkspaceLease`。新测试 `owner_gateway_error_codes_are_preserved_through_cli_mapping` 对三种假 owner 响应的 CLI 与库 code 均逐项一致并通过；未发现新的折叠路径。 | **已闭合** |
| 观察｜worker panic、连接上限、慢读停机、fallback 不安全路径、测试 sleep | 单元测试 `session::transport::owner::tests::worker_panic_is_isolated_and_pool_keeps_serving` 与 `session::transport::tests::shutdown_is_prompt_with_slow_reader_blocked_in_large_write` 独立精确运行各 1/1 通过；全量 lib 55 通过（+2）。`store_owner` 新增 fallback 0755/符号链接/普通文件、channel 目录 0755/socket 符号链接、invalid transport config 清理断言；23 项通过；先前固定的阶段 sleep 已改为 metrics/通道/Future::poll（仍保留 5–10 ms 轮询间隔与慢滴流 40 ms 模拟）。 | 已处理/部分改善；连接上限引入新风险见第 2 轮问题 2 |

## 作者未提供的第 2 轮新反例、输入、输出与复现率

探针：`/tmp/opencode/B07-review-r2/probe_r2_extra.py`（真实 `target-B07-review-rework2/debug/cutline`、临时合成目录；仅本机运行）。

1. **高｜HTTP API 创建/绑定 workspace 绕过工作区租约（同一 workspace 双真实 owner）**
   - **输入**：全新临时 `ws/`、空 `data-a/`、`data-b/`。启动真实服务 A（`CUTLINE_DATA=data-a`），通过本机 HTTP `POST /api/projects`（`Host 127.0.0.1:<port>`、`x-cutline-client: local`、`Origin` 同源、JSON `{"name":"proj-a","workspace_dir":ws}`）绑定 ws；检查 ws 下 lease；再启动真实服务 B（`CUTLINE_DATA=data-b`）并同样 `POST /api/projects` 绑定同一 ws；随后分别运行 `cutline project locate ws --data data-a|data-b`。
   - **期望**：按“同一 workspace 唯一所有者”，第二个服务/第二个 API 绑定应以 `workspace_busy`（或相关结构化码）拒绝，或至少工作区租约被取得且由服务持有。
   - **实际**（连续 3 次均相同，3/3）：A 返回 201、B 返回 201，`both_alive=true`；两服务均保持运行；`ws/.cutline` 甚至不存在（`lease_file_after_api=false`、`cutline_dir_exists_after_both_api_binds=false`）；`cutline project locate ws --data data-a` 与 `--data data-b` 均退出 0，分别返回两个不同 project ID 且 `workspace_dir` 同为 ws；两服务正常 EOF 退出 0。复现率 **3/3**。
   - **定位**：`src/api.rs::create` / `src/api.rs::manage_workspace`（`Bind`/`Sync`）直接调用 `app.store` 与 `workspace_sync::sync_workspace_locked(... Some(...))`，未经过 `OwnerServer`/`RunningServer` 的 `WorkspaceOwners`，也没有从 `App` 到 `Arc<WorkspaceOwners>` 的句柄；作者残留第 4 点已提及但这是桌面/HTTP 的正常绑定入口，不只是一条旁路。

2. **普通｜连接上限 64 + 空闲连接无超时导致合法请求超时**
   - **输入**：临时 `ws/`、`data/` 先 `project open`；启动真实服务；对 `data/owner/cutline.sock` 建立 64 个只连接不发送任何字节的 Unix socket 客户端；等待 0.2 s 后运行 `cutline project locate ws --data data`。
   - **期望**：连接上限不误伤正常请求；空闲连接应被回收，或超限时明确返回 `owner_busy`。
   - **实际**：`locate` 退出 1、耗时 0.644 s、stderr 为 `{"ok":false,"error":{"code":"timeout","message":"本地 Cutline 服务请求超时"}}`，服务仍存活；64 个空闲连接持续占满 `MAX_CONNECTIONS=64`（`serve_until` 在此分支只 sleep 并停止 `accept`，连接线程无空闲读超时，`serve_connection` 仅靠 50 ms 读轮询无限存活）。复现率 **1/1（确定性）**。影响：同用户或客户端泄漏 64 条空闲连接即可让所有外部只读请求在 600 ms 内得到 `timeout`；与“正常并发/空闲客户端不应拖垮服务”的资源目标相悖。

3. **普通｜`project open` 在锁冲突下改变旧错误码并先写工作区 `.cutline`**
   - **输入 A（Store 锁被另一进程持有、无 owner/无工作区租约）**：临时 `ws/`（空）、`data/projects/`，独立进程 `flock` 持有 `data/.lock`；运行 `cutline project open ws --data data`。
   - **实际 A**：退出 1、`store_locked`（旧码保持，未创建项目），但命令**在 ws 下新建了 `.cutline/` 目录与 `workspace.lease`、`workspace.lease.owner` 两文件**（`cutline_dir_exists=true`、entries 如上）；旧行为失败时工作区不被改动。复现率 **1/1**。
   - **输入 B（同 data 已绑定 workspace，真实服务在线并持有该 workspace 租约）**：先 CLI `project open ws --data data`，再启动真实服务同 data，再运行 `cutline project open ws --data data`。
   - **实际 B**：退出 1、stderr code 为 `workspace_busy`（“工作区已被另一个 Cutline 进程占用”），而第 1 轮/旧契约同 data dir 锁冲突返回 `store_locked`；`project locate` 仍成功。复现率 **1/1**。
   - **定位**：`src/application/locate.rs::open_project` 先 `acquire_workspace_lease` 再 `open_store`，租约在失败前已通过既有 `WorkspaceLease` 切约创建 `.cutline` 文件并在 Drop 清空记录，但不回滚目录/文件；同时错误分类从 Store 锁变成 workspace 锁。现有 `cli_json::locked_store...` 只断言错误码/项目未建，未检查 workspace 树，因此未捕获副作用。

4. **普通（平台静态，未运行）｜macOS 非阻塞 connect 结构/常量不匹配**
   - `src/session/transport.rs` Unix 后端 `SockAddrUn` 在 macOS 仍按 Linux 定义为 `sun_family: u16 + sun_path[104]` 并调用 `connect(..., size_of::<SockAddrUn>())`；macOS/BSD `sockaddr_un` 是 `sun_len: u8 + sun_family: u8 + sun_path[104]`，且 `EAGAIN` 在 macOS 为 35（代码固定 `const EAGAIN: i32 = 11;`），`EINPROGRESS=36`、`SOL_SOCKET/SO_ERROR` 按 cfg 区分了但 `EAGAIN`/结构未区分。静态推导：macOS 下 `connect` 传入非法 `sun_family`/`sun_len=0` 会失败，满 backlog 的 `EAGAIN` 也不会被重试。未在 macOS 编译运行（本机无 macOS 环境），属静态证据。

5. **既有并行瞬态失败复现（判断非 B07 引入）**
   - 独立运行 5 次 `cargo test --locked --test edit_application`：4 次 15/15 通过，**1/5 在 `tests/edit_application.rs:169` `reopen store` 报 `STORE_LOCKED_CONTEXT`/`lock acquisition failed because the operation would block`**（`/tmp/opencode/B07-review-r2/edit_loop_3.log`）。该测试只用 `Store::open` 与 `Workspace`，本测试不调用 B07 改动的 `locate`/`transport`/`owner`；同二进制其余并行测试调用 `ffmpeg` 子进程，fork→exec 窗口会继承父进程打开的 `.lock` fd（CLOEXEC 仅 exec 时关闭），期间 `drop(store)` 后立即 `Store::open` 与继承 fd 冲突；与作者记录及 B05/A04 报告中的既有 fork/继承锁观察一致，不是 B07 本次改动引入，但仍是产品/测试层的真实并发风险（建议由 B05/A04 后续以串行化/受控子进程或 spawn 隔离处理，不能把它算作 B07 通过项）。

## 问题表（第 2 轮）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高** | `src/api.rs::create`、`src/api.rs::manage_workspace`（`Bind`/`Sync`/`Clear`）；`src/lib.rs::RunningServer::workspace_owners`/`OwnerServer` 注册表未注入 `App` | 启动 A（空 data-a）→ HTTP `POST /api/projects {workspace_dir: ws}`（201）→ 启动 B（空 data-b）→ 同 HTTP 绑定 ws（201）→ 两服务同时 locate 同 ws 成功且返回不同 project ID；`.cutline` 不存在（3/3） | HTTP 桌面正常绑定路径绕过 `WorkspaceOwners`/`WorkspaceLease`，同一 workspace 仍可被两个真实服务/两个 Store 独立持有；B08 写入时可能双写/游标分裂；第 1 轮“同一 workspace 唯一 owner”未闭环 | 将 `Arc<WorkspaceOwners>` 注入 `App` 或路由状态，令 `create`/`manage_workspace` 的 Bind/Sync/Clear 在操作前取得并保留该 workspace 的租约，失败结构化 `workspace_busy`，释放/切换时按引用计数释放；需协调人授权 `src/api.rs` 或统一绑定 helper；新增 A/B 双真实服务 + HTTP 绑定负向测试，断言第二次 201 改为拒绝且项目/租约/用户文件不变 | `store_owner`（新增 HTTP API 用例）、`cli_json`、`inspect_application`、`session_lease`、B08 跨入口写入回归 |
| **普通** | `src/session/transport.rs::serve_until`（`MAX_CONNECTIONS=64`、无 idle 超时/达限不 accept）、`serve_connection` | 真实服务持 workspace 时，打开 64 条只连接不发数据的 Unix socket；运行 `cutline project locate ws --data data` | 空闲连接占满 64 槽后 accept 停止，合法外部只读请求 0.644 s 得 `timeout`；引入连接上限后形成确定性服务拒绝风险（同用户/泄漏客户端） | 为连接建立后的首行/空闲阶段设置短 idle 超时并关闭；达上限时仍 accept 并立即回结构化 `owner_busy` 后关闭（或预留份额）；补 64 idle + 合法请求、idle 自动回收、shutdown 场景测试；保持慢读 shutdown <1 s | `store_owner`、`session_transport`、`internal_tool_auth` + 新并发/idle 测试 |
| **普通** | `src/application/locate.rs::open_project`（先 `acquire_workspace_lease` 再 `open_store`）/ `WorkspaceLease` 创建副作用 | ①空 ws + 独立 flock 持 `data/.lock` → `project open` 返回 `store_locked` 但 ws 新建 `.cutline/{workspace.lease,workspace.lease.owner}`；②同 data 已有绑定且真实服务在线 → `project open` 返回 `workspace_busy` 而非旧 `store_locked` | 失败 open 修改用户工作区（新增 `.cutline` 目录/文件），且同 data 在线 owner 的错误码从 `store_locked` 变为 `workspace_busy`，破坏旧 CLI 失败不变状态与错误码兼容 | 对已存在 data dir 先验证 Store 锁/打开 Store，再取得 workspace lease；对新 data dir 在租约失败时不创建 data dir，对失败前新建的 `.cutline` 采用可证明本任务新建才清理或明确记录并避免写入；补“失败 open 工作区树逐字节不变”和“同 data owner 在线 open 返回 store_locked”测试 | `cli_json`、`inspect_application`、`store_owner` |
| **普通（macOS 静态）** | `src/session/transport.rs::unix_backend::{SockAddrUn, connect_stream, EAGAIN}` | 静态核对 macOS `sockaddr_un`/errno；无 macOS 环境未运行 | macOS 上非阻塞 connect 的 family/len 与 `EAGAIN` 错误，可能无法连接/无法按有界对满 backlog 重试；与作者“macOS 未测”如实声明一致，但代码不应按 Unix 通用通过 | `#[cfg(target_os = "macos")]` 专用 `sockaddr_un { sun_len: u8, sun_family: u8, sun_path }` 并设置 `sun_len`，`EAGAIN=35`；使用平台头/绑定或至少 macOS 编译与实机验证；未验证前明确标 macOS 不通过 | macOS CI/实机 `session_transport`、`store_owner` 慢滴流/满 backlog 最小集 |
| **观察** | `src/session/transport/owner.rs::JobMetrics`、`WorkspaceOwners`、`ensure_workspace_not_owned_for_read`、`open_project_with_store`；`src/session/lease.rs` | 静态检查与并发测试；`queued_jobs` 在 `try_send` 后递增、worker 取出时递减存在短暂下溢可能；只读 lease 探测不校验 `.cutline` 父目录符号链接/属主/mode，且并发独立探测可能短暂锁冲突报 `workspace_busy`；`open_project_with_store` 在服务已持有同 workspace 租约时会自冲突 | 指标非权威/测试观测可能瞬时异常；只读探测路径安全边界弱于写 lease；B08 若直接复用 `open_project_with_store` 会被服务自身 lease 拒绝（作者已交接须复用 `WorkspaceOwners`） | 在 `try_send` 前或在锁内按发送结果更新 metrics/用 saturating 计数；只读探测复用 `prepare` 安全检查且只读打开不写；B08 写入统一走 owner 持有租约的 helper，避免同进程重复 `WorkspaceLease::try_acquire`；补 B08 前评审 | `store_owner`、`session_lease`、B08 跨入口测试 |

## 独立运行命令、计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework2`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r2/`。

| 命令/步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误/0 警告 | `/tmp/opencode/B07-review-r2/check.log` |
| 卡片验证集：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **53 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 23、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored（ignored 为既有 helper） | `/tmp/opencode/B07-review-r2/card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker` | **0** | **153 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 40+1 ignored 既有） | `/tmp/opencode/B07-review-r2/related.log` |
| 全量：`cargo test --locked --no-fail-fast` | **0** | **671 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；lib 55、main 0、集成目标合计；相对第 1 轮 664/11 增 `store_owner` +5 与 lib 单元 +2；11 ignored 均既有 manual/helper） | `/tmp/opencode/B07-review-r2/full.log` |
| 精确 lib 两条：`cargo test --locked --lib worker_panic_is_isolated_and_pool_keeps_serving`、`cargo test --locked --lib shutdown_is_prompt_with_slow_reader_blocked_in_large_write` | **0 / 0** | **1/1 通过、1/1 通过**（各过滤其余 54 条） | `/tmp/opencode/B07-review-r2/lib_panic.log`、`lib_slow.log` |
| 第 1 轮独立探针复跑：`probe_timeout.py`（drip×3、backlog×3、workspace×1、无端点对照） | 探针 0 | drip 3/3 约 0.605–0.606 s 退出 1 `timeout`；backlog 3/3 约 0.603–0.604 s 退出 1 `timeout`；跨 data dir 同 workspace 仅一个服务成功（失败者退出 1 `workspace_busy`）；无端点对照 0.605 s `store_locked` | `/tmp/opencode/B07-review-r2/probe_timeout.py` 与本轮输出 |
| 第 2 轮新探针：`probe_r2_extra.py api|open|cap` + 锁定 Store 的 open 副作用探针 | 探针 0（子进程按预期退出） | API 双服务同 workspace 3/3 成功绕过租约（两次 201、两个 locate 0）；64 idle 连接使合法 locate 0.644 s `timeout`（1/1）；`open` 锁冲突 0.005 s `store_locked` 但创建 `.cutline/{workspace.lease,workspace.lease.owner}`（1/1）；同 data owner 在线 `open` 返回 `workspace_busy`（1/1） | `/tmp/opencode/B07-review-r2/probe_r2_extra.py`、`probe-work/` |
| `cargo test --locked --test edit_application` 连续 5 次 | 0（4 次）/ 101（1 次） | 4 次 15/15；1 次 14 通过 / 1 失败：`fixed_request_id_replay_conflicts_restart_undo_and_new_version` 在 `tests/edit_application.rs:169` `reopen store` 报既有 `.lock` 继承锁冲突 | `/tmp/opencode/B07-review-r2/edit_loop_{1..5}.log`；判断为既有并发测试/fork 继承锁问题，非 B07 改动路径 |
| `git diff --check`、`git diff --cached --check` | **0 / 0** | 无空白错误 | 本轮终端 |

**环境缺项（不扩大通过）**：
- 仅 Linux x86_64 实测；**macOS 未运行/未编译**（且上表已静态发现 macOS 非阻塞 connect 结构/常量问题）；**Windows 仅静态阅读，未编译/未运行**（无 `rustup`、sysroot 仅 `x86_64-unknown-linux-gnu`；命名管道 SDDL/ACL/first-instance/Windows 写超时 no-op 均未验证）。
- 未启动真实 Tauri 桌面壳/真实浏览器 SSE；未跑真实 Pi 活动回合跨入口；无真实 Codex/Claude/Qoder/DSH/OpenCode/WorkBuddy、真实媒体/模型、FCP/FCPXML 真机；未运行前端构建/测试（本卡未改前端）；B08 写入/取消/大响应/预览/SSE 未实现。
- 同用户信任边界仍成立：无每请求令牌/对端凭据，客户端校验到 connect 间存在同用户 TOCTOU；连接上限/idle 与 API 绑定绕过均为本机同用户范围的可复现问题。

## 是否允许下游接手及明确限制

- **当前仍不允许签发 B07 通过，也不允许 B08 把第 2 轮候选当作已验收基线接入写入。** 必须先闭合 HTTP API 绑定绕过 workspace 租约（高；可能需要协调人扩大 B07 写入范围到 `src/api.rs`，或明确要求 B08 首个提交前修复并重新验收 B07），并处理连接上限空闲超时/达限 `owner_busy` 与 `project open` 失败副作用/错误码回归；macOS 静态问题在 macOS 实测前明确不通过。B08 可基于已闭合的协议 v1、`*_with_store` 层、`WorkspaceOwners`/deadline 客户端离线设计写入接口，但不得在未修复候选上声称“同一 workspace 唯一 owner”或“任意空闲/并发连接下读取有界可用”已通过。
- **本轮可保留的已验证结论（仅本机 Linux、第 2 轮五文件哈希）**：慢滴流/满 backlog 真实 CLI 约 0.6 s 结构化 `timeout`；启动/CLI/独立 open 路径跨 data dir 同 workspace 拒绝、崩溃/优雅停机释放租约且文件保留；owner 网关错误码保留；worker panic 隔离与慢读停机 <1 s 单元测试通过；第 1 轮数据目录单 Store、只读 locate/inspect 无 Turn 恢复、端点权限/身份/协议、stale/长路径/无 TCP 仍通过；卡片 53/0/2、相关 153/0/1、全量 671/0/11。**不得扩大**为 HTTP API 路径唯一、macOS/Windows 通过、64 空闲连接下正常服务、失败 open 无副作用或真实桌面/Pi/SSE/宿主/FCP 通过。
- **明确限制**：`open_project_with_store` 不能由已持有租约的 owner 服务直接重复调用（B08 须复用 `WorkspaceOwners` 或新增无自冲突写入接口）；HTTP API 绑定/切换/同步/清理需统一走共享 workspace 租约注册表；`edit_application` 既有 fork/exec 继承 `.lock` 的并行瞬态仍需 B05/A04 侧治理，不应作为 B07 通过依据；同用户信任边界、macOS/Windows 未测、真实环境项继续保留为未验。

---

# B07　独立复核　第 3 轮

- 复核人及被复核候选身份　仍为独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 3 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 3 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs 18a22229adee763cc8e99f24dff394025df1aaac4c2439a2c07b9695a8e4d68c`
  - `src/application/locate.rs 385f1381345eabc9836239a2137ce3ea27f6a17770508543d24e37af9a3a15ed`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`
  - `src/session/transport/owner.rs 1b4290136b7d08d0c89297f2cedc04de3053940cea932abf55e8a8e705ad6e07`
  - `tests/store_owner.rs 75fa57f486edc4cb6f960967dfab8daf42effdc872596568d9d0c26096b89adc`
  - `src/api.rs 2d8b1761a0fa400defd3b32177a4230515f6453de6b59d65f3cff80aee6a06c1`（协调授权最小修改）
- 结论　**返工**。第 2 轮三项必须闭合与 macOS 静态项均已实质性修复并验证：HTTP API 双服务同 workspace 第二方 409 `workspace_busy`、64 空闲/半截连接下合法 CLI 有界成功并回收、Store 锁冲突/同 data owner 在线 `project open` 返回旧 `store_locked` 且工作区无 `.cutline` 副作用、macOS/BSD `sockaddr_un`/errno/path length cfg 静态修正且 Linux 布局测试通过。但发现新的高优先级租约 stale 问题：**workspace 目录被重命名/重建后，`WorkspaceOwners` 仅按路径字符串命中旧租约条目，导致旧服务与新服务同时认为持有同一路径 workspace，旧服务还能在老路径新目录上成功 Sync（3/3）**；另有 API 失败 Bind 残留 `.cutline` 副作用与 `manage_workspace Sync` 旧 400 变新 409 两处异常/回归。当前候选仍不得签发 B07 通过，不允许 B08 作为已验收基线接入写入。
- 复核方式与环境　Linux x86_64 CachyOS；`cargo/rustc 1.101.0`、Node `v26.15.0`、FFmpeg/FFprobe `n9.1`。构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework3`、`CARGO_BUILD_JOBS=3`；清空 `CUTLINE_*`/`OPENAI_API_KEY`。临时探针/数据在 `/tmp/opencode/B07-review-r3/`，未触碰主工作区 `data/` 或真实素材；主工作区仅追加本复核报告，未提交。

## 第 2 轮问题与第 3 轮独立复验

| 复核项 | 本轮独立证据 | 结论 |
|---|---|---|
| 高｜HTTP API 绑定绕过 workspace 租约 | 独立复跑 `probe_timeout.py`/`probe_r2_extra.py api`（rework3 二进制，3/3）：A 服务 `POST /api/projects {workspace_dir:ws}` 返回 201 且 `ws/.cutline` 存在、owner PID=A；B 服务同 workspace 返回 409、`code=workspace_busy`；B 仍存活、`locate data-a` 返回 0，`locate data-b` 返回 3 `project_not_found`；两服务 EOF 退出 0。`tests/store_owner.rs` 新增 27 项中真实双进程 `http_api_workspace_binding_enforces_single_owner_across_services` 与 tower `http_api_tower_router_workspace_lease_switch_clear_release_and_auth` 均通过。 | **已闭合（正常/绑定路径）**；stale/rename 路径见第 3 轮反例 1 |
| 普通｜64 空闲连接使合法 locate `timeout` | 独立复跑 `probe_r2_extra.py cap`：打开 64 条只连接不发数据的 Unix socket，0.2 s 后真实 CLI `project locate` 退出 0、耗时 **0.007 s**、stdout 正常 JSON、服务仍存活（第 2 轮为 0.644 s `timeout`）。作者新增 `owner_idle_connections_do_not_starve_valid_requests_and_are_reclaimed`（64 条空闲+半截请求、CLI 成功、连接被回收、停机 <3 s）通过；`session_transport` 3+1 ignored 通过。 | **已闭合**；350 ms idle 对持久连接的影响见观察项 |
| 普通｜`project open` 失败创建 `.cutline` / 同 data owner 错误码 | 独立探针：外部 `flock` 持 `data/.lock` 时 `project open` 退出 1、0.006 s、`store_locked`，workspace 目录条目仍为空且 `cutline_exists=false`；同 data 真实 owner 在线时 `project open` 退出 1、`store_locked`（`probe_r2_extra.py open`）；无端点 locate 对照 0.604 s `store_locked`。`project_open_failures_have_no_workspace_side_effects_and_preserve_errors` 通过；`cli_json` 15/15 保持。 | **已闭合** |
| 普通（macOS 静态） | `transport.rs` Unix 后端已按 Apple/BSD 与 Linux/其他 Unix 分离 `SockAddrUn` 字段（Apple/BSD `sun_len:u8 + sun_family:u8 + sun_path[104]`，size/offset 断言；Linux `u16 + [u8;108]`），`sun_len` 写入 size、`EAGAIN`/`EINTR` 改用 `io::ErrorKind::{WouldBlock,Interrupted}`，`EINPROGRESS`/`SOL_SOCKET`/`SO_ERROR`/`Nfds` 按平台 cfg，`unix_socket_path_limit` 103/107 同步。Linux 精确运行布局单测 **1/1 通过**；慢滴流/满 backlog **3/3** 约 0.603–0.606 s 结构化 `timeout`；Linux 无回退。静态查看 Apple/BSD 字段与路径限长匹配；**macOS 未编译/未运行**，不写成 macOS 实机通过。 | **静态修正通过；macOS 未验** |
| 第 1/2 轮既有行为 | 卡片验证集 **57/0/2**（`store_owner` 27、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored）；相关 13 目标 **209/0/1**；全量 **676/0/11**；`cargo check` 0；worker panic/慢读停机单测在全量 lib 56 内通过；未改既有测试断言/忽略项；`git diff --check` 0。 | **保持通过** |

## 作者未提供的第 3 轮新反例、输入、输出与复现率

探针：`/tmp/opencode/B07-review-r3/probe_r3_new.py`（真实 `target-B07-review-rework3/debug/cutline`、临时合成目录）。

1. **高｜workspace 目录重命名/重建后陈旧租约条目被按路径复用，同路径出现两个 owner**
   - **输入**：临时 `ws/`、`data-a/`、`data-b/`。先 `project open ws --data data-a` 建绑定，再启动真实服务 A(data-a)；确认 A 持有 `ws/.cutline/workspace.lease`（owner PID=A）。把 `ws` 重命名为 `ws-old`，在原路径新建空目录 `ws`。启动真实服务 B(data-b)，调用 B 的 HTTP `POST /api/projects {"name":"proj-b","workspace_dir":ws}`；然后在 `ws/from-new-b.txt` 放文件，调用 A 的 HTTP `POST /api/projects/<projA>/workspace {"action":"sync"}`。
   - **期望**：`ws` 已是新目录 inode，A 的租约只绑定旧目录 inode；A 不应继续视为持有新路径 workspace；B 取得新目录租约后，A 的 Sync/Bind/Clear 应识别陈旧并重新探测/返回 `workspace_busy`，同一路径不能有两个 owner。
   - **实际**（连续 3 次均相同，3/3）：B `POST /api/projects` 返回 201，新目录 `.cutline/workspace.lease.owner` 的 PID=B；A 仍存活且 `WorkspaceOwners` 中旧 key 仍为同一 canonical 路径字符串；A 的 `manage_workspace sync` 返回 **200** 并扫描/更新新目录（未返回 `workspace_busy`）；两服务均存活，随后各自 EOF 退出 0。复现率 **3/3**。
   - **定位**：`src/session/transport/owner.rs::WorkspaceOwners::{acquire_if_absent,retain,reconcile_refs,is_held,release,release_workspace}` 全部以 `fs::canonicalize(path)` 的路径字符串作为 map 键，只判断 `leases.contains_key(&canonical)`，不校验当前目录/租约文件的 `(dev, ino)` 是否仍是取得锁时的对象。目录被替换后：
     1. 新目录 canonical 字符串相同 → `acquire_if_absent` 直接返回 `Ok(false)`，跳过 OS `WorkspaceLease::try_acquire`，误判“已持有”；`is_held` 同；
     2. `release`/`release_workspace` 先 `fs::canonicalize`，若旧路径已被移走/删除则返回 `false`，陈旧 `HeldWorkspace` 永不删除、引用计数/租约条目泄漏到服务停机；若原路径重建后又按同键命中，放大成双 owner；
     3. 旧锁实际锁在 `ws-old/.cutline/workspace.lease` 的旧 inode 上，对新 `ws` 无排他作用。

2. **普通｜API `manage_workspace Bind` 同步失败后在新 workspace 留下 `.cutline` 文件**
   - **输入**：真实服务 A(data)，`POST /api/projects {"name":"p"}` 建未绑定项目 201；把项目目录 `data/projects/<id>` 权限改 0555 使 `project.json` 更新失败；调用 `POST /api/projects/<id>/workspace {"action":"bind","path":ws}`（ws 为全新空目录）。
   - **期望**：失败返回结构化错误，项目不绑定，租约引用释放且 workspace 不被创建/修改任何 `.cutline` 文件；临时获取失败完全回滚。
   - **实际**：返回 400（`Permission denied .../project.json` 临时文件），`project.json` 的 `workspace_dir` 仍为 null，租约锁已释放（外部 `flock` 可取得），但 `ws/.cutline/{workspace.lease,workspace.lease.owner}` 被创建并保留（`cutline_exists=true`）。复现率 **1/1（确定性）**。与第 2 轮修复的 `project open` 锁冲突副作用同类，但发生在 API 写路径同步失败后；作者残留第 6 点承认未对租约获取后的底层 I/O 失败做 `.cutline` 残留验证。`manage_workspace`/`create` 在项目创建或 sync 失败后的路径也可能按同一模式留下 `.cutline`，建议一并覆盖。

3. **普通｜`manage_workspace Sync` 在 workspace 目录被删除后由旧 400 变 409 `workspace_lease_error`**
   - **输入**：真实服务 `POST /api/projects {"name":"p","workspace_dir":ws}` 201；`rmdir/rmtree ws` 删除已绑定工作区目录；调用 `POST /api/projects/<id>/workspace {"action":"sync"}`。
   - **期望**：旧 API 路由状态码/错误形状兼容（第 2 轮同输入实测为 400 `{"error":"找不到目录：<ws>"}`），或若有意改变需在接口文档/状态码契约明确。
   - **实际**：返回 409 `{"code":"workspace_lease_error","error":"workspace_lease_error: 无法取得工作区独占租约","message":"无法取得工作区独占租约"}`；同输入用第 2 轮旧二进制复测确认旧行为 400 `{"error":"找不到目录：..."}`。原因：新 `manage_workspace::Sync` 先 `owners.acquire(&current)`，路径不存在使 `canonical_workspace` 失败并映射成 `workspace_lease_error`，早于旧 `sync_workspace_locked` 的 400。且 `canonicalize` 失败使旧租约条目无法释放（与反例 1 同源泄漏）。复现率 **1/1**。

## 问题表（第 3 轮）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高** | `src/session/transport/owner.rs::WorkspaceOwners`（map 仅按 canonical path 字符串；`acquire_if_absent`/`retain`/`reconcile_refs`/`is_held`/`release`/`release_workspace`）；`src/api.rs::{create,manage_workspace}` | 启动 A 绑定 `ws`（A 持旧目录租约）→ `mv ws ws-old` → `mkdir ws` → 启动 B 并 HTTP `POST /api/projects {workspace_dir:ws}` 得 201（owner PID=B）→ A HTTP `POST .../workspace {action:"sync"}` 返回 200 | 同路径新目录由 B 持 OS 锁的同时，A 按陈旧路径键误判仍持有并成功 Sync/写 workspace；两服务同时为同一路径 owner；目录消失时陈旧引用/锁条目泄漏到停机；B08 写入将产生并发写/双游标风险 | `HeldWorkspace` 记录取得租约时的 workspace/lease 文件身份 `(dev, ino)`（或打开目录 fd 的 identity）；`acquire_if_absent`/`is_held`/`release` 对当前路径重新 stat/打开校验，身份不一致或路径缺失时移除陈旧项并释放旧锁，再按当前目录走 `WorkspaceLease::try_acquire`（被占则 `workspace_busy`）；`release` 找不到路径也要能按存储身份清理；新增 rename/recreate、rename 后 Clear/Bind、崩溃重启测试 | `store_owner`（新增 stale/rename 回归）、`session_lease`、`cli_json`、`inspect_application`、B08 跨入口写测试 |
| **普通** | `src/api.rs::manage_workspace` Bind（以及 `create` 租约后失败路径） | 服务内创建未绑定项目 → `chmod 0555 data/projects/<id>` → HTTP Bind 新 `ws` 返回 400、项目 workspace_dir 仍 null、租约已释放，但 `ws/.cutline/{workspace.lease,workspace.lease.owner}` 保留 | API 失败调用在用户 workspace 留下 `.cutline` 目录/文件，违反“失败/回滚无工作区副作用；不写租约”的严格预期 | 在获取租约前对项目可写性/更新可行性做无副作用预检（或设计可证明安全的失败清理：仅清理本请求新建且无等待者的 `.cutline` 文件，不得删除既有锁文件）；覆盖 Bind/Sync/create 各失败点；新增失败后 workspace 树逐字节不变断言 | `store_owner`（新增 API 失败副作用用例）、`cli_json`、`inspect_application`、`session_lease` |
| **普通** | `src/api.rs::manage_workspace` Sync（先 `owners.acquire` 再旧同步校验） | 服务绑定 `ws` 后删除 `ws` 目录 → HTTP `action:"sync"` | 旧 API 404/400 契约变为 409 `workspace_lease_error`（旧二进制 400 `{"error":"找不到目录..."}`），旧客户端按状态码/错误形状分支失败；且陈旧条目无法释放 | 对当前绑定路径先做 canonical/存在性检查并保留旧 `ApiError::bad` 语义（或明确版本化迁移），需要取得租约时区分“目录不存在/不可访问”和真实锁占用；同时清理陈旧 map 项；新增删除目录后的回归断言（旧状态码/错误形状） | `store_owner`、`cli_json`、`speech_api`、`speech_application` |
| **观察** | `src/session/transport.rs` 350 ms idle deadline；`WorkspaceOwners` 持久连接/进程级注册表；`Window/BSD` cfg | 复跑清理/连接测试与静态阅读：350 ms idle 在本次所有发现/连接测试中足够（CLI locate 0.007 s）；macOS/BSD 静态布局/errno 修正，Linux 布局单测 1/1；Windows 仍静态；`Edit_application` 既有 fork 继承 `.lock` 1/5 历史观察 | 合法长连接若空闲 >350 ms 会被服务主动关闭，B08/外部复用 `OwnerClient` 连接需在每次请求前重连/处理 `Disconnected`，否则可能被误判为服务错误；静态/未测平台不能扩大为实机通过；`edit_application` 属既有 B05/A04 范围 | 在 B08 明确“每请求连接/重连策略”并加长空闲/复用测试，或让 OwnerClient 在断开时按剩余 deadline 重连；macOS 至少编译与最小 socket 测试、Windows 单独验证后再扩大；保留 `edit_application` 并行 fork/继承 `.lock` 记录交 B05/A04 | `store_owner`、`session_transport`、`cli_json`、`build/test` 全量 |

## 独立运行命令、计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework3`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r3/`。

| 命令/步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误/0 警告 | `/tmp/opencode/B07-review-r3/check.log` |
| 卡片验证集：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **57 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 27、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored（ignored 均既有 helper） | `/tmp/opencode/B07-review-r3/card.log` |
| 相关回归：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker --test speech_api --test speech_application --test mcp_media_boundaries --test mcp_export_safety` | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 40+1 ignored 既有） | `/tmp/opencode/B07-review-r3/related.log` |
| 全量：`cargo test --locked --no-fail-fast` | **0** | **676 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；lib 56、main 0、集成目标 620；忽略均既有 manual/helper） | `/tmp/opencode/B07-review-r3/full.log` |
| 精确布局单测：`cargo test --locked --lib session::transport::unix_backend::tests::sockaddr_un_layout_matches_platform -- --exact` | **0** | **1/1 通过**（其余 55 filtered） | `/tmp/opencode/B07-review-r3/lib_layout.log` |
| 第 1/2 轮探针复跑：`probe_timeout.py`（drip×3、backlog×3、workspace×1）与 `probe_r2_extra.py`（api×3、open×1、cap×1） | 探针 0 | drip 3/3 0.605–0.606 s 退出 1 `timeout`；backlog 3/3 0.603–0.605 s 退出 1 `timeout`；跨 data dir 同 workspace 仅一个服务成功、失败 `workspace_busy`；API 3/3 A=201/B=409/cutline 目录存在/A locate=0/B locate=3 `project_not_found`；同 data owner open=`store_locked`；64 idle 后 CLI locate 0/0.007 s；无端点 locate 0.604 s `store_locked`；外部 flock open 0.006 s `store_locked` 且 workspace 无 `.cutline` | `/tmp/opencode/B07-review-r3/probe_timeout.py`、`probe_r2_extra.py` 与本轮输出 |
| 第 3 轮新反例探针：`probe_r3_new.py rename` ×3、`failbind`、`syncmissing`；第 2 轮旧二进制对照 `syncmissing` | 探针 0 | rename 3/3：B create 201、新 ws owner PID=B、A sync 仍 200、双服务存活；failbind：Bind 400、`.cutline` 两个文件残留、lease 可再取得、project workspace_dir=null；syncmissing：新二进制 409 `workspace_lease_error`，第 2 轮二进制同输入 400 `{"error":"找不到目录..."}` | `/tmp/opencode/B07-review-r3/probe_r3_new.py`、`probe-work/` |
| `git diff --check`、`git diff --cached --check` | **0 / 0** | 无空白错误 | 本轮终端；未改主工作区除本报告 |

**环境缺项（不扩大通过）**：
- 仅 Linux x86_64 实测；**macOS 未编译/未运行**：Apple/BSD `SockAddrUn`/`sun_len`/errno/路径长度仅静态核对 + Linux 布局单测，不宣称 macOS 实机通过；Windows 仍无 `rustup`/Windows target，仅静态阅读，命名管道 SDDL/ACL/连接驱逐/写超时 no-op 未验证。
- 未启动真实 Tauri 桌面壳/真实浏览器 SSE/真实 Pi 活动回合；无真实 Codex/Claude/Qoder/DSH/OpenCode/WorkBuddy、真实媒体/模型、FCP/FCPXML 真机；未运行前端构建/测试（本卡未改前端）；B08 写入/取消/大响应/预览未实现。
- 同用户信任边界仍成立；350 ms idle 对长连接复用的行为未在 B08 路径验证；`edit_application` 既有 fork/exec 继承 `.lock` 并行瞬态未修改，沿用前轮 1/5 观察并作为 B05/A04 范围外记录，不把本轮全量通过当作其已根治。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 把第 3 轮候选当作已验收基线接入写入。** 必须先修复高优先级 stale workspace 租约条目（含路径身份校验/缺失路径清理）并补 rename/recreate 回归；建议同轮修复 API 失败 Bind 的 `.cutline` 副作用与 `manage_workspace Sync` 缺失目录的状态码/错误形状兼容。修复后需复跑卡片验证集、相关 13 目标、全量、macOS 静态/实机条件及新增 stale/failure 用例；B08 可在限制下继续离线准备写入接口与取消/重放测试，但不得在未修复候选上声称“同 workspace 唯一 owner/失败无副作用/旧 HTTP 状态码兼容”通过。
- **本轮可保留的已验证结论（仅本机 Linux、第 3 轮六文件哈希）**：第 1 轮总 deadline/慢滴流/满 backlog ~600 ms 结构化 `timeout`；第 2 轮 API 正常跨服务同 workspace 唯一绑定、64 idle 连接下合法读取成功并回收、`project open` 失败无 `.cutline` 副作用且同 data owner `store_locked`、owner 网关错误码保留、worker panic/慢读停机；第 3 轮 `src/api.rs` 鉴权、切换/清除/释放、tower 路由测试与 Linux 布局单测通过；卡片 57/0/2、相关 209/0/1、全量 676/0/11。**不得扩大**为 rename/recreate 路径唯一、API 失败无 `.cutline` 副作用、工作区删除后 HTTP Sync 旧码兼容、macOS/Windows 通过或真实桌面/Pi/SSE/宿主/FCP 通过。
- **明确限制**：`WorkspaceOwners` 目前按 canonical 路径字符串而非目录/租约 inode 身份持有；`api.rs` 新增 409 结构化错误形状只用于 workspace 租约冲突，其他旧 `ApiError` 形状保持；350 ms idle 会关闭空闲长连接，B08 复用 `OwnerClient` 必须定义重连/请求级超时；同用户信任边界、macOS/Windows 未测、真实环境项继续保留为未验；`open_project_with_store` 自冲突与 B08 必须复用 `WorkspaceOwners` 的约束不变。

---

# B07　独立复核　第 4 轮

- 复核人及被复核候选身份　仍为独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 4 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 4 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs aea5bf076b0180bb09b31b2c95fcd055293e0500ba94b7c45e4293e709f36fa6`
  - `src/application/locate.rs 054e791e062b4d75687e093678a2ec0dd485de82a48a78af167f38da0ab77fe4`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（本轮未改）
  - `src/session/transport/owner.rs 4399b689858c171789c449d3e4b1304032b780ad3aadf7d29e44ff6660914f87`
  - `tests/store_owner.rs 9dafe2c627940f7e3cdcbddb4e6642741ad0d8b1ee9bcafea30d32a5e90d745c`
  - `src/api.rs 76f1f78f1739f332091823c1efd4677b586bc2d51044665f34bfba130ae12756`
- 结论　**返工**。第 3 轮三项问题在正常输入下均已闭合：workspace 根目录 rename/recreate 后 A 对旧路径新目录的 Sync/Bind/Clear/Create/owner 读均返回结构化 `workspace_busy` 且不破坏 B；API Bind/Sync/Create 失败对**新建** `.cutline` 的回滚生效；删除目录后的 `manage_workspace Sync` 恢复旧 400 error-only。但新实现的 `/proc/self/fd/<root_fd>/.cutline/...` 稳定路径仍按**当前目录名解析 `.cutline`**：A 的旧租约在 `.cutline` 目录被替换/改成符号链接后释放时，`WorkspaceLease::drop` 的 `clear_owner_record` 会穿过替换后的 `.cutline`：① 若 `.cutline` 是指向任意目录的符号链接且其中存在普通文件 `workspace.lease.owner`，A 的 stale 释放会**截断工作区外任意该名文件**（4/4 实测 `victim-keep-me` → 空）；② 若 `.cutline` 被换成 B 的新 `.cutline`，A 的 stale 释放会把 B 有效 owner 记录从 115 字节截断为 0（B 仍持锁并继续服务）。另发现失败回滚会清空**预置非空** lease/owner 文件字节而非逐字节保留。当前候选仍不得签发 B07 通过，不允许 B08 作为已验收基线接入写入。
- 复核方式与环境　Linux x86_64 CachyOS；`cargo/rustc 1.101.0`、Node `v26.15.0`、FFmpeg/FFprobe `n9.1`。构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework4`、`CARGO_BUILD_JOBS=3`；清空 `CUTLINE_*`/`OPENAI_API_KEY`。临时探针/数据在 `/tmp/opencode/B07-review-r4/`，未触碰主工作区 `data/` 或真实素材；主工作区仅追加本复核报告，未提交。

## 第 3 轮问题与第 4 轮独立复验

| 第 3 轮问题 | 本轮独立证据 | 结论 |
|---|---|---|
| 高｜workspace rename/recreate 后旧租约按路径复用 | 独立复跑第 3 轮探针 `probe_r3_new.py rename`（rework4）：B create 201、新 ws `.cutline/workspace.lease.owner` PID=B、A HTTP Sync **409 `workspace_busy`**、`both_alive=true`；A owner locate/inspect/Bind/Clear/Create 与 A 停机保留 B owner 由作者新增 `workspace_owner_stale_identity_after_rename_recreate_is_rejected_and_released_safely` 与 `workspace_owner_release_cleans_moved_and_deleted_directories_without_leaks` 覆盖并通过；`store_owner` 30 项通过。代码核对 `WorkspaceOwners` 已保存目录/lease `(dev,ino)` + 根目录 `File` 句柄，根路径替换检测、缺失路径 lexical lookup 与 release/停机清理在根目录层面闭合。 | **根目录 rename/recreate 已闭合**；`.cutline` 目录自身被替换时未闭合（见反例 1） |
| 普通｜API Bind 失败残留新建 `.cutline` | 独立复跑第 3 轮探针 `probe_r3_new.py failbind`（rework4）：Bind 返回 400 error-only，`cutline_exists=false`、`cutline_entries=[]`、`workspace_dir_persisted=null`、重试成功；作者 `api_failure_rollback_cleans_only_new_cutline_and_sync_keeps_old_status_shapes` 通过（新建 `.cutline`、已有空 lease/owner、已有哨兵、只读 workspace、create 失败）。 | **新建 `.cutline` 回滚已闭合**；预置非空 lease/owner 字节保持见反例 2 |
| 普通｜`manage_workspace Sync` 缺目录旧 400 变 409 | 独立 `probe_r3_new.py syncmissing`（rework4）：删除已绑定 ws 目录后 Sync 返回 **400**、响应仅 `{"error":"找不到目录：<ws>"}`（无 `code`），与第 2 轮旧二进制一致；作者新增测试还校验 stale map 清理 `held_count()==0`、重建目录 Sync 200 再持有。 | **已闭合** |
| 第 1/2/3 轮回归 | 独立复跑第 1/2/3 轮探针（rework4）：慢滴流 0.605 s、满 backlog 0.605 s 结构化 `timeout`；跨 data dir 同 workspace 仅一个服务成功、另一 `workspace_busy`；HTTP API A=201/B=409、A locate=0/B locate=3 `project_not_found`、两服务存活；同 data owner `open` 返回旧 `store_locked`；64 idle 后 CLI locate 0.011 s 成功；外部 flock open `store_locked`、工作区无 `.cutline`；无端点 locate 0.604 s `store_locked`。卡片 60/0/2、相关 209/0/1、全量重跑 679/0/11、`cargo check` 0；`src/session/transport.rs` 与第 3 轮哈希一致；未改旧测试断言/忽略项。 | **保持通过** |

## 作者未提供的第 4 轮新反例、输入、输出与复现率

探针：`/tmp/opencode/B07-review-r4/probe_r4_new.py`（真实 `target-B07-review-rework4/debug/cutline`、临时合成目录）。

1. **高｜`.cutline` 目录被替换/改成符号链接后，旧服务释放旧租约穿过替换路径截断新 owner/工作区外文件**
   - **输入 A（符号链接 → 工作区外受害文件）**：`project open ws --data data-a` 建项目并启动真实服务 A（A 持有 `ws/.cutline/workspace.lease`）。把 `ws/.cutline` 重命名为 `ws/.cutline-old`，在 workspace 外建 `victim/` 并在其中放普通文件 `victim/workspace.lease.owner`（内容 `victim-keep-me`），创建符号链接 `ws/.cutline -> victim`。触发 A 的 `POST /api/projects/<pidA>/workspace {"action":"sync"}`（A 检测到 lease 身份不匹配，进入 stale 清理并释放旧租约）。
   - **期望**：A 应只释放旧 `.cutline-old` 的旧锁/旧 owner，绝不触碰替换后的 `ws/.cutline`、符号链接目标或新 owner 记录；`ws/.cutline` 保持符号链接、victim 文件字节不变。
   - **实际**（独立探针 + 循环共 **4/4**）：A Sync 返回 409 `workspace_lease_error`（预期结构化拒绝），但 `victim/workspace.lease.owner` 从 14 字节 `victim-keep-me` 被**截断为 0 字节**（`victim_after=""`、`victim_after_len=0`），符号链接仍存在，服务仍存活。依据 `WorkspaceLease::drop` 的 `clear_owner_record(owner_path)`：`owner_path` 为 `/proc/self/fd/<workspace_root_fd>/.cutline/workspace.lease.owner`；`/proc/self/fd/<root>` 只固定了 workspace 根目录，`.cutline` 仍按当前目录项解析；`identity_matches_current` 虽识别 `.cutline` 为 symlink/身份不匹配，但 `release_held` 仍调用 `drop(lease)`，由 `clear_owner_record` 跟随该符号链接截断受害普通文件。触发路径也可以是 A 优雅停机 `release_all`（同样直接 drop 旧 lease），不仅 Sync。
   - **输入 B（替换为 B 服务新 `.cutline`，清除活 owner 记录）**：A 持旧 `ws/.cutline` 后 `mv ws/.cutline ws/.cutline-old`；启动真实服务 B(data-b) 并 HTTP `POST /api/projects {"workspace_dir":ws}` → 201，B 在新 `ws/.cutline` 创建 lease/owner（owner PID=B，115 字节）并持锁；随后 A 对绑定项目 HTTP Sync。
   - **期望**：A 旧租约释放只影响旧 `.cutline-old`；B 仍为新 `.cutline` 唯一 owner，其 `workspace.lease.owner` 字节/PID 与新 workspace 树保持不变。
   - **实际**（确定性 1/1）：A Sync 返回 409 `workspace_busy`，但 B 的 `ws/.cutline/workspace.lease.owner` 从 **115 字节被清空为 0**（`new_owner_pid_before=490868` → `new_owner_pid_after=null`）；B 仍存活且仍持有 OS 锁（外部 `flock` 不可取得，`b_lease_lock_free=false`），随后 B Sync 仍返回 200。说明锁排他尚在，但新 owner 记录被旧实例破坏；与“不改新目录/不删新 owner 记录”直接冲突。
   - **定位与最小修复**：`owner.rs::HeldWorkspace` 只保存 workspace 根目录句柄，未固定 `.cutline` 目录/owner 文件身份；`WorkspaceLease` 的 `path`/`owner_path` 用根 fd 路径拼接 `.cutline`，Drop 时经当前 `.cutline` 名称重新解析并调用 `clear_owner_record`。必须让 lease/owner 清理绑定原 `.cutline`（及 owner 文件）的 inode/句柄，例如保留 `.cutline` 目录 `File` 句柄并以 `/proc/self/fd/<cutline_fd>` 作为 lease 目录锚点，或在释放/清理前校验 `.cutline` 目录、lease 文件、owner 文件 `(dev,ino)` 且不跟随任何符号链接，不匹配则不触碰当前路径（必要时给 `WorkspaceLease` 增加按已打开文件句柄清理或禁止路径清理的最小接口，需协调授权 `session/lease.rs` 或等价设计）；`cleanup_after_failed_release` 的 `remove_file` 同样禁止经替换/符号链接 `.cutline` 执行。新增测试：替换 `.cutline` 为符号链接到含 `workspace.lease.owner` 的受害目录（A Sync 与 A 停机）后受害字节/链接不变；替换为 B 的新 `.cutline` 后 A Sync/停机均保持 B owner 字节与锁。

2. **普通｜API 失败 Bind 回滚未保留预置非空 lease/owner 字节**
   - **输入**：workspace 预置 `.cutline`（0700）内非空 `workspace.lease`（`{"stale":"lease-bytes"}`）与 `workspace.lease.owner`（`{"stale":"owner-bytes"}`），两者 0600，模拟前次崩溃遗留 stale 元数据；真实服务内建未绑定项目，`chmod 0555 data/projects/<id>`，HTTP `POST /api/projects/<id>/workspace {"action":"bind","path":ws}` 触发同步失败跨过租约获取。
   - **期望**：Bind 返回 400、项目不绑定、锁释放，且预置 lease/owner 作为“预置其他文件/实例文件”保留原字节，工作区树/字节前后一致。
   - **实际**（确定性 1/1）：`bind_status=400`，但 `lease_unchanged=false`、`owner_unchanged=false`，两个文件均从原非空内容被清零（`lease_after_len=0`、`owner_after_len=0`）。原因：`WorkspaceLease::try_acquire` 获取时按既有语义覆盖/在 Drop 时清空 lease/owner 元数据，`LeaseFootprint` 只记录文件是否存在、不保存原字节，回滚仅按 `*_created` 决定是否删除，不恢复预置内容。作者测试 (b) 仅使用空 lease/owner 文件，未覆盖非空 stale 元数据。最小修复：在获取前安全读取/锁存预置 lease/owner 原字节与 inode，若本请求失败且引用归零、lease 仍为同一 inode 且可重新锁定时原子恢复原字节；或若协调人确认受管 `.cutline` 元数据不适用“字节不变”契约，需明确写入文档/契约并从“预置文件逐字节保留”要求中排除，不得默默清空自称保持树字节一致。补非空预置元数据失败回滚测试。

## 问题表（第 4 轮）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高** | `src/session/transport/owner.rs::WorkspaceOwners::{release_held,acquire_new,cleanup_after_failed_release}` + `WorkspaceLease::drop`/`clear_owner_record` 路径（`/proc/self/fd/<root>/.cutline/...`） | A 持 `ws/.cutline` 租约 → `mv ws/.cutline ws/.cutline-old` → ①`ln -s victim ws/.cutline`（victim 内有普通文件 `workspace.lease.owner`）→ A HTTP Sync 或停机；②启动 B 并 HTTP bind `ws`（B 新建 `.cutline` 持锁写 owner）→ A Sync/停机 | ①旧服务释放旧租约时跟随被替换的 `.cutline` 符号链接截断 workspace 外任意同名普通文件（4/4 victim 字节被清空）；②清空新 owner B 的 115 字节 owner 记录（PID 丢失）而 B 仍持锁服务；违反不触碰新目录/新 owner、路径安全及 stale 清理语义 | 释放旧 lease/清理 owner 必须绑定原始 `.cutline`/owner inode（保留 `.cutline` dir fd 或 owner file handle；清理前校验 `.cutline`/lease/owner 的 dev/ino，不跟随符号链接，不匹配则不触碰路径）；`release_failed_acquisition` 清理同理。若需 `WorkspaceLease` 支持句柄清理，协调授权 `session/lease.rs` 最小改动；新增 symlink 受害与替换 `.cutline` 保留新 owner 的 A Sync/A 停机测试 | `store_owner`（新增两项回归）、`session_lease`、`cli_json`、`inspect_application`、B08 跨入口 |
| **普通** | `src/session/transport/owner.rs::WorkspaceOwners::{acquire_new,cleanup_after_failed_release,release_held}` + `LeaseFootprint` | 预置 `.cutline` 0700 + 非空 `workspace.lease`/`workspace.lease.owner`（stale JSON）→ 项目目录 0555 → HTTP Bind 新 ws 返回 400 | 项目未绑定、锁已释放，但预置 lease/owner 非空字节被清零，违反失败回滚“预置其他文件/实例文件保留、工作区树/字节前后一致” | 获取前保存预置 lease/owner 原字节与 inode，失败回滚在确认同一 inode 且未被他方持有时原子恢复；或经协调明确契约例外并同步测试/文档；新增非空预置元数据失败用例断言字节不变 | `store_owner`、`session_lease` |
| **观察** | `src/application/locate.rs`/`api.rs` 旧 400 顺序；`WorkspaceOwners` fd/refcount；macOS/Windows 静态 | 独立探针：Sync 删除 ws 后 400 error-only；15 次 failed Bind 后服务 `/proc/<pid>/fd` 21→21，10 次 workspace bind 切换后稳定 23（仅当前 workspace dir+lease 两个句柄，无累积）；rename/recreate 根目录 3/3 拒绝 `workspace_busy`；macOS `/dev/fd`/Windows fallback 仅静态 | 本轮旧错误码/鉴权/新 `.cutline` 清理/fd 在当前路径无泄漏；macOS/BSD `/dev/fd` 与 Windows identity 回退未实测；`.cutline` 目录替换与新 owner 元数据是剩余高优先级缺口 | 修复高/普通问题后复验 fd 在 stale/symlink/停机路径同样稳定；macOS 编译+rename/symlink 测试、Windows 实机另记；保留 B08 350 ms 重连/每请求新连接限制 | `store_owner`、`session_transport`、`session_lease`、`cli_json`、全量 |

## 独立运行命令、计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework4`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r4/`。

| 命令/步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误/0 警告 | `/tmp/opencode/B07-review-r4/check.log` |
| 卡片验证集：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **60 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 30、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored | `/tmp/opencode/B07-review-r4/card.log` |
| 相关回归（13 目标）：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker --test speech_api --test speech_application --test mcp_media_boundaries --test mcp_export_safety` | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 1 ignored 既有） | `/tmp/opencode/B07-review-r4/related.log` |
| 全量首次：`cargo test --locked --no-fail-fast` | **101** | 编译阶段失败，未进入测试：`failed to write query cache ... No space left on device (os error 28)`（根卷仅余约 147 MB）；记录为环境缺项，非产品断言失败 | `/tmp/opencode/B07-review-r4/full.log` |
| 清理本复核前几轮自建目录 `target-B07-review`、`target-B07-review-rework2`、`target-B07-review-rework3` 后全量重跑：`CARGO_INCREMENTAL=0 cargo test --locked --no-fail-fast` | **0** | **679 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；lib 56、main 0、集成目标 623；忽略均既有 manual/helper） | `/tmp/opencode/B07-review-r4/full_retry.log` |
| 第 1/2/3 轮探针复跑：`probe_timeout.py`（drip/backlog/workspace）、`probe_r2_extra.py`（api/open/cap）、`probe_r3_new.py`（rename/failbind/syncmissing） | 探针 0 | drip 0.605 s、backlog 0.605 s 退出 1 `timeout`；workspace 仅一个服务成功、另一 `workspace_busy`；API A=201/B=409/lease 文件存在/A locate=0/B locate=3 `project_not_found`；同 data owner open=`store_locked`；64 idle locate=0/0.011 s；open 外部锁=`store_locked` 且无 `.cutline`；rename A Sync=409 `workspace_busy`；failbind Bind=400 且 `cutline_exists=false`；syncmissing Sync=400 error-only | `/tmp/opencode/B07-review-r4/probe_timeout.py`、`probe_r2_extra.py`、`probe_r3_new.py` 及输出 |
| 第 4 轮新反例探针：`probe_r4_new.py cutline`（循环 4 次 symlink victim + 替换 `.cutline` owner）与 `leasebytes`；fd 探针 | 探针 0 | symlink victim 4/4 被截断为 0 字节；替换 `.cutline` 后 B owner 115→0 字节但 B 锁仍在、B Sync 200；预置非空 lease/owner 失败 Bind 后均变 0 字节；fd 统计：failed Bind 15 次 21→21，bind 切换后 23（仅当前 dir+lease 两个句柄） | `/tmp/opencode/B07-review-r4/probe_r4_new.py`、`probe-work/` |
| `git diff --check`、`git diff --cached --check` | **0 / 0** | 无空白错误 | 本轮终端；主工作区仅追加本报告 |

**环境缺项（不扩大通过）**：
- 仅 Linux x86_64 实测；**macOS 未编译/未运行**：Apple/BSD `SockAddrUn`/errno/路径长度及新增 `/dev/fd/<fd>` 稳定路径为静态代码，未验证 rename/.cutline symlink；Windows 仅静态/未编译，`FileIdentity` 为路径回退，不提供 dev/ino rename 检测，命名管道分支未验证。
- 首次全量因根卷空间耗尽在编译阶段退出 101；仅删除本复核前几轮自行创建的 B07 review 旧 target 目录后重跑通过，未删除他人文件或产品文件。
- 未启动真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合；无真实 Codex/Claude/Qoder/DSH/OpenCode/WorkBuddy、真实媒体/模型、FCP 真机；未跑前端构建/测试（本卡无前端变更）；B08 写入/取消/大响应未实现；`edit_application` 既有 fork/exec `.lock` 瞬态仍按 B05/A04 范围外记录，本轮 related/全量均通过。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 把第 4 轮候选当作已验收基线接入写入。** 必须先修复高优先级 `.cutline` 替换/符号链接下旧租约释放穿越路径破坏新 owner/外部文件（需固定原始 `.cutline`/owner 句柄或严格 inode 校验，不得经当前 `.cutline` 名称解析/跟随链接；可能需协调授权 `session/lease.rs` 最小改动）以及预置非空 lease/owner 字节回滚问题；修复后复跑卡片 60/0/2、相关 13 目标 209/0/1、全量 679/0/11 及新增 symlink/替换/非空元数据回归。B08 可在限制下继续离线准备写入接口与取消/幂等/重连测试，但不得在未修复候选上声称“stale 释放不破坏新 owner/工作区外文件”“失败回滚逐字节保留”或“macOS/Windows 通过”。
- **本轮可保留的已验证结论（仅本机 Linux、第 4 轮六文件哈希）**：workspace 根目录 rename/recreate 后 A 的 Sync/Bind/Clear/Create/owner 读均结构化拒绝且不改新根目录/B 锁；目录移走/删除后释放/停机清理无 map/refcount/fd 累积泄漏（已测路径）；API Bind/Sync/Create 失败对新建 `.cutline`/lease/owner 的回滚、已有哨兵保留与重试；删除工作区后 Sync 恢复旧 400 error-only 并清理 stale；第 1/2/3 轮全部探针与回归仍通过。**不得扩大**为 `.cutline` 自身替换/符号链接安全、预置非空内部元数据字节不变、macOS/Windows 通过或真实桌面/Pi/SSE/宿主/FCP 通过。
- **明确限制**：`WorkspaceLease` 的内部路径清理仍与 workspace 根 fd 下 `.cutline` 名称绑定，未固定 `.cutline` inode；受管 `.cutline` 元数据在失败获取时按既有 lease 语义被清空；350 ms idle 关闭空闲长连接，B08 必须每请求新鲜连接或按剩余 deadline 重连幂等重试；同用户信任边界、macOS/Windows 未测、真实环境项继续保留为未验；`open_project_with_store` 自冲突与 B08 必须复用服务 `WorkspaceOwners` 的约束不变。

---

# B07　独立复核　第 5 轮

- 复核人及被复核候选身份　仍为独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 5 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 5 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs bfd709dbfe38fb94095704605ae84d6083837fded82269f4005a69b0605b8a1a`
  - `src/application/locate.rs b29fee780d9a94770c4441700bb10e2387e6d7ff4132a523c1cdb23cf3e8b9d4`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（本轮未改）
  - `src/session/transport/owner.rs 6a178a9fa63a266068319744dfc60d2618618aa88419978dce7f9aef069bd97c`
  - `tests/store_owner.rs 08bd631992f3b4a539f038a12c5ae7ad7dbbb9e37118422e07a00aeeedfa52b0`
  - `src/api.rs 57d27a4c1dba19450e78ec0bd13c0b2c8f4d18e6ee633d1c81cb81a6df06315c`
  - `src/session/lease.rs f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`（与 G1 基线哈希一致，未被 B07 本轮/历轮修改）
- 结论　**返工**。第 4 轮两项问题在作者已写场景下确认闭合：`.cutline` rename+符号链接 victim 时 A Sync 不再截断 victim（独立 3/3 保持 `victim-keep-me`）；替换为 B 的新 `.cutline` 时 A Sync 返回 409 `workspace_busy` 且 B owner 115 字节/PID/锁/B Sync 200 保持；预置非空 lease/owner 字节 24/24 保留；`PinnedWorkspaceLease` 以 root/`.cutline`/lease/owner 打开句柄操作，Linux fd 稳定。**但新发现高优先级并发提交缺口：`Owners::commit` 不重新校验当前路径的 `.cutline`/租约身份。** API Bind 的慢同步期间把 `.cutline` 改名并由 B 服务取得新 `.cutline` 后，A 的 `commit` 仍向旧 `.cutline-old` 写入 owner 并返回 **200**，B 返回 201，两个项目同时绑定同一 `workspace_dir`（3/3）；另有获取阶段早失败修改预置 `.cutline` 目录权限（0755→0700）、绑定已落盘后同步失败留下未提交租约且后续 Sync 200 不 commit、停机删除已绑定项目的 `.cutline` 两项普通问题。当前候选仍不得签发 B07 通过，不允许 B08 作为已验收基线接入写入。
- 复核方式与环境　Linux x86_64 CachyOS；`cargo/rustc 1.101.0`、Node `v26.15.0`、FFmpeg/FFprobe `n9.1`。构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework5`、`CARGO_BUILD_JOBS=3`；清空 `CUTLINE_*`/`OPENAI_API_KEY`。临时探针/数据在 `/tmp/opencode/B07-review-r5/`，未触碰主工作区 `data/` 或真实素材；未删除他人/主工作区文件；主工作区仅追加本复核报告，未提交。

## 第 4 轮问题与第 5 轮独立复验

| 第 4 轮问题 | 本轮独立证据 | 结论 |
|---|---|---|
| 高｜旧租约释放穿越替换后的 `.cutline` 截断 victim/清空新 owner | 独立复跑 `probe_r4_new.py`（rework5）：① `.cutline` rename→symlink victim（victim 内 `workspace.lease.owner`=`victim-keep-me`）→A Sync 返回 409 `workspace_lease_error`，**3/3** `victim_bytes` 保持 `victim-keep-me`、symlink 仍存在；② 替换为 B 的新 `.cutline`：B HTTP create 201、新 owner PID=B 115 字节，A Sync 409 `workspace_busy`，owner 字节 115→115、PID 不变、`b_lease_lock_free=false`（B 仍持锁）、B Sync 200，两服务 EOF 退出 0。代码核对：`PinnedWorkspaceLease` 持有 `root_handle`/`cutline_dir`/`lease_file`/`owner_file` 四个打开句柄；`Drop`/`rollback_in_place` 只对打开文件句柄 `set_len`/restore/`sync_all`/`unlock`，新文件 unlink 通过 `cutline_dir` 描述符路径并校验 `(dev,ino)`；不再经 workspace 路径拼接 `.cutline` 做清理。作者新增 `workspace_owner_stale_cutline_replacement_never_touches_victim_or_new_owner` 等 33 项用例通过。 | **已闭合（Linux 实测；macOS/Windows 静态/未测）** |
| 普通｜预置非空 lease/owner 字节在失败回滚被清空 | 独立 `probe_r4_new.py leasebytes`（rework5）：预置非空 lease/owner（0600，24 字节 stale JSON）→项目目录 0555→HTTP Bind 返回 400，`lease_unchanged=true`、`owner_unchanged=true`、两文件仍 24 字节；作者 `api_and_open_failures_preserve_preexisting_nonempty_lease_and_owner_bytes` 覆盖预置 0400/0444、open/startup 失败、inode/mode/bytes、重试成功，及 hardlink/symlink 拒绝，均通过。 | **已闭合（Linux 实测）**；新发现早失败目录权限与未提交 commit 路径见下 |
| 第 1–4 轮回归 | 独立复跑前轮全部探针（rework5）：慢滴流 0.605 s、满 backlog 0.605 s 退出 1 结构化 `timeout`；跨 data dir 同 workspace 仅一方服务就绪、另一退出 1 `workspace_busy`；HTTP API A=201/lease true/B=409/两服务存活/A locate=0/B locate=3 `project_not_found`；同 data owner `open` 返回旧 `store_locked`；64 idle 后 CLI locate **0.012 s** 退出 0；rename/recreate A Sync 409 `workspace_busy`；Bind 0555 失败 400、`cutline_exists=false`；Sync 删除目录 400 error-only `{"error":"找不到目录：..."}`。`src/session/transport.rs` 哈希未变；`src/session/lease.rs` 未修改；`tests/store_owner.rs` 相对第 4 轮仅追加（删除行 0），无旧断言弱化/跳过。 | **保持通过** |

## 作者未提供的第 5 轮新反例、输入、输出与复现率

探针：`/tmp/opencode/B07-review-r5/{probe_concurrent_swap.py,probe_bind_late_fail.py}`（真实 `target-B07-review-rework5/debug/cutline`、临时合成目录）。

1. **高｜慢同步期间 `.cutline` 被替换，`commit` 不校验身份，A 仍返回成功并保留绑定**
   - **输入**：新建 temp `ws/`，放入 10000 个 `n*.txt` 拉长 `sync_workspace_locked` 扫描窗口；启动真实服务 A(data-a)，HTTP `POST /api/projects {"name":"proj-a"}` 建未绑定项目；后台线程调用 A `POST /api/projects/<pidA>/workspace {"action":"bind","path":ws}`；主线程轮询到 `ws/.cutline` 出现即 `mv ws/.cutline ws/.cutline-old-a`；随后启动真实服务 B(data-b) 并 HTTP `POST /api/projects {"name":"proj-b","workspace_dir":ws}`；等待 A Bind 完成并再调用 A 的 `Sync`。
   - **期望**：`owners.commit(&valid)` 在发布 owner/返回成功前重新校验当前路径仍指向持有身份的 `.cutline`/lease/owner；发现 `.cutline` 已被替换、当前路径由 B 持有时，A Bind 必须以 `workspace_busy`/`workspace_stale` 等结构化失败结束（并回滚/不报告绑定成功），不能把 owner 发布到旧 `.cutline-old`，也不能留下 A/B 项目同时绑定同一 ws。
   - **实际**（连续 **3/3**，`swapped_during_bind=true`）：A Bind 返回 **200**（body 含 project），B create 返回 **201**；B 在新 `ws/.cutline` 持锁且 owner PID=B、115 字节；`ws/.cutline-old-a` 仍存在且 `workspace.lease.owner` 为 115 字节（A 的 commit 已向旧目录发布）；`a_project_bound_to_ws=true`；A 的下一次 Sync 才返回 409 `workspace_busy`（此时才按 stale 清理旧租约）；A/B 均存活至 EOF 退出 0。两个服务的同步在 10000 文件 workspace 上并发运行，且两个项目均绑定同一 ws。
   - **根因定位**：`src/session/transport/owner.rs::WorkspaceOwners::commit` 仅 `lookup_key` 后直接 `held.lease.commit()`，未调用 `identity_matches_current(&held.canonical, &held.identity)`；`PinnedWorkspaceLease::commit` 也只操作已固定句柄，不校验当前目录项仍为原 `.cutline`。`src/api.rs` 在 sync 成功返回前调用 `owners.commit(&valid)` 并把 `Ok` 当成功；`lib.rs::bind_startup_workspace` 同样在成功路径 commit。并发/中途替换 `.cutline` 时 `commit` 返回 `Ok`，API 报成功。
   - **最小修复**：`WorkspaceOwners::commit` 在持有锁内先校验 `identity_matches_current`（含当前根目录/`.cutline`/lease/owner inode 与类型；若已 stale 则移除并按原句柄 rollback/release 旧 guard，再探测当前路径返回 `workspace_busy`/`workspace_stale`/`workspace_lease_error`，不得返回 `Ok`）；`PinnedWorkspaceLease::commit` 对当前路径不匹配拒绝发布；API Bind/Create/Sync/startup 在 `commit` 失败时不得保留“新绑定已落盘但返回失败”的半提交状态（保存原 `workspace_dir`/`workspace_files` 快照或按事务回滚项目，至少不能返回成功）；`commit` 前也可在同步前后各做一次身份检查。新增并发替换 `.cutline` 的慢 Bind/Sync 回归（A Bind 非 200、仅 B 拥有 ws，或 A 明确回滚）。

2. **普通｜获取阶段早失败修改预置 `.cutline` 目录权限（0755→0700）**
   - **输入**：workspace 预置 `.cutline` 目录 mode **0755**，其中 `workspace.lease` 是指向 `victim.txt`（内容 `victim-keep`）的符号链接；启动真实服务（data）并 HTTP `POST /api/projects {"name":"p","workspace_dir":ws}` 触发 `PinnedWorkspaceLease::acquire_with_root`。
   - **期望**：非法/符号链接租约被 409 `workspace_lease_error` 拒绝，预置目录/文件/victim 的字节、inode、**mode** 均保持；victim 不被写。
   - **实际**（确定性 1/1）：返回 409 `workspace_lease_error`、victim 保持 `victim-keep`、symlink 保持、无 owner 创建，但 `ws/.cutline` 权限从 **`0o755` 变为 `0o700`**（`before_mode=0o755` → `after_mode=0o700`）。对照事务路径（合法空 lease/owner + 0755 `.cutline`，项目目录 0555 使同步失败）：Bind 400 后 `.cutline` mode 恢复 `0o755`，说明 `rollback_in_place` 正常；缺陷在 `acquire_with_root` 取得目录后、构造 `PinnedWorkspaceLease`/transaction 之前的早返回分支（`open_pinned_file` 符号链接/硬链接/权限错误、`try_lock` Busy/Error、owner 文件打开错误、序列化错误等）只 `set_permissions` 收紧目录为 0700，却未恢复 `cutline_original_permissions`。
   - **最小修复**：在 `acquire_with_root` 所有 `Err` 早返回（包括 `cutline_dir` 打开后、`lease_open`/`owner_open`/`try_lock`/序列化失败）通过已打开的 `cutline_dir` 句柄恢复 `cutline_original_permissions`（仅当目录为预置、非本次创建且 inode 仍匹配；本次创建目录仍按原逻辑移除）；或把目录权限变更纳入 RAII 事务 guard，保证任何失败自动恢复。新增预置 `.cutline` 0755/0500 + symlink/hardlink/Busy/owner error 的 mode/bytes/inode 前后断言。

3. **普通｜绑定已落盘后同步失败留下未提交租约；后续 Sync 200 不 commit，停机删除已绑定项目的 `.cutline`**
   - **输入**：真实服务 A(data) + 未绑定项目 P；workspace 放 6000 个文件；后台线程调用 A `POST /api/projects/<P>/workspace {"action":"bind","path":ws}`；主线程 watcher 轮询 `data/projects/<P>/project.json`，一旦 `workspace_dir == ws`（初次绑定已持久化）立即 `chmod 0555` 项目目录，使 `sync_workspace_locked` 末尾 `workspace.update` 写 `workspace_files` 失败。
   - **期望**：绑定/同步失败必须事务性回滚（要么项目绑定与租约一并回滚并返回错误，要么确认绑定有效则 commit 发布 owner）；后续成功 Sync/停机后 `.cutline`/owner 状态与绑定一致；预置非空元数据不在失败/停机时被错误清除。
   - **实际**（**2/2**）：Bind 返回 400（Permission denied 临时文件）、`workspace_dir_persisted=true`、`ws/.cutline` 存在但 lease/owner 均为 0 字节（未 commit）；恢复权限后 HTTP Sync 返回 **200**，但 `owner_size_after_sync=0`、`lease_size_after_sync=0`（`api.rs` Sync 仅在 `newly_acquired` 时调用 `commit`，此处 `acquire_if_absent` 返回 false）；随后服务优雅停机，`cutline_exists_after_stop=false`（未提交 guard 的 `rollback_in_place` 删除本次创建 `.cutline` 目录及文件），而项目 manifest 仍绑定 `ws`。若 `.cutline` 预置非空元数据，则停机 rollback 会恢复旧 stale 字节而非正常空 lease/owner。`RunningServer::bind_startup_workspace` 在绑定已落盘后同步失败的失败路径同理（结果 Err 时无条件 `release_failed_acquisition`）。
   - **根因定位**：延迟 commit 后，`HeldWorkspace` 未记录 “committed” 查询/补提交接口；`api.rs` `manage_workspace Sync` 仅在 `newly_acquired` 才 `commit`；`manage_workspace Bind`/`create` 失败在 `bound==true` 时故意不回滚 lease，却也不 commit；`PinnedWorkspaceLease::Drop` 对未提交 guard 一律 `rollback_in_place`（删除本次创建文件/恢复预置字节），即使项目已绑定。
   - **最小修复**：为租约显式跟踪 committed 状态并在 `WorkspaceOwners` 提供幂等 `commit_if_uncommitted`/查询；`manage_workspace Sync`（及任何后续成功写操作）对已持有未提交租约补 commit；`Bind`/`create`/startup 失败若项目绑定已落盘且不回滚绑定，则必须 commit 租约，否则必须回滚项目 `workspace_dir`/`workspace_files`/相关 manifest 状态与租约，二者选一保持事务原子；未提交 guard Drop 不得删除/恢复已绑定项目仍需要的租约文件；补“同步末尾盘失败后重试/停机”确定性和启动失败测试。

## 问题表（第 5 轮）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高** | `src/session/transport/owner.rs::WorkspaceOwners::commit`、`PinnedWorkspaceLease::{commit,acquire_with_root}`；`src/api.rs::create/manage_workspace`；`src/lib.rs::bind_startup_workspace` | 10000 文件 ws 上 A HTTP Bind 慢同步；轮询到 `ws/.cutline` 后 `mv ws/.cutline ws/.cutline-old-a`；启动 B HTTP create `ws` 201；A Bind 返回 200、A 旧目录 owner 115 字节、A/B 项目均绑定 ws；A 下一次 Sync 才 409 `workspace_busy` | 锁被替换后 `commit` 未校验当前身份仍返回成功并发布旧目录 owner；两个服务可同时报告绑定成功并在同一 ws 上并发同步/后续写入，破坏事务原子性与唯一所有者成功语义（3/3） | `WorkspaceOwners::commit` 锁内校验当前根/`.cutline`/lease/owner inode 与类型，stale 时安全释放旧 guard 并返回 `workspace_busy`/`workspace_stale`/`workspace_lease_error`；`PinnedWorkspaceLease::commit` 不发布 stale；commit 失败时 API/startup 回滚或保持一致项目绑定；新增慢 Bind/Sync 并发替换 `.cutline` 测试断言 A 不返回 200、仅 B 拥有绑定/锁 | `store_owner`（新增并发 commit stale 回归）、`cli_json`、`inspect_application`、`session_lease`、B08 跨入口 |
| **普通** | `src/session/transport/owner.rs::PinnedWorkspaceLease::acquire_with_root` 早返回分支（lease/owner打开、try_lock Busy/Error、序列化、cutline_dir 打开/校验） | 预置 `.cutline` mode 0755 + `workspace.lease` symlink→victim；HTTP create workspace_dir=ws 返回 409 `workspace_lease_error` | 失败请求把预置 `.cutline` 目录 mode 从 0755 改为 0700，victim 未写但目录权限未恢复；违反预置权限/mode 在失败路径保持 | 所有获取早返回在 inode 匹配且非本次创建时通过 `cutline_dir` 句柄恢复 `cutline_original_permissions`（或 RAII 目录权限 guard）；仅本次创建目录按原逻辑移除；覆盖预置 0755/0500 + symlink/hardlink/Busy/owner error 的 mode/bytes/inode 断言 | `store_owner`（新增早失败权限回归）、`session_lease` |
| **普通** | `src/session/transport/owner.rs::WorkspaceOwners::{commit,Drop}`、`HeldWorkspace`；`src/api.rs::manage_workspace::Sync/Bind`；`src/lib.rs::bind_startup_workspace` | 6000 文件 ws；watcher 在 `project.json` 写入 `workspace_dir` 后 `chmod 0555` 项目目录使 sync 末尾失败；Bind 400 但 `workspace_dir` 持久化、`.cutline` lease/owner 0 字节；恢复权限 Sync 200 后 owner/lease 仍 0 字节；停机 `.cutline` 被删除而项目仍绑定 ws（2/2） | 已绑定项目在失败 Bind + 成功 Sync 后仍持有未提交租约，owner sidecar 不发布；停机 rollback 删除新建 `.cutline`（或恢复预置 stale 字节）而非正常已提交语义；破坏“成功后才原子提交/失败回滚”事务一致性 | `WorkspaceOwners` 暴露 committed 状态/幂等 `commit_if_uncommitted`；Sync 等成功写路径对已持有未提交租约补 commit；Bind/create/startup 失败若绑定已落盘则二选一：提交租约或回滚项目绑定/清单（不得半提交）；未提交 Drop 不破坏已绑定项目租约；补 chmod 同步末尾失败 + Sync + 停机的确定性测试 | `store_owner`（新增延迟失败/重试/停机回归）、`cli_json`、`inspect_application`、`session_lease` |
| **观察** | `PinnedWorkspaceLease` 提交/回滚/锁序；`src/session/lease.rs` 未改；macOS/BSD `/dev/fd`、Windows fallback | 独立探针与静态阅读：`.cutline` symlink victim 3/3 保持；B owner 115 字节/PID/锁/B Sync 200 保持；预置非空 lease/owner 24/24 保留；事务路径 0755 `.cutline` 失败恢复 0755；30 次失败 Bind 后服务 fd 20/20/20 稳定（成功绑定后 +4 句柄符合 root/cutline/lease/owner）；`lease.rs` 哈希 `f3da5863…` 与 G1 一致未修改；`commit` 无 parent dir fsync、rollback `restore_pinned_file`/unlink 错误静默忽略、极窄同用户 TOCTOU 与 `WorkspaceLease` 公共 API 兼容仍按既有边界 | 当前已测路径无 fd/refcount 泄漏；延迟 commit 窗口内外部 Busy 可读到旧/空 owner；commit 失败回调/回滚未注入底层写失败；macOS `/dev/fd` 与 Windows 路径回退未编译/运行，不扩大通过；350 ms idle/重连限制与 B08 约束保持 | 修复高/普通后复验 fd 与 `.cutline` 权限/commit 状态；macOS 实机/socket/rename 测试与 Windows 单独验证后再扩大；B08 必须显式 commit/处理 uncommitted/stale 身份，每请求新鲜连接或 deadline 内重连重放，禁止直接 `WorkspaceLease::try_acquire`/`Store::open`/新增 TCP/删抢占 `.lock`/`.cutline`/端点 | `store_owner`、`session_transport`、`session_lease`、`cli_json`、全量 |

## 独立运行命令、计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework5`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r5/`。

| 命令/步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误/0 警告 | `/tmp/opencode/B07-review-r5/check.log` |
| 卡片验证集：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **63 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 33、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored（既有 helper） | `/tmp/opencode/B07-review-r5/card.log` |
| 相关回归（13 目标）：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker --test speech_api --test speech_application --test mcp_media_boundaries --test mcp_export_safety` | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 1 ignored 既有） | `/tmp/opencode/B07-review-r5/related.log` |
| 全量：`cargo test --locked --no-fail-fast` | **0** | **682 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；lib 56、main 0、集成目标 626；忽略均既有 manual/helper） | `/tmp/opencode/B07-review-r5/full.log` |
| 第 1–4 轮探针复跑：`probe_timeout.py`（drip/backlog/workspace）、`probe_r2_extra.py`（api/open/cap）、`probe_r3_new.py`（rename/failbind/syncmissing）、`probe_r4_new.py`（cutline/leasebytes） | 探针 0 | drip 0.605 s、backlog 0.605 s 退出 1 `timeout`；workspace 仅一个服务成功/另一 `workspace_busy`；API A=201/B=409/A locate=0/B locate=3 `project_not_found`；同 data owner open=`store_locked`；64 idle locate 0.012 s rc0；rename/recreate A Sync=409 `workspace_busy`；failbind Bind=400 `cutline_exists=false`；syncmissing Sync=400 error-only；`.cutline` rename+symlink victim 3/3 `victim-keep-me` 不变/链接保留；替换新 `.cutline` B owner 115→115 字节、PID 不变、锁仍占用、B Sync 200；预置非空 lease/owner 失败 Bind 24/24 字节、unchanged=true | `/tmp/opencode/B07-review-r5/probe_timeout.py`、`probe_r2_extra.py`、`probe_r3_new.py`、`probe_r4_new.py` 及对应输出 |
| 第 5 轮新反例探针：`probe_concurrent_swap.py` ×3、`probe_bind_late_fail.py` ×2、`probe-work/cutline-mode-early-fail` 与 `mode-transaction`、fd 稳定性探针 | 探针 0 | 并发置换 3/3：A Bind=200、B create=201、新 `.cutline` owner PID=B、A `.cutline-old-a` owner 115 字节、A 项目绑定 ws=true、A 下次 Sync 409 busy；延迟失败 2/2：Bind 400、`workspace_dir_persisted=true`、`.cutline` lease/owner 0 字节、Sync 200 后仍 0、停机 `cutline_exists=false`；早失败 1/1：0755→0700，victim/symlink 保持；事务路径 0755 保持 0755；fd 批次 failed Bind 20/20/20 稳定，成功绑定 +4 句柄 | `/tmp/opencode/B07-review-r5/probe_concurrent_swap.py`、`probe_bind_late_fail.py` 与本轮输出 |
| `git diff --check`、`git diff --cached --check` | **0 / 0** | 无空白错误 | 本轮终端；主工作区仅追加本报告 |

**环境缺项（不扩大通过）**：
- 仅 Linux x86_64 实测；**macOS/BSD 未编译/未运行**：`PinnedWorkspaceLease` 的 `/dev/fd/<fd>` 目录/文件句柄锚点、O_NOFOLLOW/收紧/发布路径、Apple/BSD sockaddr/errno 仅静态；**Windows 未编译/未运行**：目录句柄不可用，`FileIdentity` 为路径/无 dev-ino 回退，命名管道/ACL/rename 身份保护未验证。
- 未启动真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合；无真实 Codex/Claude/Qoder/DSH/OpenCode/WorkBuddy、真实媒体/模型、FCP 真机；未跑前端构建/测试（本卡无前端变更）；B08 写入/取消/大响应未实现；`edit_application` 既有 fork/exec `.lock` 并行瞬态未修改，按 B05/A04 范围外记录（本轮 related/全量均通过）。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 把第 5 轮候选当作已验收基线接入写入。** 必须先修复高优先级 `commit` 不校验当前 `.cutline`/lease/owner 身份导致并发替换后 A 仍返回成功、双服务双绑定并在同 workspace 并发同步的问题；同轮修复早失败目录权限恢复、延迟失败未提交租约与后续成功不 commit/停机删除已绑定项目 `.cutline` 的事务缺口。修复后复跑卡片 63/0/2、相关 13 目标 209/0/1、全量 682/0/11、全部前轮探针与新增并发/延迟失败/权限/commit 回归。B08 可在限制下继续离线准备接口、取消、幂等/重放与重连测试，但不得在未修复候选上声称“commit 校验身份”“并发替换安全”“失败/停机绑定与租约一致”或“macOS/Windows 通过”。
- **本轮可保留的已验证结论（仅本机 Linux、第 5 轮六文件哈希）**：`PinnedWorkspaceLease` 四句柄固定在已测场景下使 `.cutline` rename+symlink victim / 替换新 `.cutline` 的 A Sync 与停机不再截断 victim/新 owner，B owner 115 字节/PID/锁/B Sync 200 保持；预置非空 lease/owner 字节 24/24 在 Bind 失败回滚保持；预置只读 0400/0444 与 hardlink/symlink 拒绝、事务路径目录权限恢复；第 1–4 轮全部探针与旧回归（deadline/慢滴流/满 backlog、跨 data dir 同 workspace、HTTP 双服务 409、64 idle、`project open` 旧 store_locked/无 `.cutline`、rename/recreate 身份拒绝、删除目录 Sync 旧 400、无 TCP、stale/长路径/断开）均通过；`src/session/lease.rs` 未修改。**不得扩大**为 commit-time 身份/并发安全、所有早失败权限保留、延迟失败事务一致、macOS/Windows 通过或真实桌面/Pi/SSE/宿主/FCP 通过。
- **明确限制**：延迟 commit 窗口内未发布/旧 owner sidecar 可见；`commit`/`rollback_in_place` 底层 I/O 失败错误未注入，目录 fsync 缺失、同用户极窄 TOCTOU 与 uncommitted guard 删除新 lease 文件与等待者竞态仍属残留观察；350 ms idle 关闭长连接，B08 必须每请求新鲜连接或按剩余总 deadline 重连幂等重试；`WorkspaceOwners` 的 `commit` 需与 `acquire_if_absent/retain/reconcile_refs` 的未提交状态配套；`open_project_with_store` 自冲突与 B08 不得直接调用 `WorkspaceLease::try_acquire`/`Store::open`/新增 TCP/删除抢占 `.lock`/`.cutline`/端点文件的约束不变；macOS/Windows/真实环境项继续保留为未验。

---

# B07　独立复核　第 6 轮

- 复核人及被复核候选身份　仍为独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 6 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 6 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs 4899cfa1d5d84b6a5d4ad7790858ea477a72716cf41275acde29745303fad480`
  - `src/application/locate.rs c523d3f56a65520de9e1dd3c220e0e2b1c51fcc524a233d5b1a8927fe991c577`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（本轮未改，与 files-r5 一致）
  - `src/session/transport/owner.rs fb2ba8212b88401f696d0ef77b96592c4f9382f6e24a8aee778dfd3b1274bfd8`
  - `tests/store_owner.rs 6b1f17c554e8d127973ee50b89c74bea36d12854a2dc1aed7ad0471bd1a88980`
  - `src/api.rs e248dee2183e325374d79ad85a3213ef333af8ca6fbbf192ce749f3419885b8b`
  - `src/session/lease.rs f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`（未修改）
- 结论　**返工**。第 5 轮三项问题在作者已写场景下确认闭合：慢 Bind 中途 `.cutline` 换为 B 新目录时 A 返回 409 且项目回滚未绑定、B 201/owner/PID/锁保持；早失败 `.cutline` 0755/0555/0500/0400 + symlink 保持原位/victim；延迟 sync 失败后 owner 115 字节已提交、Sync 200、停机保留 `.cutline`。**但 `WorkspaceOwners::commit` 对缺失 map key/entry 直接返回 `Ok(())`，而并发的 owner 只读请求在检查到 stale `.cutline` 时会从同一注册表移除并释放在途未提交 guard：慢 Bind 期间 `.cutline` 被改名 → 外部 CLI locate 返回 `workspace_stale` 并 prune 条目 → A Bind 的 commit 因无条目返回 Ok → A Bind **200** 且项目持久绑定、无租约，随后 B create **201** 拥有新 `.cutline`（3/3）**。当前候选仍不得签发 B07 通过，不允许 B08 作为已验收基线接入写入。
- 复核方式与环境　Linux x86_64 CachyOS；`cargo/rustc 1.101.0`、Node `v26.15.0`、FFmpeg/FFprobe `n9.1`。构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework6`、`CARGO_BUILD_JOBS=3`；清空 `CUTLINE_*`/`OPENAI_API_KEY`。临时探针/数据在 `/tmp/opencode/B07-review-r6/`，未触碰主工作区 `data/` 或真实素材；未删除他人/主工作区文件；主工作区仅追加本复核报告，未提交。

## 第 5 轮问题与第 6 轮独立复验

| 第 5 轮问题 | 本轮独立证据 | 结论 |
|---|---|---|
| 高｜慢 Bind `.cutline` 被 B 新目录替换后 `commit` 未校验身份仍 200 | 独立探针 `probe_swap_fixed.py`（rework6）：10000 文件 ws，A 慢 Bind 中 `mv .cutline .cutline-old-a` 并由 B create `ws` 201；A Bind 返回 **409** body `{"code":"workspace_stale",...}`、A manifest `workspace_dir` 回滚为 **null**、B 201/owner115/存活；作者新增 `workspace_slow_bind_identity_swap_is_rejected_without_double_binding` 通过；`WorkspaceOwners::commit`/`PinnedWorkspaceLease::commit` 已先做 root/`.cutline`/lease/owner 四项身份校验。**但加入并发 owner read 后同一场景仍可绕过（见第 6 轮反例）**。 | **无并发 prune 路径已闭合；owner read 并发 prune 路径未闭合** |
| 普通｜获取早失败修改预置 `.cutline` 权限 | 独立探针：`.cutline` mode 0755/0555/0500/0400 + `workspace.lease`→victim symlink，API create 均返回 409 `workspace_lease_error`，`mode_after` 分别保持 0o755/0o555/0o500/0o400，victim 保持 `vkeep`（0400 目录不可遍历时 link 校验需恢复0755后验证）；0755 case 链接仍 true。作者 `workspace_lease_early_failures_restore_preconfigured_cutline_mode_and_victim` 覆盖 + Busy 0400 通过。 | **已闭合（Linux 实测）** |
| 普通｜绑定落盘后 sync 失败留未提交租约/0 owner/停机删 `.cutline` | 独立 `prior_probes.py late`（rework6）：6000 文件 ws watcher 在 `project.json` 写入 `workspace_dir` 后 `chmod 0555`；Bind 400、`manifest_bound=true`、owner 115 字节已提交；恢复权限 Sync 200、owner 仍 115；优雅停机 `cutline_after_stop=true`；作者 late bind + startup 两项回归 37 项内通过。 | **已闭合（Linux 实测）** |
| 第 1–5 轮回归 | 独立 `prior_probes.py all`（rework6）：drip 0.604 s、backlog 0.606 s 退出 1 `timeout`；无端点 0.585 s `store_locked`；跨 data/HTTP API A=201/B=409 `workspace_busy`/owner 存在/A locate0/B locate3 `project_not_found`；同 data owner open=`store_locked`；外部锁 open=`store_locked` workspace 空无 `.cutline`；64 idle locate 0.01 s rc0；rename/recreate B201/A409 `workspace_busy`；failbind 400 无 `.cutline`/workspace_dir null；syncmissing 400 旧 error-only；替换新 `.cutline` B owner 115→115 锁占用；symlink victim `victim-keep-me` 保持；预置非空 lease/owner 24/24 保持；fd 10 次失败 Bind 21→20（无增长）稳定；`session/lease.rs` 哈希未变、`transport.rs` 未变、tests 相对 files-r5 删除行 0、无旧断言弱化/跳过。 | **保持通过** |

## 作者未提供的第 6 轮新反例、输入、输出与复现率

探针：`/tmp/opencode/B07-review-r6/probe_owner_prune.py`（真实 `target-B07-review-rework6/debug/cutline`、临时合成目录）。

1. **高｜owner 只读请求 prune 在途未提交租约后，`commit` 对缺失条目返回 Ok，A Bind 200 且项目绑定/无锁，B 随后 201 取得同一 workspace**
   - **输入**：新建 `ws/` 含 12000 个 `n*.txt` 扩大慢同步窗口；启动真实服务 A(data-a)，HTTP `POST /api/projects {"name":"p"}` 建未绑定项目 P（201）；后台线程执行 A `POST /api/projects/<P>/workspace {"action":"bind","path":ws}`；主线程轮询到 `ws/.cutline` 出现（A 已取得未提交 Pinned 租约）即 `mv ws/.cutline ws/.cutline-old-a`；随后运行外部真实 CLI `cutline project locate ws --data data-a`（经 owner 通道读取）；等待 A Bind 完成；再启动真实服务 B(data-b) 执行 HTTP `POST /api/projects {"name":"proj-b","workspace_dir":ws}`，最后调用 A 的 `POST /api/projects/<P>/workspace {"action":"sync"}` 并读 A manifest。
   - **期望**：外部 owner 读取在 `.cutline` 被替换后返回 `workspace_stale`/`workspace_busy` 并拒绝即可；A 的在途 Bind 必须知道租约已被 pruned/stale，`commit` 不能返回 `Ok`；A Bind 应返回结构化失败并回滚项目未绑定，不能留下“返回成功且绑定持久化但无租约/无锁”的状态；B 不应能在 A 报成功后立即无冲突取得同一 ws。
   - **实际**（连续 **3/3**）：`renamed_during_bind=true`；CLI locate 退出 1、stderr `{"ok":false,"error":{"code":"workspace_stale",...}}`（owner read 的 `check_held_identity` 检测到 `.cutline` 身份不匹配，`leases.remove` 并 drop 未提交 guard，释放旧 OS 锁/回滚旧 `.cutline-old-a` 中新建文件）；A Bind 仍完成并返回 **200**（project body），`a_project_bound=true`，但 `ws/.cutline` **不存在**（`cutline_exists_after=false`，A 已无持有租约/锁）；B create 返回 **201**（新 `.cutline`+owner）；A 下一次 Sync 才返回 409 `workspace_busy`，`a_still_bound=true`。两服务随后 EOF 退出 0。
   - **根因定位**：`src/session/transport/owner.rs::WorkspaceOwners::commit` 开头：
     - `let Some(key) = Self::lookup_key(&leases, workspace_dir).cloned() else { return Ok(()); };`
     - `let Some(held) = leases.get(&key) else { return Ok(()); };`
     当在途操作持有的唯一 map 条目被 `OwnerContext`/`check_held_identity`（或 `remove_if_stale`/`is_held`/`ref_count`/`release`/`release_failed_acquisition`）因 stale 移除后，API Bind/Sync/Create 在成功后调用 `owners.commit(&valid)` 得到 `Ok(())`，误以为已校验并提交；`api.rs` 据此返回 200/201 并保留已写入 manifest 的绑定。`WorkspaceOwners` 也没有 in-flight 操作引用，owner 只读可释放正在被慢同步使用的 guard（虽然旧锁/旧目录本已 stale，但调用方必须失败而非成功）。
   - **最小修复**：① `WorkspaceOwners::commit` 在 `lookup_key`/`get` 缺失时必须返回结构化错误（`workspace_stale`/`workspace_busy`/`workspace_lease_error`，按当前路径探测），绝不返回 `Ok(())`；所有调用方（`api.rs` create/Bind/Sync、`lib.rs` startup、`locate.rs`/open）在 commit Err 时走既有快照恢复/回滚并返回错误，不得保留绑定。② 为 WorkspaceOwners 条目/操作增加 in-flight 跟踪或本地租约 pin（操作期间 stale 检查可标记 stale/拒绝新请求但不得直接 drop 在途 guard；操作结束再清理/回滚），或至少在 acquire 后返回可校验的 lease token 并在 commit 时校验相同 token/entry 存在且身份匹配；owner read 与 API 操作共享注册表需协调。③ 增加确定性的“慢 Bind/ Sync 中 `.cutline` 改名 + 并发 owner locate/inspect/API 只读 prune → A 必须 409 且回滚未绑定，B 之后仍 201”回归，并覆盖 commit 幂等/缺失 key/多项目同 workspace refs>1。当前已写 `workspace_slow_bind_identity_swap...` 未包含并发 owner read prune。

## 问题表（第 6 轮）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高** | `src/session/transport/owner.rs::WorkspaceOwners::commit`（lookup_key/get 缺失返回 `Ok(())`）、`OwnerContext`/`WorkspaceOwners::{check_held_identity,remove_if_stale,is_held}` 与在途 API `commit` 的交互；调用方 `src/api.rs::{create,manage_workspace}`、`src/lib.rs::bind_startup_workspace`、`src/application/locate.rs::open_project_bound` | 12000 文件 ws；A HTTP Bind 未绑定项目慢同步；轮询到 `ws/.cutline` 后 `mv ws/.cutline ws/.cutline-old-a`；外部 CLI `project locate ws --data data-a` 得 `workspace_stale`；A Bind 随后返回 **200** 且 manifest 绑定 ws、无 `.cutline`/租约；B HTTP create `ws` 返回 **201**；A 下次 Sync 409 `workspace_busy`（3/3） | 并发 owner 只读 prune 在途未提交租约后，A 的 commit 误报成功，API 返回 200/201 并持久化项目绑定但服务已无该 workspace 租约/锁；B 可同时成功拥有新 `.cutline` 与同 workspace，破坏唯一所有权/事务成功语义，后续 A 请求才 409；可在慢操作并发只读下稳定复现 | `WorkspaceOwners::commit` 缺失 key/entry 必须返回当前路径对应的结构化错误（`workspace_stale`/`workspace_busy`/`workspace_lease_error`），绝不返回 Ok；调用方 commit Err 必须恢复项目快照/回滚绑定并返回错误；增加 in-flight pin/token（owner stale 检查不得在操作期间静默 drop 正在提交的 guard，或 commit 校验 token/entry 存在与身份）；补慢 Bind/Sync 中 `.cutline` 改名 + 并发 owner locate/inspect prune 的确定性回归，断言 A 409/未绑定、B 201/owner/锁保持 | `store_owner`（新增 owner-prune 并发回归）、`cli_json`、`inspect_application`、`session_lease`、B08 跨入口 |
| **普通（观察）** | `src/session/transport/owner.rs::WorkspaceOwners::commit` 错误分支（移除整个 entry 忽略 refs>1）、`PinnedWorkspaceLease::commit` 身份/权限边界；`src/api.rs`/`lib.rs`/`locate.rs::restore_project_snapshot` | 静态核对：`commit` 在 stale/Io 错误时 `leases.remove(&key)` 丢弃条目，即使同 workspace 有多个项目 `refs>1`，未按调用者 ref 释放/保留其他绑定；`restore_project_snapshot` 恢复完整 `Project` 快照（含 previews/turns/assets）而非仅 sync 触碰字段，并把 import 产生的媒体文件留在磁盘（孤儿）；`open_project_bound`/`bind_startup_workspace` 在 sync 成功后 `drop(guard)` 才 commit，若 commit 失败再 `restore_project_snapshot` 无 writer guard（并发 writer 竞态）；`matches_current_workspace` 对 PermissionDenied 返回 true 保持 chmod000 兼容；`open_pinned_file` 新建文件 metadata/收紧失败早期可能残留空文件；未做底层 restore 写失败/并发对抗注入 | 多项目同 workspace 或并发写者/预览 worker 下，commit 失败可能误释放其他引用租约或回滚覆盖并发更新；sync 部分导入文件回滚后留孤儿；权限特殊值可能隐藏替换；属静态/未注入风险，未改变本轮正常通过路径 | 按作用域细化 commit 失败释放（仅释放本调用 ref，必要时保留其他 ref 并重探身份）与 `restore_project_snapshot`（只恢复 sync 修改字段/保留并发非 sync 字段，清理本次创建媒体或明确保留策略；commit 失败恢复期间重新取得 writer guard）；补并发多项目/失败注入、预览 worker 更新、孤儿文件测试；macOS `/dev/fd`、Windows fallback、350 ms idle/重连按前轮边界保留 | `store_owner`、`session_lease`、`session_transport`、`cli_json`、全量 |
| **观察** | 真实环境/平台/测试记录 | `edit_application` 首次相关回归出现既有 1 次 fork/exec `.lock` 继承瞬态（208/1/1，原日志保留），重跑相关 209/0/1、全量 686/0/11 通过；未改旧断言/过滤，`tests/store_owner.rs` 仅追加（删除行 0）、`src/session/lease.rs`/`transport.rs` 未改；仅 Linux 实测；macOS/BSD `/dev/fd` 与 Windows 路径回退未编译运行；350 ms idle 长连接限制、同用户 TOCTOU、无真实桌面/Pi/SSE/模型/FCP 未测 | 既有非 B07 flake 继续记录；平台与真实宿主结论不扩大；当前架构其余验证有效 | 保留 B05/A04 范围外 flake 记录；macOS/Windows 实机与 B08 长连接复用/写入取消回归另行补测；本轮先修复高优先级 commit missing 路径与观察项 | 全量、相关回归、新增回归与平台后续 |

## 独立运行命令、计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework6`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r6/`。

| 命令/步骤 | 退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误/0 警告 | `/tmp/opencode/B07-review-r6/check.log` |
| 卡片验证集：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **67 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 37、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored | `/tmp/opencode/B07-review-r6/card.log` |
| 相关回归（13 目标）首次 | **101** | **208 通过 / 1 失败 / 1 忽略**：既有 `edit_application::fixed_request_id_replay_conflicts_restart_undo_and_new_version` 在 `tests/edit_application.rs:169` `reopen store` 报 `此工作区已由另一个 Cutline 进程打开`（fork/exec 继承 `.lock` 瞬态，非 B07 路径）；未改测试/跳过 | `/tmp/opencode/B07-review-r6/related.log` |
| 相关回归重跑（13 目标） | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 既有 1 ignored；`edit_application` 15/15 通过） | `/tmp/opencode/B07-review-r6/related_retry.log` |
| 全量：`cargo test --locked --no-fail-fast` | **0** | **686 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；lib 56、main 0、集成目标 630；忽略均既有 manual/helper） | `/tmp/opencode/B07-review-r6/full.log` |
| 第 1–5 轮探针复跑：`prior_probes.py all`（timeout/api/open/cap/rename/failbind/syncmissing/pinned/leasebytes/late）+ `probe_swap_fixed.py` + 模式 0755/0555/0500/0400 + fd 探针 | 探针 0 | drip 0.604 s/backlog 0.606 s `timeout`；无端点 0.585 s `store_locked`；API 201/409/A0/B3；同 data owner open=`store_locked`；外部锁 open=`store_locked` 无 `.cutline`；64 idle 0.01 s；rename B201/A409 `workspace_busy`；failbind 400 `cutline_exists=false`/wsdir null；syncmissing 400 error-only；替换新 `.cutline` owner 115→115 锁占用；symlink victim `victim-keep-me` 保持；预置非空 bytes 24/24；late bind owner115/Sync200/停机 cutline true；模式 0755/0555/0500/0400 均保持；固定慢 Bind swap A=409 `workspace_stale`/wsdir null/B=201/owner115；失败 Bind fd 10次 21→20 无增长 | `/tmp/opencode/B07-review-r6/prior_output.log`、`probe_swap_fixed.py` 输出、本轮模式输出 |
| 第 6 轮新反例探针：`probe_owner_prune.py` ×3 | 探针 0 | 3/3：`renamed_during_bind=true`；CLI locate rc=1 `workspace_stale`；A Bind **200** 且 `a_project_bound=true`、`cutline_exists_after=false`；B create **201**；A 下次 Sync 409 `workspace_busy`、`a_still_bound=true` | `/tmp/opencode/B07-review-r6/probe_owner_prune.py` 与 3 次输出 |
| `git diff --check`、`git diff --cached --check` | **0 / 0** | 无空白错误；tests 相对 files-r5 删除行 0；`lease.rs` 哈希未变；`transport.rs` 未变 | 本轮终端 |

**环境缺项（不扩大通过）**：
- 仅 Linux x86_64 实测；**macOS/BSD 未编译/未运行**：`PinnedWorkspaceLease` 的 `/dev/fd/<fd>` 句柄锚点、O_NOFOLLOW/权限恢复、commit 身份校验与 Apple/BSD sockaddr/errno 仅静态；**Windows 未编译/未运行**：目录句柄/dev-ino 不可用，`FileIdentity` 回退路径不提供完整身份，命名管道/ACL/rename 未测。
- 未启动真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合；无真实 Codex/Claude/Qoder/DSH/OpenCode/WorkBuddy、真实媒体/模型、FCP 真机；未跑前端构建/测试（本卡无前端变更）；B08 写入/取消/大响应未实现；`edit_application` 既有 fork/exec `.lock` 瞬态本轮相关首次 1 次复现并重跑通过，按 B05/A04 范围外记录。临时探针目录在 `/tmp/opencode/B07-review-r6/`（系统重启曾清理旧 `/tmp/opencode/B07-review-r*`，本轮已重建并实际运行全部前轮等价探针）。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 把第 6 轮候选当作已验收基线接入写入。** 必须先修复高优先级 `WorkspaceOwners::commit` 缺失条目返回 Ok 导致并发 owner prune 后在途 API 仍 200/持久化绑定、B 可同时取得 workspace 的缺口：commit 缺失/身份不一致必须结构化失败并使调用方回滚；建议为在途操作持有 lease token/pin，防止 owner stale prune 释放在途 guard。修复后复跑卡片 67/0/2、相关 13 目标 209/0/1、全量 686/0/11、第 1–6 轮全部探针与新增并发 prune/回滚/幂等回归；同时处理观察中的 commit 失败 refs>1 误删、restore_project_snapshot 过度恢复/并发覆盖/孤儿媒体风险（至少补测试或明确契约）。B08 可在限制下继续离线准备接口/取消/幂等/重放/重连测试，但不得在未修复候选上声称“并发只读 prune 后 commit 身份校验”“commit 幂等/缺失键安全”“失败回滚隔离并发更新”或“macOS/Windows 通过”。
- **本轮可保留的已验证结论（仅本机 Linux、第 6 轮六文件哈希）**：第 5 轮三项问题全部通过（慢 Bind `.cutline` 替换为 B 新目录且无并发 owner prune 时 A 409/项目未绑定、B 201/owner/锁保持；早失败 `.cutline` 0755/0555/0500/0400 + symlink 保留、victim 不变；late Bind/startup 同步末尾失败已提交 owner/lease、Sync 200、停机保留 `.cutline`）；第 1–5 轮全部探针与旧回归通过（deadline/慢滴流/满 backlog、64 idle、跨 data/HTTP API 唯一、rename/recreate 身份拒绝、failbind 无 `.cutline`、syncmissing 旧 400、PinnedWorkspaceLease victim/B owner、预置字节/fd 无泄漏、worker panic/无 Turn/无 TCP/旧错误形状）；`src/session/lease.rs` 未修改、旧测试未弱化。**不得扩大**为并发 owner prune 下的 commit/绑定一致性、commit 失败多引用恢复、restore 并发隔离、macOS/Windows 通过或真实桌面/Pi/SSE/宿主/FCP 通过。
- **明确限制**：`WorkspaceOwners` map 没有 in-flight 操作 pin；任何 `check_held_identity`/`remove_if_stale` 等 stale 清理都可能在 API/startup 操作进行中移除条目；`commit` 缺失 key 返回 Ok 必须修复；`restore_project_snapshot` 全量恢复可能覆盖并发 preview/turn 更新并遗留 sync 导入媒体；延迟 commit 窗口 owner sidecar 可见旧/空值；350 ms idle 关闭长连接，B08 必须每请求新鲜连接或按剩余 deadline 重连幂等重试；同用户 TOCTOU、macOS/Windows 未测、真实环境项继续保留为未验；`open_project_with_store` 自冲突与 B08 复用 `WorkspaceOwners`、不直接 `WorkspaceLease::try_acquire`/`Store::open`/新增 TCP/删抢占 `.lock`/`.cutline`/端点文件的约束不变。
---

# B07　独立复核　第 7 轮

- 复核人及被复核候选身份　独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 7 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 7 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs 79c365ac8db033b193432ab926986f799b72d827e7ffbd82405d69d26ffaf594`
  - `src/application/locate.rs 305b93f6119b05390b936e02688080d3ed8bed9b913f16c8447dec8e9ce7003e`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（未改，与前轮一致）
  - `src/session/transport/owner.rs af45135cc3c6131dfa2a1ca262b6470494cb4dfb2c882df27edc585b19bd46da`
  - `tests/store_owner.rs 154a54409d38d86d7930874d5563aa5dbac5190a168c1b05074b2829acbb3f9c`
  - `src/api.rs 27e5da0da9ab23aa8a9c54019ed1de4caeba9fe1f1dc2592da0c63e2aa41cf41`
  - `src/session/lease.rs f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`（未修改）
- 结论　**返工**。第 6 轮高项（慢 Bind 中 `.cutline` 改名 + 外部 CLI locate/inspect 只读 prune 在途未提交租约；`commit` 缺失条目返回 `Ok(())` 导致 A 200/B 201）已确认闭合：作者 ffprobe 闩锁回归通过，独立 `probe_owner_prune.py` 在 rework7 上得 A **409 `workspace_stale`**、manifest `workspace_dir=null`、无 `.cutline`/无锁定；随后 B **201** 唯一绑定；第 7 轮 token/generation、`commit_token` 四重身份、缺失/重复 token 结构化错误、最小字段 `WorkspaceRollback`、并发 Turn/preview 保留、早失败 0755/0555/0500/0400 权限/victim、guard 持到 commit/rollback 等均通过前轮与新增测试。**但发现新高优先级取消安全缺口：`WorkspaceLeaseToken` 只有普通 `Clone` 结构、无 `Drop`/取消回滚保护；HTTP 客户端在慢 Bind 同步中途 RST 断连会取消 Axum handler future，遗留活跃 token 与未提交 guard。项目 manifest 已持久绑定 `workspace_dir=ws`，但 `.cutline/workspace.lease` 与 `workspace.lease.owner` 均为 0 字节且 OS 锁仍被服务持有；随后 Clear 返回 200、项目已解除绑定，但该 `held` 条目因 active token 无法被 `release` 移除，B 服务对同一 ws create 永远 409 `workspace_busy`，直到 A 停机才 201。** 独立探针 3/3（累计 5/5）复现。另有公共 `release`+active token 后 `commit` 留下 refs=0 持锁条目的计数缺口，以及并发 POST `create` 同 ws 可出现多个 201 绑定项目。当前候选仍不得签发 B07 通过，不允许 B08 作为已验收基线接入写入。

## 第 6 轮问题与第 7 轮独立复验

| 第 6 轮问题 | 第 7 轮独立证据 | 结论 |
|---|---|---|
| 高｜慢 Bind 中 `.cutline` 改名、owner 只读 prune 在途未提交 guard 后 `commit` 误报成功导致 A 200/B 201 | 独立 `probe_owner_prune.py`（12000 文件 ws，真实 rework7 binary）：Bind 中途 `mv .cutline .cutline-old-a`，外部 CLI locate 返回 exit 1 `workspace_stale`（仅拒读，不 prune 在途 guard）；释放后 A Bind **409** body `workspace_stale`、`a_project_bound=false`、`cutline_exists_after=false`；B create **201**；A 下一次 Sync **400**“当前项目尚未设置工作区目录”，两服务退出 0。作者 `workspace_slow_bind_owner_prune_does_not_commit_missing_lease_and_rolls_back`（ffprobe `started`/`release` 文件闩锁，无固定 sleep 定序）在卡片 40 项中通过；`workspace_slow_bind_identity_swap_is_rejected_without_double_binding` 与独立 `probe_swap_fixed.py`（A 409 `workspace_stale`、wsdir null、B 201/owner 115 字节/存活）通过。 | **已闭合** |
| 普通｜commit 失败多引用误释放；全量快照恢复覆盖并发 preview/turn 并遗留媒体；guard 在 commit/rollback 前 drop；早失败空文件/权限 | 代码核对 `WorkspaceLeaseToken`/`active_tokens`/`commit_token`/`release_failed_token` 确按 token 精确递减且 `refs==0 && active_tokens.is_empty()` 才移除；作者 `workspace_owners_commit_missing_entry_errors_and_shared_ref_release_is_precise`、`workspace_rollback_preserves_concurrent_preview_turn_and_cleans_sync_artwork` 真实通过（`store_owner` 40/0/0）；`WorkspaceRollback::restore` 仅恢复 sync 字段并在 manifest 持久化后删本次新增 asset/sound/artwork 内部文件；API/startup/locate 的 guard 均持到 commit/rollback/restore 返回。**但独立测试发现公共 `release` 遇 active token 仍递减 refs，随后 `commit_token` 移除最后 token 时未清理 refs=0 条目（见新反例 2）；取消路径绕过所有 commit/rollback 分支（见新反例 1）。** | **作者已写路径与观察项已改进；取消/refs=0 边界未闭合** |
| 第 1–6 轮回归 | 独立 `prior_probes.py all`（rework7）：drip 0.605 s、backlog 0.603 s 结构化 `timeout`；无端点 0.594 s `store_locked`；HTTP API A=201/B=409 `workspace_busy`/A locate0/B locate3 `project_not_found`；同 data owner open 与外部锁 open 均 `store_locked` 且无 `.cutline`；64 idle locate 0.008 s；rename/recreate B=201/A Sync 409 `workspace_busy`；failbind 400 无 `.cutline`/wsdir null；syncmissing 400 旧 error-only；替换新 `.cutline` 后 B owner 115→115 且锁占用；symlink victim `victim-keep-me` 保持；预置非空 lease/owner 24/24 保持；late bind 失败 owner 115/已绑定、Sync 200、停机 `.cutline` 保留；早失败模式 0755/0555/0500/0400 均保持、victim `vkeep`、恢复权限后 symlink 仍 true；活跃 `.cutline` owner/lease 分别 hardlink/symlink 替换均 Sync 409（`workspace_stale`/`workspace_lease_error`）、victim 不变且链接保留、停机后不变；10 次失败 Bind fd 20→20；chmod000 兼容由作者既有测试/静态核对保持。 | **保持通过** |

## 作者未写的第 7 轮新反例、输入、输出与复现率

### 1. 高｜HTTP 断连取消慢 Bind handler：未提交 lease 与 active token 泄漏，持久绑定与无租约并存，Clear 后仍锁死 workspace

探针：`/tmp/opencode/B07-review-r7/probe_cancel_leak.py`（日志 `probe_cancel_leak.log`；真实 `target-B07-review-rework7/debug/cutline`、临时 15000 个 `n*.txt` 合成 ws）。

- **输入**：启动真实 A 服务（data-a），`POST /api/projects {"name":"p"}` 创建未绑定项目 P（201）；用原始 TCP socket 发送 `POST /api/projects/<P>/workspace {"action":"bind","path":ws}`；轮询到 `ws/.cutline` 出现（Bind 已取得未提交 lease 并写入 `workspace_dir`）后立刻对 socket 设置 `SO_LINGER {1,0}` 并 close 发送 RST；等待 1.5 s；随后调用 A `POST .../workspace {"action":"clear"}`；再启动真实 B 服务（data-b）`POST /api/projects {"name":"pb","workspace_dir":ws}`；最后优雅停机 A 并启动 B2 重试同一 ws。
- **期望**：客户端断连取消请求时，要么后台继续完成并原子 commit（manifest 绑定 + `.cutline` owner/lease 已发布 + 锁有效），要么取消回滚未完成事务（manifest `workspace_dir=null`、本次新建 `.cutline`/lease/owner 清理、active token 移除、锁释放）；Clear 后绝不能继续持有 workspace 租约；B 应在 A 空闲时获得唯一所有权（201）。
- **实际**（`probe_cancel_leak.py` **3/3**；另有独立 25000 文件试验 2/2，共 5/5）：
  - RST 后 `manifest_bound_after_abort=true`，但 `.cutline/workspace.lease` 与 `workspace.lease.owner` 均为 **0 字节**（未 commit 的 owner 记录）且进程仍持有 OS 锁；A 仍在运行。
  - A Clear 返回 **200**，`manifest_bound_after_clear=null`（项目已未绑定），但 `cutline_exists_after_clear=true`，`workspace.lease`/owner 仍为 `[0,0]`；`WorkspaceOwners.leases` 中条目因残留 `active_tokens` 无法被 `release()` 清除，guard 未 drop。
  - B（data-b）create ws 返回 **409 `workspace_busy`**，即使 A 已无任何绑定项目；仅 A 停机后 `cutline_after_a_stop=false`，B2 create 才 **201**。
  - 根因定位：
    - `src/session/transport/owner.rs::WorkspaceLeaseToken` 仅派生 `Clone, Debug`，没有 `Drop`/取消清理；`active_tokens` 仅在显式 `commit_token` 或 `release_failed_token` 中移除。
    - `src/api.rs::{create, manage_workspace(Bind/Sync)}` 与 `src/lib.rs::bind_startup_workspace` 在 await `sync_workspace_locked` 期间把 token 作为普通局部变量；客户端断连时 hyper/axum 丢弃 handler future，`_guard`/token 被直接 drop，绕过所有成功/Err 分支的 `commit_token`/`release_failed_token` 与 `WorkspaceRollback::restore`。`sync_workspace_locked` 已在同步开头持久化 `project.workspace_dir=Some(valid)`（并可已提交部分导入），形成“manifest 绑定 + 未提交 lease + 泄漏 active token”的中间态。
    - 后续 `WorkspaceOwners::release` 见 `active_tokens` 非空时拒绝移除 guard；`release_all` 只在停机/Drop 执行，故进程存活期间锁与空 sidecar 永久残留。
- **最小修复**：不能依赖 async handler future 的 Drop 完成事务收尾。① 将 Bind/Sync/Create/startup/owner 写路径的 `sync_workspace_locked + commit_token + 失败 rollback` 放入独立拥有所有权的任务/事务 future（如 `tokio::spawn` 持有 Arc<Workspace>、`WorkspaceRollback`、`_guard`、token），HTTP handler 只 await `JoinHandle`（drop JoinHandle 不取消任务），确保客户端断连后事务继续原子完成或自身失败回滚；或显式传递 cancellation token 并在 spawn 任务内做取消回滚，但绝不在 handler future 被 drop 时原地丢令牌。② 为 token 增加 RAII 状态/guard：未提交 drop 时至少同步 `release_failed_token` 并回滚项目同步字段（可通过 detached task），`commit_token` 消耗/标记已完成 token，避免 `Clone` 后重复释放。③ 补客户端/owner worker 取消回归：慢 Bind 中 RST/取消，断言最终要么（manifest 绑定 + owner/lease 已发布 + 锁有效），要么（manifest null + 清理 `.cutline` + 无 active token）；Clear 后同进程 B 可 201，A/B 不双绑定/不残留锁。修复同时检查 Create/Sync/startup 同样 await 路径。

### 2. 普通｜公共 `release` 遇到 active token 仍递减 refs；随后 `commit` 移除最后 token 后留下 refs=0 的已提交持锁条目

探针：临时集成测试 `tests/zz_review_r7_tmp.rs`（已运行后从隔离副本删除，原日志 `/tmp/opencode/B07-review-r7/ref_leak_test.log`，test result `1 passed`）。

- **输入**：`WorkspaceOwners::new()`；`acquire_if_absent(&ws)`（新建 refs=1/token1）→ `commit(&ws)`（token1 发布，refs=1）；`acquire_if_absent(&ws)`（已有条目，新增 ref_added=false 的 token2）；`release(&ws)`（refs 1→0，返回 false 但条目保留）；`commit(&ws)`（提交/移除 token2）；随后另一个 `WorkspaceOwners` `acquire_if_absent(&ws)`。
- **实际**：`ref_count(&ws)==0` 且 `held_count()==1`；另一 owner 获取返回 `OwnerError::WorkspaceBusy`（`workspace_busy`），必须 `release_workspace`/停机才释放。即 `WorkspaceLeaseToken` 生命周期允许“零引用已提交 guard”永久占用。根因：`release` 在 `active_tokens` 非空时仍执行 `held.refs = saturating_sub(1)` 后直接 `return false`，而 `commit_token` 移除最后 token 后未在 `refs==0 && active_tokens.is_empty()` 时移除条目/清 owner/解锁。
- **最小修复**：`WorkspaceOwners::release` 在存在 active token 时保留 pending-release 计数，或更直接：`commit_token` 成功移除 token 后若 `refs==0 && active_tokens.is_empty()` 则从 map 移除并在锁外按 committed 状态清理 owner/lease/解锁（`release_failed_token` 已有同样清理可复用）；同时明确 `release()` 返回值/并发语义并补“并发 release + commit”单元测试，覆盖 refs>1/token 重放/双 commit。B08 新代码应继续使用 pinned API 成对提交/释放。

### 3. 普通｜16 个并发 POST `/api/projects {"workspace_dir": ws}` 竞争可见空绑定，部分请求各自 201 创建多个绑定同一 ws 的项目并混入 200/409

探针：`/tmp/opencode/B07-review-r7/probe_concurrent_create.py`（日志 `probe_concurrent_create.log`）。

- **输入**：真实 A 服务空 data；16 线程 barrier 同时 `POST /api/projects {"name":"p<i>","workspace_dir":ws}`。
- **期望**：按顺序语义（既有测试断言重开已绑定 ws 返回 200 同 project、不建第二项目），并发下应最多创建一个绑定项目，其余复用返回同 ID 200/或明确冲突，不应产生多个 201 新项目。
- **实际**：5 次保存 trials 均出现 200/201/409 混合；3/5 trials 同时存在 **2–10 个** manifest `workspace_dir=ws` 的绑定项目（另 2 次 1 个）；此前同探针试验曾出现 3–9 个及 8/8 全部 201/8 个绑定。原因：`create` 在 `acquire_if_absent_pinned` 后 `find_by_workspace_dir` 与 `store.create`/`sync` 之间无按 workspace 的串行化或原子“创建或复用”操作；多个请求均可先看到无绑定再各自创建。顺序及同 workspace 多项目 Bind 可有多个引用（refs>1 设计已测），但同一 POST create 语义在并发下丢失唯一复用，导致额外项目/同步/清理语义分歧。
- **最小修复**：在 `create` 与 `bind_startup_workspace`/`open_project_bound` 对同一 canonical workspace 加操作级串行锁（例如 `WorkspaceOwners` 按 workspace 的 bind/create mutex，或 Store 内在 `projects` 锁下原子 find-or-create 绑定），并在真正持久化绑定前二次检查已有绑定；补并发 create barrier 回归断言只产生一个项目，其余 200 同 ID，无 409/多 manifest 绑定（并覆盖与 Manage Bind 并发竞争）。

## 问题表（第 7 轮，按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高** | `src/session/transport/owner.rs::WorkspaceLeaseToken`（无 Drop）、`WorkspaceOwners::{acquire_pinned,commit_token,release_failed_token,release}`、`src/api.rs::{create,manage_workspace}` await `sync_workspace_locked`、`src/lib.rs::bind_startup_workspace` | 15000 文件 ws；A 创建未绑定 P；原始 socket POST Bind，见 `ws/.cutline` 后 RST 断连；1.5s 后 manifest bound=true 而 lease/owner 均 0 字节；A Clear 200 后 manifest null 但 `.cutline`/空 lease/owner 与锁残留；B create ws 409 `workspace_busy`，仅 A 停机后 B2 201（3/3，累计5/5） | 客户端取消/断连使 handler future 被 drop，绕过 commit/rollback 与 token 释放；持久绑定与未提交 lease 并存，active token 永久占用 map 和 OS 锁；Clear 不能释放，进程存活期间阻塞其他 data-dir owner 取得 workspace（B 无法唯一接手）；同机制影响 Create/Sync/startup 及未来 B08 owner 写入取消 | 将事务执行移入 detached/owned task（drop JoinHandle 不取消），或构造取消安全 RAII token/事务在 drop/取消时完成回滚；commit 消耗 token 防重复；确保断连后最终状态原子一致。补慢 Bind RST/取消回归断言两合法终态、Clear 后 B 201、无 active token/锁泄漏，并覆盖 Create/Sync/startup | `store_owner` 新增取消回归、`cli_json`、`session_lease`、`session_transport`、B08 owner 写取消回归、全量 |
| **普通** | `src/session/transport/owner.rs::{WorkspaceOwners::release, commit_token}` | `acquire_if_absent`→`commit`（refs1）→`acquire_if_absent`（ref_added=false active token）→`release`（refs→0 仍持有）→`commit`（移除 token）→另一 owner 获取 | `ref_count==0 && held_count==1`，已提交 guard 永久持锁，另一 owner 得 `workspace_busy`；公共兼容/并发 API 的 refcount 生命周期不闭合 | `commit_token` 移除最后 token 后若 refs==0 && active_tokens 空则移除条目并清理/解锁；或 release 延迟扣减/记录 pending；补并发 release+commit、token 重放/双 commit/refs>1 测试 | `store_owner`、`session_lease` |
| **普通** | `src/api.rs::create`（`find_by_workspace_dir` 到 `store.create/sync_workspace_locked` 窗口）、`src/lib.rs::bind_startup_workspace`、`src/application/locate.rs::open_project_bound` | 16 并发 POST `/api/projects {"workspace_dir":ws}` barrier | 5 trials 均混合 200/201/409；3/5 同时 2–10 个绑定项目（此前 3–9 及 8/8）；违反顺序 create 复用同一绑定项目的语义，产生额外项目/重复同步 | 按 canonical workspace 串行化 find-or-create 或 Store 锁内原子操作+二次检查；补并发 create barrier 断言一个 201 其余同 ID 200，无重复绑定/冲突 | `store_owner`、`cli_json`、全量 |
| **观察** | `WorkspaceRollback::restore`、`open_project_bound` commit 失败恢复、`PinnedWorkspaceLease::matches_current_workspace` PermissionDenied、同用户 TOCTOU | 静态核对 + 作者测试；`WorkspaceRollback` 按 ID 集清理本次 sync 新增；`open_project_bound` commit 失败 `lease.rollback()` 后忽略 `rollback.restore` 失败可能留 manifest 绑定无 lease；chmod000 兼容保留；底层 I/O/目录 fsync/临时文件清理错误静默 | 极端并发绕过 writer guard 的新增 asset 可能被误判为 sync 新增删除；manifest 不可写且 commit 失败时 CLI open 可能留绑定无 lease；均未在正常管理路径/实测中影响本轮通过项 | 后续补底层写失败注入/并发非 sync asset 测试；明确/强化 restore 失败状态处理；macOS/Windows 与真实环境另行验证 | 后续 `store_owner`、全量 |
| **观察** | `edit_application` 既有 fork/exec `.lock` 瞬态 | 作者记录全量首次 688/1/11、重跑 689/0/11；独立本轮相关 209/0/1、全量见下表 | 非 B07 路径既有并行 flake 仍归 B05/A04 范围外，不作为 B07 通过或失败依据 | 继续保留原日志/不改测试/不跳过 | 全量 |

## 独立运行命令、真实计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework7`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r7/`。

| 命令/步骤 | 真实退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误 / 0 警告 | `check.log` |
| **卡片验证集**：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **70 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 40、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored | `card.log` |
| **相关回归 13 目标**：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker --test speech_api --test speech_application --test mcp_media_boundaries --test mcp_export_safety` | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 既有 1 ignored；`edit_application` 15/15 通过） | `related.log` |
| **全量 Rust**：`cargo test --locked --no-fail-fast` | ****0**** | ****689 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；lib 56、main 0、集成 633、doc 0；相对第 6 轮 686 增加 `store_owner` +3；忽略均既有 manual/helper）** | `full.log` |
| 第 1–6 轮独立探针复跑：`prior_probes.py all`、`probe_owner_prune.py`、`probe_swap_fixed.py`、模式 0755/0555/0500/0400、fd 20→20、活跃 owner/lease hardlink/symlink | 探针均 0 | 详见上文逐项输出：drip 0.605s/backlog 0.603s `timeout`；无端点 0.594s `store_locked`；API 201/409/A0/B3；open 同 data/外部锁 `store_locked`；64 idle 0.008s；rename/recreate 409 `workspace_busy`；failbind 400 无 `.cutline`；syncmissing 400 旧形状；替换 `.cutline` owner115→115/锁占用；symlink victim 保持；预置字节24/24；late fail owner115/Sync200/停机保留；模式权限/victim/symlink 保持；活跃 owner/lease 替换均 409 + victim 不变/链接保留；fd 20→20；owner-prune 新反例 A409/未绑定/B201；swap A409/wsdir null/B201 | `prior_output.log`、`probe_owner_prune.log`、`probe_swap_fixed.log`、`fd_probe.log` |
| 新反例脚本：`probe_cancel_leak.py` ×3、临时 `zz_review_r7_tmp.rs` ×1、`probe_concurrent_create.py` ×5 | 探针 0 | 取消泄漏 3/3（累计5/5）manifest bound + lease/owner 0 + Clear 后 B 409/停机后 B2 201；公共 release+commit 测试 1 passed（refs0/held1/Busy）；并发 create 3/5 trials >1 bound（2–10）、全程 200/201/409 混合 | `probe_cancel_leak.log`、`ref_leak_test.log`、`probe_concurrent_create.log` |
| `git diff --check`、隔离副本哈希/临时测试清理 | **0** | 无空白错误；六文件哈希与作者一致；`tests/zz_review_r7_tmp.rs` 已删除；`src/session/lease.rs`、`src/session/transport.rs` 未改；`tests/store_owner.rs` 相对 r6 仅追加（37→40） | 本轮终端 |

**环境缺项（不扩大通过范围）**：仅 Linux x86_64 实测；**macOS/BSD 未编译/未运行**：`/dev/fd` 句柄锚点、O_NOFOLLOW/权限恢复、token/identity 逻辑与 sockaddr/errno 仅静态；**Windows 未编译/未运行**：目录句柄/dev-ino 回退、命名管道/ACL/权限/取消路径仅静态。未启动真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合/真实媒体模型/FCP 真机；未运行前端构建/测试（本卡无前端改动）；350 ms idle 关闭长连接仍在，B08 写入/取消/大响应必须每请求新鲜连接或按剩余总 deadline 重连幂等重试，且必须复用本次修复后的取消安全 token 事务接口；同用户信任边界/TOCTOU、底层 fsync/写失败注入仍属观察残留。本轮相关回归与全量均一次通过，未复现既有 `edit_application` 并行 `.lock` flake，仍保留作者/上轮记录）。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 将第 7 轮候选当作已验收基线接入写入。** 必须先修复高优先级 HTTP/owner 取消安全：慢 Bind/Create/Sync/startup 在 await 同步期间客户端 RST、超时取消或 worker future drop 时，不能让 `WorkspaceLeaseToken` 与未提交 `PinnedWorkspaceLease` 留在 `WorkspaceOwners.leases/active_tokens`，也不能留下持久化绑定与 0 字节 lease/owner + 持锁并存的中间态；必须保证事务 detached 继续原子 commit/rollback，或取消回滚并从 active_tokens/refs 清理。同步修复公共 `release` + active token 后 `commit_token` refs0 泄漏与并发 `create` 同 ws 重复绑定。修复后复跑卡片 70/0/2、相关 209/0/1、全量 689/0/11（或实际 retry）、第 1–7 轮全部探针，以及新增断连取消/refs0/并发 create 确定性回归。
- **本轮可保留的已验证结论（仅本机 Linux、第 7 轮六文件哈希）**：第 6 轮高项在作者无 RST 的慢 Bind + owner 只读 prune 场景及无并发读慢 Bind 替换场景确认闭合（A 409 `workspace_stale`、manifest 未绑定、无 `.cutline`/旧目录空且无 owner、B 201/owner 115/锁/Sync 保持）；`commit_token` 缺失/重复/身份校验与按 token 精确释放 refs>1 逻辑、`WorkspaceRollback` 最小字段回滚/并发 Turn/preview 保留/本次新增 artwork 文件清理、guard 持到 commit/rollback、早失败权限 0755/0555/0500/0400/victim 保持均由作者测试（`store_owner` 40）与独立探针确认；第 1–6 轮全部行为与旧错误/退出码/鉴权/无 TCP/稳定 fd 回归保持；`tests/store_owner.rs` 未改旧断言/无跳过（37→40），`src/session/lease.rs`/`transport.rs` 未改。**不得扩大**为客户端取消/断连下的 token 事务安全、refs0 清理、并发 create 唯一复用、macOS/Windows 通过或真实桌面/Pi/SSE/宿主/FCP 通过。
- **明确限制**：`WorkspaceLeaseToken` 目前为可 Clone 的普通值，无 Drop/取消语义；`active_tokens` 必须与事务生命周期绑定并在取消时清理；`release` 在 active token 存在时会降 refs 但不清理，`commit_token` 需在 refs0 时收尾；`check_held_identity`/`remove_if_stale`/`acquire_pinned` 在 active token 下只拒绝不 prune 的设计保留；延迟 commit 窗口 owner 记录可见旧/空值；350 ms idle、同用户 TOCTOU、chmod000 PermissionDenied 兼容、底层写失败/fsync 静默继续保留为未解/观察；B08 必须等待取消安全事务与 refs 修复后再以 pinned API 接入，不得直接 `WorkspaceLease::try_acquire`/`Store::open`、新增 TCP、删除/抢占 `.lock`/`.cutline`/端点文件。

---

# B07　独立复核　第 8 轮

- 复核人及被复核候选身份　独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 8 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 8 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs 736f8f9eb814a2960c49536726b62b1c8370ae1c253d91a013d0f761021a7eea`
  - `src/application/locate.rs a251cbb6edcdfe8d65e6f4ef0099ee02c1cce338ff7d878193e7d357d2293c8e`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（本轮未改）
  - `src/session/transport/owner.rs e23a37c3bd6ddfbcf029d5a268d2f3c6a1fe4ec1f5aa1e51473851a9ed50f50c`
  - `tests/store_owner.rs 45dcbd894c4f02dbd631a69c650bb238235f460a267456ba61d5505ef57ffba3`
  - `src/api.rs 46b8ddd5e05c8d505e57de7a132abcbb3ff2bdfb34337551d3710d200e1188f4`
  - `src/session/lease.rs f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`（未修改）
- 结论　**返工**。第 7 轮三项问题在作者已写场景与独立探针中确认闭合：HTTP 断连取消慢 Bind/Create/Sync 经 detached `tokio::spawn` 继续完成原子提交（独立 `probe_cancel_leak.py` 3/3 得 manifest 绑定、owner/lease `[115,115]`、Clear 后 `[0,0]`、B 201）；公共 `release` + active token pending_releases 后最后 token 提交/失败释放原子收尾，不再出现 `refs==0 && held_count>0`（独立临时测试并通过）；16 并发 create 5/5 均为 `{"200":15,"201":1}`、1 个绑定项目/同 project_id；前 7 轮探针、早失败权限/victim、owner-prune、活跃 owner/lease hardlink/symlink、fd、错误形状回归保持。**但发现第 8 轮新高优先级数据丢失反例：`locate::open_project_bound` 在取得 workspace writer guard 之前创建 `OpenCancelGuard { armed: true }`；当 writer 正被并发写操作占用导致 `workspace.acquire()` 返回 Err 时，直接 `return` 未 disarm，Drop 异步执行 `WorkspaceRollback::restore`，把失败 open 之前捕获的旧快照覆盖到并发写者刚提交的项目上，并删除并发写者新增的 asset/sound/artwork 项目内媒体文件。独立测试 3/3 复现：失败的 `open_project_with_store` 返回 `workspace_busy` 后，并发写者的新项目名/workspace_files/issues 全部回退为旧值，新 asset 从 manifest 移除且其媒体文件被删除。** 另发现 detached 事务在优雅停机时未被等待/取消回滚：慢 Bind 阻塞中 A 服务 0.007 s 退出，manifest 已持久绑定但 `.cutline`/lease 消失，重启 reconcile 直接提交绑定而不同步完成，项目留在部分同步状态。当前候选不得签发 B07 通过，不允许 B08 以第 8 轮候选作为已验收基线接入写入。

## 第 7 轮问题与第 8 轮独立复验

| 第 7 轮问题 | 第 8 轮独立证据 | 结论 |
|---|---|---|
| 高｜HTTP 断连取消慢 Bind 泄漏 active token/未提交 lease/0 字节 owner/锁；Clear 后仍占锁阻塞 B | 独立 `probe_cancel_leak.py`（rework8 binary，3 trials ×15000 文件 ws，原始 socket RST 后 1.5 s）：3/3 `manifest_bound_after_abort=true`、`owner_lease_len_after_abort=[115,115]`（合法 committed 终态），Clear **200**、manifest null、owner/lease `[0,0]`、`cutline_exists_after_clear=true` 但锁已由 guard drop 释放；B data-b create 同 ws **201**，A 停机后 B 仍 201；两服务退出 0。作者 cards 中 `workspace_http_cancel_slow_operations_finish_consistent_and_release_lease`（ffprobe 文件闩锁 + RST Bind/Create/Sync）40→43 项全过。**但优雅停机中途（不先等 detached 完成）存在部分状态，见新反例 2。** | **客户端断连运行中已闭合；服务停机事务原子性未闭合** |
| 普通｜公共 `release` 遇 active token 递减 refs；最后 token commit 后留 refs=0 持锁条目 | 独立临时测试复跑第 7 轮序列（源码/log 在 `/tmp/opencode/B07-review-r8/`，已删除隔离副本临时文件）：`acquire_if_absent`→`commit`→`acquire_if_absent`（active token）→`release` 后 `ref_count=1`、`held_count=1`（pending 延迟）；最后 `commit` 后 `ref_count=0`、`held_count=0`，另一 `WorkspaceOwners` 立即 `acquire_if_absent` 成功、commit/release 后锁释放，测试 `1 passed`。作者 `workspace_owners_release_active_token_invariants_and_reusable_lock` 覆盖重复 commit/重复 release/另一 owner/失败 acquire，卡片 43/43 通过。 | **已闭合** |
| 普通｜16 并发 POST create 同 ws 竞争产生多个 201/绑定项目 | 独立 `probe_concurrent_create.py`（16 线程 barrier ×5 trials，rework8）：5/5 均 `statuses={"200":15,"201":1}`、`bound_projects=1`、唯一 project_id；作者 `workspace_concurrent_create_barrier_reuses_single_binding` 覆盖 8/16/32、重复重开、不同 ws 并行、重启，卡片通过。检查 `lock_workspace_operation` 使用 canonical 键 + Weak map，不同 ws 并行，跨 data dir 仍由 OS lease 409。 | **已闭合** |
| 第 1–7 轮回归 | 独立 `prior_probes.py all`（rework8）：drip 0.609 s/backlog 0.607 s `timeout`；无端点 0.593 s `store_locked`；HTTP API A201/B409 `workspace_busy`/A locate0/B locate3；同 data owner open 与外部锁 open 均 `store_locked` 无 `.cutline`；64 idle locate 0.014 s；rename/recreate A Sync 409 `workspace_busy`；failbind 400 无 `.cutline`/wsdir null；syncmissing 400 旧 error-only；替换新 `.cutline` B owner 115→115/锁占用；symlink victim `victim-keep-me` 保持；早失败模式 0755/0555/0500/0400 保持/victim/symlink 保持；预置 lease/owner 字节 24/24；late bind 失败 owner115/已绑定、Sync200、停机 `.cutline` 保留；`probe_owner_prune.py` A Bind 409 `workspace_stale`/未绑定/无 `.cutline`/B201/A 后续 Sync400；`probe_swap_fixed.py` A409/wsdir null/B201/owner115；活跃 owner/lease hardlink/symlink 替换均 409（`workspace_stale`/`workspace_lease_error`）、victim 不变/链接保留/停机不变；fd 10 次失败 Bind 20→20。 | **保持通过** |

## 作者未写的第 8 轮新反例、输入、输出与复现率

### 1. 高｜失败的 `open_project_with_store` 在 writer busy 时仍触发 `OpenCancelGuard` 异步回滚，覆盖并发写者更新并删除新导入 asset 媒体文件

探针源码：`/tmp/opencode/B07-review-r8/probe_open_cancel_busy.rs`（临时置于隔离副本 `tests/zz_review_r8_opencancel.rs` 运行后删除）；日志 `opencancel_test3.log`。

- **输入**：临时 `Store::open(data)`；创建项目 P 并以 `workspace.update` 设为 `workspace_dir=ws`、`name="old-name"`、`workspace_files=["old.txt"]`；测试持有 `let _writer = workspace.acquire()` 模拟正在执行的写事务；调用公开 `locate::open_project_with_store(&store, ws)`（期望 `workspace_busy` 且完全无副作用）；随后在写者锁内完成并发写者更新：`name="new-name"`、`workspace_files=["new.txt"]`、`workspace_issues=["new-issue"]`，并向 `media/` 写入新 asset 文件 `media/<uuid>.mp4`、在 manifest `assets` 添加对应 `Asset`；随后让后台任务运行（`yield_now` + 短轮询最多 100 次）并读取最终 snapshot/媒体文件状态。
- **期望**：失败的 open 因 `workspace.acquire()` 返回 busy 而直接返回结构化 `workspace_busy`，**不得修改项目**；并发写者已提交的 name/workspace_files/issues 与新 asset/媒体文件必须全部保持。
- **实际**（3/3，每次均完全一致）：open 返回 `workspace_busy` 后，`OpenCancelGuard` Drop 在 runtime 上异步执行 `WorkspaceRollback::restore`；最终输出：
  - `err=workspace_busy reverted=true name="old-name" files=["old.txt"] issues=[] assets_has=false asset_file_exists=false`
  - 即并发写者的 rename、workspace_files/issues 更新全部被旧快照覆盖；新 asset 从 manifest 移除，且 `workspace.dir/media/<id>.mp4` 被 `WorkspaceRollback::restore` 删除（永久数据丢失）。
- **根因定位**：`src/application/locate.rs::open_project_bound`：
  1. 在 `before_snapshot`/`rollback` 后、`workspace.acquire()` 之前构造 `let mut cancel_guard = OpenCancelGuard { workspace, rollback, armed: true };`；当 `workspace.acquire()` 返回 `Err` 时直接 `return Err(...)`，没有 `cancel_guard.armed = false`，Drop 仍 spawn `rollback.restore(&workspace)`。尽管失败 open 没有执行任何 sync，仍执行了异步恢复，覆盖并发写者的同步字段并删除其新增媒体。
  2. 更广义地，即使 disarm 了 acquire 失败路径，`OpenCancelGuard` 在成功取得 guard 后若 future 被 cancel/panic 触发 Drop，`OpenCancelGuard` 的清理任务同样不持有 workspace writer guard（`guard` 局部声明在 `cancel_guard` 之后、先于其 drop，或任务被 spawn 到其他 worker）；restore 仍可与后续写者并发，存在同样覆盖/删除风险。`WorkspaceLeaseGuard::Drop` 的异步 restore 在 API create/Bind/Sync 路径也未持有 writer guard，属同类结构性风险（当前正常 detached 完成路径不触发 drop cleanup）。
- **最小修复**：① `open_project_bound` 仅在 `workspace.acquire()` 成功后创建/武装 `OpenCancelGuard`；busy 错误路径零副作用直接返回；所有非 sync 失败路径明确 disarm。② 让 cleanup 生命周期持有 writer guard（例如把 `OwnedMutexGuard` 移入 `OpenCancelGuard`/cleanup task，在 restore 完成后才 drop），确保 restore 与并发写串行；或把整个 `open_project_bound` 改为 detached 事务，像 HTTP 路径一样原子继续/回滚；不要在释放 writer guard 后无锁 restore。③ 添加确定性回归：writer busy 时 open 失败后并发写者 rename/sync/import asset 保留且媒体文件存在；cancel/drop 中途 restore 与并发写者串行、不删他人新增媒体；检查 `WorkspaceLeaseGuard` cleanup 同样持锁。

### 2. 普通｜优雅停机不等待/中止 detached 事务：慢 Bind 被 runtime 截断后留下已绑定 manifest + 无 `.cutline`/lease 的部分状态，重启 reconcile 以不完整同步提交

探针：`/tmp/opencode/B07-review-r8/probe_shutdown_detached.py`、`/tmp/opencode/B07-review-r8/probe_shutdown_restart.py`；日志 `probe_shutdown_detached.log`、`probe_shutdown_restart.log`。

- **输入**：临时 ws 含 `dummy.mp4`（invalid）+ `doc.txt`；设置 `FFPROBE` 为 `started`/`release` 文件闩锁包装脚本（`-version` 直通，其他调用触碰 `started` 后在循环等待 `release`）；启动真实 A 服务 `cutline --desktop`；创建未绑定项目 P；原始 socket POST Bind，等待 `ws/.cutline` 与 `started` 后 RST 断连；保持 `release` 不存在，关闭 A stdin 触发优雅停机；记录退出耗时、manifest/`.cutline`/owner/lease 状态及孤儿进程；随后写 `release` 并单独重启 A（不启动 B），检查 manifest 并在重启后调用 Sync。
- **期望**：优雅停机应等待/取消 detached 事务并使其原子完成（完整提交：manifest 绑定且 `.cutline`/owner/lease 已提交/锁释放；或完整回滚：manifest 未绑定且本次 `.cutline` 清理）；不能留下部分 manifest + 无租约，也不能由重启 reconcile 将未完成 sync 的绑定当成功。
- **实际**：
  - `probe_shutdown_detached.py`（3/3 复跑，日志 `probe_shutdown_detached_{1,2,3}.log`）：`saw_started=true`；A 优雅停机 **0.007–0.008 s** 退出 `0`；`manifest_after_stop=true`（241 字节，workspace_dir 已持久绑定 ws），`cutline_after_stop=false`（`.cutline` 整个被移除，`.cutline/workspace.lease` 与 owner 都不存在）；`orphan_processes=[]`；B 服务随后 create ws 返回 **201**。
  - `probe_shutdown_restart.py`：停机后 `after_stop={"workspace_dir":true,"workspace_files":null,"workspace_issues":null,"assets":0,"cutline_exists":false}`；单独重启 A 后 `after_restart={"workspace_dir":true,"workspace_files":null,"workspace_issues":null,"assets":0,"cutline_exists":true,"owner_len":115}`（启动 reconcile 直接取得/提交 lease）；随后 HTTP Sync **200** 才把 `workspace_files` 补为 `["doc.txt"]`、issues 记录 dummy 无法读取。
- **根因**：HTTP handler 的 detached `JoinHandle` 仅被 handler await；客户端已断开后 handler future 被 drop，JoinHandle 丢弃不强引用后台任务。`start_server` 的 graceful shutdown 只等待 axum in-flight 连接，不跟踪 detached workspace 任务；`RunningServer`/runtime 在主函数返回后 drop，Tokio 取消仍阻塞在同步中的 detached future。`WorkspaceLeaseGuard` Drop 可能尝试 spawn cleanup，但 runtime 关闭中清理未完成，最终由 `PinnedWorkspaceLease` Drop 回滚/释放新 `.cutline`/锁（因此无锁/进程泄漏）；`sync_workspace_locked` 早先持久化的 `workspace_dir` 留在 manifest，重启 `OwnerServer::start` 的 `collect_bound_workspace_refs` 仅重新取得/提交租约而不补跑 sync，形成“部分同步的绑定”被恢复。这是作者第 8 轮残留第 2/3 项提及但未做 shutdown 注入验证的明确复现。
- **最小修复**：在服务/App 或 `WorkspaceOwners` 注册 detached 事务任务句柄/关闭令牌，graceful shutdown 时显式等待事务完成（有界）或取消并等待 rollback/cleanup task 完成后再释放 runtime/退出；停机路径需把未提交事务的项目字段回滚到绑定前快照，随后清理 `.cutline`/token；不要把 runtime drop 当成事务边界；补 RST + 立即 EOF 停机（慢 Bind/Create/Sync 闩锁）回归，断言仅完整 commit（含 workspace_files/owner/lease）或完整 rollback（manifest null、无 `.cutline`/无 active token/无孤儿子进程），重启后不出现半同步绑定。

## 问题表（第 8 轮，按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高** | `src/application/locate.rs::open_project_bound` 的 `OpenCancelGuard`（armed 早于 `workspace.acquire`、Drop 异步 `rollback.restore` 无 writer guard）；同类 `WorkspaceLeaseGuard::Drop` cleanup | 持有 `workspace.acquire()` writer guard；调用公开 `open_project_with_store(&store, ws)` 得 `workspace_busy`；在 guard 内完成并发 update（name/workspace_files/issues + 新 Asset + `media/<id>.mp4`）；等待异步 cleanup | 3/3 失败 open 把并发写者刚提交的 name/files/issues 回退为旧快照，新 asset 从 manifest 删除且媒体文件被永久删除；属于失败调用造成数据丢失，B08 existing-Store open 层不可用；busy 路径本应无副作用 | 仅 `workspace.acquire()` 成功后创建/武装 guard；busy 路径立即返回且零副作用；cleanup 必须持有 writer guard 或事务 detached 串行化 restore，禁止释放 writer 后无锁 restore；补 busy open 无副作用与 cancel 中途并发写/媒体保留测试 | `store_owner` 新回归、`cli_json`、`inspect_application`、`session_lease`、B08 open 并发回归、全量 |
| **普通** | `src/api.rs::{create_with_workspace, manage_workspace_inner}` detached `tokio::spawn` 生命周期、`src/lib.rs::start_server` graceful shutdown、`src/session/transport/owner.rs::WorkspaceLeaseGuard`/`WorkspaceOwners` 停机清理、`locate::WorkspaceRollback` | ffprobe 闩锁阻塞慢 Bind；原始 socket RST；不释放 latch，立即关闭 stdin 触发 A 优雅停机 | A 0.007 s 退出；manifest 已绑定 ws 但 `.cutline`/lease 被移除；重启 reconcile 提交未完成 sync 的绑定（workspace_files 为空），后续 Sync 才补齐；无锁/孤儿进程残留但事务既非完整 commit 也非完整 rollback | 注册并追踪 detached 事务，graceful shutdown 等待完成或有界取消并等待 rollback/cleanup；保证停机后 manifest/lease 二态一致；补 RST+立即停机慢 Bind/Create/Sync 闩锁回归与重启一致性断言 | `store_owner` 停机回归、`session_lease`、`session_transport`、全量、B08 取消/停机 |
| **观察** | `WorkspaceLeaseGuard::Drop`/`OpenCancelGuard::Drop` runtime 关闭/无线程失败路径、`WorkspaceRollback` ID 集合清理、`open_project_bound` commit 失败 restore、`PinnedWorkspaceLease::matches_current_workspace` PermissionDenied、同用户 TOCTOU、底层 fsync/写失败 | 代码核对 + 作者新增测试 + 独立停机/取消探针 | 极端 runtime shutdown/panic/无线程时 cleanup spawn 可能不执行或滞后；restore 仅恢复 sync 字段并按旧 ID 集删本次新增（绕 writer guard 的并发 asset 可能误删）；chmod000 兼容保留；底层 I/O 注入未测 | 记录并后续补 cleanup 同步兜底/停机等待/并发非 sync asset 测试；macOS/Windows/真实环境另行验证 | 后续 `store_owner`、全量 |
| **观察** | `edit_application` 既有 fork/exec `.lock` 瞬态 | 本轮独立相关 209/0/1、全量见下表均未复现；历史作者/前轮日志保留 | 非 B07 路径既有并行 flake 归 B05/A04 范围外，不作为 B07 通过或失败依据 | 保留原日志，不改测试/不跳过 | 全量 |

## 独立运行命令、真实计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework8`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r8/`。

| 命令/步骤 | 真实退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误 / 0 警告 | `check.log` |
| **卡片验证集**：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **73 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 43、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored | `card.log` |
| **相关回归 13 目标**：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker --test speech_api --test speech_application --test mcp_media_boundaries --test mcp_export_safety` | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 既有 1 ignored；`edit_application` 15/15） | `related.log` |
| **全量 Rust**：`cargo test --locked --no-fail-fast` | **0** | **692 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；lib 56、main 0、集成 636、doc 0；相对第 7 轮 689 增加 `store_owner` +3；忽略均既有 manual/helper；本轮未复现 `edit_application` 并行 flake） | `full.log` |
| 第 1–7 轮独立探针复跑：`prior_probes.py all`、`probe_owner_prune.py`、`probe_swap_fixed.py`、`probe_cancel_leak.py`、`probe_concurrent_create.py`、fd、模式 0755/0555/0500/0400、活跃 owner/lease hardlink/symlink | 探针 0 | 详见上文输出：drip 0.609s/backlog 0.607s `timeout`；无端点 0.593s `store_locked`；API 201/409/A0/B3；open 同 data/外部锁 `store_locked`；64 idle 0.014s；rename/recreate 409 `workspace_busy`；failbind400 无 `.cutline`；syncmissing400 旧形状；替换 `.cutline` owner 115→115/锁占用；symlink victim 保持；early modes 保持/victim；预置字节24/24；late fail owner115/Sync200/停机保留；owner-prune A409/未绑定/无 `.cutline`/B201；swap A409/wsdir null/B201/owner115；cancel 3/3 owner/lease `[115,115]`/Clear后`[0,0]`/B201；concurrent create 5/5 15×200+1×201/1 bound；活跃 owner/lease hardlink/symlink 409 + victim/链接保留；fd20→20 | `prior_output.log`、`probe_owner_prune.log`、`probe_swap_fixed.log`、`probe_cancel_leak.log`、`probe_concurrent_create.log`、`fd_probe.log` |
| 独立临时测试：`r7` public `release`+active token 序列 | **0** | **1 通过 / 0 失败**：pending 不提前降 refs，最后 commit 后 `held_count=0`、另一 owner 可立即 acquire | `refleak_test.log` |
| 作者未写新反例探针：`probe_open_cancel_busy.rs`（3 trials） | **101**（探针按预期断言违规失败） | **3/3** `err=workspace_busy reverted=true name="old-name" files=["old.txt"] issues=[] assets_has=false asset_file_exists=false` | `opencancel_test3.log`、`probe_open_cancel_busy.rs` |
| 新停机探针：`probe_shutdown_detached.py`（3/3）、`probe_shutdown_restart.py` | 探针 0 | A 优雅停机 0.007–0.008s exit0（3/3）；manifest bound true、`.cutline=false`；无孤儿进程；B create 201；restart reconcile owner_len115、workspace_files null；之后 Sync 200 补齐 `["doc.txt"]`/issue | `probe_shutdown_detached.log`、`probe_shutdown_restart.log` |
| `git diff --check`、隔离副本哈希/临时测试清理 | **0** | 无空白错误；六文件哈希与作者第 8 轮一致；`src/session/lease.rs`/`transport.rs` 未改；`tests/store_owner.rs` 40→43 仅追加；临时测试 `zz_review_r8_*.rs` 均已删除 | 本轮终端 |

**环境缺项（不扩大通过范围）**：仅 Linux x86_64 实测；**macOS/BSD 未编译/未运行**：`/dev/fd` 句柄锚点、O_NOFOLLOW/权限/commit 身份、detached/guard 取消语义与 Apple/BSD sockaddr/errno 仅静态；**Windows 未编译/未运行**：目录句柄/dev-ino 回退、命名管道/ACL/权限/取消/停机路径仅静态，不宣称 Windows 通过。未启动真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合/真实媒体模型/FCP 真机；未运行前端构建/测试（本卡无前端改动）；350 ms idle 关闭长连接仍在，B08 写入/取消/大响应必须每请求新鲜连接或剩余总 deadline 内重连幂等重试，并必须复用修复后的取消安全/停机安全 token 事务接口；同用户 TOCTOU、底层 fsync/写失败注入、真实媒体导入失败清理仍属观察残留。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 将第 8 轮候选当作已验收基线接入写入。** 必须先修复高优先级 `OpenCancelGuard`：writer busy 时 `open_project_bound` 失败仍执行异步 rollback，覆盖并发写者的同步字段并删除新增 asset 媒体文件（3/3 复现）；同时保证 `OpenCancelGuard`/`WorkspaceLeaseGuard` cleanup 全程持 writer guard 或通过 detached 事务串行化，失败路径零副作用。再处理普通 shutdown 原子性：优雅停机等待/取消 detached 事务并完成 commit/rollback，避免 manifest 绑定而 `.cutline`/lease 消失、重启 reconcile 提交未完成 sync 的部分绑定。修复后复跑卡片 73/0/2、相关 209/0/1、全量 692/0/11（或实际 retry）、第 1–8 轮全部探针，以及新增 busy-open 数据保留/媒体文件、取消+停机原子性回归。
- **本轮可保留的已验证结论（仅本机 Linux、第 8 轮六文件哈希）**：第 7 轮 HTTP 断连取消（运行中服务）detached 事务原子完成、Clear 释放锁/B 201、active token pending_releases 最后收尾无 refs0 持锁、16 并发 create 唯一项目复用已闭合；第 1–7 轮行为与旧错误/退出码/鉴权/无 TCP/重启幂等边界保持；`commit_token` 缺失/重复/身份校验、早失败权限/字节/inode/victim、owner-prune、活跃 owner/lease 替换 victim、`WorkspaceRollback` 并发 preview/turn 保留与 sync 新增 artwork 清理、fd 稳定由作者卡片 73/0/2 与独立探针确认。**不得扩大**为 `open_project_with_store` busy/cancel/panic 无副作用、detached 事务停机原子性、macOS/Windows 通过或真实桌面/Pi/SSE/宿主/FCP 通过。
- **明确限制**：`OpenCancelGuard` 当前在 `workspace.acquire()` 前 armed，Drop spawn 的 restore 不持有 writer guard；`WorkspaceLeaseGuard::Drop` cleanup 同样依赖 runtime 且无 writer guard；detached HTTP 任务句柄未纳入 graceful shutdown；`sync_workspace_locked` 在 commit 前先持久化 workspace_dir，进程中途退出可能留下需重启 reconcile/再次 Sync 的绑定；350 ms idle、同用户 TOCTOU、chmod000 PermissionDenied 兼容、底层写失败/fsync 静默继续保留为未解/观察；B08 必须等待上述修复后再用 pinned API 接入，不得直接 `WorkspaceLease::try_acquire`/`Store::open`、新增 TCP、删除/抢占 `.lock`/`.cutline`/端点文件。

---

# B07　独立复核　第 9 轮

- 复核人及被复核候选身份　独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 9 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 9 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs a931ce41a1d0e10211122f5497878a2cff8c045809e15e80d753e1eb4251d7ef`
  - `src/application/locate.rs b057c14189ae827e1b1b913396c3f6cea715aab821ffd45c09197572b9f1c68c`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（本轮未改）
  - `src/session/transport/owner.rs 37867164ca561c85bbff8f015465469a7b7f00a6619d61762ec911c5962356dc`
  - `tests/store_owner.rs bb23441aaeec9767cf591fece9e57cb3332ac8d2151ece0135e3fbe40e1f9d0f`
  - `src/api.rs 833331edd59885440516e1234e19479da96d43c94cbdea13ef3da5da39020383`
  - `src/session/lease.rs f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`（未修改）
- 结论　**返工**。第 8 轮两项高/普通问题确认闭合：busy writer 下 `open_project_with_store` 返回 `workspace_busy` 零副作用且并发写者字段/asset/媒体全部保留（独立 `probe_open_cancel_busy_fixed.rs` 3/3 输出 `reverted=false name="new-name" ... assets_has=true asset_file_exists=true`）；RST+立即 EOF 优雅停机经 detached 事务 permit/shutdown token/Notify 取消回滚，独立慢 Bind 停机探针 A 0.016 s exit 0、manifest `workspace_dir=null`、无 `.cutline`/owner/lease、无孤儿子进程，重启不接纳半同步绑定；作者 47 项 `store_owner`（含平稳停机 Bind/Create/Sync、startup 取消、busy open、cleanup writer guard、bypass asset 保留）通过，第 1–8 轮探针/回归保持。**但发现两项新缺陷：① 停机期间排队等待 workspace 操作锁的多个 `POST /api/projects {"workspace_dir": ws}` 在 shutdown token 已取消后仍逐个执行 `app.store.create`，8 个请求全部返回 503“Cutline 服务正在关闭”却留下 8 个未绑定项目条目（项目总数 1→9），连续 3/3 复现；② `.workspace-sync-committed` marker 使用直接 `fs::write`/`is_file`，符号链接 marker 会在成功 Bind 时把 victim 文件覆盖为 `1\n`，损坏为目录的 marker 被当作缺失，使正常已提交空绑定在 `.cutline` 被删除重建且工作区有新候选文件时被误回滚解绑。** 两项均属本轮新增 shutdown/marker 机制的可复现缺陷，当前候选仍不得签发 B07 通过，不允许 B08 以本轮作为已验收基线接入写入。

## 第 8 轮问题与第 9 轮独立复验

| 第 8 轮问题 | 第 9 轮独立证据 | 结论 |
|---|---|---|
| 高｜失败的 `open_project_with_store` busy 时武装 `OpenCancelGuard`，异步 rollback 覆盖并发写者并删除新 asset/媒体 | 独立修正谓词后的 `probe_open_cancel_busy_fixed.rs`（3 trials，rework9 源码临时集成测试运行后删除）：每次 `err=workspace_busy reverted=false name="new-name" files=["new.txt"] issues=["new-issue"] assets_has=true asset_file_exists=true`；任务测试 exit0。作者新增 `open_project_with_store_busy_has_no_side_effects_with_concurrent_writer`、`open_project_cancel_cleanup_holds_writer_guard_and_preserves_bypass_asset` 通过；`WorkspaceRollback` 仅清理 `workspace_rel.is_some()` 的 sync-owned 新增项，bypass-writer asset/media 保留；`OpenCancelGuard`/`WorkspaceLeaseGuard` cleanup 持 writer guard 至 restore/token 释放。 | **已闭合** |
| 普通｜优雅停机不等待 detached 事务，慢 Bind 留下 manifest bound + 无 `.cutline`，重启 reconcile 接受半同步绑定 | 独立 `probe_shutdown_detached.py`（rework9）：慢 Bind ffprobe 闩锁 + RST + 立即 EOF，`a_exit=0` 0.016 s，`manifest_after_stop=false`、`cutline_after_stop=false`、owner/lease null、`orphan_processes=[]`、B create **201**，A 重启在 B 持锁时 409 `workspace_busy`；独立 `probe_shutdown_restart.py`：停机 `workspace_dir=false/cutline=false`，单独重启后仍 `workspace_dir=false/cutline=false/owner_len=null`，后续 Sync **400** 不再接受半同步绑定；`probe_startup_shutdown.py`（startup-folder 慢 Bind + EOF）exit1 0.007 s、manifest_bound=false、cutline absent、锁空闲、重启成功绑定。作者 `workspace_graceful_shutdown_drains_detached_transactions_without_partial_state`（Bind/双 Bind/Sync/Create + 重启）与 `startup_reconcile_rolls_back_orphan_partial_binding_without_lease` 通过。**新增排队 Create 在停机后仍创建孤儿项目（见新反例 1）。** | **已写场景闭合；并发排队 Create 停机未闭合** |
| 第 1–8 轮回归 | 独立 `prior_probes.py all`（rework9）：drip 0.610 s/backlog 0.609 s `timeout`；无端点 0.607 s `store_locked`；API A201/B409 `workspace_busy`/A locate0/B locate3；同 data owner open 与外部锁 open 均 `store_locked` 无 `.cutline`；64 idle 0.010 s；rename/recreate A Sync 409；failbind 400 无 `.cutline`/wsdir null；syncmissing 400 旧 error-only；替换新 `.cutline` owner 116→116/锁占用；symlink victim 保持；early mode 0755/0555/0500/0400 保持/victim/symlink 保持；预置 lease/owner 24/24；late bind 400 owner116/已绑定、Sync200、停机 `.cutline` 保留；`probe_owner_prune.py` A Bind409 `workspace_stale`/未绑定/无 `.cutline`/B201/A 后续Sync400；`probe_swap_fixed.py` A409/wsdir null/B201/owner116；`probe_cancel_leak.py` 3/3 owner/lease `[116,116]`、Clear 200/`[0,0]`、B201；`probe_concurrent_create.py` 5/5 `{"200":15,"201":1}`/1 bound；活跃 owner/lease hardlink/symlink 409+ victim/链接留存；fd 20→20。 | **保持通过** |

## 作者未写的第 9 轮新反例、输入、输出与复现率

### 1. 普通｜停机期间排队等待 workspace 操作锁的 Create 请求在 shutdown token 取消后仍写盘，全部 503 但留下孤儿未绑定项目

探针：`/tmp/opencode/B07-review-r9/probe_shutdown_queued_create.py`（日志 `probe_shutdown_queued_create.log`；真实 `target-B07-review-rework9/debug/cutline`）。

- **输入**：合成 ws 含 invalid `dummy.mp4`+`doc.txt`；`FFPROBE` 替换为 `started`/`release` 文件闩锁脚本；启动真实 A 服务；`POST /api/projects {"name":"slow-bind"}` 得到项目 P；原始 socket 发 `POST /api/projects/P/workspace {"action":"bind","path":ws}`，等 `ws/.cutline` 与 `started` 后 RST 断连（慢 Bind 事务占 workspace 操作锁并阻塞闩锁）；随后启动 8 个并发 HTTP `POST /api/projects {"name":"queued-i","workspace_dir":ws}` 等待操作锁（0.5 s 后全部仍存活、项目数仍 1）；关闭 A stdin 触发优雅停机（不释放闩锁）。
- **期望**：shutdown token 已取消后，排队中的请求在取得锁时应立即返回 unavailable，不再执行 `store.create` 等副作用；除原始已存在项目 P 外不应新增项目条目；所有请求 503、无新 manifest/`.cutline`，服务有界退出且无锁/进程泄漏。
- **实际**（连续 **3/3**，日志 `probe_shutdown_queued_create.log` 及复跑输出）：
  - 8 个排队请求全部返回 **503** `Cutline 服务正在关闭`；A 优雅停机 exit0 0.016–0.032 s；无线程悬挂；`.cutline` 不存在、owner/lease null。
  - 但 `project_count=9`、`unbound_projects=9`、`bound_projects=0`：停机前只有 1 个项目（原始 `slow-bind`），8 个被取消请求各自仍在 `data/projects/<uuid>/project.json` 写入了一个未绑定项目（`queued-5/3/2/6/1/...`，`workspace_dir=null`、`workspace_files=null`、issues null）。
- **根因**：`src/api.rs::create_with_workspace` 先 `lock_workspace_operation(&valid).await`，随后即 `acquire_if_absent_pinned`、`store.find_by_workspace_dir`、`store.create`、`ws.acquire`、`select!` 才检查 `shutdown.cancelled()`；`manage_workspace_inner` 同样在若干副作用前无 shutdown 快检。排队请求在锁释放后（shutdown 已取消）依次继续并完成 `store.create`，之后才进入 `select!` 走 `rollback_and_release`，但 Store 无删除 API（作者第 9 轮残留 #3 已提及单个取消 Create 留未绑定条目），因此每请求留下一个孤儿项目；这是可在取得锁后、创建任何项目之前通过检查 shutdown token 避免的窗口。
- **最小修复**：在 `create_with_workspace` 取得操作锁后、任何 `acquire/create` 前检查 `shutdown.is_cancelled()` 并立即返回 `ApiError::unavailable("Cutline 服务正在关闭")`；在 `store.create` 前再次快检；`manage_workspace_inner` Bind/Sync/Clear（尤其 Clear 是否允许停机后完成需明确策略）取得锁后同样快检；`bind_startup_inner` 同步检查。若仍需支持取消后的新建 Create 清理，需 Store 层授权删除 API；当前至少保证停机已取消的排队任务零新写。补多请求排队 create + 慢 Bind RST + EOF 回归：全部 503、项目总数不增（仅原项目）、无 `.cutline`/锁/孤儿任务。

### 2. 普通｜`.workspace-sync-committed` marker 路径不防 symlink/hardlink，victim 被覆盖；damaged 非普通 marker 被当缺失，正常已提交空绑定被误回滚

探针：`/tmp/opencode/B07-review-r9/probe_marker_edges.py`（日志 `probe_marker_edges.log`；真实 rework9 binary）。

- **输入/实际**：
  1. **symlink marker**：启动真实服务，`POST /api/projects {"name":"p"}` 得项目 P；创建 `victim.txt` 内容 `VICTIM-KEEP`；在 `data/projects/P/.workspace-sync-committed` 放指向 victim 的符号链接；`POST /api/projects/P/workspace {"action":"bind","path":ws}` 返回 **200**。结果 `marker_islink=true`、`victim="1\n"`——`mark_workspace_sync_committed` 的 `fs::write` 跟随符号链接把项目外 victim 覆盖；`workspace_sync_is_committed` 的 `.is_file()` 也跟随链接，任意指向普通文件的 marker 会被当作已完成提交。
  2. **damaged marker（目录）+ 已提交空绑定**：`POST /api/projects {"name":"empty","workspace_dir":ws-empty}` 返回 **201**（`marker_after_commit=true`）；停机后把 marker 替换为目录，删除 `.cutline` 目录并在 workspace 新建 `doc.txt`；重启服务。结果 `dir_marker_restart={"ready":true,"workspace_dir":null,"cutline_exists":false,"owner_after":false}`——正常已提交空绑定的 marker 因非普通文件被 `is_file()` 判为缺失，heuristic 将其当孤儿半同步解绑；无 `.cutline`/owner 且未重新绑定。
  3. 对照：**valid marker** 正常空绑定停机后删除整个 workspace 重建并加入 `doc.txt`，重启仍 `workspace_dir_kept=true, cutline_exists=true`（marker 文件正常时保留行为符合预期）。
- **影响**：marker 路径为 app 数据目录内部路径，利用需对 data dir 有写权限（同用户/同权限本地写入属既有信任边界），但这是本轮新增 marker 的路径安全/损坏处理缺口：symlink/hardlink 可导致项目数据外文件被覆盖，损坏/非普通 marker 会把已提交空绑定误判为孤儿并解绑；`fs::write` 失败也被忽略，可能留下 marker 缺失的已提交项目。
- **最小修复**：marker 读写改 `symlink_metadata` 校验普通文件、拒绝 symlink/hardlink（Unix `nlink==1`，必要时属主/模式 0600 或仅存在性安全策略），写入走临时文件 `O_NOFOLLOW`/`create_new` + rename + fsync，失败返回结构化错误或至少不把已提交项目标为已写成功；`workspace_sync_is_committed` 对损坏/非普通 marker 采取保守失败/保留策略，不视作“缺失”触发回滚；损坏 marker 与孤儿/正常空绑定分类需显式测试，清理仅按 exact regular-file marker。补 symlink/hardlink marker victim、marker 为目录/0 字节/不可读、正常空绑定删除重建、旧项目无 marker、孤儿 marker 损坏等回归，断言 victim 不变、已提交绑定不被误回滚、孤儿不被误接受。

## 问题表（第 9 轮，按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **普通** | `src/api.rs::create_with_workspace`（锁后 `store.create` 前无 shutdown 检查）、`manage_workspace_inner`、`src/lib.rs::bind_startup_inner`；`WorkspaceOwners::shutdown_handle/TransactionPermit` | 慢 Bind 占 ws 操作锁 + ffprobe 闩锁；8 个并发 POST `create(workspace_dir=ws)` 等锁；EOF 停机 | 3/3 8 个排队请求均 503 `Cutline 服务正在关闭`，但 shutdown 后仍各自 `store.create`，项目总数 1→9、9 个未绑定 manifest（仅 1 个原项目），产生用户可见孤儿项目；停机等待/退出本身及时无锁泄漏 | 锁后/任何副作用前检查 `shutdown.is_cancelled()` 返回 503；create 前二查；Manage/Startup 快检并明确 Clear 停机策略；补多排队 create 停机回归断言项目数不增/无新 manifest/全 503/有界退出 | `store_owner` 新停机并发回归、`cli_json`、`session_lease`、`session_transport`、全量、B08 取消/停机 |
| **普通** | `src/application/locate.rs::{mark_workspace_sync_committed, clear_workspace_sync_committed, workspace_sync_is_committed}`、`WorkspaceRollback::restore` 的 marker 清理 | `data/projects/<id>/.workspace-sync-committed` 为 symlink→victim 后 Bind；或正常空绑定后 marker 换目录、删 `.cutline`、加 doc.txt 重启 | symlink marker 成功 Bind 将 victim 覆盖为 `1\n`（路径未防 symlink/hardlink）；非普通/损坏 marker 被当缺失，正常已提交空绑定被误回滚解绑；marker 写入失败静默；有效 marker 的删除重建保留已通过 | `symlink_metadata` 拒绝 symlink/nlink>1/非普通；marker 原子写+O_NOFOLLOW/rename/fsync，错误结构化或保守；损坏 marker 不静默缺失、不触发正常绑定回滚；仅精确普通文件清理；补 victim/损坏/空绑定/旧项目/孤儿回归 | `store_owner` marker/停机回归、`inspect_application`、全量、B08 启动/写入 |
| **观察** | `workspace_has_sync_candidate` heuristic（4096 visited/depth32、目录忽略集合、无 candidate 不 rollback） | 静态核对作者 orphan 回滚测试与正常空绑定 | 仅对“无 marker+无 `.cutline`+同步字段全空+存在可扫描候选文件”的子集自动回滚；空/不可支持文件/超限工作区/旧无 marker 项目存在启发式误判空间（已由其候选扫描条件限制，未在正常有 marker 数据误伤） | 后续以 marker 为核心持久状态替代启发式，明确 legacy 无 marker 迁移/拒绝策略；补旧项目/空绑定/超限候选测试 | 后续 `store_owner`、全量 |
| **观察** | 既有 `edit_application` fork/exec `.lock` 瞬态、macOS/BSD/Windows 静态、同用户 TOCTOU、底层 fsync/写失败注入、真实环境 | 本轮卡片/相关/全量见下表，未复现既有 flake；仅 Linux x86_64 实测 | 非 B07 路径既有并行 flake 归 B05/A04 外；macOS/Windows/真实桌面/Pi/SSE/FCP 未验，跨平台取消/停机/权限路径静态 | 保留历史日志不改测试/不跳过；跨平台与真实环境另行验证 | 后续全量/平台/真实宿主 |

## 独立运行命令、真实计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework9`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r9/`。

| 命令/步骤 | 真实退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误 / 0 警告 | `check.log` |
| **卡片验证集**：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **77 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 47、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored | `card.log` |
| **相关回归 13 目标**：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker --test speech_api --test speech_application --test mcp_media_boundaries --test mcp_export_safety` | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 既有 1 ignored；`edit_application` 15/15） | `related.log` |
| **全量 Rust**：`cargo test --locked --no-fail-fast` | **0** | **696 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；相对第 8 轮 692 增加 `store_owner` +4；忽略均既有 manual/helper；本轮未复现 `edit_application` 并行 flake） | `full.log` |
| 第 1–8 轮独立探针复跑：`prior_probes.py all`、`probe_owner_prune.py`、`probe_swap_fixed.py`、`probe_cancel_leak.py`、`probe_concurrent_create.py`、fd、模式 0755/0555/0500/0400、活跃 owner/lease hardlink/symlink、`probe_shutdown_detached.py`、`probe_shutdown_restart.py`、`probe_startup_shutdown.py`、`probe_open_cancel_busy_fixed.rs` | 探针 0（除 busy 源码修正后 0） | 详见上文：drip 0.610s/backlog 0.609s；无端点 0.607s；API 201/409/A0/B3；64 idle 0.010s；rename 409/failbind400/syncmissing400；replace owner116→116；symlink victim 保持；modes 保持/victim；preexisting24/24；late fail owner116/Sync200/cutline true；owner-prune A409/未绑定/B201；swap A409/wsdir null/B201/owner116；cancel 3/3 `[116,116]`/Clear`[0,0]`/B201；concurrent create 5/5 15×200+1×201/1 bound；活跃 hardlink/symlink 409/victim 保留；fd20→20；busy open 3/3 reverted=false；停机 Bind RST EOF manifest null/cutline absent/B201；重启不接纳半同步 Sync400；startup shutdown exit1 manifest unbound/restart bound；shutdown restart after restart bound=false/owner null | `prior_output.log`、`probe_owner_prune.log`、`probe_swap_fixed.log`、`probe_cancel_leak.log`、`probe_concurrent_create.log`、`fd_probe.log`、`probe_shutdown_detached.log`、`probe_shutdown_restart.log`、`probe_startup_shutdown.log`、`opencancel_test.log` |
| **作者未写新反例 1**：`probe_shutdown_queued_create.py` ×3 | **0**（脚本） | **3/3**：8 排队 create 全 503，A exit0 0.016–0.032s，`project_count=9`/`unbound_projects=9`/`bound_projects=0`，cutline absent/owner lease null | `probe_shutdown_queued_create.log` 及复跑输出 |
| **作者未写新反例 2**：`probe_marker_edges.py` | **0**（脚本） | symlink marker Bind200/victim `"1\n"`；dir marker 正常空绑定重启 `workspace_dir=null`/cutline false；valid marker 删除重建目录保留 `workspace_dir_kept=true`/cutline true | `probe_marker_edges.log` |
| `git diff --check`、隔离副本哈希/临时测试清理 | **0** | 无空白错误；六文件哈希与作者第 9 轮一致；`src/session/lease.rs`/`transport.rs` 未改；`tests/store_owner.rs` 43→47 仅追加；临时 `zz_review_r9_*.rs` 已删除 | 本轮终端 |

**环境缺项（不扩大通过范围）**：仅 Linux x86_64 实测；**macOS/BSD 未编译/未运行**：`/dev/fd` 句柄锚点、O_NOFOLLOW/权限/commit 身份、detached permit/shutdown token、marker 清理与 Apple/BSD sockaddr/errno 仅静态；**Windows 未编译/未运行**：目录句柄/dev-ino 回退、命名管道/ACL/权限/取消/停机/marker 路径仅静态，不宣称 Windows 通过。未启动真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合/真实媒体模型/FCP 真机；未运行前端构建/测试（本卡无前端改动）；350 ms idle 关闭长连接仍在，B08 写入/取消/大响应必须每请求新鲜连接或剩余总 deadline 内重连幂等重试；同用户 TOCTOU、底层 fsync/写失败注入、真实媒体导入失败清理、`workspace_has_sync_candidate` 启发式覆盖范围仍属观察残留。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 将第 9 轮候选当作已验收基线接入写入。** 先修复两项可复现缺陷：① 停机已取消后排队事务仍写盘创建孤儿项目（锁后/`store.create` 前检查 shutdown token，Manage/Startup 同步，明确 Clear 策略；补排队并发停机回归）；② `.workspace-sync-committed` marker 路径安全/损坏处理（拒绝 symlink/hardlink/非普通、原子写、损坏不误当缺失、不误回滚正常空绑定、失败不静默）。修复后复跑卡片 77/0/2、相关 209/0/1、全量 696/0/11（或实际 retry）、第 1–9 轮全部探针，以及新增排队 create 停机、marker symlink/损坏/空绑定回归。
- **本轮可保留的已验证结论（仅本机 Linux、第 9 轮六文件哈希）**：第 8 轮 busy open 零副作用/并发 writer asset媒体保留、cleanup writer guard 串行、RST+EOF 慢 Bind/Create/Sync 完整 rollback（或已提交绑定 Sync 保留原 files/issues）、startup-folder 慢 Bind 停机取消可重启、重启不再接受孤儿半同步绑定（有候选文件时）、正常有 marker 的空绑定删除重建目录保留、pinned token pending release/refs0 清理、并发 create 单绑定、第 1–8 轮所有探针/旧错误/权限/victim/owner-prune/swap/fd 稳定均通过；`src/session/lease.rs`/`transport.rs` 未改，旧测试未弱化。**不得扩大**为排队 Create 停机零写入、marker 路径/损坏安全、无 runtime/阻塞线程超时/底层 I/O 注入、macOS/Windows 通过或真实桌面/Pi/SSE/宿主/FCP 通过。
- **明确限制**：`Handler` 仅在 select 的 sync await 阶段监听 shutdown token，取得操作锁后的 `store.create`/marker/lease 取得前仍可发生副作用；Store 无删除 API 导致单个已取消 Create 仍可能留未绑定条目；marker 路径在 app data dir 仍按同用户信任但不应跟随 symlink/hardlink；`workspace_has_sync_candidate` 仅覆盖候选扫描子集；30 s 停机等待超时后继续关停/阻塞 spawn_blocking 未注入；350 ms idle、chmod000 PermissionDenied 兼容、同用户 TOCTOU、底层写失败保持；B08 必须等待修复后复用 pinned token/guard/事务 permit，不得绕过 shutdown 检查或自行写 marker。

---

# B07　独立复核　第 10 轮

- 复核人及被复核候选身份　独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 10 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 10 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs 168206154688bb38ddc00b66e6645b4392486f1ca0c1a29780bf2bdd3b1716de`
  - `src/application/locate.rs ebeac360696babe2dc54eb17794cc007ab5f2d2fc2da5682600d13e34acb2f41`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（本轮未改）
  - `src/session/transport/owner.rs c8bf56ddbd13dcfe782cacb49ee0b9b31981d520197831f301503a1b81a850ef`
  - `tests/store_owner.rs 4677b6153a9c173a096c685b313bc567fe3163c79d44d38c0b871a7221c910f7`
  - `src/api.rs ddb995a1619854e7b04eebe3d02b680d7c1af84fcdb201dbe5b25c4f0524c148`
  - `src/session/lease.rs f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`（未修改）
- 结论　**返工**。第 9 轮两项问题在作者场景与独立探针中确认闭合：慢 Bind 占锁时 8 排队 Create 全部 503 且 `project_count=1`（无新项目/manifest/锁/fd 泄漏，重启一致）；marker symlink 返回 500 且 victim `VICTIM-KEEP` 不变，已提交空绑定 receipt 有效时损坏 marker 不误回滚；第 8 轮 busy open/停机 drain、第 1–8 轮探针全部保持通过。**但发现第 10 轮新兼容性缺陷（可致旧项目失去所有权并被另一 data dir 接管）：第 9 轮合法旧项目在常见 `umask 002` 下生成的 legacy marker 为 `1\n` + mode 0664（无 receipt）；第 10 轮将其判为 `Damaged(权限不安全 664)`，启动 reconcile 虽保留 manifest，却跳过启动租约恢复并继续提供服务：owner/lease 为空、工作区锁空闲，A 的 Sync/Bind 返回 500 `workspace_marker_error`，Clear 后 marker 仍残留，且另一 data dir 的 B 可 create 同 workspace 返回 201，即使 A 仍在运行且项目 manifest 仍绑定该 workspace。控制组 `umask 022` 生成的 mode 0644 legacy marker 则正常恢复 lease、B 409 workspace_busy。** 当前候选不得签发 B07 通过，不允许 B08 以第 10 轮候选作为已验收基线接入写入。

## 第 9 轮问题与第 10 轮独立复验

| 第 9 轮问题 | 第 10 轮独立证据 | 结论 |
|---|---|---|
| 普通｜停机期间排队等待 workspace 操作锁的 Create 在 shutdown 后仍写盘产生孤儿项目 | 独立 `probe_shutdown_queued_create.py`（rework10）：slow Bind 占 ws 操作锁 + 8 并发 Create 等锁 + stdin EOF；8 请求全 **503** `Cutline 服务正在关闭`，A exit0 **0.007 s**，`project_count=1`（仅原 slow-bind）、`unbound_projects=1`、`bound_projects=0`、`listed responses 8`、`.cutline=false`、owner/lease null、无线程存活。作者 `workspace_shutdown_queued_creates_cancel_before_project_creation`、`workspace_shutdown_queued_manage_actions_cancel_before_side_effects`（16 并发 Create、Manage Bind/Sync/Clear queue）通过卡片 51 项。 | **已闭合** |
| 普通｜`.workspace-sync-committed` marker 不防 symlink/hardlink/dir，损坏 marker 误当缺失导致正常空绑定误回滚 | 独立 `probe_marker_edges.py`（rework10）：symlink marker→victim 下 Bind 返回 **500**，`marker_islink=true`、victim `VICTIM-KEEP` 未被覆盖；提交空绑定后 marker 改目录删除 `.cutline` 重建并加 doc.txt，重启 `workspace_dir` 保持、`.cutline` 重建、owner 恢复（receipt 有效）；valid marker 删除重建保留。作者 `workspace_sync_marker_rejects_unsafe_paths_and_clear_only_regular`（symlink/悬空/目录/hardlink/空/未知/错 UUID/chmod000/receipt symlink 全部 500 且零跟随/覆盖、原子写/清理）与 `workspace_reconcile_marker_damage_preserves_committed_and_orphan_visible` 通过。 | **新写入路径闭合；旧项目 legacy marker 权限兼容未闭合（见新反例）** |
| 第 1–9 轮回归 | 独立 `prior_probes.py all`：drip 0.606 s/backlog 0.605 s `timeout`；无端点 0.603 s `store_locked`；API A201/B409 `workspace_busy`/A locate0/B locate3；同 data owner open 与外部锁 open 均 `store_locked` 无 `.cutline`；64 idle 0.007 s；rename/recreate 409；failbind400 无 `.cutline`；syncmissing400 旧 error-only；替换 `.cutline` owner116→116/锁占用；symlink victim 保持；early modes保持；预置字节24/24；late fail owner116/Sync200/停机 cutline true；`probe_owner_prune.py` A409/未绑定/无 `.cutline`/B201/A待机Sync400；`probe_swap_fixed.py` A409/wsdir null/B201/owner116；`probe_cancel_leak.py` 3/3 owner/lease `[116,116]`、Clear后`[0,0]`、B201；`probe_concurrent_create.py` 5/5 `15×200+1×201`/1绑定；`probe_shutdown_detached.py` A exit0 0.004s/manifest null/无 `.cutline`/无孤儿进程/B201；`probe_shutdown_restart.py` 停机与重启均为未绑定、Sync400；`probe_startup_shutdown.py` exit1 0.007s/manifest unbound/无 `.cutline`/锁空闲/重启成功；`probe_open_cancel_busy_fixed.rs` 3/3 reverted=false name/files/issues/assets/media 全保留；活跃 owner/lease hardlink/symlink 409+victim；fd20→20。 | **保持通过** |

## 作者未写的第 10 轮新反例、输入、输出与复现率

### 1. 高｜第 9 轮合法旧项目在 `umask 002` 下产生的 legacy marker（mode 0664）被第 10 轮判为损坏：启动跳过租约恢复，旧项目变为无主、无法 Sync/Bind/Clear 重绑，另一 data dir 可接管

探针：`/tmp/opencode/B07-review-r10/probe_legacy_umask_marker.py`、`probe_legacy_umask_impact.py`（日志 `probe_legacy_umask_marker_3.log`、`probe_legacy_umask_impact.log`；实际使用已构建的第 9 轮二进制 `target-B07-review-rework9/debug/cutline` 创建旧项目，再用第 10 轮 `target-B07-review-rework10/debug/cutline` 启动/操作）。

- **输入**：临时 `data`/`ws`（含 `doc.txt`）；以 `umask 002` 启动第 9 轮真实服务（`preexec_fn os.umask(0o002)`）；`POST /api/projects {"name":"legacy","workspace_dir":ws}` 返回 201 并正常绑定；优雅停机。检查旧产物：`.workspace-sync-committed` 内容 `1\n`、mode **0664**、无 `.workspace-sync-receipt`；停机后 `.cutline/workspace.lease` 与 owner 均 0 字节（正常释放）。随后用第 10 轮服务启动同 data dir（默认 umask 0022 不影响读取），检查 owner/lease、外部 `flock` 工作区锁、A HTTP Sync/Clear/Bind 及 B（另一 data dir）create 同 ws；同时做 `umask 022` 对照（旧 marker mode 0644）。
- **期望**：旧轮合法 committed 项目（无 receipt 但 marker 为常规文件、nlink=1、属主当前用户、无执行位、内容为 legacy `1\n`）应被识别为兼容已提交绑定，正常恢复租约/锁并继续 Sync/Bind；至少不能在尚未完成租约恢复时继续提供绑定服务并在另一 data dir 可取得同一 ws；旧项目 Clear 后应可重新绑定（不应被残留 marker 永久拒绝）。
- **实际**（`probe_legacy_umask_marker.py` **3/3**；`probe_legacy_umask_impact.py` 1/1）：
  - `umask 022` 对照（旧 marker mode `0o644`）：第 10 轮 ready，`owner` 非空（116 字节）、`lease_ws_lock_free=false`（A 持锁）、B create ws **409 `workspace_busy`**；正常恢复。
  - `umask 002` 旧项目（marker mode `0o664`）：第 10 轮 ready 但 stderr 输出：
    `工作区绑定 <id>（<ws>）同步完成标记损坏且无有效提交证据；保留项目/资产/.cutline，跳过启动租约恢复，需人工修复：权限不安全（664）`
    停机后/启动后 `workspace.lease` 与 owner 均 **0 字节**，`lock_free_after_r10_start=true`；A 服务仍存活且 manifest `workspace_dir` 仍为 ws；但 B（data-b）`POST /api/projects {"workspace_dir":ws}` 返回 **201** 并接管 owner/锁（即便 A 正在运行）。
  - A API 影响：`POST /api/projects/<id>/workspace {"action":"sync"}` 返回 **500** `code="workspace_marker_error"`（`... .workspace-sync-committed 异常，拒绝写入：权限不安全（664）`）；`Clear` 返回 **200** 且 manifest `workspace_dir=null`，但旧 marker 0664 仍在项目目录残留；随后 `Bind` 仍返回 **500 `workspace_marker_error`**，旧项目无法通过 API 重新绑定（Clear 只移除验证通过的 regular marker，0664 被判损坏而跳过，后续写入预检继续拒绝），需手工修复数据目录。
- **根因**：`src/application/locate.rs::validate_marker_metadata` 对所有 marker 一视同仁要求 `mode & 0o022 == 0`；第 9 轮 `mark_workspace_sync_committed` 使用 `fs::write` 创建 marker，文件权限为 `0666 & !umask`，在常见 `umask 002` 下为 `0664`。第 10 轮 `WorkspaceSyncEvidence` 将该合法旧 marker 分类为 `Damaged("权限不安全（664）")`；`collect_bound_workspace_refs` 对无有效 receipt 的 `unconfirmed_damage` 仅保留文件并 `continue`，**跳过启动租约恢复**，却仍启动 HTTP 服务并保留 bound manifest；`mark_workspace_sync_committed`/`clear_workspace_sync_committed` 又因 Damaged 永久拒绝写入/清理，使旧项目失去 owner lease、无法再 Sync/Bind，且 B 可在 A 运行期间取得 workspace。旧 `1\n` marker 兼容只测试了 mode 0644（umask022），未覆盖 umask002 的 0664 旧文件。
- **最小修复**：为旧轮 marker 提供明确兼容/迁移策略：对确认为 legacy committed marker（常规文件、nlink=1、属主当前 euid、无执行位、内容严格 `1\n`、无损坏字符/大小合规）在**启动/后续操作**中安全迁移——例如仅允许旧 legacy 模式的 group-writable 位并原子重写为 0600 v1 marker + receipt（写前验证路径/O_NOFOLLOW/同目录 rename，失败则拒绝启动或明确报错），或在无法迁移时拒绝服务启动/显式 migration-required 错误，绝不“跳过租约恢复但仍启动 bound 服务”。同时 Clear/Bind/Sync 对可迁移 legacy marker 不得永久 500；在迁移前需保证并发/跨 data dir 不会出现 A 无锁而 B 201。补回归：用第 9 轮旧二进制或 fixture（`1\n`、0664、无 receipt、正常 `.cutline`）升级第10轮，断言 owner/lease 建立且 B 409/无法接管、Sync/Bind/Clear 正常并升级为 0600 marker+receipt；同时覆盖 umask022（0644）、symbolic/hardlink/damaged 仍拒绝。

## 问题表（第 10 轮，按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **高** | `src/application/locate.rs::{validate_marker_metadata, read_marker_file, mark_workspace_sync_committed, clear_workspace_sync_committed}` 的 legacy marker 兼容；`src/session/transport/owner.rs::collect_bound_workspace_refs` 的 unconfirmed-damage `continue` 路径 | 第9轮 binary 在 `umask 002` 创建并正常绑定项目→停服→第10轮启动同 data；legacy marker `1\n` mode 0664 无 receipt | 第10轮将合法旧 marker 判 Damaged，启动跳过租约恢复且继续提供 bound 项目：owner/lease 0、锁空闲；A Sync/Bind 500 `workspace_marker_error`、Clear 后 marker 残留无法重绑；B 另一 data dir create 同 ws **201**（A 仍运行）撕裂唯一 owner；旧项目升级后失去所有权、无法操作，控制组 mode0644 正常，3/3 复现 | 识别/迁移合法 legacy marker（或对无法安全迁移者明确拒绝启动，绝不无锁运行 bound 项目）；迁移原子写 0600 marker+receipt，保持 victim/hardlink/damaged 拒绝；Clear/Bind 对可迁移旧 marker 不再永久 500；补旧二进制/0664 fixture 升级、B 接管拒绝、Sync/Bind/Clear 回归及 0644 对照 | `store_owner` 新增 legacy umask 回归、`inspect_application`、`session_lease`、`session_transport`、全量、B08 旧项目加载 |
| **观察** | `WorkspaceSyncEvidence::anomaly`、marker 临时文件/TOCTOU、`workspace_has_sync_candidate` heuristic、`build start` 日志 | 静态核对 + 独立探针 | marker Valid 但 receipt Missing 时 anomaly 不记录缺失告警（仅 marker 损坏/receipt 损坏/marker 缺失+receipt valid 才记）；崩溃可能留 `.workspace-sync-*.tmp` 未清理；同用户 TOCTOU/底层 I/O 注入/旧无 marker 空绑定启发式限制保留；`startup_bind` 取消时 CLI exit1 已确认状态回滚可重启 | 后续补 receipt 缺失告警、启动清理自己临时文件、marker/旧项目迁移策略测试；保留同用户/跨平台/真实环境限制 | 后续 `store_owner`、全量 |
| **观察** | `edit_application` 既有 fork/exec `.lock` 瞬态；macOS/BSD/Windows 静态；真实桌面/Pi/SSE/FCP 未测 | 本轮卡片/相关/全量见下表，未复现既有 flake；仅 Linux x86_64 实测 | 非 B07 路径既有并行 flake 归 B05/A04 外；跨平台与真实环境未验 | 保留历史日志不改测试/跳过；另机验证 | 后续全量/平台/真实宿主 |

## 独立运行命令、真实计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework10`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r10/`。

| 命令/步骤 | 真实退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误 / 0 警告 | `check.log` |
| **卡片验证集**：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **81 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 51、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored | `card.log` |
| **相关回归 13 目标**：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker --test speech_api --test speech_application --test mcp_media_boundaries --test mcp_export_safety` | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 既有 1 ignored；`edit_application` 15/15） | `related.log` |
| **全量 Rust**：`cargo test --locked --no-fail-fast` | **0** | **700 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；相对第 9 轮 696 增加 `store_owner` +4；忽略均既有 manual/helper；本轮未复现 `edit_application` 并行 flake） | `full.log` |
| 第 9 轮新增反例复跑：`probe_shutdown_queued_create.py`、`probe_marker_edges.py` | 探针 0 | 见上：排队 8 Create 全503/project_count1/无 `.cutline`/exit0 0.007s；symlink marker Bind500/victim `VICTIM-KEEP`；dir marker 正常绑定保留/owner 恢复；valid marker 保留 | `probe_shutdown_queued_create.log`、`probe_marker_edges.log` |
| 第 1–8 轮独立探针复跑：`prior_probes.py all`、`probe_owner_prune.py`、`probe_swap_fixed.py`、`probe_cancel_leak.py`、`probe_concurrent_create.py`、`probe_shutdown_detached.py`、`probe_shutdown_restart.py`、`probe_startup_shutdown.py`、`probe_open_cancel_busy_fixed.rs`、活跃 hardlink/symlink、模式0755/0555/0500/0400、fd | 探针 0 | 详见上文：drip0.606s/backlog0.605s；无端点0.603s；API201/409/A0/B3；64 idle0.007s；rename409/failbind400/syncmissing400；replace owner116→116；symlink victim/victim保持；early modes保持；preexisting24/24；late fail owner116/Sync200/cutline true；owner-prune A409/未绑定/B201；swap A409/wsdir null/B201；cancel 3/3 `[116,116]`/Clear`[0,0]`/B201；concurrent 5/5 `15×200+1×201`/1绑定；active hardlink/symlink 409+victim；busy open 3/3 reverted=false；shutdown detached exit0 0.004s/manifest null/cutline absent；restart 未绑定/Sync400；startup exit1/manifest unbound/无cutline/锁空闲/重启成功；fd20→20 | `prior_output.log`、`probe_owner_prune.log`、`probe_swap_fixed.log`、`probe_cancel_leak.log`、`probe_concurrent_create.log`、`probe_shutdown_detached.log`、`probe_shutdown_restart.log`、`probe_startup_shutdown.log`、`opencancel_test.log`、`fd_probe.log` |
| **作者未写新反例**：`probe_legacy_umask_marker.py` ×3、`probe_legacy_umask_impact.py` | 探针 0 | `umask022` legacy marker 0644：A 恢复 lease/owner116、B409；`umask002` legacy marker 0664：3/3 A skip lease（owner/lease0、lock_free true）、B create **201**、A alive；impact：A Sync **500 workspace_marker_error**、Clear **200** 后 marker 仍在、Bind **500 workspace_marker_error**、B create **201** | `probe_legacy_umask_marker_3.log`、`probe_legacy_umask_impact.log` |
| `git diff --check`、隔离副本哈希/临时测试清理 | **0** | 无空白错误；六文件哈希与作者第10轮一致；`src/session/lease.rs`/`transport.rs` 未改；`tests/store_owner.rs` 47→51 仅追加；临时 `zz_review_r10_*.rs` 已删除 | 本轮终端 |

**环境缺项（不扩大通过范围）**：仅 Linux x86_64 实测；**macOS/BSD 未编译/未运行**：`/dev/fd`、`O_NOFOLLOW`、Unix metadata/rename+dir fsync、legacy marker 兼容/权限、detached permit/shutdown、Apple/BSD sockaddr/errno 仅静态；**Windows 未编译/未运行**：MARKER_O_NOFOLLOW=0、无 Unix 权限/硬链接/属主校验、目录句柄/dev-ino、命名管道/ACL/取消/停机仅静态，不宣称 Windows 通过。未启动真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合/真实媒体模型/FCP 真机；未运行前端构建/测试（本卡无前端改动）；350 ms idle 关闭长连接仍在，B08 写入/取消/大响应必须每请求新鲜连接或剩余总 deadline 内重连幂等重试；同用户 TOCTOU、底层 fsync/写失败注入、真实媒体导入失败清理、`workspace_has_sync_candidate` 启发式限制保留。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 将第 10 轮候选当作已验收基线接入写入。** 必须先修复 legacy marker 兼容：第 9 轮在 `umask 002` 生成的合法 `1\n` marker（0664、无 receipt）当前被第10轮判损坏并跳过启动租约恢复，旧项目无主、Sync/Bind 永久 500、Clear 残留 marker，且 B 可在 A 运行时接管 workspace；须做安全迁移（或明确拒绝启动，绝不无锁运行 bound 服务），补旧二进制/0664 升级回归及 B 接管拒绝、Clear/Bind 正常。修复后复跑卡片 81/0/2、相关 209/0/1、全量 700/0/11（或实际 retry）、第 1–9 轮全部探针与 legacy umask 回归。
- **本轮可保留的已验证结论（仅本机 Linux、第 10 轮六文件哈希）**：第9轮 queued Create 停机零新项目（8 请求全503、project_count1）、Manage 排队取消零副作用；marker/receipt 新写路径对 symlink/悬空/目录/hardlink/空/未知/错 UUID/chmod000 拒绝并零 victim 覆盖、原子写/失败结构化、Clear 仅删合法 regular；receipt 有效时损坏 marker 不误回滚正常空绑定；损坏无证据孤儿保留且跳过 lease；legacy marker mode0644（umask022）兼容；第8轮 busy open/cleanup writer guard、停机 drain、Reboot拒绝半同步、第1–9轮所有探针/旧错误/权限/victim/owner-prune/swap/fd 稳定均通过；`src/session/lease.rs`/`transport.rs` 未改，旧断言未弱化。**不得扩大**为 legacy marker 0664/umask002 兼容、无主 bound 服务安全、跨平台 marker 权限、阻塞线程 timeout、底层 I/O、macOS/Windows 或真实环境通过。
- **明确限制**：`validate_marker_metadata` 对权限的策略同时作用于旧轮 marker，需补充旧版本迁移/接受规则；`collect_bound_workspace_refs` 对无 receipt 的 Damaged marker 保留但跳过租约恢复，会使运行中的 bound 项目无 owner 锁；`WorkspaceSyncEvidence::anomaly` 未记录 marker Valid+receipt Missing；marker 临时文件/同用户 TOCTOU/底层 I/O 注入未测；`workspace_has_sync_candidate` 启发式仍覆盖有限子集；350 ms idle、chmod000 PermissionDenied 兼容、30 s 停机等待/阻塞 spawn_blocking 保留；B08 必须等待修复后再复用 marker/receipt helper 与 pinned token/guard/事务 permit。

---

# B07　独立复核　第 11 轮

- 复核人及被复核候选身份　独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 11 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 11 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs 168206154688bb38ddc00b66e6645b4392486f1ca0c1a29780bf2bdd3b1716de`（本轮未改）
  - `src/application/locate.rs 608f7bcffd4dbd11507d11eef0b076f01082dd7cab335a0dc6e3108f19ba4a9c`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（未改）
  - `src/session/transport/owner.rs c91e461fba4b7870ff2e23e4b36d3ae22b98a6fb1527ff9bf0faf0092c94604b`
  - `tests/store_owner.rs b374a74dd9133e098f38f16b8c203d409f327389e97fe7cddcb0cba8cf4eac35`
  - `src/api.rs ddb995a1619854e7b04eebe3d02b680d7c1af84fcdb201dbe5b25c4f0524c148`（未改）
  - `src/session/lease.rs f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`（未修改）
- 结论　**返工**。第 10 轮高项 legacy 兼容已确认闭合：真实 rework9 二进制在 `umask 002/007/022/077` 生成的 `1\n` legacy marker（0664/0660/0644/0600、无 receipt）均可被 rework11 启动识别并原子升级为 0600 v1 marker + 0600 receipt，A 恢复 owner/lease 116 字节与 OS 锁，B 另一 data dir create 返回 409 `workspace_busy`，A Sync/Clear/Bind/重启均正常；0666/0700/只读父目录/目录/symlink/hardlink 等不安全形态拒绝启动且保留证据。第 8–10 轮探针与前 1–9 轮回归保持通过。**但发现第 11 轮新增的遗留 marker 临时文件清理过宽：`is_marker_temp_name` 只要文件名以 `.` 开头、以 `.tmp` 结尾且包含 `workspace-sync-committed` 或 `workspace-sync-receipt` 即清理，真实服务启动时会误删项目数据目录内不属于应用临时文件模式的普通用户文件（如 `.notes-workspace-sync-committed-backup.tmp`、`.user-workspace-sync-receipt-old.tmp`），且清理发生在 marker/receipt 证据校验之前；未满足“只清自身命名普通文件、不误删用户文件”的要求。** 当前候选不得签发 B07 通过，不允许 B08 以第 11 轮候选作为已验收基线接入写入。

## 第 10 轮问题与第 11 轮独立复验

| 第 10 轮问题 | 第 11 轮独立证据 | 结论 |
|---|---|---|
| 高｜第 9 轮旧项目 `umask 002` 生成 legacy marker（`1\n`、0664、无 receipt）被第 10 轮判损坏，跳过租约恢复且 B 可接管 | 独立 `probe_legacy_umask_marker.py`（rework9 真实旧二进制生成，rework11 启动）：`umask 022` legacy 0644 与 `umask 002` legacy 0664 均升级成功，A ready、stderr 记录“已将旧版工作区同步标记升级为安全格式”、owner 116 字节、`lease_ws_lock_free=false`、B create **409 `workspace_busy`**、A alive；独立 `probe_legacy_umask_impact.py`：A Sync **200**、Clear **200** 且 marker/receipt 不存在、manifest null、Bind **200**、B **409**；独立 `probe_legacy_umask_matrix.py` 覆盖真实旧二进制 0664/0660/0644/0600（umask 002/007/022/077），4/4 新 marker+receipt 均 0600 + v1 内容、owner/lease `[116,116]`、锁持有、B409、Clear 无残留、重新 Bind 200、重启 ready。作者 `workspace_legacy_round9_marker_modes_migrate_and_keep_ownership`、`workspace_legacy_marker_umask002_child_blocks_b_takeover`、`workspace_legacy_marker_unsafe_or_readonly_rejected_without_victim_damage`、`workspace_marker_missing_receipt_warns_and_cleans_stale_temp` 在 55 项 `store_owner` 中通过。 | **已闭合** |
| 普通｜遗留 marker 临时文件清理只清自身命名普通文件、不误删用户文件 | 独立 `probe_temp_cleanup_user.py`（2 trials，rework11 真实服务）：在已提交绑定的项目数据目录创建用户文件 `.notes-workspace-sync-committed-backup.tmp`、`.user-workspace-sync-receipt-old.tmp`、`.workspace-sync-committed.user-notes.tmp`、`.workspace-sync-receipt.user-notes.tmp` 与 `.other.tmp`；重启服务后前四项**全部被删除**（`files_after_restart=false`），仅 `.other.tmp` 保留。`probe_temp_cleanup_broad.py` 同样确认。 | **未闭合（新反例见下）** |
| 第 1–10 轮回归 | 独立 `prior_probes.py all`：drip 0.605 s/backlog 0.604 s `timeout`；无端点 0.602 s `store_locked`；API A201/B409 `workspace_busy`/A locate0/B locate3；同 data owner open 与外部锁 open 均 `store_locked` 无 `.cutline`；64 idle 0.011 s；rename/recreate 409；failbind 400 无 `.cutline`；syncmissing 400 旧 error-only；替换 `.cutline` owner116→116/锁占用；symlink victim 保持；early modes 保持；预置字节24/24；late fail owner116/Sync200/停机 cutline true；`probe_owner_prune.py` A409/未绑定/无 `.cutline`/B201/A Sync400；`probe_swap_fixed.py` A409/wsdir null/B201/owner116；`probe_cancel_leak.py` 3/3 `[116,116]`/Clear `[0,0]`/B201；`probe_concurrent_create.py` 5/5 `15×200+1×201`/1 bound；`probe_shutdown_queued_create.py` 8×503/project_count1/exit0 0.015s；`probe_marker_edges.py` symlink Bind500/victim `VICTIM-KEEP`、dir marker 保留；`probe_shutdown_detached.py` exit0 0.008s/manifest null/无 `.cutline`/无孤儿进程/B201；`probe_shutdown_restart.py` 未绑定/Sync400；`probe_startup_shutdown.py` exit1 0.003s/manifest unbound/无 `.cutline`/锁空闲/重启 bound；`probe_open_cancel_busy_fixed.rs` 3/3 reverted=false/新字段/asset/media 保持；活跃 owner/lease hardlink/symlink 409+victim；fd20→20。 | **保持通过** |

## 作者未写的第 11 轮新反例、输入、输出与复现率

### 1. 普通｜启动清理遗留 marker 临时文件用宽泛 `contains` 匹配，误删项目目录内命名含 marker 子串的用户普通文件

探针：`/tmp/opencode/B07-review-r11/probe_temp_cleanup_user.py`、`probe_temp_cleanup_broad.py`（日志 `probe_temp_cleanup_user.log`、`probe_temp_cleanup_broad.log`；真实 rework11 二进制）。

- **输入**：启动真实服务，`POST /api/projects {"name":"p","workspace_dir":ws}` 创建并提交绑定（正常生成 marker/receipt），优雅停机。在项目数据目录 `data/projects/<id>/` 写入用户普通文件（0600、nlink=1、属主当前用户）：
  - `.notes-workspace-sync-committed-backup.tmp`
  - `.user-workspace-sync-receipt-old.tmp`
  - `.workspace-sync-committed.user-notes.tmp`
  - `.workspace-sync-receipt.user-notes.tmp`
  - `.other.tmp`
  重启真实服务，等待启动完成后检查文件是否存在/内容。
- **期望**：仅清理应用自身旧/新版本创建的临时命名（新格式 `.workspace-sync-committed.<uuid>.tmp`/`.workspace-sync-receipt.<uuid>.tmp`，旧格式 `..workspace-sync-committed.<uuid>.tmp`/`..workspace-sync-receipt.<uuid>.tmp`，或至少必须以对应 marker 文件名为前缀）；其他用户文件（含名称恰含 marker 字串、但非应用临时前缀的普通文件）应保留；清理不应在证据校验前误删无关文件。
- **实际**（`probe_temp_cleanup_user.py` **2/2**，`probe_temp_cleanup_broad.py` 1/1）：
  - 重启后四个自定义用户文件全部不存在（`false`），`.other.tmp` 保留；包括明显以 `.notes-` / `.user-` 开头、非 `.workspace-sync-*` 前缀的两个文件仍被删除。
  - 原因：`src/application/locate.rs::is_marker_temp_name` 仅判断 `name.starts_with('.') && name.ends_with(".tmp") && (name.contains("workspace-sync-committed") || name.contains("workspace-sync-receipt"))`，没有限定前缀为 `.workspace-sync-committed.`/`..workspace-sync-committed.`/`.workspace-sync-receipt.`/`..workspace-sync-receipt.` 或校验临时名格式；`cleanup_stale_marker_temp_files` 在 OwnerServer 启动 `inspect_workspace_sync_evidence` 之前对每个绑定项目目录调用，因此任何普通文件只要满足宽泛命名且 nlink=1、属主 euid、非 symlink/目录即被删除；即使项目 marker 之后被判损坏导致启动被拒，删除也已发生。
- **最小修复**：`is_marker_temp_name` 改为严格匹配自身临时命名（仅允许 `.workspace-sync-committed.<suffix>.tmp`、`..workspace-sync-committed.<suffix>.tmp`、`.workspace-sync-receipt.<suffix>.tmp`、`..workspace-sync-receipt.<suffix>.tmp`，其中 `<suffix>` 可限定为 Uuid simple/hex 或旧格式已知后缀；不得用 `contains` 匹配任意用户文件名）；清理前先验证项目目录父路径安全（非 symlink/非 world-writable/属主当前），只清 regular/nlink=1/属主 euid 且不碰 symlink/目录/其他文件；对无法确认属自身命名的一律保留并可选记录日志。补回归覆盖正例（新旧真实临时名被清）与反例（`.notes-workspace-sync-committed-backup.tmp`、`.user-workspace-sync-receipt-old.tmp`、`.workspace-sync-committed.notes.tmp` 等保留），并验证清理失败/只读/损坏 marker 路径不删用户文件。

## 问题表（第 11 轮，按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **普通** | `src/application/locate.rs::{is_marker_temp_name, cleanup_stale_marker_temp_files}`；`src/session/transport/owner.rs::collect_bound_workspace_refs` 启动清理时机 | 正常绑定项目停机后在 data/projects/<id> 放 `.notes-workspace-sync-committed-backup.tmp`/`.user-workspace-sync-receipt-old.tmp`/`.workspace-sync-committed.user-notes.tmp` 等普通用户文件；重启 rework11 服务 | 启动清理 `contains` 过宽，2/2 删除上述非自身临时命名文件（仅 `.other.tmp` 保留）；清理在 marker 证据校验之前，损坏 marker 拒绝启动场景也会先删文件；违反“只清自身命名普通文件、不误删用户文件/不删除无法确认文件” | 严格前缀+格式匹配自身临时名（拒绝 `contains` 宽泛匹配），只清新/旧精确临时模式；先检查父目录安全；无法确认保留；补正反例回归（临时名清理、相似名/无关 `.tmp` 保留、symlink/hardlink/directory/损坏启动不误删） | `store_owner` marker/启动清理回归、`inspect_application`、全量、B08 启动恢复 |
| **观察** | `cleanup_stale_marker_temp_files` 未验证父目录安全；`WorkspaceSyncEvidence` 未来未知版本；同用户 TOCTOU/底层 I/O；既有 feature 列表 | 静态核对 + 第11轮 legacy/unsafe/缺失 receipt 探针 | 临时清理直接 `read_dir(&workspace.dir)`，未先复用父目录安全校验；未来未知 marker/receipt 两缺失有效证据时启动拒绝并保留；同用户/底层 I/O/30s shutdown/启发式边界保持 | 后续将父目录校验纳入清理前置；补未来版本/只读/并发升级/低层 I/O 测试；跨平台与真实环境另行验证 | 后续 `store_owner`、全量 |
| **观察** | `edit_application` 既有 fork/exec `.lock` 瞬态、macOS/BSD/Windows、真实环境 | 本轮卡片/相关/全量见下表，未复现既有 flake；仅 Linux x86_64 实测 | 非 B07 flake 归 B05/A04 外；跨平台/真实桌面/Pi/SSE/FCP 未验 | 保留历史日志不改测试/跳过；另行平台/真机验证 | 全量/平台/真实宿主 |

## 独立运行命令、真实计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework11`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r11/`。

| 命令/步骤 | 真实退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误 / 0 警告 | `check.log` |
| **卡片验证集**：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **85 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 55、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored | `card.log` |
| **相关回归 13 目标**：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker --test speech_api --test speech_application --test mcp_media_boundaries --test mcp_export_safety` | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 既有 1 ignored；`edit_application` 15/15） | `related.log` |
| **全量 Rust**：`cargo test --locked --no-fail-fast` | **0** | **704 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；相对第 10 轮 700 增加 `store_owner` +4；忽略均既有 manual/helper；本轮未复现 `edit_application` 并行 flake） | `full_clean.log`（首次输出受并发重复写尾行，干净重跑同 704/0/11） |
| 第 10 轮 legacy 反例复跑：`probe_legacy_umask_marker.py`、`probe_legacy_umask_impact.py`、`probe_legacy_umask_matrix.py`、`probe_temp_cleanup_user.py`、`probe_temp_cleanup_broad.py` | 探针 0 | legacy：umask002/022 owner116、lock_free false、B409、Sync/Clear/Bind/重启 200；矩阵 umask022/002/007/077 旧 marker 0644/0664/0660/0600 → 新 marker/receipt 0600 v1、owner/lease `[116,116]`、锁持有、B409、Clear 去除、rebind200、restart ready；temp cleanup：自定义 4 文件全被删除（2/2），`.other.tmp` 保留 | `probe_legacy_umask_marker.log`、`probe_legacy_umask_impact.log`、`probe_legacy_umask_matrix.log`、`probe_temp_cleanup_user.log`、`probe_temp_cleanup_broad.log` |
| 第 1–10 轮探针/回归复跑：`prior_probes.py all`、`probe_owner_prune.py`、`probe_swap_fixed.py`、`probe_cancel_leak.py`、`probe_concurrent_create.py`、`probe_shutdown_queued_create.py`、`probe_marker_edges.py`、`probe_shutdown_detached.py`、`probe_shutdown_restart.py`、`probe_startup_shutdown.py`、`probe_open_cancel_busy_fixed.rs`、活跃 hardlink/symlink、模式、fd | 探针 0 | 见上：drip0.605s/backlog0.604s；无端点0.602s；API201/409/A0/B3；64 idle0.011s；rename409/failbind400/syncmissing400；replace owner116→116；victim保持；modes保持；preexisting24/24；late fail owner116/Sync200/cutline true；owner-prune A409/未绑定/B201；swap A409/wsdir null/B201；cancel3/3 `[116,116]`/Clear`[0,0]`/B201；concurrent5/5 `15×200+1×201`；queued 8×503/project_count1；marker symlink Bind500/victim keep；shutdown detached exit0 0.008s/manifest null/无 `.cutline`；restart未绑定/Sync400；startup exit1/manifest unbound/锁空闲/重启成功；busy open3/3 reverted=false；active hardlink/symlink409+victim；fd20→20 | `prior_output.log`、`probe_owner_prune.log`、`probe_swap_fixed.log`、`probe_cancel_leak.log`、`probe_concurrent_create.log`、`probe_shutdown_queued_create.log`、`probe_marker_edges.log`、`probe_shutdown_detached.log`、`probe_shutdown_restart.log`、`probe_startup_shutdown.log`、`opencancel_test.log`、`fd_probe.log` |
| `git diff --check`、隔离副本哈希/临时测试清理 | **0** | 无空白错误；六文件哈希与作者第 11 轮一致；`src/lib.rs`/`api.rs`/`session/transport.rs`/`lease.rs` 未改；`tests/store_owner.rs` 51→55 仅追加；临时 `zz_review_r11_*.rs` 已删除 | 本轮终端 |

**环境缺项（不扩大通过范围）**：仅 Linux x86_64 实测；**macOS/BSD 未编译/未运行**：`O_NOFOLLOW`、Unix metadata/owner/group/mode/rename+dir fsync、legacy 兼容/升级、detached permit/shutdown、Apple/BSD sockaddr/errno 仅静态；**Windows 未编译/未运行**：无 Unix 权限/硬链接/属主/组校验、`MARKER_O_NOFOLLOW=0`、目录句柄/dev-ino、命名管道/ACL/取消/停机仅静态，不宣称 Windows 通过。未启动真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合/真实媒体模型/FCP 真机；未运行前端构建/测试（本卡无前端改动）；350 ms idle 关闭长连接仍在，B08 写入/取消/大响应必须每请求新鲜连接或剩余总 deadline 内重连幂等重试；同用户 TOCTOU、底层 fsync/写失败、真实媒体导入失败清理、`workspace_has_sync_candidate` 启发式限制保留。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 将第 11 轮候选当作已验收基线接入写入。** 先修复启动临时文件清理过宽：`is_marker_temp_name` 不得用 `contains` 匹配任意用户文件，应严格限定应用自身新/旧临时命名模式；清理前先验证父目录安全，只清可确认 regular/nlink=1/属主 euid 且匹配精确模式的临时文件，无法确认一律保留；补相似名用户文件、symlink/hardlink/目录/只读/损坏 marker 启动不误删回归。修复后复跑卡片 85/0/2、相关 209/0/1、全量 704/0/11（或实际 retry）、第 1–10 轮全部探针与 legacy/清理回归。
- **本轮可保留的已验证结论（仅本机 Linux、第 11 轮六文件哈希）**：第 10 轮 legacy marker 高项在真实 rework9 二进制 umask 002/007/022/077 矩阵下全部安全升级且 A 恢复 owner/lease/锁、B409 不可接管；安全拒绝 0666/0700/只读或 world-writable 父目录/目录/symlink/hardlink/未知内容并保留证据；`workspace_legacy_marker_unsafe_or_readonly_rejected_without_victim_damage`、`workspace_marker_missing_receipt_warns_and_cleans_stale_temp` 通过；valid marker+receipt Missing 告警/重启兼容/新 receipt 重建；第 1–10 轮所有探针/旧错误/权限/victim/owner-prune/swap/detached drain/queued shutdown/busy open/fd 稳定均通过；`src/lib.rs`/`api.rs`/`transport.rs`/`lease.rs` 未改，旧断言未弱化，仅旧孤儿损坏断言按新拒绝启动策略收紧。**不得扩大**为临时文件清理只删自身文件（本反例未闭合）、无父目录 TOCTOU、底层 I/O 注入、macOS/Windows 或真实环境通过。
- **明确限制**：`cleanup_stale_marker_temp_files` 目前宽泛名称匹配且先于父目录/证据校验执行；仅 Linux 行为已测；legacy 兼容仍受父目录安全/属主/组/权限/内容精确限制；未来未知 marker/receipt 版本按不可确认拒绝启动；同用户 TOCTOU、marker 临时文件崩溃残留、30 s 停机等待/spawn_blocking、真实宿主/FCP 服务器未测；B08 必须等待清理修复后再复用 marker/receipt helper 与 pinned token/guard/permit，禁止自行清理未知数据文件或绕过 legacy 安全策略。

---

# B07　独立复核　第 12 轮

- 复核人及被复核候选身份　独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 12 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 12 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs 168206154688bb38ddc00b66e6645b4392486f1ca0c1a29780bf2bdd3b1716de`（本轮未改）
  - `src/application/locate.rs ff6ad1ef552479a543012bfadc7636c4e7a194a01668011d0693696883042de7`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（未改）
  - `src/session/transport/owner.rs 056594c172ef3ec704940804944bc86c4f3c8ee02dc8f278943f55f3308b33cd`
  - `tests/store_owner.rs fe84326fe60620acb007a33ee3b47ce74594f924a1ee1af15cc26bea4cfa9ed4`
  - `src/api.rs ddb995a1619854e7b04eebe3d02b680d7c1af84fcdb201dbe5b25c4f0524c148`（未改）
  - `src/session/lease.rs f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`（未修改）
- 结论　**返工**。第 11 轮问题（临时文件清理过宽、清理早于证据校验）已确认闭合：`is_marker_temp_name` 严格匹配四种真实临时命名（单/双点 marker/receipt + 32 位小写 hex + `.tmp`），用户相似 `.tmp` 全部保留；清理仅在父目录安全、marker/receipt 证据校验和 legacy 升级/异常判定之后、且 `cleanup_eligible` 时执行；symlink/hardlink/目录/不安全 mode/非 UTF-8 均不删；损坏 marker、异常 receipt、未来 v2 marker、只读目录等不清理；legacy umask 002/007/022/077 与第 8–11 轮全部探针保持通过。**但发现第 12 轮清理时机仍非全局事务安全的新反例：清理在遍历每个项目时逐个执行，早于整个 OwnerServer 启动成功。① 数据目录含一个干净已提交项目（带真实自身 temp）与一个损坏 marker 项目时，按 created_at 倒序先处理干净项目并删除其 temp，随后损坏项目导致整个启动失败；② 单项目 clean evidence + 真实 temp，另一 data dir 的 B 已占用该 workspace，A 启动因 `workspace_busy` 失败，但清理在 lease 获取前已删除 A 的 temp。两种启动拒绝场景均发生自身临时文件删除，违反“启动拒绝…不删除任何用户或临时文件”的明确要求。** 当前候选仍不得签发 B07 通过，不允许 B08 以第 12 轮候选作为已验收基线接入写入。

## 第 11 轮问题与第 12 轮独立复验

| 第 11 轮问题 | 第 12 轮独立证据 | 结论 |
|---|---|---|
| 普通｜启动清理临时文件名称匹配过宽，误删用户文件且先于证据校验 | 独立 `probe_temp_cleanup_user.py`（2 trials，rework12）：`.notes-workspace-sync-committed-backup.tmp`、`.user-workspace-sync-receipt-old.tmp`、`.workspace-sync-committed.user-notes.tmp`、`.workspace-sync-receipt.user-notes.tmp`、`.other.tmp` 全部保留；`probe_temp_cleanup_broad.py` 六个相似名全部保留且内容 `USER-DATA` 不变。独立 `probe_cleanup_round12_edges.py`：四种真实 32hex hex 临时名均删除；31/33 位、大写/混合大小写、三重前缀、`.tmp.tmp`、`.TMP`、`.deadbeef.tmp`、用户 suffix/marker substring 全部保留；symlink/hardlink/目录/0660/non-UTF8 保留且 victim `VICTIM-KEEP`/硬链接 victim 未变；损坏 marker 启动拒绝且整个项目树逐项不变；未来 v2 marker+valid receipt 启动不清理、Sync/Bind500、Clear200 只删 receipt 保留 v2 marker/temp/user；只读父目录启动成功且 temp 保留。作者 56 项 `store_owner` 全通过。 | **单项目异常/只读路径已闭合；多项目/后续失败时不清理未闭合（见新反例）** |
| 第 1–11 轮回归 | 独立 `prior_probes.py all`：drip 0.610 s/backlog 0.605 s `timeout`；无端点 0.601 s `store_locked`；API A201/B409 `workspace_busy`/A locate0/B locate3；同 data owner open 与外部锁 open 均 `store_locked` 无 `.cutline`；64 idle 0.010 s；rename/recreate 409；failbind 400 无 `.cutline`；syncmissing 400 旧 error-only；替换 `.cutline` owner116→116/锁占用；symlink victim 保持；early modes保持；预置字节24/24；late fail owner116/Sync200/停机 cutline true；`probe_owner_prune.py` A409/未绑定/无 `.cutline`/B201/A Sync400；`probe_swap_fixed.py` A409/wsdir null/B201/owner116；`probe_cancel_leak.py` 3/3 `[116,116]`/Clear`[0,0]`/B201；`probe_concurrent_create.py` 5/5 `15×200+1×201`/1 bound；`probe_shutdown_queued_create.py` 8×503/project_count1/exit0 0.015s；`probe_marker_edges.py` symlink Bind500/victim `VICTIM-KEEP`/dir marker receipt valid 保留；`probe_shutdown_detached.py` exit0 0.007s/manifest null/无 `.cutline`/无孤儿/B201；`probe_shutdown_restart.py` 未绑定/Sync400；`probe_startup_shutdown.py` exit1 0.007s/manifest unbound/无 `.cutline`/锁空闲/重启 bound；`probe_open_cancel_busy_fixed.rs` 3/3 reverted=false/字段/asset/media 保留；活跃 owner/lease hardlink/symlink 409+victim；fd20→20；legacy 真实 rework9 二进制 umask 022/002/007/077 矩阵 4/4 升级 0600 v1+receipt、owner/lease `[116,116]`、锁持有、B409、Sync/Clear/Bind/重启正常。 | **保持通过** |

## 作者未写的第 12 轮新反例、输入、输出与复现率

### 1. 普通｜启动清理在遍历单个项目时立即执行，后续项目损坏或 workspace_busy 导致整个启动失败时仍已删除自身临时文件

探针：`/tmp/opencode/B07-review-r12/probe_cleanup_on_failed_startup_multiproject.py`、`probe_cleanup_on_busy_startup.py`（日志 `*.log`；真实 rework12 二进制）。

- **输入 A（多项目，后续损坏导致启动拒绝）**：同一 data 目录依次绑定创建 `bad`（先）与 `good`（后，created_at 更新）两个项目，各含 `doc.txt`；正常提交生成 marker/receipt。停机后把 `bad` 的 marker/receipt 移除并在 marker 路径创建目录（无有效提交证据的损坏 marker）；在 `good` 项目数据目录放置真实自身临时文件 `.workspace-sync-committed.<32位小写hex>.tmp`（0600、属主当前用户、nlink=1）。启动 rework12 服务。
- **输入 B（单项目 clean evidence，另 data dir 占用 workspace）**：创建并提交绑定项目 A、停机；放置相同合法自身 temp 文件；启动另一 data dir B 并创建绑定同一 workspace（B 201 持锁）；随后启动 A。
- **期望**：整个 OwnerServer 启动任一阶段失败（包括另一项目 marker 损坏拒绝或 workspace_busy 拒绝）时不得删除任何用户或临时文件；清理应在全部项目证据/升级校验与租约启动均成功后再执行。
- **实际**：
  - A：`good_tmp_before=true`；启动 exit **1**、`ready=false`，stderr 致命错误来自 `bad`（“同步完成标记损坏且无有效提交证据，拒绝启动 … 不是普通文件”），但 `good_tmp_after=false`——`good` 的合法自身 temp 文件已被删除，`good_marker_exists=true`、`bad_marker_is_dir=true`，`good` `.cutline/workspace.lease.owner` 长度 0（服务未启动、无 owner）。
  - B：`b_create=201`；A 启动 exit **1**、`ready=false`，stderr 为 `workspace_busy`（B 仍存活）；`temp_before=true`、`temp_after=false`，A 的自身 temp 文件在租约获取失败前已被清理。
- **根因**：`src/session/transport/owner.rs::collect_bound_workspace_refs` 在 `for entry in entries` 循环中，每处理一个 committed 项目即立即调用 `locate::cleanup_stale_marker_temp_files(&workspace)`；整个循环可能后续因另一个损坏 marker 返回 `OwnerError::Thread`，或循环完成后 `reconcile_refs_pinned` 因其他 data dir 持锁返回 `workspace_busy`，但此前已发生的清理不会回滚。因此清理不再严格限制在“整次服务启动成功”路径，违反启动拒绝不删除任何临时/用户文件的要求。相关地，若干净项目是 legacy 而后续项目失败，前半段的 marker/receipt 迁移副作用也会先发生（虽为安全升级，但启动并未成功）。
- **最小修复**：把清理改为两阶段：第一遍只做只读校验/分类/legacy 升级（或先把升级与清理都收集），在 `collect_bound_workspace_refs` 成功返回且所有 bound workspace 的 `reconcile_refs_pinned`/关键启动步骤均成功后再执行清理；任何早退（marker 异常/未知/只读/拒绝启动/workspace_busy 等）不得发生清理删除。更彻底可把 legacy 升级也延后到全局预检通过后，或明确回滚启动前副作用。补回归：A) 多项目（good clean + bad damaged/unsafe/read-only/unknown）按不同 created_at 顺序启动失败，断言 good 与 bad 项目文件树（含自身 exact temp 与用户文件）逐字节不变；B) 多项目顺序下 good legacy + bad damaged 失败时旧证据保持/不删；C) B 占用 workspace 导致 A `workspace_busy` 启动失败时 A exact temp 与文件树不变；D) 正常成功启动仍清理 exact temp 且保留用户文件/受保护 temp。

## 问题表（第 12 轮，按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **普通** | `src/session/transport/owner.rs::collect_bound_workspace_refs` 循环内 `cleanup_stale_marker_temp_files` 调用时机；`OwnerServer::start_with_config` 启动失败路径 | 同一 data 内 good(clean 自身 temp)+bad(damaged marker) 按 good 先处理；或单项目 clean temp 但另一 data B 持 workspace 锁 | 启动被整体拒绝 exit1（malformed marker / workspace_busy），但此前已删除 good/A 的真实自身 32hex temp 文件（两种启动拒绝场景均复现）；失败启动产生不可逆磁盘副作用；与“启动拒绝不删除任何临时文件”契约冲突；若前面是 legacy 还会先发生 marker/receipt 升级副作用 | 清理延后到所有项目证据校验/legacy 升级/租约获取/关键启动步骤全部成功后再执行；任一拒绝/失败路径零清理删除（建议升级副作用也延后或回滚）；补多项目/workspace_busy/只读/损坏/未来版本启动失败文件树不变回归 | `store_owner` 启动清理失败路径回归、`inspect_application`、`session_lease`、`session_transport`、全量、B08 启动恢复 |
| **观察** | 同用户 TOCTOU、文件系统掉电/底层 I/O、`workspace_has_sync_candidate`、30s shutdown/spawn_blocking、单 Create 取消遗留未绑定项目等既有边界 | 静态核对/历史记录 | 既有残留未扩大；本轮 marker 严格格式/顺序/异常保护在单项目场景通过 | 保留并后续平台/底层注入验证 | 后续 `store_owner`、全量 |
| **观察** | `edit_application` 既有 fork/exec `.lock` 瞬态 | 独立相关首次运行出现 `fixed_request_id_replay_conflicts_restart_undo_and_new_version` reopen store `.lock` 占用失败（208/1/1），重跑见下表 | 非 B07 路径既有并行 flake 归 B05/A04 外，不修改测试/跳过 | 保留原失败日志与重跑日志 | 全量 |

## 独立运行命令、真实计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework12`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r12/`。

| 命令/步骤 | 真实退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误 / 0 警告 | `check.log` |
| **卡片验证集**：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **86 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 56、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored | `card.log` |
| **相关回归 13 目标首次**：`cargo test --locked --no-fail-fast --test mcp_stdio ... --test edit_application ...` | **101** | **208 通过 / 1 失败 / 1 忽略**：既有 `edit_application::fixed_request_id_replay_conflicts_restart_undo_and_new_version` `reopen store: 此工作区已由另一个 Cutline 进程打开`（fork/exec `.lock` 瞬态，非 B07 路径）；保留原日志不改测试/跳过 | `related.log` |
| **相关回归 13 目标重跑** | ****0**** | ****209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 既有 1 ignored；`edit_application` 15/15）** | `related_retry.log` |
| **全量 Rust 首次**：`cargo test --locked --no-fail-fast` | **101** | **704 通过 / 1 失败 / 11 忽略**：既有非 B07 测试 `tests/session_lease.rs::cross_process_lost_response_and_crash_replay_commit_once` 在 `session_lease.rs:899` 报 `silent helper must not write a result`（未改 `session_lease`/Store/process；卡片 `session_lease` 7/0/1 通过），原日志保留 | `full.log` |
| **全量 Rust 重跑 1** | **101** | **704 通过 / 1 失败 / 11 忽略**：既有 `edit_application::fixed_request_id_replay_conflicts_restart_undo_and_new_version` fork/exec `.lock` 瞬态（`reopen store: 此工作区已由另一个 Cutline 进程打开`），原日志保留 | `full_retry.log` |
| **全量 Rust 重跑 2** | **0** | **705 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；相对第 11 轮 704 增加 `store_owner` +1；忽略均既有 manual/helper） | `full_retry2.log` |
| 第 11 轮清理探针复跑：`probe_temp_cleanup_user.py`（2 trials）、`probe_temp_cleanup_broad.py`、`probe_cleanup_round12_edges.py` | 探针 0 | 用户/相似文件全部保留；精确四种自身 temp 清理；31/33位/大写/三重/双 `.tmp`/TMP/deadbeef/用户缀/nonUTF8/symlink/hardlink/目录/0660 保留；victim 不变；损坏 marker 拒绝树不变；future v2+valid receipt 启动不清理、Sync/Bind500、Clear 保留 marker/temp/user；只读 temp 保留 | `probe_temp_cleanup_user.log`、`probe_temp_cleanup_broad.log`、`probe_cleanup_round12_edges.log` |
| 第 8–11 轮探针/回归复跑：`prior_probes.py all`、`probe_owner_prune.py`、`probe_swap_fixed.py`、`probe_cancel_leak.py`、`probe_concurrent_create.py`、`probe_shutdown_queued_create.py`、`probe_marker_edges.py`、`probe_shutdown_detached.py`、`probe_shutdown_restart.py`、`probe_startup_shutdown.py`、`probe_open_cancel_busy_fixed.rs`、legacy marker/impact/matrix（rework9 旧二进制）、活跃 hardlink/symlink、模式、fd | 探针 0 | 详见上文：drip0.610s/backlog0.605s；无端点0.601s；API201/409/A0/B3；64 idle0.010s；rename409/failbind400/syncmissing400；replace owner116→116；victim保持；modes保持；preexisting24/24；late fail owner116/Sync200/cutline true；owner-prune A409/B201；swap A409/B201；cancel3/3`[116,116]`/Clear`[0,0]`/B201；concurrent5/5`15×200+1×201`；queued8×503/project_count1/exit0 0.015s；marker symlink Bind500/victim；shutdown detached exit0 0.007s/manifest null；restart未绑定/Sync400；startup exit1/回滚/重启bound；busy open3/3；active hardlink/symlink409；fd20→20；legacy umask022/002/007/077 4/4升级0600 v1+receipt/owner116/锁/B409/Clear/rebind/restart | `prior_output.log`、`probe_owner_prune.log`、`probe_swap_fixed.log`、`probe_cancel_leak.log`、`probe_concurrent_create.log`、`probe_shutdown_queued_create.log`、`probe_marker_edges.log`、`probe_shutdown_detached.log`、`probe_shutdown_restart.log`、`probe_startup_shutdown.log`、`opencancel_test.log`、`fd_probe.log`、`probe_legacy_umask_matrix.log`、`probe_legacy_umask_marker.log`、`probe_legacy_umask_impact.log` |
| **作者未写新反例**：`probe_cleanup_on_failed_startup_multiproject.py`、`probe_cleanup_on_busy_startup.py` | 探针 0 | 多项目：good temp 删除（before true→after false）、启动 exit1 因 bad marker damaged；单项目/B 持锁：A 启动 exit1 `workspace_busy`、temp before true→after false、B alive | `probe_cleanup_on_failed_startup_multiproject.log`、`probe_cleanup_on_busy_startup.log` |
| `git diff --check`、隔离副本哈希/临时测试清理 | **0** | 无空白错误；六文件哈希与作者第12轮一致；`src/lib.rs`/`api.rs`/`session/transport.rs`/`lease.rs` 未改；`tests/store_owner.rs` 55→56 仅调整/新增；临时 `zz_review_r12_*.rs` 已删除 | 本轮终端 |

**失败/环境记录**：相关首次出现既有 `edit_application` `.lock` flake（208/1/1），重跑 209/0/1；全量首次出现既有非 B07 `session_lease` helper `silent helper must not write a result` 失败（704/1/11，session_lease 未改且卡片通过），全量重跑 1 命中既有 edit_application flake（704/1/11），全量重跑 2 705/0/11 通过；全部日志保留，不修改测试/不跳过，不作为 B07 通过依据。

**环境缺项（不扩大通过范围）**：仅 Linux x86_64 实测；**macOS/BSD 未编译/未运行**：`O_NOFOLLOW`、Unix metadata/owner/group/mode/rename+dir fsync、legacy 升级/临时清理、detached permit/shutdown、Apple/BSD sockaddr/errno 仅静态；**Windows 未编译/未运行**：`MARKER_O_NOFOLLOW=0`、无 Unix 权限/硬链接/属主/组校验、目录句柄/dev-ino、命名管道/ACL/取消/停机仅静态，不宣称 Windows 通过。未启动真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合/真实媒体模型/FCP 真机；未运行前端构建/测试（本卡无前端改动）；350 ms idle 关闭长连接仍在，B08 写入/取消/大响应必须每请求新鲜连接或剩余总 deadline 内重连幂等重试；同用户 TOCTOU、底层 fsync/写失败/磁盘满、真实媒体导入失败清理、`workspace_has_sync_candidate` 启发式限制保留。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 将第 12 轮候选当作已验收基线接入写入。** 先修复清理时机：把 `cleanup_stale_marker_temp_files` 延后到所有 bound 项目证据/legacy 升级校验与 lease/关键启动步骤全部成功之后（任一启动拒绝/失败路径零清理删除），并补多项目损坏 marker、workspace_busy、只读/未来版本启动失败文件树不变回归；修复后复跑卡片 86/0/2、相关 209/0/1、全量 705/0/11（或实际 retry）、第 1–11 轮全部探针与清理回归。
- **本轮可保留的已验证结论（仅本机 Linux、第 12 轮六文件哈希）**：严格临时命名精确匹配四种真实格式、用户相似文件/31-33位/大小写/非UTF8/路径变体全部保留；真正自身 temp 仅 clean regular/nlink=1/euid/安全父路径/安全 mode 删除，symlink/hardlink/目录/不安全 mode 保留不伤 victim；单项目损坏 marker/异常 receipt/未来 v2/只读等路径清理顺序与文件树保持；未知/未来 marker 不覆盖、Sync/Bind500、Clear 仅删合法 v1 receipt；legacy umask 002/007/022/077 升级、B409、Sync/Clear/Bind/重启；第 1–11 轮全部行为/错误/权限/victim/owner-prune/swap/detached 停机/queued shutdown/busy open/fd 稳定通过；`src/lib.rs`/`api.rs`/`transport.rs`/`lease.rs` 未改，旧断言未弱化。**不得扩大**为启动整体失败路径零清理/零副作用、跨平台 marker 权限、底层 I/O、macOS/Windows 或真实环境通过。
- **明确限制**：`collect_bound_workspace_refs` 按项目循环中立即清理，后续项目错误或 lease busy 会使整个启动失败但已清理的 temp 不恢复；legacy 升级亦可能在后续项目失败前发生；严格匹配只认可真实 32 位小写 hex 临时名（旧非真实测试名/deadbeef 保留符合预期）；同用户 TOCTOU、marker 临时崩溃残留、30 s shutdown/阻塞 spawn_blocking、单 Create 取消未绑定条目保留；B08 必须等待清理时机修复后再复用 marker/receipt/legacy helper 与 pinned token/guard/permit。

---

# B07　独立复核　第 13 轮

- 复核人及被复核候选身份　独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 与作者第 13 轮副本 `/home/k0/Code/.cutline-alpha-work/B07` 逐字节一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`。第 13 轮六文件 SHA-256 与作者报告一致：
  - `src/lib.rs 168206154688bb38ddc00b66e6645b4392486f1ca0c1a29780bf2bdd3b1716de`（本轮未改）
  - `src/application/locate.rs 3ee031e9f4e5311fbd532526cd66b2a96cf162c65b6ba3d858e3cee810df2299`
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（未改）
  - `src/session/transport/owner.rs 62627552b9dd872ba5f08d051ad54560ff82c73775d8d0add51a984e4f5b40f1`
  - `tests/store_owner.rs a6d6d531170b6b404a66875c1b191646bcbe53e224f0b99ba0bc2b75926f33e0`
  - `src/api.rs ddb995a1619854e7b04eebe3d02b680d7c1af84fcdb201dbe5b25c4f0524c148`（未改）
  - `src/session/lease.rs f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`（未修改）
- 结论　**返工**。第 12 轮启动副作用问题已确认闭合：独立多项目 good(clean+真实 temp)/bad(damaged marker) 与 B 占 workspace `workspace_busy` 探针均显示启动失败时 good temp `before=true → after=true`、legacy marker 未升级、项目/workspace 树不变；阶段性只读 plan 与“全部校验/租约/transport/worker/serve 就绪后 apply”通过作者 57 项 `store_owner` 与独立两阶段失败探针。前 1–12 轮 legacy/marker/temp 清理/停机/并发/fd 探针保持通过。**但发现两阶段实现中的新阶段2失败残留反例：多 workspace 中先前 workspace 的 `commit_token` 已成功、后续 workspace 的 `commit_token` 因路径身份变化失败时，启动 exit1 且 `release_all()` 释放租约，但先前 workspace 若启动前原本没有 `.cutline` 目录，失败后仍留下新建的 `.cutline/workspace.lease` 与 `.cutline/workspace.lease.owner`（0 字节、无锁但存在）。** 该行为直接违反本轮复核要求“阶段2任一失败（含 lease commit）保证所有项目树与 workspace 状态完全不变”；作者第 13 轮残留仅说明 phase3 应用阶段失败可能有此残留，未覆盖阶段2 commit 循环失败。另独立探针确认 phase3 apply 失败同样会在先前 workspace 留下 `.cutline` 0 字节 sidecar（已知相位残留）。当前候选仍不得签发 B07 通过，不允许 B08 以第 13 轮候选作为已验收基线接入写入。

## 第 12 轮问题与第 13 轮独立复验

| 第 12 轮问题 | 第 13 轮独立证据 | 结论 |
|---|---|---|
| 普通｜启动清理/legacy 升级在逐项目遍历时立即执行，后续项目损坏或 `workspace_busy` 导致整体启动失败仍先删自身 temp | 独立 `probe_cleanup_on_failed_startup_multiproject.py`（rework13，good 更新先、bad marker 目录）：`good_tmp_before=true`、启动 exit1 因 bad marker 拒绝、**`good_tmp_after=true`**、good marker 保留，bad marker dir 保留，good `.cutline/workspace.lease.owner` 0/未建 owner；独立 `probe_cleanup_on_busy_startup.py`：B 201 持 ws，A 启动 exit1 `workspace_busy`、`temp_before=true/temp_after=true`、B alive；独立 `probe_phase2_second_busy_fresh_cutline.py`：A 两 workspace 清空 `.cutline`，B 占第二个 ws，A 启动 exit1 `workspace_busy`、第一 workspace `.cutline` before false/after false、两 workspace 递归 tree（mode/size/inode）不变、channel 未残留、B alive。作者 `workspace_startup_failure_is_transactional_for_cleanup_and_legacy_upgrade` 通过（57 项 `store_owner`）。 | **阶段1/阶段2早期与 phase3 清理/升级判定已闭合；阶段2后段 commit 失败 workspace 残留未闭合（见新反例）** |
| 第 1–12 轮回归 | 独立 `prior_probes.py all`（rework13）：drip 0.605 s/backlog 0.604 s `timeout`；无端点 0.600 s `store_locked`；API A201/B409/A0/B3；同 data owner open 与外部锁 open 均 `store_locked` 无 `.cutline`；64 idle 0.007 s；rename/recreate 409；failbind400 无 `.cutline`；syncmissing400 旧形状；replace `.cutline` owner116→116/锁占用；symlink victim保持；early modes 0755/0555/0500/0400+victim保持；预置字节24/24；late fail owner116/Sync200/cutline true；`probe_owner_prune.py` A409/未绑定/无 `.cutline`/B201/A Sync400；`probe_swap_fixed.py` A409/wsdir null/B201/owner116；`probe_cancel_leak.py` 3/3 `[116,116]`/Clear`[0,0]`/B201；`probe_concurrent_create.py` 5/5 `15×200+1×201`/1 bound；`probe_shutdown_queued_create.py` 8×503/project_count1/exit0 0.008s；`probe_marker_edges.py` symlink Bind500/victim `VICTIM-KEEP`/dir marker receipt valid保留；`probe_shutdown_detached.py` exit0 0.007s/manifest null/无 `.cutline`/无孤儿/B201；`probe_shutdown_restart.py` 未绑定/Sync400；`probe_startup_shutdown.py` exit1 0.007s/manifest unbound/无 `.cutline`/锁空闲/重启bound；`probe_open_cancel_busy_fixed.rs` 3/3 reverted=false/字段/asset/media保留；活跃 owner/lease hardlink/symlink409+victim；`probe_temp_cleanup_user.py` 2/2 用户相似文件保留；`probe_temp_cleanup_broad.py` 6 相似文件内容 USER-DATA保留；`probe_legacy_umask_matrix.py` 真实旧 rework9 二进制 umask022/002/007/077 4/4 升级0600 v1+receipt/owner116/锁持有/B409/Clear无残留/rebind200/restart；fd20→20。 | **保持通过** |

## 作者未写的第 13 轮新反例、输入、输出与复现率

### 1. 普通｜阶段2多 workspace 中前序 `commit_token` 成功后序 commit 失败：`release_all` 释放租约但把新建 `.cutline` 空 sidecar 留在启动前本无 `.cutline` 的 workspace，违反阶段2失败 workspace 完全不变

探针：`/tmp/opencode/B07-review-r13/probe_phase2_commit_failure_leftover_cutline.py`（日志 `probe_phase2_commit_failure_leftover_cutline.log`、`_1.log`、`_2.log`；真实 rework13 二进制）。

- **输入**：临时 data + 24 个独立 workspace（名称 `00-ws`…`23-ws` 各含 `doc.txt`）；启动真实服务逐一 `POST /api/projects` 创建/绑定 24 个 clean committed projects（生成 valid marker+receipt），优雅停机；删除 `00-ws/.cutline` 与 `01-ws/.cutline`（模拟 workspace 复制/缺少隐藏租约目录的已提交项目，两 workspace 启动前均无 `.cutline`）；启动监控线程，在 `01-ws/.cutline` 一出现即 `rename` 为 `.cutline-race-old`（模拟 plan/阶段2 之间外部同用户路径变化，使第二个 workspace 的 `concurrent plan` 后身份失效）；启动服务。
- **期望**：阶段2 `reconcile_refs_pinned`/`commit_token` 循环中，第一个 workspace `commit_token` 成功后若第二个 commit 因 stale identity 失败，必须释放全部租约且保证所有 workspace 恢复启动前状态——尤其 `00-ws` 原本无 `.cutline`，失败后仍应无 `.cutline`（不留下新建空 lease/owner 文件）。
- **实际**（**3/3** 复现）：服务 exit **1**、未 ready，stderr `workspace_stale：工作区 .../01-ws 已被替换或旧租约已失效`（stale fail 正确结构化）；但：
  - `ws1_cutline_before=false` → **`ws1_cutline_after=true`**；`00-ws/.cutline` 中存在 `workspace.lease`、`workspace.lease.owner`，大小均 **0 字节**（`release_all` 后无锁/无 owner，但启动新建目录及 sidecar 保留）；`retry_ready=true`（后续可恢复）。
  - 根因：`src/session/transport/owner.rs::OwnerServer::start_with_config` 阶段2先循环 `reconcile_refs_pinned` 获取全部 lease/token，再循环 `commit_token`；首个 token commit 成功将先前 workspace 的 `PinnedWorkspaceLease` 标为 committed，第二个 token commit 失败进入错误分支调用 `workspace_owners.release_all()`。`release_all` drop committed `PinnedWorkspaceLease` 只 `set_len(0)` 清空其已打开 owner/lease 并解锁，不会像 uncommitted rollback 那样移除本次新建的 `.cutline` 目录/文件（也无法区分启动前是否已有 `.cutline`）；因此先前已 commit workspace 留下 0 字节 `.cutline` sidecar。作者第 13 轮残留 #3 只声明“应用阶段失败时”可能存在空 `.cutline`，但本反例发生在阶段2 `commit_token` 循环，且复核要求明确阶段2任一失败（含 lease commit）所有 workspace 状态完全不变。
- **同类确认（作者已列为残留）**：独立 `probe_apply_failure_workspace_side_effect.py`/`probe_apply_failure_cleanup.py`（数据：clean good 无 `.cutline`+orphan 项目 dir 只读导致 phase3 `apply_orphan_rollbacks` 失败）也观察到 startup exit1、`good_cutline_before=false → after=true` 且 `workspace.lease`/owner 均0、channel dir 清理 `owner_channel_exists=false`；该 phase3 行为可恢复（retry ready）。本次阶段2 commit 反例属于同一释放路径但落在明确要求无任何 workspace 变化的阶段2。
- **最小修复**：为启动流程增加专门的事务回滚：在 plan/acquire 前记录每个 workspace 启动前 `.cutline` 是否存在、原目录/lease/owner 身份与字节/权限；若阶段2（任一 `reconcile_refs_pinned`/channel/worker/serve/`commit_token`）或阶段3失败，释放全部租约后对本次启动新建的 `.cutline` 进行精确清理（仅当目录及其中 lease/owner inode/身份确为本次 acquire 创建且原路径原本无 `.cutline` 时删除自己创建的文件/目录；原存在 `.cutline` 时恢复原字节/mode/inode），不得触碰 workspace 用户文件或预置 sidecar；或让 `release_all` 有启动清理模式，对 committed-but-created lease 执行 rollback_in_place 的创建物清理而不是普通 committed Drop。覆盖 phase2 多 workspace 后序 commit stale/busy 失败、serve/commit 失败、phase3 orphan/legacy apply 失败，断言先前与后续 workspace 递归树（类型/字节/mode/nlink/dev/ino）完全一致、无 channel/lock/fd 泄漏；重试启动成功。

## 问题表（第 13 轮，按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **普通** | `src/session/transport/owner.rs::OwnerServer::start_with_config` 阶段2 `commit_token` 失败清理 + `WorkspaceOwners::release_all` committed lease Drop；同类 phase3 apply 失败清理 | 24 clean projects/workspaces；删 `00-ws/.cutline`、`01-ws/.cutline`；启动 watcher 将 `01-ws/.cutline` 一创建即改名，使 `01-ws` commit stale；服务启动 exit1 | 首个 `00-ws` commit 成功后被 `release_all` 释放，但留下新建 `.cutline/workspace.lease`+owner 0 字节文件；startup 失败却改变先前 workspace 树状态，违反阶段2任一失败（含 lease commit）workspace 完全不变；3/3 复现；retry 可恢复；phase3 apply 失败同残留（作者已记录） | 启动事务记录 pre-start `.cutline` footprint；阶段2/3任一失败时对本次新建 `.cutline` 精确移除本次创建文件/目录并恢复既有 sidecar，使用启动清理模式而非普通 committed Drop；补多 workspace commit 失败/apply 失败完整树断言与重试 | `store_owner` 启动事务回归、`session_lease`、`session_transport`、全量、B08 启动恢复 |
| **观察** | 阶段3部分已应用：`apply_orphan_rollbacks` 多 orphan 后序失败时前序已回滚；legacy 迁移失败时前序已升级；plan/apply 同用户 TOCTOU；marker 严格临时规则/未知版本边界 | 代码核对 + phase3 apply 失败探针/作者残留记录 | 单项目 manifest/迁移每步完整可恢复，无锁/fd/channel 泄漏；跨项目部分已应用非全局原子，启动失败可能已解除前序孤儿绑定/升级前序 marker，重试从剩余项目继续；同用户/底层 I/O 残留保持 | 后续可评估启动应用阶段全局两阶段提交/回滚日志；至少文档和重试测试；保留同用户 TOCTOU/底层 I/O/30s shutdown/阻塞 spawn_blocking 记录 | 后续 `store_owner`、全量 |
| **观察** | 非 B07 既有测试 flakiness：`edit_application` fork/exec `.lock` 与 `session_lease` silent helper | 本轮独立相关/全量见下表；保留原日志不改测试/跳过 | 非 B07 路径既有并行 flake 归 B05/A04 外，不作为 B07 通过依据 | 原日志保留，重跑记录 | 全量/平台 |

## 独立运行命令、真实计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework13`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r13/`。

| 命令/步骤 | 真实退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误 / 0 警告 | `check.log` |
| **卡片验证集**：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **87 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 57、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored | `card.log` |
| **相关回归 13 目标**：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker --test speech_api --test speech_application --test mcp_media_boundaries --test mcp_export_safety` | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 既有 1 ignored；`edit_application` 15/15） | `related.log` |
| **全量 Rust**：`cargo test --locked --no-fail-fast` | **0** | **706 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；相对第 12 轮 705 增加 `store_owner` +1；忽略均既有 manual/helper；本轮未复现既有 `edit_application`/`session_lease` 并行 flake） | `full.log` |
| 第 12 轮反例复跑：`probe_cleanup_on_failed_startup_multiproject.py`、`probe_cleanup_on_busy_startup.py`、`probe_phase2_second_busy_fresh_cutline.py` | 探针 0 | 多项目 good/bad：exit1 bad marker，good temp `before=true→after=true`、good marker保留、bad marker dir保留；B busy clean：exit1 `workspace_busy`、temp `before=true→after=true`、B alive；B busy two clean workspaces fresh no-cutline：exit1 `workspace_busy`、ws1 `.cutline` false→false、两 workspace tree unchanged、channel absent、B alive | `probe_cleanup_on_failed_startup_multiproject.log`、`probe_cleanup_on_busy_startup.log`、`probe_phase2_second_busy_fresh_cutline.log` |
| 第 1–12 轮清理/legacy/marker/停机/并发回归：`prior_probes.py all`、`probe_marker_edges.py`、`probe_legacy_umask_matrix.py`、`probe_legacy_umask_marker.py`、`probe_temp_cleanup_user.py`、`probe_temp_cleanup_broad.py`、`probe_shutdown_queued_create.py`、`probe_shutdown_detached.py`、`probe_shutdown_restart.py`、`probe_startup_shutdown.py`、`probe_cancel_leak.py`、`probe_concurrent_create.py`、`probe_owner_prune.py`、`probe_swap_fixed.py`、`probe_open_cancel_busy_fixed.rs`、活跃 hardlink/symlink、模式、fd | 探针 0 | 见上：drip0.605s/backlog0.604s；无端点0.600s；API201/409/A0/B3；64 idle0.007s；rename409/failbind400/syncmissing400；replace owner116→116；victim/victim保持；early modes保持/preexisting24/24；late fail owner116/Sync200/cutline true；owner-prune A409/B201；swap A409/B201；cancel3/3`[116,116]`/Clear`[0,0]`/B201；concurrent5/5`15×200+1×201`；queued8×503/project_count1/exit0 0.008s；marker symlink Bind500/victim keep、dir marker保留；shutdown detached exit0 0.007s/manifest null/无 `.cutline`；restart未绑定/Sync400；startup exit1/回滚/重启bound；busy open3/3；active hardlink/symlink409；temp cleanup用户/相似文件全保留；legacy umask022/002/007/077 4/4升级0600 v1+receipt/owner116/锁/B409/Clear/rebind/restart；fd20→20 | `prior_output.log`、`probe_marker_edges.log`、`probe_legacy_umask_matrix.log`、`probe_legacy_umask_marker.log`、`probe_temp_cleanup_user.log`、`probe_temp_cleanup_broad.log`、`probe_shutdown_queued_create.log`、`probe_shutdown_detached.log`、`probe_shutdown_restart.log`、`probe_startup_shutdown.log`、`probe_cancel_leak.log`、`probe_concurrent_create.log`、`probe_owner_prune.log`、`probe_swap_fixed.log`、`opencancel_test.log`、`fd_probe.log` |
| **作者未写新反例**：`probe_phase2_commit_failure_leftover_cutline.py` ×3；phase3 对照 `probe_apply_failure_workspace_side_effect.py`/`probe_apply_failure_cleanup.py` | 探针 0 | 3/3：服务 exit1 `workspace_stale` on `01-ws`，`00-ws` `.cutline` `before=false→after=true` 含 0 字节 lease/owner，`retry_ready=true`；phase3 apply failure exit1，good `.cutline` before false→after true 含 0 bytes，channel dir cleaned，retry ready | `probe_phase2_commit_failure_leftover_cutline.log`、`_1.log`、`_2.log`、`probe_apply_failure_workspace_side_effect.log`、`probe_apply_failure_cleanup.log` |
| `git diff --check`、隔离副本哈希/临时测试清理 | **0** | 无空白错误；六文件哈希与作者第 13 轮一致；`src/lib.rs`/`api.rs`/`session/transport.rs`/`lease.rs` 未改；`tests/store_owner.rs` 56→57 仅追加；临时 `zz_review_r13_*.rs` 已删除 | 本轮终端 |

**环境缺项（不扩大通过范围）**：仅 Linux x86_64 实测；**macOS/BSD 未编译/未运行**：`O_NOFOLLOW`/Unix metadata/owner/group/mode/rename+fsync、legacy 升级/清理、两阶段启动/TOCTOU、detached permit/shutdown、Apple/BSD sockaddr/errno 仅静态；**Windows 未编译/未运行**：无 Unix 权限/硬链接/属主/组校验、`MARKER_O_NOFOLLOW=0`、目录句柄/dev-ino、命名管道/ACL/取消/停机/两阶段失败清理仅静态，不宣称 Windows 通过。未启动真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合/真实媒体模型/FCP 真机；未运行前端构建/测试（本卡无前端改动）；350 ms idle 关闭长连接仍在，B08 写入/取消/大响应必须每请求新鲜连接或剩余总 deadline 内重连幂等重试；同用户 TOCTOU、底层 fsync/写失败/磁盘满、真实媒体导入失败清理、`workspace_has_sync_candidate` 启发式限制保留。

## 是否允许下游接手及明确限制

- **当前仍不能签发 B07 通过，也不允许 B08 将第 13 轮候选当作已验收基线接入写入。** 先修复启动阶段2/阶段3失败时的 workspace 残留：记录每个 workspace 启动前是否已有 `.cutline` 及其身份/字节/mode；任何 `commit_token`、serve/worker/channel 或 apply 失败后用启动专用回滚仅清理本次新建的 `.cutline` 文件/目录（恢复原存在 sidecar），不得留下 0 字节 lease/owner；补多 workspace 后序 commit stale/busy、apply orphan/legacy 失败、worker/channel 失败完整 workspace 树不变与重试回归。修复后复跑卡片 87/0/2、相关 209/0/1、全量 706/0/11（或实际 retry）、第 1–12 轮全部探针与启动事务回归。
- **本轮可保留的已验证结论（仅本机 Linux、第 13 轮六文件哈希）**：第 12 轮启动清理副作用在多项目 good/bad 双向、B busy clean/legacy、两 workspace 第二 busy 场景闭合（失败前只读 plan、无删除/升级/manifest 改动，workspace `.cutline`/树/inode 不变，channel/lock 无残留）；正常成功清理严格自身 temp/保留用户/legacy umask 002/007/022/077 原子升级与 B409/owner/锁；第 1–12 轮所有探针/旧错误/权限/victim/owner-prune/swap/detached shutdown/queued Create/busy open/fd 稳定均通过；`src/lib.rs`/`api.rs`/`transport.rs`/`lease.rs` 未改，旧断言未弱化，`tests/store_owner.rs` 仅追加 1 项。**不得扩大**为阶段2 commit 失败/阶段3 apply 失败 workspace 完全不变、跨项目 apply 全原子、跨平台/底层 I/O/真实环境通过。
- **明确限制**：阶段2 `commit_token` 成功后遗留下一次失败会通过 `release_all` 走普通 committed Drop，保留新建 `.cutline` 0 字节 sidecar；阶段3 orphan/legacy 应用为逐项目原子而非全局原子，部分已应用会保留但可重试；`preflight_legacy` 只校验 Unix owner write/exec 模式位，不预检底层磁盘满/只读挂载；`plan/apply` 间同用户 TOCTOU、30s shutdown/阻塞 spawn_blocking、`workspace_has_sync_candidate` 启发式、单 Create 取消未绑定项目残留等既有边界保持；B08 必须等待修复后再复用两阶段启动/lease/guard/marker helper。


---

# B07　独立复核　第 14 轮

- 复核人及被复核候选身份　独立复核人 `subagent-B07-review`（只读复验；未参与实现）。隔离副本 `/home/k0/Code/.cutline-alpha-work/B07-review` 六文件 SHA-256 与作者第 14 轮报告一致；基线 HEAD 仍 `58c30868bca8336e0c599a65f6c88a4d0aec1001`：
  - `src/lib.rs 168206154688bb38ddc00b66e6645b4392486f1ca0c1a29780bf2bdd3b1716de`（未改）
  - `src/application/locate.rs 3ee031e9f4e5311fbd532526cd66b2a96cf162c65b6ba3d858e3cee810df2299`（未改）
  - `src/session/transport.rs ff1d9d214374d4424dcd5ce91692aa80bdfa75686e3520ba1f7a4cbedb0fe826`（未改）
  - `src/session/transport/owner.rs 1c6e820baf6d7ca109a6637aa693fb22154350a2e8d628f1bce9c9ab627d0b2c`（本轮修改）
  - `tests/store_owner.rs eda3bd180d16c50a555c97f6130a09104ec7a429e27c25a184361458c28d9c8a`（本轮修改）
  - `src/api.rs ddb995a1619854e7b04eebe3d02b680d7c1af84fcdb201dbe5b25c4f0524c148`（未改）
  - `src/session/lease.rs f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`（未改）
- 本轮变更范围仅 `owner.rs` 与 `tests/store_owner.rs`（diff 行数分别 396、197）；其余五文件哈希未变。新增 `StartupOwnerBackup`、`PinnedWorkspaceLease::{commit_startup,rollback_startup,finalize_startup_backup}`、`WorkspaceOwners::{commit_token_startup,rollback_startup_tokens,finalize_startup_tokens}`，`start_with_config` 全部启动失败路径改用 `rollback_startup_tokens(&bound_tokens)`，成功启动末尾 `finalize_startup_tokens(&bound_tokens)`。旧断言未删改，`store_owner` 仍 57 项；既有事务测试仅补充夹具与原字段/harness 扩展断言。
- **结论：通过（保留作者已记录的非阻断残留；允许 B08 在明确限制下接手）。** 第 13 轮 blocker（阶段2前序已 commit 后序失败留下新建 0 字节 `.cutline` sidecar）在多场景独立探针中闭合：24 workspace mid-commit stale、第二 workspace busy、phase3 orphan apply 失败均不再残留新建 sidecar，预置自定义 `.cutline`/lease/owner 的字节/mode/inode 精确恢复（含 owner 原 inode 从 `.owner-startup-*.bak` 恢复），`.owner-startup-*` 备份在失败回滚/正常成功 finalize 后清除；无 channel/锁/线程残留，重试成功。**本轮没有发现新的阻断级缺陷。** 但保留以下经独立实测确认的既有边界，不得扩大为跨项目全原子/外部同用户干扰/底层 I/O 故障保证：阶段3 orphan/legacy apply 仍为逐项目完整原子而非跨项目全局回滚（部分已应用项目在启动失败后保留完整有效的新状态，重试续完）；finalize 删备份遇外部同用户 chmod/底层 I/O 失败时启动仍成功但残留内部备份；旧 `edit_application` `.lock` 与 `session_lease` silent helper 并行瞬态仍属非 B07。

## 第 13 轮问题闭合与第 1–13 轮回归

| 第 13 轮问题 | 第 14 轮独立证据 | 结论 |
|---|---|---|
| 普通｜阶段2前序 `commit_token` 成功后序 commit 失败，先前本无 `.cutline` 的 workspace 留下新建 0 字节 sidecar | 独立 `probe_phase2_commit_failure_leftover_cutline.py`（rework14）：24 个真实绑定 workspace，删 `00/01-ws/.cutline`，watcher 将新 `01-ws/.cutline` 改名触发 stale：服务 exit1 `workspace_stale`，`ws1_cutline_before=false`、**`ws1_cutline_after=false`**、无 entries/sizes，`retry_ready=true`。作者/Rust `workspace_startup_failure_is_transactional_for_cleanup_and_legacy_upgrade`（`store_owner` 57 项）扩展 24 workspace 预置自定义 sidecar+race 与 phase3 预置 sidecar 失败回滚断言通过。独立 `probe_phase2_second_busy_fresh_cutline.py`：第二 ws 被 B 占时 exit1 `workspace_busy`、两 workspace 树不变、channel 不存在、B alive。独立复跑作者 `r14_probe_new.py`（改用独立 target 二进制）：race24 `ws0_tree_exact_restored=true`/`ws0_sidecars_exact=true`/`ws1_no_new_cutline=true`/其他22不变/channel absent/retry ready/backup absent；phase3 `good_ws_tree_exact_restored=true`/`good_sidecars_exact=true`/`orphan_ws_unchanged=true`/channel absent/retry ready。 | **闭合** |
| 普通｜阶段3 apply 失败时前序已 commit 租约普通 committed Drop 留下新建 sidecar/预置 owner 被替换未恢复 | 独立 `probe_apply_failure_workspace_side_effect.py`/`probe_apply_failure_cleanup.py`（rework14）：预置 good 无 `.cutline`、orphan 项目目录 0555 使 apply 失败：exit1，`good_cutline_before=false`、**`good_cutline_after=false`**、good marker 保留、orphan workspace 无 `.cutline`、`owner_channel_exists=false`；pre-existing 自定义 sidecar（0640/0604，GOOD-LEASE/OWNER 原字节与 inode）由独立 `probe_r14_author_unwritten_phase3_partial.py` 验证 good/全部 bound workspace 递归树（类型/字节/mode/nlink/dev/ino）**完全恢复**，无 backup/channel，修复权限后 retry 成功且 orphan 解绑。 | **闭合** |
| 第 12 轮启动清理副作用（多项目 good/bad、B busy、单/多 workspace） | 独立 `probe_cleanup_on_failed_startup_multiproject.py`：good temp `before=true → after=true`、启动 exit1 bad marker、good marker/bad marker dir 保留；`probe_cleanup_on_busy_startup.py`：B 201 持 ws，A exit1 `workspace_busy`、temp `before=true → after=true`、B alive；`probe_phase2_second_busy_fresh_cutline.py` 两 workspace `.cutline` 状态不变。 | **保持闭合** |
| 第 1–13 轮全部历史探针/旧错误/权限/marker/legacy/temp/停机/并发/fd | 见下表逐项复跑结果，均通过；活跃 owner/lease hardlink/symlink 409+victim 保持、early modes 0755/0555/0500/0400 保持。 | **保持通过** |

## 作者未写的第 14 轮新探针、输入、输出与复现

### 1. 普通复验（通过）｜24 workspace 混合预置 footprint 在阶段2 mid-commit stale 失败后精确恢复

探针：`/tmp/opencode/B07-review-r14/probe_r14_author_unwritten_mixed_sidecar_restore.py`（日志同名 `.log`；独立 target 二进制）。

- **输入**：真实服务创建并停止后留下 24 个 bound projects/workspace（`w00`…`w23`，各含用户 `doc.txt`）。启动前构造混合预置 footprint：
  - `w00/.cutline` 目录 mode **0750**，预置非空自定义 lease（`MIX-LEASE-00\n`, 0640）与 owner（`MIX-OWNER-00\n`, 0604），另有额外用户文件 `extra-user.txt`（0644）与子目录 `keep-sub/nested.txt`；
  - `w01/.cutline` 目录 mode **0555**，预置自定义 lease/owner（0640/0604）；
  - `w02` 无 `.cutline`；
  - `w03/.cutline` 为优雅停机后的 0 字节 lease/owner（0600，目录0700）；
  - `w04` 仅预置 lease（`LEASE-ONLY-04\n`, 0640，无 owner）；
  - `w05` 仅预置 owner（`OWNER-ONLY-05\n`, 0604，无 lease）；
  - `w06`…`w22` 为正常停机 footprint；`w23` 删除 `.cutline` 并由 watcher 在其新建 lease/owner 出现后立即 `rename` 为 `.cutline-race-old` 触发提交 stale。
- **结果**：服务 exit **1**，stderr 含 `workspace_stale`，`renamed=true`；`projects_tree_unchanged=true`；**`w00`…`w22` 全部 23 个 workspace 递归树（类型/字节/mode/nlink/dev/ino）逐项完全恢复，`per_ws_diff=[]`**；`w23/.cutline` 创建前不存在、失败后仍不存在；被外部改名的 `.cutline-race-old` 内**无任何 startup lease/owner 文件**（`entries=[]`，pinned fd 清理成功），`w23/doc.txt` 保持；全部 workspace 无 `.owner-startup-*` 备份；owner channel 目录不存在。重试启动 ready，24 个 workspace owner/lease 均非空、无 backup；`w00` 额外用户文件/子目录内容保留；优雅停机后全部 sidecar 归 0 且目录保留。**证明预置自定义 sidecar、目录特殊权限、lease-only/owner-only、无 `.cutline`、0 字节 sidecar 在已 commit 与前序未 commit 两类 token 回滚下均精确恢复。**

### 2. 观察（既有残留确认）｜阶段3 orphan/legacy 部分已应用：无用户数据/资产丢失，但项目树/标记保留首个已完成事务，非跨项目全局提交

探针：`/tmp/opencode/B07-review-r14/probe_r14_author_unwritten_phase3_partial.py`（日志同名 `.log`）。

- **场景 A（orphan 部分应用）**：预置 `good` + 8 个 fillers 均带自定义非空 sidecar；两个 orphan 项目 `orphanA`（`created_at=200`，先处理）、`orphanB`（`created_at=100`，项目目录 chmod 0555 使 update 失败）。启动 exit **1**，stderr 含 `回滚未完成工作区绑定失败`；**`orphanA.project.json.workspace_dir = null`（首个 orphan 已完整解除绑定，部分应用保留）**，`orphanB.workspace_dir` 仍为原路径；所有 9 个 bound workspace 递归树（含自定义 sidecar 字节/mode/inode）**完全恢复**，`diff_ws=[]`；两个 orphan workspace 树不变；其余项目目录不变；channel 不存在、无 backup。恢复权限后 retry ready，`orphanB` 解除绑定，全部 owner 非空、无 backup、用户文件完整、retry 停机 exit0。
- **场景 B（legacy 部分升级）**：预置 `good`、`legacyok`、`legacybad` 与 40 个 fillers（均自定义 sidecar 0604/0640）；把 `legacyok`/`legacybad` marker 改回真实旧格式 `1\n`（0644）并删 receipt、设 `created_at` 使 `legacyok` 先处理；watcher 在阶段2 `good/.cutline` 出现 `.owner-startup-*.bak` 后把 `legacybad` 项目目录 chmod 0555 使其升级失败。启动 exit **1**，stderr 含 `旧版同步完成标记安全升级失败`；**`legacyok` marker 已升级为 `cutline.workspace-sync.v1 …` + receipt（首个完整升级保留）**，`legacybad` marker 仍 `1\n`、无 receipt；43 个 workspace（含 `good`/`legacyok`/`legacybad`/40 fillers）递归树**全部精确恢复，`diff_ws=[]`**；channel 不存在、无 backup、全部用户 `doc.txt` 内容保持。恢复权限后 retry ready，`legacybad` 也升级为 v1+receipt，全部 owner 非空、无 backup、用户文件完整，停机 exit0。
- **判断**：作者第 14 轮残留 #2 已明确“阶段3多 orphan/legacy 为逐项目完整原子，非跨项目全局两阶段提交”。独立探针确认每个已应用项目状态完整可恢复、重试可续完、**没有修改 workspace 用户文件/资产数据、没有半写坏 manifest 或丢失项目数据**；作为已记录残留不阻断 B07，但不得宣称 stage3 全局原子或启动失败时所有项目树与启动前一致。

### 3. 观察（既有残留确认）｜finalize 删内部备份在外部同用户 chmod 竞态下失败时启动仍成功，备份保留至停机后

探针：`/tmp/opencode/B07-review-r14/probe_r14_author_unwritten_finalize_failure.py`（日志同名 `.log`）。

- **输入**：预置 `a-good-ws` 自定义非空 lease/owner（0640/0604）+ 40 个其他 worker workspace，其中 16 个带旧 legacy marker 以拉长阶段3 apply 窗口；watcher 在 `good/.cutline` 出现 `.owner-startup-*.bak` 后立即 `chmod 0555` 该 `.cutline`，使 `finalize_startup_backup` 的 `remove_file` 失败。
- **结果**：启动仍 **ready=true**、alive=true，最终停机 exit **0**；stderr 明确记录 `Cutline: 无法清理启动租约旧记录备份 /proc/self/fd/.../.owner-startup-<uuid>.bak：Permission denied (os error 13)`；运行中对全部 legacy 升级成功，但 `good/.cutline` 内 `.owner-startup-<uuid>.bak` 保留，停机清空 lease/owner 为 0 后备份仍存在。正常无外部干扰路径（混合探针 retry/作者探针）成功启动后备份均清除，重试/停机正常。
- **判断**：与作者残留 #3 的“同用户 TOCTOU、外部替换保留备份、底层 I/O/写失败注入未保证、崩溃窗口未自动清理”同类；`finalize` 清理失败采用记录错误不阻断已就绪服务的策略，保留内部备份。作为非阻断观察记录，B08 不得假设外部并发修改/磁盘故障下成功启动一定无 `.owner-startup-*` 备份。

## 问题表（第 14 轮，按严重程度）

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| **无新增阻断/普通问题** | — | 第13轮两类反例、混合预置 footprint、phase3 apply 失败、作者全部新探针均通过；旧断言/行为保持 | 第13轮新建 `.cutline`/0 字节 sidecar 残留已闭合；预置 inode/mode/字节恢复、失败无备份/channel、retry 成功 | 后续改 startup/release 逻辑仍须跑本文最小复验集 | 卡片 87、相关 209、全量 706、`store_owner` 57、全部独立探针 |
| **观察（既有残留）** | `owner.rs::apply_orphan_rollbacks`、legacy migration 循环 | 多 orphan/legacy 首个可写、后序项目目录只读/权限失败：启动 exit1，首个 manifest 解绑或 marker 升级已完成并保留；后序未变；bound workspace 树完全恢复；修权限 retry 完成 | 阶段3逐项目完整原子，非跨项目全局回滚；无用户文件/资产丢失，无半写 | 若未来要求启动失败项目树也全局不变，需跨项目事务日志/预提交 apply；当前已写入报告限制并由 retry 验证 | `store_owner`、本文 `probe_r14_author_unwritten_phase3_partial.py`、B08 交接 |
| **观察（既有残留）** | `owner.rs::PinnedWorkspaceLease::finalize_startup_backup` / `WorkspaceOwners::finalize_startup_tokens` | 启动成功前外部同用户 chmod `.cutline` 0555（或底层 remove 失败）：启动仍 ready，记录错误并保留 `.owner-startup-*.bak`；正常路径清除 | 成功启动 cleanup 失败不阻断服务，内部备份残留（不含主 lease 记录新内容）；需同用户 TOCTOU/IO 故障 | 若要求 cleanup 失败即失败或自动恢复，需额外启动失败语义/备份扫描；当前正常路径与失败回滚已验证并记录限制 | 启动成功/retry/重启、B08 交接 |
| **观察（非 B07）** | 既有 `edit_application` `.lock` / `session_lease` silent helper 并行瞬态 | 全量首次出现 `edit_application::fixed_request_id_replay_conflicts_restart_undo_and_new_version` `此工作区已由另一个 Cutline 进程打开`；全量重跑与单独 `edit_application` 重跑均通过；历史失败日志保留 | 非 B07 路径既有 flake，不归 B07 通过依据，不改测试/不跳过 | 保留原日志，后续归 B05/A04 范围 | 全量、单独 `edit_application` |

## 独立运行命令、真实计数与环境缺项

所有命令在 `/home/k0/Code/.cutline-alpha-work/B07-review`，`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-B07-review-rework14`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_*`/`OPENAI_API_KEY`；日志在 `/tmp/opencode/B07-review-r14/`。

| 命令/步骤 | 真实退出码 | 通过 / 失败 / 忽略 / 内部跳过 | 证据 |
|---|---|---|---|
| `cargo check --locked --tests` | **0** | 0 错误 / 0 警告 | `check.log` |
| **卡片验证集**：`cargo test --locked --no-fail-fast --test store_owner --test session_transport --test session_lease --test cli_json --test inspect_application --test internal_tool_auth` | **0** | **87 通过 / 0 失败 / 2 忽略 / 0 内部跳过**：`store_owner` 57、`cli_json` 15、`inspect_application` 4、`internal_tool_auth` 1、`session_lease` 7+1 ignored、`session_transport` 3+1 ignored | `card.log` |
| **相关回归 13 目标**：`cargo test --locked --no-fail-fast --test mcp_stdio --test project_task_mcp --test session_commit --test mcp_edit_retry --test mcp_edit_contract --test mcp_job_lifecycle --test host_integrations --test edit_application --test preview_worker --test speech_api --test speech_application --test mcp_media_boundaries --test mcp_export_safety` | **0** | **209 通过 / 0 失败 / 1 忽略 / 0 内部跳过**（`preview_worker` 既有 1 ignored；`edit_application` 15/15） | `related.log` |
| **全量 Rust 首次**：`cargo test --locked --no-fail-fast` | **101** | **705 通过 / 1 失败 / 11 忽略 / 0 内部跳过**（失败=既有 `edit_application` `.lock` flake：`fixed_request_id_replay_conflicts_restart_undo_and_new_version`） | `full_run1_failed.log` |
| **全量 Rust 重跑**：`cargo test --locked --no-fail-fast` | **0** | **706 通过 / 0 失败 / 11 忽略 / 0 内部跳过**（48 结果段；忽略均既有 manual/helper） | `full.log` |
| 失败目标单独重跑：`cargo test --locked --no-fail-fast --test edit_application`（全量重跑结束后） | **0** | **15 通过 / 0 失败 / 0 忽略 / 0 内部跳过** | `edit_application_retry_alone.log`（另一次与全量并行时的单独重跑同 flake 失败日志 `edit_application_retry.log` 保留，属并行/既有 flake 记录） |
| 第 13 轮反例及启动失败清理：`probe_phase2_commit_failure_leftover_cutline.py`、`probe_apply_failure_workspace_side_effect.py`、`probe_apply_failure_cleanup.py`、`probe_cleanup_on_failed_startup_multiproject.py`、`probe_cleanup_on_busy_startup.py`、`probe_phase2_second_busy_fresh_cutline.py`、作者 `r14_probe_new.py`（独立 target） | 脚本 **0** | phase2 commit failure：exit1 `workspace_stale`、`ws1_cutline_before=false`/`after=false`、retry ready；apply failure：exit1、good `.cutline` before false/after false、good marker 保留、orphan ws 无 `.cutline`、channel absent；multiproject good/bad：exit1 bad marker、good tmp `before=true→after=true`、markers 保留；B busy：exit1 `workspace_busy`、tmp `before=true→after=true`、B alive；second busy：exit1、两 ws tree unchanged、channel absent、B alive；作者新探针：race24/phase3 全部 footprint 精确恢复、backup/channel absent、retry ready | 同名 `.log` |
| 第 1–13 轮历史探针复跑：`prior_probes.py all`、`probe_owner_prune.py`、`probe_swap_fixed.py`、`probe_cancel_leak.py`、`probe_concurrent_create.py`、`probe_marker_edges.py`、`probe_legacy_umask_matrix.py`、`probe_legacy_umask_marker.py`、`probe_legacy_umask_impact.py`、`probe_temp_cleanup_user.py`、`probe_temp_cleanup_broad.py`、`probe_shutdown_queued_create.py`、`probe_shutdown_detached.py`、`probe_shutdown_restart.py`、`probe_startup_shutdown.py`、`probe_open_cancel_busy_fixed.rs`（临时 `tests/zz_review_r14_opencancel.rs` 已删）、inline 活跃 hardlink/symlink+early modes、`fd_probe.py` | 脚本均 **0**；临时 Rust 测试 exit0 | `prior_probes all`：drip 0.606 s / backlog 0.604 s `timeout`；无端点 0.600 s `store_locked`；API A201/B409/A0/B3；同 data open/外部锁 open 均 `store_locked` 无 `.cutline`；64 idle 0.007 s；rename/recreate 409；failbind400 无 `.cutline`；syncmissing400；replace `.cutline` owner116→116/锁占用；symlink victim 保持；early mode 0755/0555 保持+victim；预置字节 24/24；late fail owner116/Sync200/cutline true；owner-prune A409/未绑定/无 `.cutline`/B201；swap A409/wsdir null/B201/owner116；cancel 3/3 `[116,116]`/Clear `[0,0]`/B201；concurrent 5/5 `15×200+1×201`/1 bound；queued 8×503/project_count1/exit0 0.008 s；marker symlink Bind500/victim `VICTIM-KEEP`、dir marker valid 保留；shutdown detached exit0 0.007 s/manifest null/无 `.cutline`/B201；restart 未绑定/Sync400；startup shutdown exit1 0.007 s/回滚/重绑成功；`probe_open_cancel_busy_fixed.rs` 3/3 `workspace_busy reverted=false`/字段/asset 保留；活跃 owner/lease hardlink/symlink 409+`victim-keep-me`、lease 错误形状；early modes 0755/0555/0500/0400 保持；temp cleanup 2/2 用户相似文件保留/严格自身 temp 正确；legacy umask 022/002/007/077 4/4 真实旧二进制升级 0600 v1+receipt/owner116/锁/B409/Clear 无残留/rebind200/restart；fd 20→20 | `prior_output.log`、`fd_probe.log`、`probe_*.log`、`hardlink_symlink_modes.log`、`opencancel_test.log` |
| **作者未写新探针**：`probe_r14_author_unwritten_mixed_sidecar_restore.py`、`probe_r14_author_unwritten_phase3_partial.py`、`probe_r14_author_unwritten_finalize_failure.py` | 脚本均 **0** | 混合 24 footprint：exit1 stale、0..22 全树精确恢复、`w23` 无 `.cutline`/改名目录空、无 backup/channel、retry owner 非空/backup 清除/额外用户文件保留/停机 sidecar 归0；phase3 部分应用：orphanA 解绑保留/orphanB 失败后重试解绑；legacyok 升级保留/legacybad 失败后重试升级；全部 workspace 树精确恢复、无 backup/channel、用户文件完整；finalize 外部 chmod 竞态：ready 成功、记录权限错误、`.owner-startup-*.bak` 保留至停机后（观察残留） | 同名 `.log` |
| 代码与仓库卫生 | **0** | 隔离副本 `git diff --check` 0；六文件哈希与作者报告一致；`store_owner` 57 项未变、无新增忽略/固定 sleep；临时测试已删除；主工作区仅追加本复核报告，未改产品/测试、未提交 | 终端记录 |

**环境缺项（不扩大通过范围）**：仅 Linux x86_64 实测；**macOS/BSD 未编译/未运行**：`O_NOFOLLOW`/Unix metadata/owner/group/mode/rename+fsync、启动 owner inode 备份/回滚、两阶段启动/TOCTOU、detached permit/shutdown、Apple/BSD sockaddr/errno 仅静态；**Windows 未编译/未运行**：无 Unix 权限/硬链接/属主/组校验、`MARKER_O_NOFOLLOW=0`、目录句柄/dev-ino、命名管道/ACL/取消/停机/启动回滚仅静态，不宣称 Windows 通过。阶段3跨项目全局回滚/事务日志未实现，本文用只读项目目录/外部 chmod 竞态验证逐项目部分应用与回滚；真实磁盘满/底层 fsync 失败/只读挂载预检未注入（`preflight_legacy` 仅校验 owner 模式位）；同用户 TOCTOU、崩溃窗口遗留 `.owner-startup-*` 备份未自动清理；`workspace_has_sync_candidate` 启发式阈值/扩展名限制保持；`bind_startup_workspace` EOF 取消退出码 1、30 s 停机等待/阻塞 `spawn_blocking`、单 Create 取消未绑定残留保持；350 ms idle 长连接仍在，B08 写入/取消/大响应必须每请求新鲜连接或剩余总 deadline 内重连幂等重试；真实 Tauri 桌面壳/浏览器 SSE/真实 Pi 活动回合/真实媒体模型/FCP 真机未测；未运行前端构建（本卡无前端改动）；真实 Codex/Claude/Qoder/DSH/OpenCode/WorkBuddy 宿主未测。

## 是否允许下游接手及明确限制

- **允许 B08 在下列限制下接手第 14 轮候选作为基线**；第 13 轮 blocker 已闭合，当前不要求再返工。若后续再改 `owner.rs` 启动事务/release 路径，必须重跑本文最小复验集与作者新探针。
- **B08 必须复用**：两阶段启动只读 plan/apply、`PinnedWorkspaceLease` 启动事务 `commit_startup`/`rollback_startup`/`finalize_startup_backup`、`WorkspaceOwners::commit_token_startup`/`rollback_startup_tokens`/`finalize_startup_tokens`、`WorkspaceOwners` 操作锁/transaction permit/`WorkspaceLeaseGuard`/`WorkspaceRollback`、marker v1+receipt/legacy 安全升级 helper、`OwnerClient` 每请求新鲜连接或剩余 deadline 内重连幂等。**禁止**在启动失败路径用普通 `release_all()` 代替 `rollback_startup_tokens`，禁止在阶段1只读规划前清理/升级/改 manifest，禁止直接 `WorkspaceLease::try_acquire`/`Store::open`、新增 TCP、删除/抢占 `.lock`/`.cutline`/端点文件。
- **交接时明确不得假设**：阶段3 orphan/legacy 失败是跨项目全局原子（已完成的逐项目解绑/升级可能保留，但均为完整有效状态且无用户数据/资产丢失，重试可续完）；成功启动在外部同用户干扰/底层 I/O 失败时一定清掉 `.owner-startup-*` 内部备份；同用户 TOCTOU/底层磁盘满/只读挂载/跨崩溃备份自动恢复已保证；macOS/BSD/Windows 或真实桌面壳/真实媒体环境已通过（需另验后再扩大范围）。B08 自身写入/取消/大响应仍需处理 350 ms idle 持久连接限制与剩余总 deadline 重连幂等，并沿用启动事务回滚语义。
