# T05-A · 基线记录 v1

复制 `template.json`，把每条测量填成一条独立记录；`example.json` 仅演示字段与校验，不是实测结果。
校验命令：`cargo test --locked --test baseline_record`。

## 填写约定

- `null` 表示未知或尚未取得；`0` 表示已经测量且结果为零，两者不能互换。缺少宿主用量时，四个 `usage` 数值都填 `null`。
- 身份与对照字段必须填写：`sample_id`、`asset_id`（脱敏标识，不写本机路径或私有文件名）、`instruction`（原样保留对照指令，不截断）、`model`（含版本）、`system`（宿主、系统、硬件、编解码器与 FFmpeg 版本）、`commit`（被测代码提交）。
- `cache_state` 只能填 `cold` 或 `warm`，与本次 `cache_read_tokens` 计量分开记录。
- `first_reviewable_ms` 为从提交指令到首个可审片版本的毫秒数；`encode_count` 为整片视频编码次数，`0` 是合法实测值；`peak_memory_mb` 为峰值内存；`tool_turns`、`tool_calls`、`retries`、`manual_corrections` 保留原始整数次数。
- `usage.input_tokens` 已包含 `usage.cache_read_tokens`（缓存读取是输入的子集），`usage.total_tokens` 应等于输入 + 输出，缓存读取不再加一次。输入 1200（其中缓存读取 800）、输出 100 时总量是 1300，不是 2100。
- `billing.source` 只能填 `host_reported`、`provider_bill`、`provider_dashboard`、`estimated` 或 `unknown`；估算不得冒充实际账单。`billing.amount_usd` 未知填 `null`，实测零费用填 `0`。
- `statistics.sample_count` 保留原始样本数（单条记录为 1）。样本数不足 30 时不得填写 `p95_first_reviewable_ms` 或 `p95_target_met`（保持 `null`），不能据此报告 P95 达标。达标声明必须同时有 P95 数值。
