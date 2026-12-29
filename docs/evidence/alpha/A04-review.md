# A04　独立复核　第 1 轮

- 复核人与被复核候选身份　独立复核人（只读复核，未修改任何产品、测试或验收基准）。候选为 HEAD `58c3086` 加工作区现有改动；隔离复核副本 `A04-review` 与主工作区 `src/session/lease.rs`、`tests/session_lease.rs` 的 SHA-256 分别一致为 `f3da58635e440684da6c74e462760996e4ad64121a9153107f705d49e990a4c8`、`1d7570b4abd79db6b3f5c2829290407ebc74f6769058b2a08652d26eb77140f1`。A04 范围相对 HEAD 的唯一产品差异是 `src/session/lease.rs` 增加 6 行（2 个显式 `unlock()` 与注释）；`tests/session_lease.rs` 与 HEAD 字节一致，未删改断言。工具链 `cargo 1.100.1` / `rustc 1.100.1`，Linux CachyOS 7.4.0-3-cachyos x86_64，16 逻辑 CPU，uid 1000。构建均使用 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-A04-review`、`CARGO_BUILD_JOBS=3`。
- 结论　**通过（仅限 Linux 已实测范围；可交下游 G1，但须保留下述平台与范围限制）**。补丁最小、位置正确，未改变锁语义、重入、崩溃释放、旧文件保护、真实占用 Busy 或错误路径 Io 分类；未发现本卡范围内的阻断或高等级问题。

## 独立推导的预期、与原卡的差异

1. 正常请求预期：同一工作区由 OS advisory lock 排他。真实活进程占用时，其余获取返回 `LeaseError::Busy` / `busy`，携带 holder PID/lease_id，且不改写持有者记录或租约文件字节；同进程二次获取仍 Busy；释放后文件保留、内容清空、可立即重获且 lease_id 更新；5 个真实进程竞争恰一个赢家；SIGKILL 后记录留在盘上但锁释放；跨进程丢响应重放只提交一次。
2. 失败路径预期：`.cutline` 为普通文件、`.cutline`/租约文件/owner sidecar 为符号链接或 owner sidecar 为硬链接、owner sidecar 为目录、工作区不可写等拒绝场景，必须返回 `LeaseError::Io` / `io_error`，不得报 Busy，且受害者文件、目录、硬链接源与阻塞文件保持不变，不发布 holder 记录；权限恢复后可以正常获取。
3. 旧入口与并发语义预期：租约文件名、owner sidecar、`schema_version=1`、Unix 镜像格式与 `Busy.holder` 兼容读取不变；旧版只读权限 `0400/0444/0000` 与宽松权限文件仍收紧到 `0600` 后获取；释放不 unlink；每次 `try_lock()` 成功后的所有错误返回路径都必须显式释放锁，且释放前的清理（清 sidecar、`set_len(0)`）必须在解锁之前完成，避免与下一持有者竞态。
4. 根因预期：`try_lock()` 成功后 `write_owner_record` 或 Unix `write_owner_in_place` 失败时，原实现只清空文件并返回错误，依赖 `File` 关闭释放锁；若同进程其他线程在此窗口 fork/exec 子进程，子进程短暂继承同一 open file description 的 fd（CLOEXEC 只在 exec 生效），父进程关闭自身 fd 后锁仍被该 OFD 引用，下一轮获取会误报 `Busy { holder: None }`。对同一 OFD 显式 `LOCK_UN` 可立即解除锁，即使子进程仍短暂持有继承 fd。
5. 与原卡的差异：卡片允许“不能复现时仅交证据”，本次复核确认作者已能复现并修复；作者报告中的失败行号含 759 与 776，本次独立基线复现 9/30 轮均命中 759（随机时序差异，不影响根因）；其余预期与卡片一致。

## 核对过的变更与未跟踪文件

- `src/session/lease.rs` `WorkspaceLease::try_acquire`：仅在 `try_lock()` 成功后的两条错误分支各加一次 `file.unlock()`。第一处在 `write_owner_record()` 失败后的 `set_len(0)` 之后、`return Err(error)` 之前；第二处在 Unix `write_owner_in_place()` 失败后的 `clear_owner_record()`、`set_len(0)` 之后、构造 `LeaseError::Io` 之前。两处均是清理完成后、返回前解锁，没有在解锁后继续操作文件；成功获得租约的路径没有提前解锁，`Drop` 逻辑未改。
- `tests/session_lease.rs`：`git diff -- tests/session_lease.rs` 为空，SHA-256 与 HEAD 及作者报告一致；未删除断言、未把 Busy 加入允许集合、未关闭测试并行、未放宽权限/路径检查。
- 未跟踪/其他已修改文件：隔离副本与主工作区共有的 `docs/alpha/*`、`docs/evidence/*`、宿主集成包、`tests/host_integrations.rs`、`tests/project_task_mcp.rs` 及 `src/mcp/tools.rs` 等为基线已有改动，本卡未触碰；复核只写了本报告。未发现本卡引入新文件、可执行位、依赖或数据格式变更。
- 相邻锁审计（仅观察）：`src/session/transport.rs` `bind` 在目录 `try_lock` 成功后有多条直接 `return` 路径依赖 `dir_handle` 关闭释放锁；`src/session/publish.rs` `create_stage` 在暂存文件 `try_lock` 成功后也有早退分支依赖 `file` 关闭释放。它们不在 A04 修改范围，未修改、未验证同窗口影响，列为后续审计观察项。

## 作者未提供的反例、原始输入、实际输出、复现率

1. **独立基线复现（不是作者日志）**：在只读副本之外建立基线源码副本（仅将 `src/session/lease.rs` 还原到 HEAD，SHA-256 `69a29c1ac83f647fec4aefea45d0f7bbc90e8ac88100ed70732ad8b28ddc972d`，测试文件同 HEAD），默认并行运行 `session_lease` 30 轮：**9/30 轮失败（exit 101，每次 6 passed / 1 failed / 1 ignored）**，失败轮次为 3、5、6、10、11、14、19、26、27，全部为 `tests/session_lease.rs:759:9: assertion failed: !error.is_busy()`（owner 硬链接拒绝分支误报 Busy）。修复副本同环境 50/50 通过（0 次 Busy 误分类）。
2. **独立最小探针（外部 crate，不修改产品/测试）**：在 `/tmp/opencode` 写独立探针，分别链接复核副本（含修复）与基线副本（不含修复），在独立临时目录执行：
   - owner sidecar 是目录（作者未写的新拒绝路径）：两者均返回 `io_error`、非 Busy；目录、目录内哨兵文件、外部 victim 文件均保持；移除目录后可正常获取。
   - 工作区目录 `0500`（真实权限拒绝分类）：两者均返回 `io_error`，具体操作是 `创建租约目录`，`ErrorKind::PermissionDenied`、`raw_os_error=Some(13)`（EACCES），未创建 `.cutline`；恢复 `0700` 后可获取。该 PermissionDenied 是测试主动制造的工作区写权限不足，不是产品锁或沙箱异常。
   - fork 继承 fd 窗口（作者未写的外部探针）：工作线程反复在 owner 符号链接拒绝路径上 `try_acquire`，主线程 `fork` 出暂停在 `sleep` 的子进程（模拟 exec 关闭 CLOEXEC 前的窗口），通过 `/proc/<pid>/fd` 确认子进程确实继承 `workspace.lease` fd，停止工作线程后检查 `/proc/locks` 并立即再次获取：
     - 基线副本：**5/5** 次确认继承 fd 后 `/proc/locks` 仍可见该 inode 的 FLOCK；下一次获取得到 `busy`，即使移除 owner 符号链接后仍为 `busy`（`worker_busy` 1–2 次）。
     - 修复副本：**5/5** 次继承 fd 仍存在，但 `/proc/locks` 均不可见该锁；下一次获取得到 `io_error`，移除 owner 符号链接后在子进程仍存活时立即得到 `ok`（`worker_busy=0`）。
   - 该探针直接验证“共享 OFD 的显式 `LOCK_UN` 释放”与错误分类；子进程用 fork 后暂停代替 exec 前窗口，未测真实 exec 时序，但足以构成稳定最小反例与修复对照。

## 问题与观察

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 观察 | `src/session/lease.rs` `WorkspaceLease::try_acquire` | 审阅代码：两处清理 `let _ = file.unlock();` 同 `Drop` 一样忽略 unlock 返回值；无 unlock 失败注入测试 | 若极少数情况下 `unlock` 自身失败，回退到关闭 fd；若同时存在继承 fd，仍可能延迟到 exec 释放；不会误改错误分类或发布 holder 记录 | 当前无需改代码；如需故障注入，可单独加可控 unlock 失败测试，不能为此放宽断言 | `session_lease` 全套与 `session::lease::tests` |
| 观察 | `src/session/lease.rs` `try_acquire` 成功后 panic/析构路径 | 在 `try_lock` 成功后 `write_owner_record`/写入前发生 panic 且并发 fork，析构仍只依赖关闭 fd | 非正常错误返回路径，本轮未构造 panic+并发 fork 组合；属残差窗口 | 后续若在持锁区新增提前返回或可能 panic 的逻辑，须保持显式 unlock 或 RAII 锁守卫；保留 `member` 断言不放宽 | 默认并行多轮 `session_lease` |
| 观察 | `src/session/transport.rs` `Transport::bind`；`src/session/publish.rs` `create_stage` | 审阅发现另有 `try_lock` 成功后提前返回仅靠 drop 关闭的路径 | 同类继承 fd 窗口在理论上可能造成传输/发布路径瞬时 Busy/失败；不在 A04 可写范围，本次未改未测 | 由对应责任卡/G1 决定是否审计与补测试，不能算作 A04 已验内容 | `session_transport`、`session_publish` 及并发进程测试 |
| 观察 | 平台与文件系统 | 仅 Linux `/tmp` tmpfs + 本机 `/` 路径运行；未编译、未实跑 Windows；未测 macOS、NFS/overlay/受限沙箱 | Windows 的 `LockFileEx` 继承与解锁语义、其他文件系统行为无实机证据，不能外推为通过；A04 的 Linux 结论不被此否定 | 若 G1 范围包含 Windows/macOS 或非本机文件系统，必须另做实机复验并单列结果 | 对应平台真实构建与运行，不能以 Linux 结果替代 |

- 本卡范围无阻断、高、普通等级问题；上述均为观察项/未测项。

## 独立运行命令、计数和环境缺项

所有命令均在隔离副本执行并设 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-A04-review`、`CARGO_BUILD_JOBS=3`，清空 `CUTLINE_INTERNAL_TOKEN CUTLINE_PROJECT_ID CUTLINE_URL CUTLINE_PORT OPENAI_API_KEY CUTLINE_DATA`。本机证据日志保存在临时目录（路径代号 `/tmp/opencode/A04-review-evidence`），未写入仓库。

| 实际命令或步骤 | 退出码 | 通过 / 失败 / 忽略（内部跳过） | 证据 |
|---|---:|---|---|
| `cargo test --locked --test session_lease unsafe_lease_paths_are_rejected_without_touching_existing_files -- --exact --nocapture`（首次构建后精确单跑） | 0 | 1 passed / 0 failed / 0 ignored（7 filtered） | `build-and-exact.log` |
| 精确单用例循环 10 轮，同上命令 | 全 0 | 每轮 1 passed / 0 failed / 0 ignored（7 filtered），共 10/10 轮通过 | `single.tsv`、`single-1..10.log` |
| `cargo test --locked --test session_lease -- --test-threads=1` ×10 轮 | 全 0 | 每轮 7 passed / 0 failed / 1 ignored，共 70 passed，0 failed | `serial.tsv`、`serial-1..10.log` |
| `cargo test --locked --test session_lease`（默认并行，16 线程）×50 轮 | 全 0 | 每轮 7 passed / 0 failed / 1 ignored，共 350 passed，0 failed，0 Busy 误分类 | `parallel.tsv`、`parallel-1..50.log` |
| 与真实子进程竞争测试同跑 10 轮：每轮前台直接运行 `session_lease` 测试二进制 50 次（默认并行），后台循环 10 次依次运行 4 个精确用例（5 进程竞争、SIGKILL 持有者、独占释放、跨进程丢响应重放） | 前台/后台全 0 | 10 轮 ×（前台 50 次 × 7 passed + 后台 10 套 × 4 个 1 passed）；累计前台 500 次运行、后台 400 次精确运行，0 failed | `contend-summary.tsv`、`contend/` |
| `cargo test --locked --no-fail-fast --test session_lease --test session_commit --test session_transport --test session_publish --test recovery_faults`（卡片整组验证） | 0 | **35 passed / 0 failed / 4 ignored**：recovery_faults 6+1 ignored，session_commit 10，session_lease 7+1 ignored，session_publish 9+1 ignored，session_transport 3+1 ignored；4 个 ignored 均为各文件显式 `#[ignore]` 的 `subprocess_helper`，未计为通过 | `full-validation.log` |
| `cargo test --locked --lib session::lease::tests -- --nocapture` | 0 | 3 passed / 0 failed / 0 ignored（49 filtered） | `lib-lease.log` |
| 基线副本 `cargo test --locked --test session_lease`（默认并行）×30 轮（仅复核用临时副本，还原 6 行修复，未改候选） | 9 轮 101，其余 0 | 21 轮 7 passed / 0 failed / 1 ignored；9 轮 6 passed / 1 failed / 1 ignored，失败均为 `tests/session_lease.rs:759` `!error.is_busy()` | `prefix-parallel.tsv`、`prefix-parallel/round-*.log` |
| 外部探针 `cargo run --offline`（链接复核副本 / 链接基线副本各一次） | 均 0 | 上述错误分类、目录 owner、权限拒绝与 5/5 继承 fd 对照结果 | `probe-fixed.log`、`probe-prefix.log` |

### 逐轮矩阵（修复候选）

| 轮次 | 单用例精确（1 线程） | 整组串行（1 线程） | 整组默认并行（16 线程） |
|---:|---|---|---|
| 1 | exit 0，1 passed，66ms | exit 0，7 passed/1 ignored，222ms | exit 0，7 passed/1 ignored，130ms |
| 2 | exit 0，1 passed，67ms | exit 0，7 passed/1 ignored，233ms | exit 0，7 passed/1 ignored，131ms |
| 3 | exit 0，1 passed，62ms | exit 0，7 passed/1 ignored，232ms | exit 0，7 passed/1 ignored，129ms |
| 4 | exit 0，1 passed，62ms | exit 0，7 passed/1 ignored，223ms | exit 0，7 passed/1 ignored，129ms |
| 5 | exit 0，1 passed，65ms | exit 0，7 passed/1 ignored，223ms | exit 0，7 passed/1 ignored，130ms |
| 6 | exit 0，1 passed，70ms | exit 0，7 passed/1 ignored，226ms | exit 0，7 passed/1 ignored，130ms |
| 7 | exit 0，1 passed，67ms | exit 0，7 passed/1 ignored，233ms | exit 0，7 passed/1 ignored，129ms |
| 8 | exit 0，1 passed，65ms | exit 0，7 passed/1 ignored，225ms | exit 0，7 passed/1 ignored，130ms |
| 9 | exit 0，1 passed，66ms | exit 0，7 passed/1 ignored，224ms | exit 0，7 passed/1 ignored，129ms |
| 10 | exit 0，1 passed，67ms | exit 0，7 passed/1 ignored，226ms | exit 0，7 passed/1 ignored，127ms |

默认并行第 11–20 轮每轮均 exit 0、7 passed/1 ignored，耗时依次 128、128、129、129、129、128、127、127、135、128ms；第 21–30 轮依次 129、127、129、126、130、127、131、127、129、129ms；第 31–40 轮依次 127、130、128、129、129、132、129、129、128、127ms；第 41–50 轮依次 132、129、125、128、124、125、124、124、126、127ms。全部 50 轮均 0 failed；除每轮 1 个显式 ignored 的 `subprocess_helper` 外无内部跳过。

竞争同跑逐轮均为 `fg_fail=0`（50 次前台全 0）且 `bg_rc=0`（10 套后台全 0）；运行结束后用进程表检查（排除 shell 自身命令行匹配）未见 `session_lease`/`subprocess_helper` 残留进程。注：脚本中的 `pgrep` 模式曾匹配到自身 shell 命令行（输出 2），已核对为自匹配误报，不是残留 helper。

### 环境缺项与分类

- 已实测：Linux x86_64 `7.4.0-3-cachyos`，Rust/Cargo 1.100.1，16 逻辑 CPU，同用户 `tmpfs` `/tmp` 与 ext 根分区；测试均为本机临时目录，无网络/密钥/外部模型。
- 未实测：**Windows 未编译、未实跑**（`File::try_lock`/`unlock` 在 Windows 的 `LockFileEx`、句柄继承与命名管道场景无证据）；macOS、NFS/overlay/权限沙箱、unlock 失败注入未覆盖；不把 Linux 结果外推为这些平台或文件系统通过。
- 测试中未出现 PermissionDenied；仅独立探针在刻意设置的工作区 `0500` 上得到 `创建租约目录` 的 EACCES，已按操作核实为预期权限拒绝，未归因产品锁。

## 是否允许下游接手及限制

- **允许 G1 接手本卡的 Linux 候选补丁**。建议将本补丁与候选基线一起纳入集成副本，复跑卡片整组验证（`session_lease`、`session_commit`、`session_transport`、`session_publish`、`recovery_faults`）及默认并行多轮 `session_lease`，确认真实占用仍 Busy、拒绝路径仍 io_error、未删断言或关闭并行。
- 明确限制：
  1. 本通过结论仅覆盖 Linux 已测范围；若 G1/G2 验收包含 Windows，须补真实 Windows 编译与运行，当前该平台仍为未测，不得宣称通过；macOS 同理。
  2. 相邻的 `transport.rs`/`publish.rs` 同类“锁成功后早退仅靠 drop”路径属于范围外观察项，需由对应责任卡或 G1 安排审计/补测；不能把 A04 的验证结果直接视为它们已覆盖。
  3. 补丁忽略 `unlock()` 错误与持锁期间 panic+并发 fork 的关闭窗口是已知残差，本轮未发现实际失败，后续改 `try_acquire` 时必须保持显式解锁位于所有清理之后、返回之前，并保留 Busy 不被放宽进拒绝断言。
