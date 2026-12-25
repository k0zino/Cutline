# T11-A · 中文口播标注 v1（schema / 空表 / 匿名示例）

本目录固定中文口播标注 v1 的字段、单位、保护规则和空数据清单。
**当前状态：`template_only`，0/30 段，缺少授权真实素材，不能称语料已齐。**
目录内没有任何真实人声、媒体文件、真实姓名、邮箱、私有路径或完整私有转写。

## 文件

| 文件 | 用途 |
| --- | --- |
| `schema.json` | v1 字段契约、枚举、时间区间约定与保护规则 |
| `manifest.json` | 数据清单：`status:"template_only"`、`dataset_count:0`、目标 30 段、留出 10 段、防泄漏规则、问卷预留 |
| `annotations.jsonl` | 空数据表（0 行；T11-B 获得授权素材后逐行写入真实标注） |
| `template.json` | 单条标注的空模板（字段齐全，未知填 `null`） |
| `samples/sample-neg-01.json` | 否定保护示例：“不是/不含”与金额必须保留 |
| `samples/sample-corr-01.json` | 纠错示例：旧段为可删候选，保留“不对”和修正后金额，修正边界需人工确认 |
| `samples/sample-rep-01.json` | 重复强调示例：“真的、真的”整体保护，不可按口吃删除 |
| `samples/sample-demo-01.json` | 演示停顿/录屏依赖示例：演示操作停顿与动作区间不得因静音删除 |
| `questionnaire_schema.json` | T11-B 预留：独立判断与随机顺序配对问卷、统计口径；当前无投票数据 |

## 固定标注项（schema_version = 1）

顶层必需字段：`schema_version`、`id`、`asset_code`、`tag`、`language`、`source_type`、
`split`、`speaker_id_group`、`source_group`、`transcript_version`、`duration_frames`、
`timebase`、`text`、`words`、`protected`、`deletable_ranges`、`cut_windows`、
`visual_dependencies`、`disputes`、`annotator`、`notes`、`confidence`。

- **原文与词级结构**：`text` 为中文原文；`words[]` 使用最小命名（`id`、`text`、`start_frame`、`end_frame`），只读参考 `src/transcribe.rs` 的句级 `id`/`text`/`start_frame`/`end_frame` 与词级 `start_frame`/`end_frame` 字段命名，不耦合源码类型。
- **保护内容**：`protected[]` 记录 `kind`、原文片段 `quote`、`char_range`、`word_ids`、
  `frame_range`、`confidence`、`reason`、`deletion_policy:"forbid"`；覆盖否定、数字、单位、
  修正词、修正后金额、重复强调、结论、演示操作指令等。
- **可删范围**：`deletable_ranges[]` 用 `decision` 区分 `allow` / `conditional_allow` / `forbid`，
  并给出词句、字符与帧区间及理由。候选与保护区间冲突时必须标 `forbid`，不得静默冲突。
- **可接受剪点窗口**：`cut_windows[]` 含起止帧、`fps_num/fps_den`、`unit:"frame"`、
  `interval:"[start,end)"`、`kind`、`boundary`、`between_word_ids`、`related_deletion` 与说明。
- **画面依赖**：`visual_dependencies[]` 用类型化 `type`（`screen_action`、`screen_demo`、
  `action_result`、`action_pause`、`other`）、`action`、`word_ids`、`frame_range`、
  `must_keep_silence` 与理由表达动作前后/录屏演示停顿。
- **争议理由**：`disputes[]` 记录 `category`（`ambiguity`/`low_confidence`/`human_review`/`other`）、
  `reason`、`severity`、`requires_human_review` 与相关词 ID。
- **标注者**：`annotator` 只含匿名代号 `annotator_id`、标注版本 `annotation_version`、
  日期 `annotated_at`、独立判断 `independent_judgment` 与方法，不含真实姓名或邮箱。
- **辅助字段**：`language`、`source_type`、`transcript_version`、`notes`、`confidence`。
  结构允许在 v1 内新增可选字段且不改变既有字段语义；删除或改义必须升级 `schema_version`。

## 单位与区间约定

- 示例统一 25/1 fps；所有帧号为从素材起点 0 起算的整数绝对源帧。
- 时间与字符区间一律左闭右开 `[start, end)`，`start < end`；相邻区间首尾相接不算重叠。
- `char_range` 按 Unicode 字符下标计，可含标点；校验时必须与原文 `text` 的对应子串等于 `quote`。
- 剪点窗口必须落在 `between_word_ids` 两个词之间，且不得与保护区间重叠。

## 保护优先与低置信规则

1. 否定、数字、单位、修正词与修正后金额、重复强调、演示操作指令默认保护，删除即阻止发布。
2. 低置信、歧义、边界不清晰时保留原段并写入 `disputes`，交人工复核。
3. 重复强调不可当口吃或机械重复去重；两次重读与顿挫整体保留。
4. 录屏演示停顿、动作前后画面属于画面依赖；`must_keep_silence:true` 的区间不得被当静音删除。
5. 不得为通过校验编造真实素材、真实听者或投票结果。

## 数据清单与 T11-B 待做

- 目标 30 段真实授权中文素材，覆盖快慢语速、口音、中英混说、口误重录、访谈插话与录屏教学；
  其中留出 10 段不参与调参（提示词、阈值、模型选择均不可用），只用于最终评测。
- 按 `speaker_id_group` 与 `source_group` 分组防泄漏：同一说话人或同源片段/素材只能落入一个 split。
- 当前 `annotations.jsonl` 为空文件，`dataset_count = 0`，`questionnaire_schema.json`
  仅预留字段与统计口径，`recorded_votes = []`。
- T11-B 补齐真实授权素材、30 段标注、留出集、泄漏检查、独立判断问卷（留出 10 段 × 3 名母语听者，
  至少 8 段获 2 人以上愿意继续修改）与随机顺序配对问卷（新版胜率 ≥70%，平局单列）。

## 校验

```sh
cargo test --locked --test speech_annotation -- --nocapture
cargo check --locked --tests
```

测试只读 JSON fixture，校验 schema 字段、区间与 fps、保护/可删冲突、匿名与无私有路径/媒体模式、
manifest 的 `template_only`/0/30/留出 10/防泄漏声明和问卷预留；不代表已有真实语料或投票。
