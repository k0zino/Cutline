# Lessons

开发过程中踩过的真实问题，记在这里作为后续改代码的硬约束。

## 1. 数据模型与多轨道

- `63677b7` 把多轨做成了“主轨 `clips` + 单条静音 `overlays`（写死叫 V2）”。这种写法在真实剪辑里不可用：B-roll 和画中画经常不止一层，上层视频本身也带声音和变速；主轨一旦做区间删除或调序，没有统一的区间投影映射（`SpanMap`），上层画面、字幕、打点音效就会全部错位。
- 前端 `Timeline.tsx` 早期只给子轨道加了左侧标签列，时间尺（`.ruler`）和主轨（`.track`）没留相同列宽，导致上下轨道的时间轴和播放头在横向上错位。所有轨道行（含刻度尺、主画面、原声波形、字幕、上层画面、配乐音效）必须共用同一套网格列宽。

## 2. 上下文与 Token 成本

- 早期每加一个功能就注册新工具，常驻工具堆到 14 个（`extensions/cutline.ts` + `prompt.md` 超过 24 KB），每次对话固定白烧几千 Token。
- 硬规则：常驻工具只保留 `inspect_project`、`view_frames`、`transcribe_audio`、`apply_edit` 四个；封面、声音检索、合成音效、信号测量、导入、导出全部走 `cutline` 命令行子命令，按需调用。
- 接口传参不要强制用 36 位 UUID，统一支持 `a1`、`c1`、`ov1`、`cap1`、`s1`、`img1`、`v1` 短代号。
- 修改字幕、叠画、音效必须走增量操作（`caption_ops` / `overlay_ops` / `cue_ops`），禁止为了改一条字幕重传整个数组。`--continue` 会话在工程状态指纹未变时不重复发送工程状态。

## 3. 跨版本与系统环境陷阱

- FFmpeg 8/9 已经移除了 `-filter_complex_script`，在 `render.rs` 中直接传 `-filter_complex <graph>`（单次输入控制在 80 路以内，命令行长度远低于 Windows 上限）。
- `remove_range` 早期留着单片段时代的 `position == 0` 校验，导致同一时间线剪第二刀直接报错；多区间删留统一用按源帧映射的批量 `cut_working_ranges`。
- FCPXML 1.10 里写 `<text-style ref="...">` 必须同时输出 `<text-style-def>`，上层画面与附加音轨必须显式标 `lane`，否则达芬奇和 Final Cut 导入会丢样式或塌成单轨。
- macOS 下实现本地目录列表（`/api/fs/list`）时，只读用户当前点开的目录，绝对不要提前 `read_dir` 预扫未点开的子目录——扫到 `~/Desktop`、`~/Documents`、`~/Movies`、`~/Pictures` 会直接触发 macOS TCC 权限弹窗把请求卡死。
- `/assets/app.js` 和 `/assets/app.css` 开启了 `Cache-Control: immutable`，未带哈希文件名时必须在服务端输出的 `index.html`（`no-store`）里拼上内容哈希查询串 `?v=<hash>`，否则重新编译前端后浏览器刷新仍会一直读旧缓存。

## 4. 待清理的技术债

- `src/agent.rs`（约 2100 行）和 `src/project.rs`（约 1850 行）过长，里面还留着兼容旧测试脚本的老工具分支（`view_storyboard`、`look_at_frames`）和全量 JSON 输出分支。后续应删掉旧分支并拆分这两个文件，不要继续往里堆代码。
- 文档只写实际已验证的行为和限制，不造概念词。
