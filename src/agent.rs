use std::{collections::HashSet, env, fmt::Write as _, path::PathBuf, time::Duration};

use anyhow::Context;
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    audio::{self, catalog},
    cover::{self, Artwork, Design, Generation, Ratio},
    media::{self, Engines},
    project::{
        self, Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Edit, FrameSpan,
        MAX_ASSETS, MAX_CAPTIONS, Operation, OverlayMode, OverlaySource, Project, Revision,
        Selection, Status, ToolStep, Turn, TurnUsage,
    },
    render as video_render,
    store::Workspace,
    time::Rate,
    transcribe::{self, Transcript},
};

pub const MAX_VIDEO_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const INSTRUCTIONS: &str = "\
You are the video editing agent in Cutline. Reply concisely in the user's language.
Core workflow & token discipline:
- Use short aliases (`a1`, `c1`, `ov1`, `cap1`, `s1`, `img1`, `v1`, `current`) everywhere instead of copying UUIDs.
- For speech/talking-head edits, call `transcribe_audio` (compact line format) and prefer `keep_segments`, `cut_segments`, `trim_silences`, `remove_ranges`, and `auto_captions` inside `apply_edit` so deterministic engine code computes frame numbers and subtitles cleanly.
- For visual pacing or reframing (`16:9`/`9:16`/`1:1`/`3:4`), scan with `view_frames` (default contact-sheet grid) and check specific cut frames via `frames: [...]` only when needed.
- Multi-track: `clips` is Track 1 (primary magnetic spine); `overlays` / `overlay_ops` place unlimited upper video/graphic tracks (`track: 1, 2, 3...`, with optional `speed`, `scale`, `focus_x/y`, and `gain_db` >= -90 to enable upper-track audio). Cutting Track 1 automatically ripples existing upper tracks, captions, and synced SFX.
- Prefer incremental `caption_ops`, `overlay_ops`, and `cue_ops` (`add`/`patch`/`remove`) over rewriting unchanged items. Set `proof: \"none\"` on pure text/typo patches when visual re-inspection is unnecessary.
- Only report an edit complete after `apply_edit` succeeds.";

const MAX_ROUNDS: usize = 24;
const MAX_CALLS: usize = 48;

#[derive(Clone)]
pub struct Provider {
    client: Client,
    endpoint: Url,
    key: Option<String>,
    pub model: String,
    pub image_model: String,
}

impl Provider {
    pub fn from_env() -> anyhow::Result<Self> {
        let address = env::var("CUTLINE_RESPONSES_URL").ok().filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "https://api.openai.com/v1/responses".into());
        let endpoint = Url::parse(&address).map_err(|_| anyhow::anyhow!("CUTLINE_RESPONSES_URL 无效"))?;
        let local = endpoint.host_str().is_some_and(|host| matches!(host, "127.0.0.1" | "[::1]" | "localhost"));
        anyhow::ensure!(
            (endpoint.scheme() == "https" || (endpoint.scheme() == "http" && local))
                && endpoint.host().is_some() && endpoint.username().is_empty()
                && endpoint.password().is_none() && endpoint.fragment().is_none(),
            "模型地址必须为 HTTPS 或本机 HTTP，且不能在 URL 中携带用户名或密码"
        );
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()?;
        let model = env::var("CUTLINE_MODEL").ok().filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| "gpt-5.4-mini".into());
        let key = env::var("OPENAI_API_KEY").ok().filter(|key| !key.trim().is_empty());
        let image_model = env::var("CUTLINE_IMAGE_MODEL").ok().filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| "gpt-image-2.5-flare".into());
        Ok(Self { client, endpoint, key, model, image_model })
    }

    pub fn ready(&self) -> bool {
        self.key.is_some()
    }

    pub fn origin(&self) -> String {
        self.endpoint.origin().ascii_serialization()
    }

    pub fn configure(&mut self, model: &str, image_model: Option<&str>, key: &str) -> anyhow::Result<()> {
        let model = model.trim();
        let key = key.trim();
        let image_model = image_model.unwrap_or(&self.image_model).trim().to_owned();
        for name in [model, &image_model] {
            anyhow::ensure!((1..=128).contains(&name.len()) && name.bytes().all(|c| c.is_ascii_graphic()), "请填写有效的模型 ID");
        }
        if !key.is_empty() {
            anyhow::ensure!(key.len() <= 4096 && key.bytes().all(|c| c.is_ascii_graphic()), "密钥格式无效");
            self.key = Some(key.to_owned());
        }
        anyhow::ensure!(self.ready(), "请填写 API 密钥");
        self.model = model.to_owned();
        self.image_model = image_model;
        Ok(())
    }

    pub async fn generate_background(&self, workspace: &Workspace, body: Generation) -> anyhow::Result<Artwork> {
        let key = self.key.as_deref().context("请先在模型设置里填写 API 密钥")?;
        cover::check_capacity(&workspace.snapshot().await)?;
        let prompt = body.prompt.trim();
        anyhow::ensure!((1..=1500).contains(&prompt.chars().count()), "请用 1–1500 字描述底图");
        let size = match body.ratio {
            Ratio::Wide => "1536x1024",
            Ratio::Portrait | Ratio::Tall => "1024x1536",
            Ratio::Square => "1024x1024",
        };
        let relative = if self.endpoint.path().ends_with('/') { "../images/generations" } else { "images/generations" };
        let url = self.endpoint.join(relative)?;
        let mut response = self.client.post(url).bearer_auth(key)
            .timeout(Duration::from_secs(240))
            .json(&json!({"model": self.image_model, "size": size, "n": 1,
                "prompt": format!("Video cover background only, full bleed. No text, titles, labels, logos or watermark. Allow room for later cropping. {prompt}")}))
            .send().await.map_err(|_| anyhow::anyhow!("无法连接生图服务，或生成超时"))?;
        anyhow::ensure!(response.status().is_success(), "生图服务返回 HTTP {}，请检查模型、额度和 Images API 支持", response.status().as_u16());
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| anyhow::anyhow!("接收图片时连接中断"))? {
            anyhow::ensure!(bytes.len() + chunk.len() <= 23 * 1024 * 1024, "生图结果过大");
            bytes.extend_from_slice(&chunk);
        }
        let result: Value = serde_json::from_slice(&bytes).context("无法读取生图结果")?;
        let data = result["data"][0]["b64_json"].as_str().context("生图接口没有返回 base64 图片")?;
        let image = STANDARD.decode(data).context("生图接口返回了无效图片")?;
        let name = prompt.chars().filter(|c| !c.is_control()).take(60).collect();
        cover::add_artwork(workspace, image, name, Some(self.image_model.clone())).await
    }

    pub async fn transcribe_audio_bytes(
        &self,
        bytes: &[u8],
        filename: &str,
        language: Option<&str>,
    ) -> anyhow::Result<Value> {
        let key = self.key.as_deref().context("请先在模型设置里填写 API 密钥")?;
        let model = env::var("CUTLINE_ASR_MODEL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "whisper-1".into());
        let relative = if self.endpoint.path().ends_with('/') { "../audio/transcriptions" } else { "audio/transcriptions" };
        let url = self.endpoint.join(relative)?;

        let boundary = format!("----cutline-asr-{}", Uuid::new_v4().simple());
        let mut body = Vec::with_capacity(bytes.len() + 1024);
        let push_field = |buf: &mut Vec<u8>, name: &str, value: &str| {
            buf.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
        };
        push_field(&mut body, "model", &model);
        push_field(&mut body, "response_format", "verbose_json");
        push_field(&mut body, "timestamp_granularities[]", "segment");
        push_field(&mut body, "timestamp_granularities[]", "word");
        if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
            push_field(&mut body, "language", lang);
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: audio/flac\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let response = self
            .client
            .post(url)
            .bearer_auth(key)
            .timeout(Duration::from_secs(240))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("无法连接云端语音转写服务，或转写超时"))?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let detail = response.text().await.unwrap_or_default();
            let snippet: String = detail.chars().take(200).collect();
            anyhow::bail!("云端转写返回 HTTP {status}：{snippet}");
        }
        let parsed: Value = response.json().await.context("无法解析云端转写结果")?;
        Ok(parsed)
    }

    async fn round(
        &self,
        input: &[Value],
        tools: &[Value],
        workspace: &Workspace,
        turn_id: Uuid,
    ) -> anyhow::Result<Vec<Value>> {
        let key = self.key.as_deref().context("未配置 OPENAI_API_KEY")?;
        let mut response = self.client.post(self.endpoint.clone()).bearer_auth(key)
            .header("Accept", "text/event-stream")
            .json(&json!({
                "model": self.model,
                "instructions": INSTRUCTIONS,
                "input": input,
                "tools": tools,
                "stream": true,
                "store": false,
                "parallel_tool_calls": true,
                "max_output_tokens": 8192,
                "include": ["reasoning.encrypted_content"]
            }))
            .send().await.map_err(|_| anyhow::anyhow!("无法连接模型服务，或连接已超时"))?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let detail = response.text().await.ok().and_then(|body| {
                serde_json::from_str::<Value>(&body).ok()
                    .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                    .or_else(|| (!body.trim().is_empty()).then(|| body.chars().take(200).collect()))
            });
            let suffix = detail.map(|msg| format!("：{msg}")).unwrap_or_default();
            match status {
                401 | 403 => anyhow::bail!("模型服务拒绝了认证或当前模型的访问，请检查配置{suffix}"),
                429 => anyhow::bail!("模型服务限流或额度不足{suffix}"),
                status => anyhow::bail!("模型服务返回 HTTP {status}，请检查 Responses 接口和模型能力{suffix}"),
            }
        }
        anyhow::ensure!(
            response.headers().get("content-type").and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("text/event-stream")),
            "模型服务没有返回 Responses 事件流"
        );
        let mut pending = Vec::new();
        let mut data = Vec::new();
        let mut first_text = true;
        let mut bytes = 0;
        while let Some(chunk) = response.chunk().await.map_err(|_| anyhow::anyhow!("模型事件流连接中断"))? {
            bytes += chunk.len();
            anyhow::ensure!(bytes <= 4 * 1024 * 1024, "模型事件流超过大小限制");
            pending.extend_from_slice(&chunk);
            let mut used = 0;
            for line in pending.split_inclusive(|byte| *byte == b'\n') {
                let Some(line_without_feed) = line.strip_suffix(b"\n") else { break };
                used += line.len();
                let line = line_without_feed.strip_suffix(b"\r").unwrap_or(line_without_feed);
                if let Some(value) = line.strip_prefix(b"data:") {
                    if !data.is_empty() {
                        data.push(b'\n');
                    }
                    data.extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
                }
                if !line.is_empty() || data.is_empty() {
                    continue;
                }
                let raw = std::mem::take(&mut data);
                if raw == b"[DONE]" {
                    continue;
                }
                let event: Value = serde_json::from_slice(&raw).map_err(|_| anyhow::anyhow!("模型返回了无法解析的事件"))?;
                match event["type"].as_str() {
                    Some("response.output_text.delta" | "response.refusal.delta") => {
                        if let Some(delta) = event["delta"].as_str().filter(|delta| !delta.is_empty()) {
                            workspace.append_reply(turn_id, delta, first_text).await;
                            first_text = false;
                        }
                    }
                    Some("response.completed") => {
                        if let Some(u) = extract_responses_usage(&event["response"]["usage"]) {
                            workspace.add_usage(turn_id, u).await;
                        }
                        let output = event["response"]["output"].as_array().context("模型没有返回完整结果")?;
                        if first_text {
                            let text = output.iter().filter(|item| item["type"] == "message")
                                .flat_map(|item| item["content"].as_array().into_iter().flatten())
                                .filter_map(|item| item["text"].as_str().or_else(|| item["refusal"].as_str()))
                                .collect::<Vec<_>>().join("\n");
                            if !text.is_empty() {
                                workspace.append_reply(turn_id, &text, true).await;
                            }
                        }
                        return Ok(output.clone());
                    }
                    Some("response.incomplete") => anyhow::bail!("模型没有生成完整结果，本次未执行不完整的工具调用"),
                    Some("response.failed" | "error") => {
                        let detail = event["response"]["error"]["message"].as_str()
                            .or_else(|| event["error"]["message"].as_str())
                            .map(|msg| format!("：{msg}"))
                            .unwrap_or_default();
                        anyhow::bail!("模型生成失败{detail}");
                    }
                    _ => (),
                }
            }
            pending.drain(..used);
        }
        anyhow::bail!("模型事件流在完成前中断")
    }
}

fn extract_responses_usage(usage: &Value) -> Option<TurnUsage> {
    if !usage.is_object() {
        return None;
    }
    let input = usage["input_tokens"].as_u64().unwrap_or(0);
    let output = usage["output_tokens"].as_u64().unwrap_or(0);
    let cache_read = usage["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0);
    let total = usage["total_tokens"].as_u64().unwrap_or(input + output);
    let u = TurnUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: 0,
        total_tokens: total,
        cost_usd: None,
    };
    (!u.is_empty()).then_some(u)
}

pub async fn run(
    workspace: &Workspace,
    turn_id: Uuid,
    cancel: CancellationToken,
    task: impl Future<Output = anyhow::Result<()>>,
) {
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        result = task => Some(result),
    };
    let (status, notice) = match result {
        None => (Status::Stopped, Some("已停止。".into())),
        Some(Ok(())) => (Status::Done, None),
        Some(Err(error)) => (Status::Failed, Some(error.to_string())),
    };
    workspace.finish(turn_id, status, notice).await;
}

pub async fn run_turn(
    provider: &Provider,
    engines: &Engines,
    workspace: &Workspace,
    turn: &Turn,
) -> anyhow::Result<()> {
    let project = workspace.snapshot().await;
    let mut input = Vec::new();
    for past in project.turns.iter().rev().skip(1).take(6).rev() {
        if past.model.is_none() {
            if let Some(id) = past.revision {
                let label = project.revision(id).map(|r| format!("v{}", r.number)).unwrap_or_else(|_| id.to_string());
                input.push(json!({"role": "developer", "content": format!(
                    "Completed manual edit: {} → {label}", past.user
                )}));
            }
            continue;
        }
        input.push(user_input(&project, past));
        if !past.reply.is_empty() {
            input.push(json!({"role": "assistant", "content": past.reply}));
        }
    }
    input.push(json!({"role": "developer", "content": compact_project_digest(workspace, &project)}));
    input.push(user_input(&project, turn));
    let tools = definitions();
    let mut calls = HashSet::new();
    for round in 0..MAX_ROUNDS {
        let output = provider.round(&input, &tools, workspace, turn.id).await?;
        let requested = output.iter().filter(|item| item["type"] == "function_call").collect::<Vec<_>>();
        if requested.is_empty() {
            let state = workspace.snapshot().await;
            anyhow::ensure!(
                state.turns.last().is_some_and(|turn| !turn.reply.is_empty() || turn.revision.is_some())
                    || state.covers.last().is_some_and(|c| c.turn_id == Some(turn.id))
                    || state.sounds.last().is_some_and(|s| s.turn_id == Some(turn.id)),
                "模型没有返回可显示的内容"
            );
            return Ok(());
        }
        anyhow::ensure!(round + 1 < MAX_ROUNDS && calls.len() + requested.len() <= MAX_CALLS, "此轮已达到工具调用上限");
        let mut results = Vec::new();
        for call in requested {
            let call_id = call["call_id"].as_str().filter(|id| !id.is_empty() && id.len() <= 128)
                .context("模型工具调用缺少有效 ID")?;
            anyhow::ensure!(calls.insert(call_id.to_owned()), "模型重复了同一个工具调用");
            let name = call["name"].as_str().unwrap_or("unknown");
            let step_id = Uuid::new_v4();
            workspace.start_step(turn.id, ToolStep {
                id: step_id, tool: name.into(), status: Status::Running, summary: String::new(), detail: None,
            }).await.context("无法保存工具记录")?;
            let arguments = call["arguments"].as_str().and_then(|arguments| {
                let mut v: Value = serde_json::from_str(arguments).ok()?;
                if let Some(obj) = v.as_object_mut() {
                    obj.entry("compact").or_insert(json!(true));
                }
                Some(v)
            });
            let outcome = match arguments {
                Some(arguments) => use_tool(name, arguments, provider, engines, workspace, turn.id).await,
                None => Err(anyhow::anyhow!("工具参数不是有效的 JSON")),
            };
            let (status, summary, content) = match outcome {
                Ok(outcome) => {
                    let (summary, content) = outcome.into_responses();
                    (Status::Done, summary, content)
                }
                Err(error) => {
                    let message = error.to_string();
                    (Status::Failed, message.clone(), vec![responses_text(json!({"ok": false, "error": message}))])
                }
            };
            workspace.finish_step(turn.id, step_id, status, summary, None).await.context("无法保存工具结果")?;
            results.push(json!({"type": "function_call_output", "call_id": call_id, "output": content}));
        }
        input.extend(output);
        input.extend(results);
    }
    unreachable!("last round cannot schedule tools")
}

fn format_selection_compact(project: &Project, selection: Selection) -> String {
    match selection {
        Selection::Source { asset_id, start_frame, end_frame } => {
            format!("source {} frames {start_frame}..{end_frame} (end exclusive)", project.asset_alias(asset_id))
        }
        Selection::Timeline { revision_id, start_frame, end_frame, clip_id } => {
            let rev_label = project.revision(revision_id).map(|r| format!("v{}", r.number)).unwrap_or_else(|_| revision_id.to_string());
            let clip_part = clip_id
                .and_then(|cid| {
                    project.revision(revision_id).ok().and_then(|r| {
                        r.clips.iter().position(|c| c.id == cid).map(|i| format!(" (clip c{})", i + 1))
                    })
                })
                .unwrap_or_default();
            format!("timeline {rev_label}{clip_part} frames {start_frame}..{end_frame} (end exclusive)")
        }
    }
}

fn user_message_text(project: &Project, turn: &Turn) -> String {
    let mut context = turn.selection.map_or_else(
        || turn.user.clone(),
        |selection| format!("{}\n\n[Attached selection: {}]", turn.user, format_selection_compact(project, selection)),
    );
    if let Some(cover) = &turn.cover {
        context.push_str(&format!("\n\n[Attached cover draft: {}]", json!(cover)));
    }
    if let Some(draft) = &turn.mix_draft {
        context.push_str(&format!("\n\n[Attached mix draft: {}]", json!(draft)));
    }
    context
}

fn user_input(project: &Project, turn: &Turn) -> Value {
    json!({"role": "user", "content": user_message_text(project, turn)})
}

/// Fingerprint of external project state so follow-up turns in `--continue` sessions avoid
/// re-sending unchanged project metadata on every turn.
pub fn project_fingerprint(workspace: &Workspace, project: &Project) -> String {
    let tr_mask: u64 = project
        .assets
        .iter()
        .enumerate()
        .fold(0u64, |acc, (i, a)| acc | (u64::from(workspace.asset_transcript_path(a.id).is_file()) << (i % 63)));
    format!(
        "cur={:?}|rev={}|a={}|tr={tr_mask}|s={}|art={}|cov={}",
        project.current,
        project.revisions.len(),
        project.assets.len(),
        project.sounds.len(),
        project.artwork.len(),
        project.covers.len()
    )
}

/// Build an ultra-compact plain-text project digest using short IDs (`a1`, `c1`, `ov1`, `cap1`, `s1`, `img1`, `v1`).
pub fn compact_project_digest(workspace: &Workspace, project: &Project) -> String {
    let mut out = String::new();
    let fps_str = project
        .rate
        .map(|r| format!("{:.2} fps ({}/{})", r.native_fps(), r.num, r.den))
        .unwrap_or_else(|| "unset".into());
    let _ = writeln!(
        out,
        "Project \"{}\" | rate: {fps_str} | work_dir: {}",
        project.name,
        workspace.work_dir().display()
    );

    if project.assets.is_empty() {
        let _ = writeln!(out, "Assets: (none)");
    } else {
        let _ = writeln!(out, "Assets ({}):", project.assets.len());
        let rate = project.rate.unwrap_or(Rate { num: 30, den: 1 });
        for (i, a) in project.assets.iter().enumerate() {
            let secs = a.frames as f64 / rate.native_fps();
            let has_tr = workspace.asset_transcript_path(a.id).is_file();
            let _ = writeln!(
                out,
                "  a{}: \"{}\" ({}f / {:.2}s, {}x{}, audio={}, transcript={})",
                i + 1, a.name, a.frames, secs, a.width, a.height, a.has_audio,
                if has_tr { "cached" } else { "no" }
            );
        }
    }

    if !project.artwork.is_empty() {
        let items: Vec<String> = project
            .artwork
            .iter()
            .enumerate()
            .map(|(i, art)| format!("img{}=\"{}\"({}x{})", i + 1, art.name, art.width, art.height))
            .collect();
        let _ = writeln!(out, "Artwork: {}", items.join(", "));
    }

    if !project.sounds.is_empty() {
        let items: Vec<String> = project
            .sounds
            .iter()
            .enumerate()
            .map(|(i, s)| format!("s{}=\"{}\"({}ms,peak@{}ms)", i + 1, s.name, s.analysis.duration_ms, s.analysis.strongest_ms))
            .collect();
        let _ = writeln!(out, "Sounds: {}", items.join(", "));
    }

    if let Some(rev) = project.current() {
        out.push_str(&format_revision_digest(project, rev));
    } else {
        let _ = writeln!(out, "Timeline: empty (expected_revision: null)");
    }
    out.trim_end().to_owned()
}

pub fn format_revision_digest(project: &Project, rev: &Revision) -> String {
    let mut out = String::new();
    let secs = rev.frames as f64 / rev.rate.native_fps();
    let _ = writeln!(
        out,
        "Current Timeline: v{} ({}f / {:.2}s, {}x{}, {} visual tracks, {} captions, {} audio cues)",
        rev.number, rev.frames, secs, rev.width, rev.height, rev.track_count(), rev.captions.len(), rev.mix.cues.len()
    );
    for (i, c) in rev.clips.iter().enumerate().take(24) {
        let mut extras = Vec::new();
        if (c.scale - 1.0).abs() >= 1e-3 { extras.push(format!("scale={:.2}", c.scale)); }
        if c.focus_x != 50 || c.focus_y != 50 { extras.push(format!("focus={},{}", c.focus_x, c.focus_y)); }
        if (c.speed - 1.0).abs() >= 1e-3 { extras.push(format!("speed={:.2}x", c.speed)); }
        if c.gain_db.abs() >= 1e-3 { extras.push(format!("gain={:.1}dB", c.gain_db)); }
        if let Some(tr) = c.transition_in { extras.push(format!("in={:?}:{}f", tr.kind, tr.duration_frames)); }
        let suffix = if extras.is_empty() { String::new() } else { format!(" ({})", extras.join(", ")) };
        let _ = writeln!(
            out,
            "  c{} [track 1]: {}[{}..{}] -> tl {}..{}{}",
            i + 1, project.asset_alias(c.asset_id), c.in_frame, c.out_frame, c.start_frame, c.end_frame(), suffix
        );
    }
    if rev.clips.len() > 24 {
        let _ = writeln!(out, "  ... (+{} more spine clips)", rev.clips.len() - 24);
    }
    for (i, ov) in rev.overlays.iter().enumerate().take(16) {
        let src = match &ov.source {
            OverlaySource::Asset { id, in_frame } => format!("{}[{in_frame}..]", project.asset_alias(*id)),
            OverlaySource::Image { id } => project.artwork_alias(*id),
        };
        let audio_tag = if ov.gain_db > -95.9 { format!(", audio={:.1}dB", ov.gain_db) } else { String::new() };
        let speed_tag = if (ov.speed - 1.0).abs() >= 1e-3 { format!(", speed={:.2}x", ov.speed) } else { String::new() };
        let _ = writeln!(
            out,
            "  ov{} [track {}]: {} -> tl {}..{} ({:?}{speed_tag}{audio_tag})",
            i + 1, ov.track + 1, src, ov.start_frame, ov.end_frame, ov.mode
        );
    }
    if !rev.captions.is_empty() {
        for (i, cap) in rev.captions.iter().enumerate().take(12) {
            let _ = writeln!(out, "  cap{}: tl {}..{} \"{}\"", i + 1, cap.start_frame, cap.end_frame, cap.text);
        }
        if rev.captions.len() > 12 {
            let _ = writeln!(out, "  ... (+{} more captions, cap1..cap{})", rev.captions.len() - 12, rev.captions.len());
        }
    }
    if !rev.mix.cues.is_empty() || rev.mix.source_gain_db.abs() >= 1e-3 || rev.mix.duck_music {
        let _ = writeln!(
            out,
            "  mix: source_gain={:.1}dB, duck_music={}, cues={}",
            rev.mix.source_gain_db, rev.mix.duck_music, rev.mix.cues.len()
        );
    }
    out
}

pub fn format_pi_prompt(
    workspace: &Workspace,
    project: &Project,
    turn: &Turn,
    last_fingerprint: Option<&str>,
) -> (String, String) {
    let fp = project_fingerprint(workspace, project);
    let mut manual = Vec::new();
    for past in project.turns.iter().rev().skip(1) {
        if past.model.is_some() {
            break;
        }
        if let Some(id) = past.revision {
            let vlabel = project.revision(id).map(|r| format!("v{}", r.number)).unwrap_or_else(|_| id.to_string());
            manual.push(format!("- {} → {vlabel}", past.user));
        }
    }

    let mut sections = Vec::new();
    if !manual.is_empty() {
        manual.reverse();
        sections.push(format!("Manual edits since last turn:\n{}", manual.join("\n")));
    }

    if manual.is_empty() && last_fingerprint == Some(fp.as_str()) {
        if let Some(rev) = project.current() {
            sections.push(format!(
                "[Project state unchanged: v{} · {}f @ {:.2}fps · {} tracks · {} captions]",
                rev.number, rev.frames, rev.rate.native_fps(), rev.track_count(), rev.captions.len()
            ));
        } else {
            sections.push(format!("[Project state unchanged: {} assets, empty timeline]", project.assets.len()));
        }
    } else {
        sections.push(format!("Project state:\n{}", compact_project_digest(workspace, project)));
    }

    sections.push(format!("User request:\n{}", user_message_text(project, turn)));
    (sections.join("\n\n"), fp)
}

pub async fn render(engines: &Engines, workspace: &Workspace, project: &Project, revision: Revision) -> anyhow::Result<()> {
    let staged = video_render::stage(engines, workspace, project, &revision).await
        .inspect_err(|error| eprintln!("Cutline render stage failed: {error:#}"))
        .map_err(|error| anyhow::anyhow!("未能生成试看：{error}"))?;
    workspace.publish(revision, staged).await.context("未能保存已渲染的版本")
}

pub fn project_view(workspace: &Workspace, project: &Project) -> Value {
    let assets = project.assets.iter().enumerate().map(|(i, asset)| json!({
        "alias": format!("a{}", i + 1),
        "asset_id": asset.id, "name": asset.name, "frames": asset.frames,
        "width": asset.width, "height": asset.height, "has_audio": asset.has_audio,
        "has_transcript": workspace.asset_transcript_path(asset.id).is_file(),
        "scene_cut_frames": asset.cuts, "suggested_sample_frames": asset.samples,
        "path": workspace.source_path(asset),
    })).collect::<Vec<_>>();
    let sounds = project.sounds.iter().enumerate().map(|(i, s)| json!({
        "alias": format!("s{}", i + 1),
        "sound_id": s.id, "name": s.name, "duration_ms": s.analysis.duration_ms, "lufs": s.analysis.lufs,
        "true_peak_db": s.analysis.true_peak_db, "strongest_ms": s.analysis.strongest_ms,
        "credit": s.credit, "synthesized": s.synth.is_some(),
        "path": workspace.sound_path(s.id),
    })).collect::<Vec<_>>();
    let background_images = project.artwork.iter().enumerate().map(|(i, art)| json!({
        "alias": format!("img{}", i + 1),
        "id": art.id, "name": art.name, "model": art.model, "width": art.width, "height": art.height,
        "path": workspace.dir.join("artwork").join(format!("{}.jpg", art.id)),
    })).collect::<Vec<_>>();
    let current_revision_paths = project.current().map(|rev| {
        let dir = workspace.revision_dir(rev.id);
        json!({
            "video_path": dir.join("preview.mp4"),
            "original_audio_path": audio::original(&dir, project, rev),
        })
    });
    json!({
        "frame_rate": project.rate,
        "workspace_dir": workspace.dir,
        "work_dir": workspace.work_dir(),
        "assets": assets,
        "current_revision": project.current(),
        "current_revision_paths": current_revision_paths,
        "sounds": sounds,
        "project_name": project.name,
        "latest_cover": project.covers.last(),
        "background_images": background_images,
    })
}

pub enum ToolContent {
    Text(String),
    Image { data: String, mime_type: String },
}

pub struct Outcome {
    pub summary: String,
    pub content: Vec<ToolContent>,
}

impl Outcome {
    fn text(summary: String, result: Value) -> Self {
        Self { summary, content: vec![ToolContent::Text(result.to_string())] }
    }

    fn plain(summary: String, text: String) -> Self {
        Self { summary, content: vec![ToolContent::Text(text)] }
    }

    fn push_jpeg(&mut self, bytes: Vec<u8>) {
        self.content.push(ToolContent::Image {
            data: STANDARD.encode(bytes),
            mime_type: "image/jpeg".into(),
        });
    }

    pub fn into_responses(self) -> (String, Vec<Value>) {
        let content = self.content.into_iter().map(|item| match item {
            ToolContent::Text(text) => json!({"type": "input_text", "text": text}),
            ToolContent::Image { data, mime_type } => json!({
                "type": "input_image", "detail": "low",
                "image_url": format!("data:{mime_type};base64,{data}"),
            }),
        }).collect();
        (self.summary, content)
    }

    pub fn into_pi(self) -> (String, Vec<Value>) {
        let content = self.content.into_iter().map(|item| match item {
            ToolContent::Text(text) => json!({"type": "text", "text": text}),
            ToolContent::Image { data, mime_type } => json!({
                "type": "image", "data": data, "mimeType": mime_type,
            }),
        }).collect();
        (self.summary, content)
    }
}

fn responses_text(result: Value) -> Value {
    json!({"type": "input_text", "text": result.to_string()})
}

pub async fn import_video_staged(
    engines: &Engines,
    workspace: &Workspace,
    incoming: tempfile::NamedTempFile,
    name: String,
    extension: String,
) -> anyhow::Result<(Project, Asset)> {
    let project = workspace.snapshot().await;
    anyhow::ensure!(project.assets.len() < MAX_ASSETS, "每个项目最多导入 {MAX_ASSETS} 个素材");
    let media_dir = workspace.dir.join("media");
    tokio::fs::create_dir_all(&media_dir).await?;
    let (incoming, info, extension) = media::probe_or_normalize(engines, incoming, &media_dir, &extension, project.rate).await?;
    let rate = project.rate.unwrap_or(info.rate);
    let frames = rate.whole_frames(info.ticks)?;
    anyhow::ensure!(frames > 0, "按项目帧率换算后，素材不足一帧");
    let poster_frame = [frames / 3];
    let (cuts, images) = tokio::join!(
        media::scene_cuts(engines, incoming.path(), frames, rate),
        media::extract(engines, incoming.path(), &media_dir, &poster_frame, rate),
    );
    let cuts = cuts.unwrap_or_default();
    let samples = media::sample_frames(frames, &cuts);
    let image = images.map_err(|_| anyhow::anyhow!("该视频无法解码出可用画面"))?.remove(0);
    let asset = Asset {
        id: Uuid::new_v4(), name, extension, frames, width: info.width, height: info.height,
        has_audio: info.has_audio, cuts, samples,
    };
    let destination = workspace.source_path(&asset);
    let poster = workspace.poster_path(asset.id);
    let mut saved_source = false;
    let mut saved_poster = false;
    let saved_asset = asset.clone();
    let result = workspace.update(|project| {
        anyhow::ensure!(project.assets.len() < MAX_ASSETS, "每个项目最多导入 {MAX_ASSETS} 个素材");
        incoming.persist_noclobber(&destination)?;
        saved_source = true;
        use std::io::Write;
        let mut cover = tempfile::NamedTempFile::new_in(&media_dir)?;
        cover.write_all(&image)?;
        cover.as_file().sync_all()?;
        cover.persist_noclobber(&poster)?;
        saved_poster = true;
        project.rate = Some(rate);
        project.assets.push(asset);
        Ok(project.clone())
    }).await;
    if result.is_err() {
        if saved_source { let _ = std::fs::remove_file(destination); }
        if saved_poster { let _ = std::fs::remove_file(poster); }
    }
    Ok((result?, saved_asset))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectProjectRequest {
    #[serde(default)]
    compact: bool,
    detail: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportMediaRequest {
    kind: ImportMediaKind,
    path: String,
    name: Option<String>,
    #[serde(default)]
    compact: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ImportMediaKind {
    Video,
    Sound,
    Artwork,
}

async fn import_local_media(
    engines: &Engines,
    workspace: &Workspace,
    turn_id: Uuid,
    req: ImportMediaRequest,
) -> anyhow::Result<Outcome> {
    let raw = PathBuf::from(req.path.trim());
    anyhow::ensure!(!raw.as_os_str().is_empty(), "请提供文件路径");
    let resolved = if raw.is_absolute() { raw } else { workspace.work_dir().join(raw) };
    let meta = tokio::fs::metadata(&resolved).await.with_context(|| format!("找不到文件：{}", resolved.display()))?;
    anyhow::ensure!(meta.is_file(), "路径不是普通文件：{}", resolved.display());
    let file_name = resolved.file_name().and_then(|n| n.to_str()).unwrap_or("imported");
    let display_name: String = req.name.as_deref().unwrap_or(file_name)
        .chars().filter(|c| !c.is_control()).take(120).collect();
    anyhow::ensure!(!display_name.trim().is_empty(), "无效文件名");
    match req.kind {
        ImportMediaKind::Video => {
            anyhow::ensure!(meta.len() > 0 && meta.len() <= MAX_VIDEO_BYTES, "单个视频素材不能为空或超过 2 GiB");
            let ext = resolved.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
            anyhow::ensure!(matches!(ext.as_str(), "mp4" | "mov" | "mkv" | "webm"), "视频导入支持 MP4、MOV、MKV 或 WebM");
            let media_dir = workspace.dir.join("media");
            tokio::fs::create_dir_all(&media_dir).await?;
            let incoming = tempfile::Builder::new().prefix(".incoming-").tempfile_in(&media_dir)?;
            tokio::fs::copy(&resolved, incoming.path()).await.context("复制视频到工程目录失败")?;
            let (updated, asset) = import_video_staged(engines, workspace, incoming, display_name, ext).await?;
            let alias = updated.asset_alias(asset.id);
            let summary = format!("导入视频 {alias} ({}) · {} 帧", asset.name, asset.frames);
            if req.compact {
                Ok(Outcome::plain(summary.clone(), format!("{alias}: \"{}\" ({}f, {}x{}, audio={})", asset.name, asset.frames, asset.width, asset.height, asset.has_audio)))
            } else {
                let path = workspace.source_path(&asset);
                Ok(Outcome::text(summary, json!({"ok": true, "kind": "video", "alias": alias, "asset_id": asset.id, "asset": asset, "path": path})))
            }
        }
        ImportMediaKind::Sound => {
            anyhow::ensure!(meta.len() > 0 && meta.len() <= audio::MAX_BYTES as u64, "音频不能为空或超过 64 MiB");
            let bytes = tokio::fs::read(&resolved).await.context("读取音频文件失败")?;
            let input = audio::Input { name: display_name, bytes, credit: None, synth: None };
            let sound = audio::import(engines, workspace, input, Some(turn_id)).await?;
            let updated = workspace.snapshot().await;
            let alias = updated.sound_alias(sound.id);
            let summary = format!("导入声音 {alias} ({}) · {} ms", sound.name, sound.analysis.duration_ms);
            if req.compact {
                Ok(Outcome::plain(
                    summary.clone(),
                    format!(
                        "{alias}: \"{}\" ({}ms, lufs={:?}, peak={}ms)",
                        sound.name, sound.analysis.duration_ms, sound.analysis.lufs, sound.analysis.strongest_ms
                    ),
                ))
            } else {
                let path = workspace.sound_path(sound.id);
                Ok(Outcome::text(
                    summary,
                    json!({"ok": true, "kind": "sound", "alias": alias, "sound_id": sound.id, "name": sound.name, "analysis": sound.analysis, "path": path}),
                ))
            }
        }
        ImportMediaKind::Artwork => {
            cover::check_capacity(&workspace.snapshot().await)?;
            anyhow::ensure!(meta.len() > 0 && meta.len() <= cover::IMAGE_LIMIT as u64, "底图不能为空或超过 16 MiB");
            let bytes = tokio::fs::read(&resolved).await.context("读取图片文件失败")?;
            let item = cover::add_artwork(workspace, bytes, display_name, None).await?;
            let updated = workspace.snapshot().await;
            let alias = updated.artwork_alias(item.id);
            let summary = format!("导入图片 {alias} ({}) · {} × {}", item.name, item.width, item.height);
            if req.compact {
                Ok(Outcome::plain(summary.clone(), format!("{alias}: \"{}\" ({}x{})", item.name, item.width, item.height)))
            } else {
                let path = workspace.dir.join("artwork").join(format!("{}.jpg", item.id));
                Ok(Outcome::text(summary, json!({"ok": true, "kind": "artwork", "alias": alias, "image": item, "path": path})))
            }
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SampleTarget {
    Source,
    Timeline,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewFramesRequest {
    target: Option<SampleTarget>,
    id: Option<String>,
    frames: Option<Vec<i64>>,
    start_frame: Option<i64>,
    end_frame: Option<i64>,
    count: Option<usize>,
    cols: Option<usize>,
    #[serde(default)]
    compact: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TranscribeRequest {
    target: Option<SampleTarget>,
    id: Option<String>,
    language: Option<String>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    words_for: Vec<usize>,
    #[serde(default)]
    compact: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioRequest {
    target: String,
    id: String,
    #[serde(default)]
    start_ms: u32,
    duration_ms: Option<u32>,
    #[serde(default)]
    compact: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trial {
    revision_id: String,
    mix: project::MixInput,
    #[serde(default)]
    start_ms: u32,
    duration_ms: Option<u32>,
    #[serde(default)]
    compact: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportTimelineRequest {
    format: String,
    id: Option<String>,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProofMode {
    #[default]
    Changed,
    Overview,
    None,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SegmentCutRequest {
    asset_id: Option<String>,
    segments: Vec<usize>,
    #[serde(default = "default_pad_frames")]
    pad_frames: i64,
    #[serde(default)]
    punch_in: bool,
}

fn default_pad_frames() -> i64 { 3 }
fn default_min_quiet_ms() -> u32 { 450 }
fn default_pad_ms() -> u32 { 80 }
fn default_max_caption_chars() -> usize { 18 }

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrimSilencesRequest {
    asset_id: Option<String>,
    #[serde(default = "default_min_quiet_ms")]
    min_quiet_ms: u32,
    #[serde(default = "default_pad_ms")]
    pad_ms: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AutoCaptionsRequest {
    #[serde(default = "default_max_caption_chars")]
    max_chars: usize,
    #[serde(default)]
    style: CaptionStyle,
    #[serde(default)]
    position: CaptionPosition,
    #[serde(default)]
    color: CaptionColor,
    pub size: Option<u8>,
    #[serde(default)]
    highlight_keywords: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyEditPayload {
    expected_revision: Option<String>,
    #[serde(default)]
    operations: Vec<Operation>,
    keep_segments: Option<SegmentCutRequest>,
    cut_segments: Option<SegmentCutRequest>,
    trim_silences: Option<TrimSilencesRequest>,
    auto_captions: Option<AutoCaptionsRequest>,
    mix: Option<project::MixInput>,
    #[serde(default)]
    cue_ops: Vec<audio::CueOp>,
    source_gain_db: Option<f32>,
    duck_music: Option<bool>,
    canvas: Option<project::Canvas>,
    overlays: Option<Vec<project::OverlayInput>>,
    #[serde(default)]
    overlay_ops: Vec<project::OverlayOp>,
    captions: Option<Vec<Caption>>,
    #[serde(default)]
    pub caption_ops: Vec<project::CaptionOp>,
    #[serde(default)]
    proof: ProofMode,
    #[serde(default)]
    compact: bool,
}

fn infer_sample_target(project: &Project, target: Option<SampleTarget>, raw_id: Option<&str>) -> anyhow::Result<(SampleTarget, Uuid, String)> {
    let hint = raw_id.map(str::trim).filter(|s| !s.is_empty());
    let chosen_target = match target {
        Some(t) => t,
        None => match hint {
            Some(s) if matches!(s.to_ascii_lowercase().as_str(), "current" | "latest")
                || s.starts_with('v') || s.starts_with('V') || s.starts_with('r') => SampleTarget::Timeline,
            Some(_) => SampleTarget::Source,
            None => if project.current.is_some() { SampleTarget::Timeline } else { SampleTarget::Source },
        },
    };
    match chosen_target {
        SampleTarget::Source => {
            let id = match hint {
                Some(s) => project.resolve_asset_id(s)?,
                None => project.assets.first().context("工程还没有视频素材")?.id,
            };
            let label = project.asset_alias(id);
            Ok((SampleTarget::Source, id, label))
        }
        SampleTarget::Timeline => {
            let id = match hint {
                Some(s) => project.resolve_revision_id(s)?,
                None => project.current.context("当前还没有已生成的剪辑版本")?,
            };
            let num = project.revision(id)?.number;
            Ok((SampleTarget::Timeline, id, format!("v{num}")))
        }
    }
}

fn format_compact_transcript(label: &str, rate: Rate, total_frames: i64, transcript: &Transcript, words_for: &[usize]) -> String {
    let mut out = String::new();
    let secs = total_frames as f64 / rate.native_fps();
    let lang = transcript.language.as_deref().unwrap_or("auto");
    let _ = writeln!(
        out,
        "Transcript {label} (lang={lang}, engine={}, {total_frames}f / {secs:.2}s, {} segments):",
        transcript.engine,
        transcript.segments.len()
    );
    for seg in &transcript.segments {
        let _ = writeln!(
            out,
            "#{} [f{}..{} | {:.2}-{:.2}s] {}",
            seg.id,
            seg.start_frame,
            seg.end_frame,
            f64::from(seg.start_ms) / 1000.0,
            f64::from(seg.end_ms) / 1000.0,
            seg.text
        );
        if words_for.contains(&seg.id) && !seg.words.is_empty() {
            let wline: Vec<String> = seg
                .words
                .iter()
                .map(|w| format!("{}[f{}..{}]", w.word, w.start_frame, w.end_frame))
                .collect();
            let _ = writeln!(out, "  words #{}: {}", seg.id, wline.join(" "));
        }
    }
    out.trim_end().to_owned()
}

async fn ensure_asset_transcript(
    engines: &Engines,
    provider: &Provider,
    workspace: &Workspace,
    project: &Project,
    asset_id: Uuid,
) -> anyhow::Result<Transcript> {
    let asset = project.asset(asset_id)?;
    anyhow::ensure!(asset.has_audio, "素材 {} 不含原声音轨，无法按台词剪辑", project.asset_alias(asset_id));
    let rate = project.rate.context("工程还没有帧率")?;
    transcribe::transcribe(
        engines,
        provider,
        &workspace.source_path(asset),
        &workspace.asset_transcript_path(asset_id),
        &workspace.dir,
        rate,
        asset.frames,
        None,
        false,
    )
    .await
}

fn build_auto_captions(
    project: &Project,
    revision: &Revision,
    transcripts: &std::collections::HashMap<Uuid, Transcript>,
    spec: &AutoCaptionsRequest,
) -> Vec<Caption> {
    let max_chars = spec.max_chars.clamp(6, 60);
    let size = spec.size.unwrap_or(100).clamp(60, 160);
    let mut captions: Vec<Caption> = Vec::new();

    for clip in &revision.clips {
        let Some(tr) = transcripts.get(&clip.asset_id) else { continue };
        let speed = f64::from(clip.speed);
        for seg in &tr.segments {
            let ov_start = clip.in_frame.max(seg.start_frame);
            let ov_end = clip.out_frame.min(seg.end_frame);
            if ov_end <= ov_start {
                continue;
            }
            let cards = split_segment_cards(seg, ov_start, ov_end, max_chars);
            for (src_s, src_e, card_text) in cards {
                let text = card_text.trim().to_owned();
                if text.is_empty() {
                    continue;
                }
                let tl_start = (clip.start_frame + ((src_s - clip.in_frame) as f64 / speed).round() as i64)
                    .clamp(0, revision.frames.saturating_sub(1));
                let tl_end = (clip.start_frame + ((src_e - clip.in_frame) as f64 / speed).round() as i64)
                    .clamp(tl_start + 1, clip.end_frame().min(revision.frames));
                if tl_end <= tl_start {
                    continue;
                }
                if let Some(prev) = captions.last_mut()
                    && prev.position == spec.position
                    && tl_start < prev.end_frame
                {
                    if tl_start > prev.start_frame {
                        prev.end_frame = tl_start;
                    } else {
                        continue;
                    }
                }
                let highlight = spec
                    .highlight_keywords
                    .iter()
                    .find(|kw| !kw.trim().is_empty() && text.to_lowercase().contains(&kw.trim().to_lowercase()))
                    .cloned();
                captions.push(Caption {
                    id: Uuid::new_v4(),
                    start_frame: tl_start,
                    end_frame: tl_end,
                    text,
                    style: spec.style,
                    position: spec.position,
                    color: spec.color,
                    size,
                    highlight,
                });
                if captions.len() >= MAX_CAPTIONS {
                    let _ = project;
                    return captions;
                }
            }
        }
    }
    captions
}

fn split_segment_cards(
    seg: &transcribe::TranscriptSegment,
    ov_start: i64,
    ov_end: i64,
    max_chars: usize,
) -> Vec<(i64, i64, String)> {
    let clean = seg.text.trim();
    if clean.chars().count() <= max_chars {
        return vec![(ov_start, ov_end, clean.to_owned())];
    }
    let is_break = |s: &str| {
        s.ends_with(['，', '。', '！', '？', '；', '、', ',', '.', '!', '?', ';'])
    };

    if !seg.words.is_empty() {
        let mut cards = Vec::new();
        let mut buf = String::new();
        let mut card_s: Option<i64> = None;
        let mut card_e = ov_start;
        for w in seg.words.iter().filter(|w| w.end_frame > ov_start && w.start_frame < ov_end) {
            let token = w.word.trim();
            if token.is_empty() {
                continue;
            }
            let sep = if !buf.is_empty()
                && buf.chars().last().is_some_and(|c| c.is_ascii_alphanumeric())
                && token.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            {
                " "
            } else {
                ""
            };
            let projected_len = buf.chars().count() + sep.len() + token.chars().count();
            if !buf.is_empty() && projected_len > max_chars {
                if let Some(s0) = card_s {
                    cards.push((s0.max(ov_start), card_e.clamp(s0.max(ov_start) + 1, ov_end), buf.trim().to_owned()));
                }
                buf.clear();
                card_s = None;
            }
            if card_s.is_none() {
                card_s = Some(w.start_frame.max(ov_start));
            }
            if !buf.is_empty() {
                buf.push_str(sep);
            }
            buf.push_str(token);
            card_e = w.end_frame.min(ov_end);
            if is_break(&buf) && buf.chars().count() >= max_chars / 2 {
                if let Some(s0) = card_s {
                    cards.push((s0.max(ov_start), card_e.clamp(s0.max(ov_start) + 1, ov_end), buf.trim().to_owned()));
                }
                buf.clear();
                card_s = None;
            }
        }
        if !buf.trim().is_empty()
            && let Some(s0) = card_s
        {
            cards.push((s0.max(ov_start), card_e.clamp(s0.max(ov_start) + 1, ov_end), buf.trim().to_owned()));
        }
        if !cards.is_empty() {
            return cards;
        }
    }

    // Fallback: proportional character splitting at punctuation / max_chars boundaries.
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in clean.chars() {
        cur.push(ch);
        let len = cur.chars().count();
        if (matches!(ch, '，' | '。' | '！' | '？' | '；' | ',' | '.' | '!' | '?' | ';') && len >= 6) || len >= max_chars {
            let trimmed = cur.trim_matches(['，', ',', ' ']).trim().to_owned();
            if !trimmed.is_empty() {
                chunks.push(trimmed);
            }
            cur.clear();
        }
    }
    if !cur.trim().is_empty() {
        chunks.push(cur.trim().to_owned());
    }
    let total_chars: usize = chunks.iter().map(|c| c.chars().count().max(1)).sum();
    let span = (ov_end - ov_start).max(1);
    let mut acc_chars = 0usize;
    let mut out = Vec::with_capacity(chunks.len());
    for (idx, part) in chunks.into_iter().enumerate() {
        let s = ov_start + ((acc_chars as i64 * span) / total_chars.max(1) as i64);
        acc_chars += part.chars().count().max(1);
        let e = if idx + 1 == out.capacity() {
            ov_end
        } else {
            (ov_start + ((acc_chars as i64 * span) / total_chars.max(1) as i64)).max(s + 1).min(ov_end)
        };
        if e > s {
            out.push((s, e, part));
        }
    }
    out
}

fn normalize_design_background(project: &Project, mut arguments: Value) -> anyhow::Result<Value> {
    if let Some(bg) = arguments.get_mut("background").and_then(Value::as_object_mut)
        && let (Some(kind), Some(raw_id)) = (
            bg.get("kind").and_then(Value::as_str).map(str::to_owned),
            bg.get("id").and_then(Value::as_str).map(str::to_owned),
        )
    {
        let resolved = match kind.as_str() {
            "source" => project.resolve_asset_id(&raw_id)?,
            "timeline" => project.resolve_revision_id(&raw_id)?,
            "image" => project.resolve_artwork_id(&raw_id)?,
            _ => anyhow::bail!("未知封面底图类型「{kind}」"),
        };
        bg.insert("id".into(), json!(resolved));
    }
    Ok(arguments)
}

pub async fn use_tool(
    name: &str,
    mut arguments: Value,
    provider: &Provider,
    engines: &Engines,
    workspace: &Workspace,
    turn_id: Uuid,
) -> anyhow::Result<Outcome> {
    let project = workspace.snapshot().await;
    match name {
        "inspect_project" => {
            let req: InspectProjectRequest = serde_json::from_value(arguments)
                .map_err(|_| anyhow::anyhow!("inspect_project 参数无效"))?;
            let summary = format!(
                "{} 个素材 · {} 个片段",
                project.assets.len(),
                project.current().map_or(0, |revision| revision.clips.len())
            );
            if req.compact && req.detail.as_deref() != Some("json") {
                Ok(Outcome::plain(summary, compact_project_digest(workspace, &project)))
            } else {
                Ok(Outcome::text(summary, project_view(workspace, &project)))
            }
        }
        "import_media" => {
            let request: ImportMediaRequest = serde_json::from_value(arguments)
                .map_err(|_| anyhow::anyhow!("导入素材需要 kind (video/sound/artwork) 和本地 path"))?;
            import_local_media(engines, workspace, turn_id, request).await
        }
        "view_frames" | "view_storyboard" | "look_at_frames" => {
            let default_count = if name == "view_storyboard" { 16 } else { 12 };
            let request: ViewFramesRequest = serde_json::from_value(arguments)
                .map_err(|_| anyhow::anyhow!("查看画面参数无效"))?;
            let (target, resolved_id, label) = infer_sample_target(&project, request.target, request.id.as_deref())?;
            let (path, limit, rate) = match target {
                SampleTarget::Source => {
                    let asset = project.asset(resolved_id)?;
                    (workspace.source_path(asset), asset.frames, project.rate.context("工程还没有帧率")?)
                }
                SampleTarget::Timeline => {
                    let revision = project.revision(resolved_id)?;
                    (workspace.revision_dir(resolved_id).join("preview.mp4"), revision.frames, revision.rate)
                }
            };

            if name == "look_at_frames" || request.frames.is_some() {
                let mut frames = request.frames.context("取帧需要 1–8 个有效帧号")?;
                frames.sort_unstable();
                frames.dedup();
                anyhow::ensure!(
                    (1..=8).contains(&frames.len()) && frames.iter().all(|f| (0..limit).contains(f)),
                    "取帧需要 1–8 个有效帧号（0..{limit}）"
                );
                let images = media::extract(engines, &path, &workspace.dir, &frames, rate)
                    .await
                    .context("没有从指定素材或版本中读到样帧")?;
                let summary = format!("查看了 {label} 的 {} 帧", frames.len());
                let mut outcome = if request.compact {
                    Outcome::plain(summary, format!("{label} frames {:?} @ {:.2}fps", frames, rate.native_fps()))
                } else {
                    Outcome::text(
                        summary,
                        json!({"ok": true, "id": resolved_id, "frame_rate": rate, "frames_in_image_order": frames}),
                    )
                };
                for jpg in images {
                    outcome.push_jpeg(jpg);
                }
                Ok(outcome)
            } else {
                let start = request.start_frame.unwrap_or(0).clamp(0, limit.saturating_sub(1));
                let end = request.end_frame.unwrap_or(limit).clamp(start + 1, limit);
                let span = end - start;
                let count = request.count.unwrap_or(default_count).clamp(1, 25).min(span as usize);
                let cols = request.cols.unwrap_or(4).clamp(1, 5);
                let mut frames: Vec<i64> = if count == 1 {
                    vec![start]
                } else {
                    (0..count)
                        .map(|i| start + (i as i64 * (span - 1)) / (count as i64 - 1))
                        .collect()
                };
                frames.sort_unstable();
                frames.dedup();
                let tile_px = if request.compact { 256 } else { 320 };
                let sheet = media::storyboard_sized(engines, &path, &workspace.dir, &frames, rate, cols, tile_px)
                    .await
                    .context("无法生成故事板缩略图")?;
                let summary = format!("故事板 {label} · {} 格 · 帧 {}–{}", frames.len(), start, end);
                let mut outcome = if request.compact {
                    Outcome::plain(summary, format!("{label} storyboard f{start}..{end} ({} tiles @ {:.2}fps)", frames.len(), rate.native_fps()))
                } else {
                    Outcome::text(
                        summary,
                        json!({"ok": true, "id": resolved_id, "frame_rate": rate, "start_frame": start, "end_frame": end, "frames": frames}),
                    )
                };
                outcome.push_jpeg(sheet);
                Ok(outcome)
            }
        }
        "transcribe_audio" => {
            let request: TranscribeRequest = serde_json::from_value(arguments)
                .map_err(|_| anyhow::anyhow!("语音转写参数无效"))?;
            let (target, resolved_id, label) = infer_sample_target(
                &project,
                Some(request.target.unwrap_or(SampleTarget::Source)),
                request.id.as_deref(),
            )?;
            let (media_path, cache_path, limit, rate) = match target {
                SampleTarget::Source => {
                    let asset = project.asset(resolved_id)?;
                    anyhow::ensure!(asset.has_audio, "该视频素材不含原声音轨");
                    (
                        workspace.source_path(asset),
                        workspace.asset_transcript_path(asset.id),
                        asset.frames,
                        project.rate.context("工程还没有帧率")?,
                    )
                }
                SampleTarget::Timeline => {
                    let revision = project.revision(resolved_id)?;
                    (
                        workspace.revision_dir(revision.id).join("preview.mp4"),
                        workspace.revision_transcript_path(revision.id),
                        revision.frames,
                        revision.rate,
                    )
                }
            };
            let transcript = transcribe::transcribe(
                engines,
                provider,
                &media_path,
                &cache_path,
                &workspace.dir,
                rate,
                limit,
                request.language.as_deref(),
                request.force,
            )
            .await?;
            let summary = format!("转写 {label} · {} 段台词 ({})", transcript.segments.len(), transcript.engine);
            if request.compact {
                Ok(Outcome::plain(
                    summary,
                    format_compact_transcript(&label, rate, limit, &transcript, &request.words_for),
                ))
            } else {
                Ok(Outcome::text(
                    summary,
                    json!({"ok": true, "id": resolved_id, "frame_rate": rate, "transcript": transcript}),
                ))
            }
        }
        "generate_background" => {
            let turn = project.turns.last().context("对话已切换")?;
            anyhow::ensure!(!turn.steps.iter().any(|s| s.tool == name && s.status == Status::Done),
                "这轮已经生成过底图，请复用已有图片");
            let body: Generation = serde_json::from_value(arguments).context("需要指定生图提示和画幅")?;
            let item = provider.generate_background(workspace, body).await?;
            let updated = workspace.snapshot().await;
            let alias = updated.artwork_alias(item.id);
            Ok(Outcome::text(format!("生成底图 {alias}"), json!({"ok": true, "alias": alias, "image": item})))
        }
        "preview_cover" | "create_cover" => {
            arguments = normalize_design_background(&project, arguments)?;
            let design: Design = serde_json::from_value(arguments).context("封面参数不符合工具定义")?;
            let (width, height) = design.ratio.dimensions();
            let jpg = cover::render(engines, workspace, &project, &design, true).await?;
            let mut outcome = if name == "create_cover" {
                let cover = cover::save(engines, workspace, &project, design, Some(turn_id)).await?;
                Outcome::text(format!("封面 {} · {width} × {height}", cover.number),
                    json!({"ok": true, "saved": true, "cover": cover, "width": width, "height": height}))
            } else {
                Outcome::text(format!("预览排版 · {width} × {height}"),
                    json!({"ok": true, "saved": false, "design": design, "width": width, "height": height}))
            };
            outcome.push_jpeg(jpg);
            Ok(outcome)
        }
        "search_audio" => {
            let compact = arguments.get("compact").and_then(Value::as_bool).unwrap_or(false);
            if let Some(obj) = arguments.as_object_mut() {
                obj.remove("compact");
            }
            let hits = catalog::search(serde_json::from_value(arguments)?).await?;
            let summary = format!("{} 条候选声音", hits.len());
            if compact {
                let mut lines = vec![format!("Openverse candidates ({}):", hits.len())];
                for h in &hits {
                    lines.push(format!(
                        "  {} | \"{}\" | {:?}ms | {} ({})",
                        h.credit.id, h.name, h.duration_ms, h.credit.license, h.credit.creator
                    ));
                }
                Ok(Outcome::plain(summary, lines.join("\n")))
            } else {
                Ok(Outcome::text(summary, json!({"ok": true, "candidates": hits})))
            }
        }
        "collect_audio" | "synthesize_audio" => {
            let compact = arguments.get("compact").and_then(Value::as_bool).unwrap_or(false);
            if let Some(obj) = arguments.as_object_mut() {
                obj.remove("compact");
            }
            let sound = if name == "collect_audio" {
                let request: catalog::Collect = serde_json::from_value(arguments)?;
                catalog::collect(engines, workspace, request.id, Some(turn_id)).await?
            } else {
                let spec: audio::Synth = serde_json::from_value(arguments)?;
                let input = tokio::task::spawn_blocking(move || spec.build()).await??;
                audio::import(engines, workspace, input, Some(turn_id)).await?
            };
            let updated = workspace.snapshot().await;
            let alias = updated.sound_alias(sound.id);
            let summary = format!("{alias} ({}) · {} ms", sound.name, sound.analysis.duration_ms);
            if compact {
                Ok(Outcome::plain(
                    summary,
                    format!(
                        "{alias}: \"{}\" ({}ms, lufs={:?}, true_peak={:?}dB, peak_at={}ms)",
                        sound.name, sound.analysis.duration_ms, sound.analysis.lufs, sound.analysis.true_peak_db, sound.analysis.strongest_ms
                    ),
                ))
            } else {
                Ok(Outcome::text(summary,
                    json!({"ok": true, "alias": alias, "sound_id": sound.id, "name": sound.name, "analysis": sound.analysis, "credit": sound.credit})))
            }
        }
        "analyze_audio" => {
            let request: AudioRequest = serde_json::from_value(arguments)?;
            let candidate;
            let path = match request.target.as_str() {
                "candidate" => {
                    let cid: Uuid = request.id.parse().context("候选声音 ID 须为 Openverse UUID")?;
                    (candidate, _) = catalog::candidate(engines, workspace, cid, false).await?;
                    candidate.to_path_buf()
                }
                "sound" => {
                    let sid = project.resolve_sound_id(&request.id)?;
                    workspace.sound_path(sid)
                }
                "source" => {
                    let aid = project.resolve_asset_id(&request.id)?;
                    workspace.source_path(project.asset(aid)?)
                }
                "timeline" => {
                    let rid = project.resolve_revision_id(&request.id)?;
                    workspace.revision_dir(rid).join("preview.mp4")
                }
                "original" => {
                    let rid = project.resolve_revision_id(&request.id)?;
                    audio::original(&workspace.revision_dir(rid), &project, project.revision(rid)?)
                        .context("这版成片没有原声音轨")?
                }
                _ => anyhow::bail!("请指定 candidate、sound、source、original 或 timeline"),
            };
            let analysis = audio::analyze(engines, &path, request.start_ms, request.duration_ms.unwrap_or(600_000)).await?;
            let summary = format!("分析了 {} ms 音频", analysis.duration_ms);
            if request.compact {
                Ok(Outcome::plain(
                    summary,
                    format!(
                        "duration={}ms lufs={:?} true_peak={:?}dB strongest={}ms\nquiet_ms={:?}\nattacks_ms={:?}",
                        analysis.duration_ms, analysis.lufs, analysis.true_peak_db, analysis.strongest_ms,
                        analysis.quiet_ms, analysis.attacks_ms
                    ),
                ))
            } else {
                Ok(Outcome::text(summary, json!({"ok": true, "start_ms": request.start_ms, "analysis": analysis})))
            }
        }
        "audition_mix" => {
            let trial: Trial = serde_json::from_value(arguments)?;
            let rev_id = project.resolve_revision_id(&trial.revision_id)?;
            let video = project.revision(rev_id)?;
            let mix = trial.mix.into_mix(&project)?;
            let analysis = audio::audition(engines, workspace, &project, video, &mix, trial.start_ms, trial.duration_ms).await?;
            let summary = format!("试混 {} 段声音 · 未改动成片", mix.cues.len());
            if trial.compact {
                Ok(Outcome::plain(
                    summary,
                    format!(
                        "audition ({} cues): lufs={:?}, true_peak={:?}dB, strongest={}ms",
                        mix.cues.len(), analysis.lufs, analysis.true_peak_db, analysis.strongest_ms
                    ),
                ))
            } else {
                Ok(Outcome::text(summary, json!({"ok": true, "committed": false, "start_ms": trial.start_ms, "analysis": analysis})))
            }
        }
        "export_timeline" => {
            let req: ExportTimelineRequest = serde_json::from_value(arguments)?;
            let rid = project.resolve_revision_id(req.id.as_deref().unwrap_or("current"))?;
            let rev = project.revision(rid)?;
            match req.format.as_str() {
                "srt" => Ok(Outcome::plain(format!("导出 v{} SRT 字幕", rev.number), video_render::export_srt(rev))),
                "fcpxml" => Ok(Outcome::plain(format!("导出 v{} FCPXML", rev.number), video_render::export_fcpxml(workspace, &project, rev))),
                other => anyhow::bail!("不支持的导出格式：{other}"),
            }
        }
        "apply_edit" => {
            if !arguments.get("expected_revision").is_some() {
                // Default to current revision when omitted in compact mode, while keeping strict concurrency safety when specified.
                if arguments.get("compact").and_then(Value::as_bool) == Some(true) {
                    arguments["expected_revision"] = match project.current {
                        Some(_) => json!("current"),
                        None => Value::Null,
                    };
                } else {
                    anyhow::bail!("需要指定 expected_revision，空时间线请使用 null");
                }
            }
            let mut payload: ApplyEditPayload = serde_json::from_value(arguments)
                .map_err(|err| anyhow::anyhow!("剪辑操作或参数不符合工具定义：{err}"))?;

            // Expand high-level deterministic operations (keep_segments / cut_segments / trim_silences) into frame-exact Operations!
            expand_high_level_ops(engines, provider, workspace, &project, &mut payload).await?;

            let auto_captions = payload.auto_captions.take();
            let proof_mode = payload.proof;
            let compact = payload.compact;

            let turn = project.turns.last().filter(|turn| turn.id == turn_id).context("对话已切换")?;
            let mut revision = project::plan(
                &project,
                turn,
                Edit {
                    expected_revision: payload.expected_revision,
                    operations: payload.operations,
                    mix: payload.mix,
                    cue_ops: payload.cue_ops,
                    source_gain_db: payload.source_gain_db,
                    duck_music: payload.duck_music,
                    canvas: payload.canvas,
                    overlays: payload.overlays,
                    overlay_ops: payload.overlay_ops,
                    captions: payload.captions,
                    caption_ops: payload.caption_ops,
                },
            )?;

            if let Some(spec) = &auto_captions {
                let mut transcripts = std::collections::HashMap::new();
                for clip in &revision.clips {
                    if !transcripts.contains_key(&clip.asset_id)
                        && project.asset(clip.asset_id).is_ok_and(|a| a.has_audio)
                    {
                        let tr = ensure_asset_transcript(engines, provider, workspace, &project, clip.asset_id).await?;
                        transcripts.insert(clip.asset_id, tr);
                    }
                }
                revision.captions = build_auto_captions(&project, &revision, &transcripts, spec);
            }

            let prev_rev = project.current();
            let visual_changed = prev_rev.is_none_or(|prev| !prev.visual_equals(&revision));
            let proof_frames = if visual_changed && proof_mode != ProofMode::None {
                collect_proof_frames(prev_rev, &revision, proof_mode)
            } else {
                Vec::new()
            };
            let warnings = project::check_quality_warnings(&revision);
            let rev_id = revision.id;
            let rev_rate = revision.rate;
            let summary = format!(
                "第 {} 版 · {} 帧{}{} · 已检查音画",
                revision.number,
                revision.frames,
                if revision.overlays.is_empty() { String::new() } else { format!(" · {} 轨画面", revision.track_count()) },
                if revision.captions.is_empty() { String::new() } else { format!(" · {} 字幕", revision.captions.len()) },
            );

            let mut result = if compact {
                let mut body = format_revision_digest(&project, &revision);
                if !proof_frames.is_empty() {
                    let _ = writeln!(body, "Proof frames: {:?}", proof_frames);
                }
                if !warnings.is_empty() {
                    let _ = writeln!(body, "Warnings: {}", warnings.join("；"));
                }
                Outcome::plain(summary, body.trim_end().to_owned())
            } else {
                Outcome::text(
                    summary,
                    json!({
                        "ok": true,
                        "verified": true,
                        "revision": revision,
                        "proof_frames": proof_frames,
                        "warnings": warnings,
                    }),
                )
            };

            render(engines, workspace, &project, revision).await?;
            if !proof_frames.is_empty() {
                let movie = workspace.revision_dir(rev_id).join("preview.mp4");
                let tile_px = if compact { 240 } else { 320 };
                if let Ok(strip) = media::storyboard_sized(engines, &movie, &workspace.dir, &proof_frames, rev_rate, proof_frames.len().min(4), tile_px).await {
                    result.push_jpeg(strip);
                }
            }
            Ok(result)
        }
        _ => anyhow::bail!("此工具无法使用"),
    }
}

async fn expand_high_level_ops(
    engines: &Engines,
    provider: &Provider,
    workspace: &Workspace,
    project: &Project,
    payload: &mut ApplyEditPayload,
) -> anyhow::Result<()> {
    if (payload.keep_segments.is_some() || payload.cut_segments.is_some())
        && let Some(prev) = project.current()
    {
        let mut clears: Vec<Operation> = prev
            .clips
            .iter()
            .map(|c| Operation::Remove { clip_id: c.id.to_string() })
            .collect();
        clears.append(&mut payload.operations);
        payload.operations = clears;
    }

    if let Some(keep) = payload.keep_segments.take() {
        anyhow::ensure!(!keep.segments.is_empty(), "keep_segments 至少需要 1 个台词段号");
        let aid = match keep.asset_id.as_deref() {
            Some(raw) => project.resolve_asset_id(raw)?,
            None => project.assets.first().context("工程还没有视频素材")?.id,
        };
        let asset = project.asset(aid)?;
        let alias = project.asset_alias(aid);
        let tr = ensure_asset_transcript(engines, provider, workspace, project, aid).await?;
        let pad = keep.pad_frames.clamp(0, 60);
        for (idx, seg_id) in keep.segments.iter().copied().enumerate() {
            let seg = tr.segments.iter().find(|s| s.id == seg_id)
                .with_context(|| format!("在 {alias} 的转写中找不到第 #{seg_id} 段台词"))?;
            let in_f = (seg.start_frame - pad).clamp(0, asset.frames - 1);
            let out_f = (seg.end_frame + pad).clamp(in_f + 1, asset.frames);
            let scale = if keep.punch_in && idx % 2 == 1 { 1.12 } else { 1.0 };
            payload.operations.push(Operation::Append {
                asset_id: alias.clone(),
                in_frame: in_f,
                out_frame: out_f,
                scale,
                focus_x: 50,
                focus_y: if keep.punch_in { 44 } else { 50 },
                speed: 1.0,
                gain_db: 0.0,
                transition_in: None,
            });
        }
    }

    if let Some(cut) = payload.cut_segments.take() {
        anyhow::ensure!(!cut.segments.is_empty(), "cut_segments 至少需要 1 个台词段号");
        let aid = match cut.asset_id.as_deref() {
            Some(raw) => project.resolve_asset_id(raw)?,
            None => project.assets.first().context("工程还没有视频素材")?.id,
        };
        let asset = project.asset(aid)?;
        let alias = project.asset_alias(aid);
        let tr = ensure_asset_transcript(engines, provider, workspace, project, aid).await?;
        let pad = cut.pad_frames.clamp(0, 60);
        let mut excluded: Vec<(i64, i64)> = Vec::new();
        for seg_id in cut.segments {
            let seg = tr.segments.iter().find(|s| s.id == seg_id)
                .with_context(|| format!("在 {alias} 的转写中找不到第 #{seg_id} 段台词"))?;
            let s = (seg.start_frame + pad).min(seg.end_frame - 1).max(0);
            let e = (seg.end_frame - pad).max(s + 1).min(asset.frames);
            excluded.push((s, e));
        }
        excluded.sort_unstable();
        if let Some(rev) = project.current() {
            let mut tl_ranges = Vec::new();
            for clip in rev.clips.iter().filter(|c| c.asset_id == aid) {
                for &(es, ee) in &excluded {
                    let ov_s = es.max(clip.in_frame);
                    let ov_e = ee.min(clip.out_frame);
                    if ov_s < ov_e {
                        let ts = clip.start_frame + ((ov_s - clip.in_frame) as f64 / f64::from(clip.speed)).round() as i64;
                        let te = (clip.start_frame + ((ov_e - clip.in_frame) as f64 / f64::from(clip.speed)).round() as i64)
                            .max(ts + 1)
                            .min(clip.end_frame());
                        tl_ranges.push(FrameSpan { start_frame: ts, end_frame: te });
                    }
                }
            }
            if !tl_ranges.is_empty() {
                payload.operations.insert(0, Operation::RemoveRanges { ranges: tl_ranges });
            }
        } else {
            let mut cursor = 0;
            for (es, ee) in excluded {
                if cursor < es {
                    payload.operations.push(Operation::Append {
                        asset_id: alias.clone(),
                        in_frame: cursor,
                        out_frame: es,
                        scale: 1.0,
                        focus_x: 50,
                        focus_y: 50,
                        speed: 1.0,
                        gain_db: 0.0,
                        transition_in: None,
                    });
                }
                cursor = cursor.max(ee);
            }
            if cursor < asset.frames {
                payload.operations.push(Operation::Append {
                    asset_id: alias,
                    in_frame: cursor,
                    out_frame: asset.frames,
                    scale: 1.0,
                    focus_x: 50,
                    focus_y: 50,
                    speed: 1.0,
                    gain_db: 0.0,
                    transition_in: None,
                });
            }
        }
    }

    if let Some(trim) = payload.trim_silences.take() {
        let rate = project.rate.context("工程还没有帧率")?;
        let fps = rate.native_fps();
        let min_q = trim.min_quiet_ms.max(150);
        let pad_ms = trim.pad_ms.min(min_q / 3);

        if let Some(rev) = project.current() {
            let dry = audio::original(&workspace.revision_dir(rev.id), project, rev)
                .context("当前时间线不含原声，无法自动裁切静音")?;
            let analysis = audio::analyze(engines, &dry, 0, 600_000).await?;
            let mut ranges = Vec::new();
            for (qs, qe) in analysis.quiet_ms {
                if qe.saturating_sub(qs) >= min_q {
                    let cs = qs + pad_ms;
                    let ce = qe.saturating_sub(pad_ms);
                    if ce > cs {
                        let fs = ((f64::from(cs) / 1000.0) * fps).round() as i64;
                        let fe = ((f64::from(ce) / 1000.0) * fps).round() as i64;
                        let fs = fs.clamp(0, rev.frames - 1);
                        let fe = fe.clamp(fs + 1, rev.frames);
                        if fe > fs && !(fs == 0 && fe == rev.frames) {
                            ranges.push(FrameSpan { start_frame: fs, end_frame: fe });
                        }
                    }
                }
            }
            if !ranges.is_empty() {
                payload.operations.insert(0, Operation::RemoveRanges { ranges });
            }
        } else {
            let aid = match trim.asset_id.as_deref() {
                Some(raw) => project.resolve_asset_id(raw)?,
                None => project.assets.first().context("工程还没有视频素材")?.id,
            };
            let asset = project.asset(aid)?;
            let alias = project.asset_alias(aid);
            let analysis = audio::analyze(engines, &workspace.source_path(asset), 0, 600_000).await?;
            let mut quiet_frames: Vec<(i64, i64)> = Vec::new();
            for (qs, qe) in analysis.quiet_ms {
                if qe.saturating_sub(qs) >= min_q {
                    let cs = qs + pad_ms;
                    let ce = qe.saturating_sub(pad_ms);
                    if ce > cs {
                        let fs = (((f64::from(cs) / 1000.0) * fps).round() as i64).clamp(0, asset.frames - 1);
                        let fe = (((f64::from(ce) / 1000.0) * fps).round() as i64).clamp(fs + 1, asset.frames);
                        quiet_frames.push((fs, fe));
                    }
                }
            }
            quiet_frames.sort_unstable();
            let mut cursor = 0;
            for (qs, qe) in quiet_frames {
                if cursor < qs {
                    payload.operations.push(Operation::Append {
                        asset_id: alias.clone(),
                        in_frame: cursor,
                        out_frame: qs,
                        scale: 1.0,
                        focus_x: 50,
                        focus_y: 50,
                        speed: 1.0,
                        gain_db: 0.0,
                        transition_in: None,
                    });
                }
                cursor = cursor.max(qe);
            }
            if cursor < asset.frames {
                payload.operations.push(Operation::Append {
                    asset_id: alias,
                    in_frame: cursor,
                    out_frame: asset.frames,
                    scale: 1.0,
                    focus_x: 50,
                    focus_y: 50,
                    speed: 1.0,
                    gain_db: 0.0,
                    transition_in: None,
                });
            }
        }
    }
    Ok(())
}

/// Diff-aware visual proof sampler: focuses on newly added or modified cut transitions,
/// modified multi-track overlays, and evenly spread modified captions across the entire timeline.
fn collect_proof_frames(prev: Option<&Revision>, revision: &Revision, mode: ProofMode) -> Vec<i64> {
    if revision.frames <= 0 || mode == ProofMode::None {
        return Vec::new();
    }
    let last = revision.frames - 1;
    if mode == ProofMode::Overview {
        let count = 8usize.min(revision.frames as usize);
        let mut frames: Vec<i64> = if count == 1 {
            vec![0]
        } else {
            (0..count).map(|i| (i as i64 * last) / (count as i64 - 1)).collect()
        };
        frames.sort_unstable();
        frames.dedup();
        return frames;
    }

    let mut picks = Vec::new();
    let mut push = |f: i64| {
        let clamped = f.clamp(0, last);
        if !picks.contains(&clamped) && picks.len() < 8 {
            picks.push(clamped);
        }
    };

    push(revision.focus_frame);
    if revision.focus_frame > 0 {
        push(revision.focus_frame - 1);
    }

    // Check changed/new cut points across ALL spine clips (not just the first 2!).
    let prev_cuts: HashSet<(Uuid, i64)> = prev
        .map(|p| p.clips.iter().skip(1).map(|c| (c.asset_id, c.in_frame)).collect())
        .unwrap_or_default();
    let changed_cuts: Vec<i64> = revision
        .clips
        .iter()
        .skip(1)
        .filter(|c| !prev_cuts.contains(&(c.asset_id, c.in_frame)))
        .map(|c| c.start_frame)
        .collect();
    for cut_f in spread_sample(&changed_cuts, 3) {
        if cut_f > 0 {
            push(cut_f - 1);
        }
        push(cut_f);
    }

    // Check changed/new multi-track overlays across ALL tracks.
    let changed_ovs: Vec<i64> = revision
        .overlays
        .iter()
        .filter(|ov| prev.is_none_or(|p| !p.overlays.contains(ov)))
        .map(|ov| (ov.start_frame + ov.end_frame) / 2)
        .collect();
    for f in spread_sample(&changed_ovs, 2) {
        push(f);
    }

    // Check changed/new captions spread across start, middle, and end (not just captions[0]!).
    let changed_caps: Vec<i64> = revision
        .captions
        .iter()
        .filter(|cap| prev.is_none_or(|p| !p.captions.contains(cap)))
        .map(|cap| (cap.start_frame + cap.end_frame) / 2)
        .collect();
    for f in spread_sample(&changed_caps, 3) {
        push(f);
    }

    push(0);
    push(last);
    picks.sort_unstable();
    picks.dedup();
    picks.truncate(8);
    picks
}

fn spread_sample(items: &[i64], max_picks: usize) -> Vec<i64> {
    if items.len() <= max_picks {
        return items.to_vec();
    }
    if max_picks <= 1 {
        return vec![items[items.len() / 2]];
    }
    (0..max_picks)
        .map(|i| items[(i * (items.len() - 1)) / (max_picks - 1)])
        .collect()
}

/// Unified 4-tool definitions for the Responses API fallback (matching the 4 core Pi extension tools).
fn definitions() -> Vec<Value> {
    fn object(properties: Value, required: &[&str]) -> Value {
        json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false})
    }
    fn function(name: &str, description: &str, parameters: Value) -> Value {
        json!({"type": "function", "name": name, "description": description, "strict": false, "parameters": parameters})
    }
    let id_ref = json!({"type": "string", "description": "Short alias like 'a1', 'c1', 'ov1', 'cap1', 's1', 'img1', 'v1', 'current', or UUID."});
    let frame = json!({"type": "integer", "minimum": 0});
    let pos_frame = json!({"type": "integer", "minimum": 1});
    let span = object(json!({"start_frame": frame, "end_frame": pos_frame}), &["start_frame", "end_frame"]);

    vec![
        function(
            "inspect_project",
            "Read compact project digest (assets a1..aN, timeline clips c1..cN, multi-track overlays ov1..ovN, captions, sounds).",
            object(json!({"detail": {"type": "string", "enum": ["compact", "json"]}}), &[]),
        ),
        function(
            "view_frames",
            "Inspect video visuals: omit `frames` for a frame-labeled storyboard grid, or pass `frames` (1-8 indexes) for exact single frames.",
            object(
                json!({
                    "target": {"type": "string", "enum": ["source", "timeline"]},
                    "id": id_ref,
                    "frames": {"type": "array", "minItems": 1, "maxItems": 8, "items": frame},
                    "start_frame": frame,
                    "end_frame": pos_frame,
                    "count": {"type": "integer", "minimum": 1, "maximum": 25},
                    "cols": {"type": "integer", "minimum": 1, "maximum": 5}
                }),
                &[],
            ),
        ),
        function(
            "transcribe_audio",
            "Transcribe speech into compact frame-aligned lines (#1 [fS..E] text). Pass `words_for` only for segment IDs needing word-level frames.",
            object(
                json!({
                    "target": {"type": "string", "enum": ["source", "timeline"]},
                    "id": id_ref,
                    "language": {"type": "string"},
                    "force": {"type": "boolean"},
                    "words_for": {"type": "array", "items": {"type": "integer", "minimum": 1}}
                }),
                &[],
            ),
        ),
        function(
            "apply_edit",
            "Apply non-destructive multi-track timeline edits, transcript-based cuts, auto-captions, overlays, and audio mix.",
            json!({
                "type": "object",
                "properties": {
                    "expected_revision": {"type": ["string", "null"]},
                    "canvas": {"type": "string", "enum": ["native", "16:9", "9:16", "1:1", "3:4", "4:3"]},
                    "keep_segments": object(json!({
                        "asset_id": id_ref,
                        "segments": {"type": "array", "items": {"type": "integer", "minimum": 1}},
                        "pad_frames": frame,
                        "punch_in": {"type": "boolean"}
                    }), &["segments"]),
                    "cut_segments": object(json!({
                        "asset_id": id_ref,
                        "segments": {"type": "array", "items": {"type": "integer", "minimum": 1}},
                        "pad_frames": frame
                    }), &["segments"]),
                    "trim_silences": object(json!({
                        "asset_id": id_ref,
                        "min_quiet_ms": {"type": "integer", "minimum": 150},
                        "pad_ms": frame
                    }), &[]),
                    "auto_captions": object(json!({
                        "max_chars": {"type": "integer", "minimum": 6, "maximum": 60},
                        "style": {"type": "string", "enum": ["subtitle", "title", "callout"]},
                        "position": {"type": "string", "enum": ["top", "center", "bottom"]},
                        "color": {"type": "string", "enum": ["white", "yellow", "cream", "black"]},
                        "highlight_keywords": {"type": "array", "items": {"type": "string"}}
                    }), &[]),
                    "operations": {"type": "array", "items": {"type": "object"}},
                    "overlay_ops": {"type": "array", "items": {"type": "object"}},
                    "caption_ops": {"type": "array", "items": {"type": "object"}},
                    "cue_ops": {"type": "array", "items": {"type": "object"}},
                    "source_gain_db": {"type": "number"},
                    "duck_music": {"type": "boolean"},
                    "proof": {"type": "string", "enum": ["changed", "overview", "none"]},
                    "ranges_hint": {"type": "array", "items": span}
                }
            }),
        ),
    ]
}

// Keep OverlayMode used warning-free in tests/imports.
const _: Option<OverlayMode> = None;
