# A03　独立复核　第 1 轮

- 复核人及被复核候选身份　独立复核 subagent（跨平台测试与 CI 复核）；被复核候选为 A03 第 1 轮作者报告 `docs/evidence/alpha/A03.md` 及其合并到主工作区状态的未提交改动。复核基线 HEAD 为 `58c3086`，隔离复核副本 `/home/k0/Code/.cutline-alpha-work/A03-review` 与主工作区 A03 相关文件逐字节一致：
  - `tests/delivery_reconnect.rs` SHA-256 `3a83c44ee959ed7a555b578a4956ec34a77e0481ec3f3ee5c9d7acbac68f9ba9`
  - `.github/workflows/ci.yml` SHA-256 `ee2a1381c245f81419ddab7d78d50842b27433bc96634f84c738a3388a047594`
  - `docs/evidence/alpha/A03.md` SHA-256 `91c8bce91f5f790c5db2de49998067a48714240adbfe023a8a5b3cb998e819d5`
- 结论　**返工**。测试侧的 A03 改动在 Linux 本机满足原测试意图并通过目标验证；但 CI 新增的 `libx264` 校验命令在 GitHub Actions `shell: bash` 的 `pipefail` 语义下会稳定以退出码 141 失败，导致 core job 在 `cargo check/test` 之前中断。**当前候选不能验收为 CI 已校准**；修复该 YAML 步骤并复验后可重新送审。
- 独立推导的预期、与原卡的差异
  - 从 A03 卡片与 `docs/alpha/VERIFY.md` 独立推导：原失败发生在测试样片创建阶段（328 UTF-8 字节单组件超过 Linux/macOS 单组件 255 字节限制，错误为 `ENAMETOOLONG`/`InvalidFilename`），不是产品收集逻辑失败。修复应保留：普通中文、空格、`#`、`%`、emoji 和长组件的实际文件断言；可创建的长中文单组件仍需 >120 UTF-8 字节并触发目标 120 字节截断；搬目录后重连、字节一致与 URI 百分号编码/解码；另覆盖深层多组件长总路径、以及不创建超限磁盘文件的超长逻辑名编码；支持超长单组件的平台仍执行 328 字节原场景；Linux 上不得用静默跳过替代常驻覆盖。
  - CI 预期：在 Linux/macOS/Windows core job 的 `cargo test` 之前提供 FFmpeg/libx264 和可用 CJK 字体；Linux 安装 `ffmpeg` 与 `fonts-noto-cjk`，macOS/Windows按平台安装 FFmpeg；校验 `libx264` 不得在缺少时让媒体测试静默漂移；准确说明 Unix wrapper 测试在 Windows 因 `#[cfg(unix)]` 不运行，而非把 Windows 写成已覆盖；不得把静态 YAML 解析写成远端 CI 通过。
  - 核对结论：`tests/delivery_reconnect.rs` 的测试意图保留完整，未删减或放宽原断言；新增深层路径与超长逻辑名测试合理，能力分支确实在运行时先尝试创建 328 字节单组件并只接受超长名错误。与原卡差异仅在测试注释把 Windows NTFS 误写成 255 字节限制，以及 CI 校验管道存在上述阻断缺陷；未发现 A03 修改产品源码或锁文件。
- 核对过的变更和未跟踪文件
  - A03 范围差异：`tests/delivery_reconnect.rs`（+358/-2）与 `.github/workflows/ci.yml`（+23/-2）；作者报告 `docs/evidence/alpha/A03.md` 为新增未跟踪文件。未发现新增产品文件或可执行位变化。
  - 逐项核对 `special_characters_long_names_and_moved_roots_encode_uris_unambiguously`：原特殊符号、搬目录、ASCII 目标、`<=120` 文件名、URI `%23/%25/%20` 与解码、Windows/UNC URI 向量断言均保留；长单组件由 328 字节改为 139 字节（`"很长的中文片段名称".repeat(5) + ".mov"`，9 字符/27 字节 ×5 + 4 = 139）并新增磁盘文件名与长度断言，仍 >120 且实际触发截断。
  - 新增 `deep_multi_component_long_path_collects_moves_and_reconnects`（源路径 6 层、搬移根 5 层加中文/空格/`#`/`%`/emoji，路径均 >260 字节、单组件 <=255 字节）；新增 `overlong_logical_names_encode_and_truncate_without_creating_overlong_files`（磁盘短名，逻辑名分别为 328 字节与 424 字节，保留原逻辑名、ASCII 目标唯一且 <=120、搬目录/URI/JSON 不泄漏临时根）；新增 `overlong_single_component_original_scenario_runs_when_filesystem_supports_it`（328 字节单组件能力探测，Linux 返回 os error 36 时打印能力说明并退出，支持平台继续完整收集/搬移/重连断言）。
  - 未跟踪/基线文件核对：`tests/host_integrations.rs` 与 `tests/project_task_mcp.rs` 属于基线 T22-A 遗留未跟踪文件，A03 未改动；`docs/alpha/*`、`integrations/*`、`packaging/*` 等为基线未跟踪内容，不在 A03 写入范围。主工作区本次只新增本复核报告，未修改任何产品、测试或验收基准。
- 作者未提供的反例、原始输入、实际输出、复现率
  - **反例（CI 阻断，作者未覆盖）**：原输入为 `.github/workflows/ci.yml` 新步骤中的 `ffmpeg -hide_banner -encoders | grep -q libx264`。在模拟 GitHub Actions `shell: bash` 的实际语义下执行 `bash --noprofile --norc -eo pipefail -c 'ffmpeg -hide_banner -encoders | grep -q libx264'`，实际退出码为 **141**（20/20 次复现；第二次 5/5 次仍为 141）。本机 `ffmpeg -hide_banner -encoders` stdout 为 13,599 字节，`libx264` 在第 52 行；`grep -q` 匹配后提前关闭管道，ffmpeg 后续写入触发 SIGPIPE，而 `shell: bash` 默认 `-eo pipefail` 将 141 传出。作为对照：去掉 `pipefail` 时同命令 5/5 退出 0；将 `grep -q` 改为完整读取的 `grep libx264` 时 5/5 退出 0；先捕获输出再 `grep -q` 时退出 0。该反例说明当前 CI 会在任何平台的 `cargo test` 之前直接失败；这是本地按 Actions bash 语义的实测，不是远端 CI 已触发的结果。
  - **独立边界用例（作者未写，非失败反例）**：在隔离副本新增仅复核用临时测试 `tests/a03_review_probe.rs`（未写入主工作区、不属于候选补丁）：
    1. 真实磁盘单组件恰好 **255 字节**（`"长".repeat(82) + "ab #%" + ".mov"` = 246+5+4 = 255 字节），验证创建、源字节保持、ASCII 目标 <=120、搬移含中文/空格/`#`/`%`/emoji 根目录、重连 `Matched`、URI 编码与解码全部一致；
    2. 磁盘短名配 **404 字节纯 ASCII 逻辑名** `"a".repeat(400) + ".mov"`，验证目标 ASCII 文件名恰好落在 **120 字节**上限、重连匹配。
    实际输出：`2 passed; 0 failed; 0 ignored`，退出码 0，说明产品编码/截断/重连在更靠近 NAME_MAX 与 120 字节上限处未发现问题。
  - **能力分支可见性核对**：`overlong_single_component_original_scenario_runs_when_filesystem_supports_it` 用 `--nocapture` 运行时退出 0（1 passed），输出 `CAPABILITY A03: filesystem rejected the 328-byte single component (File name too long (os error 36))...`；不加 `--nocapture` 时默认测试输出只有 `1 passed`，提示行被 Rust 测试框架捕获。该用例在 Linux 上不计入 ignored，实际只验证“创建失败为超长错误”分支；产品覆盖由另外两个常驻测试承担。
  - 作者报告中的“修复前 `fs::write` panic os error 36 / 328 字节”与代码当前注释和测试能力分支一致；本复核未重新构造修复前旧测试，但独立核对了 328 字节计算（9 字符 × 3 字节 = 27，×12 = 324，+`.mov` = 328）及能力探测实测错误码 36。无新增产品路径缺陷反例。
- 独立运行命令、计数和环境缺项
  - 环境：Linux 7.4.0-3-cachyos x86_64；`cargo 1.100.1` / `rustc 1.100.1`；Node `v26.15.0` / npm `12.2.3`；`ffmpeg n9.1`（含 `libx264`）/ `ffprobe n9.1`；`fc-match "Noto Sans CJK SC"` → `/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc`；`/tmp` 16G tmpfs 可用约 13G，`/` 可用约 283G。所有构建使用 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-A03-review`、`CARGO_BUILD_JOBS=3`，未使用 `/tmp` 作为构建输出；本机无缺依赖。
  - 目标测试（卡片验证集）：`CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-A03-review CARGO_BUILD_JOBS=3 cargo test --locked --no-fail-fast --test delivery_reconnect --test delivery_publish --test project_task_mcp --test host_integrations` — 退出码 **0**；`delivery_reconnect` **15 passed / 0 failed / 0 ignored**，`delivery_publish` **18 passed / 0 failed / 1 ignored**（manual 样例 `writes_package_sample_for_external_verification`），`host_integrations` **4 passed / 0 failed / 0 ignored**，`project_task_mcp` **1 passed / 0 failed / 0 ignored**；合计 **38 passed / 0 failed / 1 ignored / 0 内部跳过**。注意 `delivery_reconnect` 的 15 个通过中 1 个是上述能力拒绝分支，Linux 上未执行 328 字节产品场景。
  - 单用例能力分支：`... cargo test --locked --test delivery_reconnect overlong_single_component_original_scenario_runs_when_filesystem_supports_it -- --exact --nocapture` — 退出码 0，1 passed / 0 failed / 0 ignored，14 filtered；打印能力说明。去掉 `--nocapture` 同命令退出码 0，标准输出仅 1 passed。
  - 独立边界探针：`... cargo test --locked --no-fail-fast --test a03_review_probe -- --nocapture` — 退出码 0，**2 passed / 0 failed / 0 ignored**（仅隔离副本新增文件）。
  - 静态检查：`... cargo check --locked --tests` — 退出码 0；`python3` + PyYAML 解析 `.github/workflows/ci.yml` — 退出码 0，core 共 9 步，`Install FFmpeg, libx264 and CJK font dependencies` 在第 6 步、`Check and test Rust core` 在第 7 步（安装早于 `cargo check/test`）；`git diff --check -- tests/delivery_reconnect.rs .github/workflows/ci.yml` — 退出码 0。以上 YAML 仅本地静态解析，**不代表远端 CI 通过**。
  - CI 阻断反例复现：`bash --noprofile --norc -eo pipefail -c 'ffmpeg -hide_banner -encoders | grep -q libx264'` — 退出码 141（20/20，随后再复测 5/5）；对照 `grep libx264`（不加 `-q`）退出码 0（5/5）；不加 `pipefail` 的 `grep -q` 退出码 0（5/5）；捕获输出后再 `grep -q` 退出码 0。
  - 未独立复跑/环境缺项：未跑全量 `cargo test --locked`、未跑 `mcp_stdio`/`handoff_media`/`handoff_project`（不属于本卡必需验证集，作者相关计数未由我独立复验）；未在 macOS、Windows 实机运行；未触发远端 GitHub Actions；macOS/Windows runner 内置 CJK 字体是否存在未验证（CI 步骤只在 Linux 安装 `fonts-noto-cjk`，macOS/Windows 依赖系统字体；缺失时 `project_task_mcp` 应显式失败而非静默跳过）；Windows 上 `host_integrations` 只编译 3 个非 `#[cfg(unix)]` 测试、`mcp_stdio` 应有 21 个测试、POSIX wrapper 运行测试不编译，这些计数仅为静态推导未实跑；真实 NLE 重开不在本卡验证范围。
- 是否允许下游接手，以及明确限制
  - **当前不允许按 A03 验收交接给下游 G1**（或只能把 Linux 测试证据作为未验收输入，不得把 A03 标记为通过）。A03 仍需原作者修复 `.github/workflows/ci.yml` 中的 `grep -q` 管道（并建议顺手修正 Windows NTFS/路径单位注释和 CI Windows wrapper 说明的歧义），然后重跑本地 CI 命令语义校验、目标测试与静态 YAML 解析，再由授权流程触发远端三平台 CI。
  - 修复后的复验最低集合：在 `bash --noprofile --norc -eo pipefail` 下运行实际的 `ffmpeg ... | grep ...` 步骤并确认退出 0；`python3` 解析 YAML 并核对步骤顺序；`cargo test --locked --no-fail-fast --test delivery_reconnect --test delivery_publish --test project_task_mcp --test host_integrations`；远端 Ubuntu/macOS/Windows CI 触发后记录各平台通过/失败/忽略数、CJK 字体与 `libx264` 日志，尤其核对 Windows `host_integrations` 3 个与 `mcp_stdio` 21 个的计数。不能把静态 YAML 解析或本机 Linux 通过扩写成远端 CI 或其他平台通过；`delivery_reconnect` 在 Linux 上对 328 字节原始场景只验证了创建拒绝分支，macOS/Windows 长路径、字体与 wrapper 行为仍属未测。

| 影响等级 | 文件及符号 | 复现步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 阻断 | `.github/workflows/ci.yml` 第 57 行，core job `Install FFmpeg, libx264 and CJK font dependencies` 步骤中的 `ffmpeg -hide_banner -encoders \| grep -q libx264` | `bash --noprofile --norc -eo pipefail -c 'ffmpeg -hide_banner -encoders \| grep -q libx264'`，实际退出 141（本机 20/20 复现） | GitHub Actions 对 `shell: bash` 启用 `-eo pipefail`；`grep -q` 匹配后关闭管道使 ffmpeg 收到 SIGPIPE，安装步骤在 `cargo check/test` 前失败，Linux/macOS/Windows core job 都会被阻断，CI 校准实际未完成 | 避免提前关闭管道：改为完整读取的 `ffmpeg -hide_banner -encoders \| grep libx264`（已验证退出 0 5/5），或先捕获输出到变量/临时文件再 `grep -q`，保留缺失 `libx264` 时失败；随后触发真实远端 CI 记录结果 | 本机 pipefail 复现命令退出 0；YAML 静态解析；目标四组测试；授权触发后的 Ubuntu/macOS/Windows CI 日志与计数 |
| 观察 | `tests/delivery_reconnect.rs` 第 664–669、848–850 行注释（`special_characters...`、`deep_multi_component...`） | 阅读注释与实际平台限制对照：328 UTF-8 字节中文名在 NTFS 约 110 个 UTF-16 单位，未超过 NTFS 255 UTF-16 单位限制；Windows 传统路径上限 260 为 UTF-16 单位而非字节 | 注释事实错误，可能误导后续平台工作与验收判断；代码能力分支本身会按实际创建结果处理，不影响本机测试结果 | 修正注释，分别写清 Linux/macOS APFS 255 UTF-8 字节、NTFS 255 UTF-16 单位、Windows 260 字符传统上限，并说明 `OsStr::len()` 为字节长度；仅改注释，无需改断言 | `cargo check --locked --tests` 或目标测试复跑确认无编译影响 |
| 观察 | `.github/workflows/ci.yml` 第 46、59–62 行注释与步骤名；`tests/host_integrations.rs`、`tests/mcp_stdio.rs` 的 `#[cfg(unix)]` 分支 | 静态核对 Windows 平台：`host_integrations` 仍有 3 个非 Unix 测试，`mcp_stdio` 有 21 个非 Unix 测试；仅 wrapper 运行测试被排除；macOS/Windows 未安装或预检 CJK 字体 | CI 注释容易被读成 Windows 上这些文件只跑静态断言；“CJK font dependencies”步骤只在 Linux 安装字体，macOS/Windows 字体可用性未证明，若 runner 缺字体 `project_task_mcp` 会硬失败而非静默通过 | 澄清注释为“仅这两个 Unix wrapper 运行测试不编译运行，其余测试照常”；在远端 CI 实际日志中确认 macOS/Windows 字体与测试计数，必要时增加平台字体预检 | 授权触发远端 CI 后查看三平台步骤日志、`host_integrations`/`mcp_stdio` 实际计数及 `project_task_mcp` 结果 |
| 观察 | `tests/delivery_reconnect.rs::overlong_single_component_original_scenario_runs_when_filesystem_supports_it` | `cargo test --locked --test delivery_reconnect overlong_single_component_original_scenario_runs_when_filesystem_supports_it -- --exact`（默认捕获）与加 `--nocapture` 对比 | Linux 上该用例 counted as passed/0 ignored，但实际只验证 328 字节创建被拒，未执行产品路径逻辑；默认输出看不到 `CAPABILITY` 提示，单看计数可能误以为原场景已运行 | 无需改产品代码；在报告/交接中持续明确该计数含义并保留两个常驻产品覆盖用例；可考虑让能力提示在默认输出更醒目或单列能力验证说明 | 目标测试输出与交接记录复核；确认能力说明与 `15 passed` 的真实含义一致 |

---

# A03　独立复核　第 2 轮

- 复核人及被复核候选身份　同一独立复核 subagent；被复核候选为 A03 第 2 轮返工（`docs/evidence/alpha/A03.md` 末尾“第 2 轮返工”）。复核副本 `/home/k0/Code/.cutline-alpha-work/A03-review` 与主工作区 A03 文件逐字节一致，SHA-256 均与作者报告一致：
  - `tests/delivery_reconnect.rs` `d1bc74ba839f07572747f0f1b1c2ae235234d7fad5055db147f6f890876c4230`
  - `.github/workflows/ci.yml` `921190a3a5ca6a5021031894c9a8a8f692f0a8c53f6c045ca4c9500393efc403`
  - `docs/evidence/alpha/A03.md` `979e89f2468994c45ab74ae8dce636100a5f9908c08ad0bcbbf961fb3639ee90`
  - 第 1 轮报告保留在本文件上半部分；本轮只读复核，未修改任何产品、测试或验收基准，主工作区仅追加本报告。
- 结论　**通过**（Linux 本机与 CI 配置静态/命令语义复验通过；macOS、Windows 实机与远端 GitHub Actions 仍未触发/未测，限制见下）。
- 独立推导的预期、与原卡的差异
  - CI 校验步骤必须在 GitHub Actions `shell: bash` 的 `-eo pipefail` 语义下：有 FFmpeg 且含 `libx264` 时成功；缺 `libx264` 时非零失败；FFmpeg 缺失或自身失败时也非零失败，不能误通过。返工改为先完整捕获 `encoders=$(ffmpeg -hide_banner -encoders)`，再用 `grep libx264 <<<"$encoders" >/dev/null`，消除了 `ffmpeg | grep -q` 的提前关管道 SIGPIPE 问题；步骤名改为 `Install FFmpeg/libx264 and Linux CJK fonts`，安装仍在 `cargo check/test` 之前。
  - 注释应准确区分：Linux ext4 / macOS APFS 单组件 255 UTF-8 字节；Windows NTFS 单组件 255 UTF-16 code units（328 UTF-8 字节中文名约 112 UTF-16 单位，可能可创建）；`OsStr::len()`/`str::len()` 为编码字节数而非 UTF-16 单位；Windows 上只有两个运行 POSIX wrapper 的 `#[cfg(unix)]` 测试不编译，`host_integrations` 其余 3 个与 `mcp_stdio` 其余 21 个仍运行；macOS/Windows 字体依赖系统字体且本步骤不断言 runner 一定存在，缺失时 `project_task_mcp` 显式失败；能力分支在 Linux 只验证超长创建拒绝，默认 libtest 捕获 stderr。
  - 核对结果：以上均已在当前文件中修正，测试断言逻辑和计数未改；未发现新的阻断、高风险或普通缺陷；与原卡差异仅为第 1 轮已报告的未测平台限制，本轮无新增契约偏离。
- 核对过的变更和未跟踪文件
  - 第 2 轮相对第 1 轮的差异仅涉及 `.github/workflows/ci.yml`（CI 编码器校验从 `grep -q` 管道改为捕获输出 + here-string `grep`，并澄清 CJK/Windows wrapper 注释）与 `tests/delivery_reconnect.rs`（修正 Windows NTFS/APFS/Linux 计长、`OsStr::len()`、能力分支默认捕获注释；无断言或产品代码变更）。`docs/evidence/alpha/A03.md` 追加第 2 轮记录。
  - 未发现新增产品文件、可执行位变化、锁文件或其他工作流修改；`git diff --check -- tests/delivery_reconnect.rs .github/workflows/ci.yml` 退出码 0。
  - 隔离副本保留第 1 轮独立复核用临时测试 `tests/a03_review_probe.rs`（非候选内容）；本轮在新目标目录复跑仍为 2 passed，未写入主工作区。
- 作者未提供的反例、原始输入、实际输出、复现率
  - 复核用实际 YAML 步骤尾段（Python 解析 `.github/workflows/ci.yml` 的安装步骤，取 `fi` 后实际执行行 `encoders=$(ffmpeg -hide_banner -encoders)` 与 `grep libx264 <<<"$encoders" >/dev/null`）在 `bash --noprofile --norc -eo pipefail` 下正向运行 **20/20 通过**（`real: pass=20 fail=0`）。
  - 缺 `libx264` 反例：PATH 前置仅输出 `Encoders:` 与 `V..... mpeg4` 的假 `ffmpeg`，运行同一实际 YAML 尾段 **20/20 按预期失败**（`failed_as_expected=20 unexpectedly_passed=0`，单次退出码 1）。补充边界：FFmpeg 不存在时退出 127，假 FFmpeg 自身退出 2 时步骤退出 2，均不会误通过。
  - 第 1 轮旧反例对照：`bash --noprofile --norc -eo pipefail -c 'ffmpeg -hide_banner -encoders | grep -q libx264'` 仍退出 141（3/3），确认修复针对的是真实 SIGPIPE 路径。
  - 独立边界探针复跑（隔离副本）：`cargo test --locked --no-fail-fast --test a03_review_probe -- --nocapture` 退出 0，2 passed / 0 failed / 0 ignored（255 字节单组件与 404 字节 ASCII 逻辑名落到 120 字节目标）。
- 独立运行命令、计数和环境缺项（第 2 轮）
  - 环境同第 1 轮：Linux 7.4.0-3-cachyos x86_64；`cargo/rustc 1.100.1`；`ffmpeg/ffprobe n9.1`（含 `libx264`）；`fc-match "Noto Sans CJK SC"` 可用；构建 `CARGO_TARGET_DIR=/home/k0/Code/.cutline-alpha-targets/target-A03-review-rework`、`CARGO_BUILD_JOBS=3`。本机无缺依赖。
  - `cargo test --locked --no-fail-fast --test delivery_reconnect --test delivery_publish --test project_task_mcp --test host_integrations` — 退出码 **0**；`delivery_publish` 18 passed / 0 failed / 1 ignored（manual 样例），`delivery_reconnect` 15 passed / 0 failed / 0 ignored，`host_integrations` 4 passed / 0 failed / 0 ignored，`project_task_mcp` 1 passed / 0 failed / 0 ignored；合计 **38 passed / 0 failed / 1 ignored / 0 内部跳过**。`delivery_reconnect` 的 15 个通过仍包含 1 个 Linux 328 字节创建拒绝能力分支，产品覆盖由其余常驻测试承担。
  - Python PyYAML 解析退出码 0；core 共 9 步，安装步骤索引 5、`Check and test Rust core` 索引 6（安装早于测试）；实际执行行断言无 `grep -q` 且包含捕获与 here-string grep；`git diff --check` 退出码 0。仅为本地静态 YAML 与命令语义复验，**不代表远端 CI 已通过**。
  - 探针复跑退出码 0，2 passed / 0 failed / 0 ignored。
  - 环境缺项/未测：未触发远端 GitHub Actions；未在 macOS/Windows 实机运行；`apt-get`/`brew`/`choco` 安装分支未在本机实际执行；macOS/Windows runner 内置 CJK 字体、Windows 长路径与 328 字节组件行为、Windows `host_integrations` 3 个 / `mcp_stdio` 21 个测试计数均未实跑；未重跑全量 `cargo test`、`mcp_stdio`、`handoff_media`/`handoff_project`；真实 NLE 重开不在本卡范围。作者报告第 1 轮相关回归计数未由本轮重新执行。
- 剩余问题（按严重程度）与下游接手限制

| 影响等级 | 文件及符号 | 复现/核对步骤 | 影响 | 最小修复或证据要求 | 复验集合 |
|---|---|---|---|---|---|
| 观察（未测，不是缺陷） | macOS/Windows 平台与远端 CI；`.github/workflows/ci.yml` 的 `brew install ffmpeg`、`choco install ffmpeg` 及系统 CJK 字体依赖 | 本机无法执行 macOS/Windows runner；仅静态核对 YAML，未触发远端 CI | 无法证明 macOS APFS 长组件/深层路径、Windows NTFS UTF-16 长组件与长路径、系统 CJK 字体、`host_integrations`/`mcp_stdio` 平台计数及安装步骤远端实际成功 | 按授权流程触发 Ubuntu/macOS/Windows CI，核对日志中 `libx264`、字体、`host_integrations`（Unix 4 / Windows 3）、`mcp_stdio`（Unix 22 / Windows 21）与 `project_task_mcp` 结果；不得把静态 YAML 或 Linux 通过写成远端通过 | 远端三平台 CI 全程日志与计数 |
| 观察（计数语义） | `tests/delivery_reconnect.rs::overlong_single_component_original_scenario_runs_when_filesystem_supports_it` | 默认 `cargo test` 与 `--nocapture` 对照；Linux 上仅验证 328 字节创建被拒，提示默认被 libtest 捕获 | Linux 上 `15 passed` 中该用例不代表产品逻辑执行，易被误读为原场景产品覆盖；作者报告与注释已明确，常驻两测试覆盖产品路径 | 无需改产品或断言；交接中继续明确该计数含义并在支持平台确认完整分支实跑 | 目标测试输出与下游交接记录复核 |

- 是否允许下游接手，以及明确限制　**允许下游 G1 在本限制下接手 A03 的 Linux 测试与 CI 配置交付**：第 1 轮阻断已修复且 20/20 正向、20/20 缺 `libx264` 反向及目标四组回归通过；A03 可视为 Linux 范围通过并可合并交接。明确限制：不得声明 macOS、Windows 或远端 CI 通过；POSIX wrapper 运行测试在 Windows 不编译，Windows wrapper/宿主适配不在本卡范围；Windows 测试计数与系统字体仅静态推导；A03 报告中的第 1 轮媒体/包装回归未由本轮独立复跑；后续仍须由授权流程触发远端三平台 CI 并记录真实日志与计数，任何平台失败按实际证据重新返工。
