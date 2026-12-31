use std::{
    collections::HashSet,
    env,
    fmt::{self, Write as _},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    application::{
        edit::{
            ApplyEditPayload, EditResultContent, apply_generated_captions,
            expand_high_level_ops, parse_legacy_edit_arguments,
            preload_transcripts_for_revision, render_edit_result,
        },
        locate::ERR_PROJECT_MISMATCH,
        speech::{
            self as speech_app,
            index::{
                self as speech_index, SpeechIndexBuildRequest, SpeechIndexPageRequest,
            },
            natural::{self, NaturalAnalysisRecord, NaturalAnalysisRequest},
            SpeechApplicationError, SpeechApplicationErrorCode,
        },
    },
    audio::{
        self, catalog,
        windows::{
            AUDIO_WINDOWS_SCHEMA_VERSION, AnalysisWindow, EventKind, SourceSpan,
            WindowPlanRequest, WindowWord, WindowedTranscriptInput, plan_windows,
        },
    },
    cover::{self, Artwork, Design, Generation, Ratio},
    media::{self, Engines},
    preview_tasks::worker as preview_worker,
    project::{
        self, Asset, Edit,
        MAX_ASSETS, OverlayMode, Project, Revision,
        Selection, Status, ToolStep, Turn, TurnUsage,
    },
    render as video_render,
    review::{
        self as review_service, audition::SeamAuditionSideLabel, SeamAudioInput,
        SeamPriorReviewInput, SeamReviewOptions,
    },
    session,
    speech::{
        self as speech_ir, SpeechEditRequest, SpeechFrameRange, SpeechPauseContext,
        SpeechProtectedRange, SpeechRecordingDemoRange, SpeechRhythmMode,
        SpeechRhythmPolicy, SpeechSpeakerProfile,
    },
    store::Workspace,
    time::Rate,
    transcribe::{self, LocalBackendConfig, TranscribePolicy, Transcript},
};

pub(crate) mod codex;

pub const MAX_VIDEO_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const INSTRUCTIONS: &str = concat!("\
You are the video editing agent in Cutline. Reply concisely in the user's language.
", include_str!("../extensions/conversation.md"), "
Core workflow & token discipline:
- Use short aliases (`a1`, `c1`, `ov1`, `cap1`, `s1`, `img1`, `v1`, `current`) everywhere instead of copying UUIDs.
- For speech/talking-head edits, call `transcribe_audio` (compact line format) and prefer `keep_segments`, `cut_segments`, `trim_silences`, `remove_ranges`, and `auto_captions` inside `apply_edit` so deterministic engine code computes frame numbers and subtitles cleanly.
- For visual pacing or reframing (`16:9`/`9:16`/`1:1`/`3:4`), scan with `view_frames` (default contact-sheet grid) and check specific cut frames via `frames: [...]` only when needed.
- Multi-track: `clips` is Track 1 (primary magnetic spine); `overlays` / `overlay_ops` place unlimited upper video/graphic tracks (`track: 1, 2, 3...`, with optional `speed`, `scale`, `focus_x/y`, and `gain_db` >= -90 to enable upper-track audio). Cutting Track 1 automatically ripples existing upper tracks, captions, and synced SFX.
- Prefer incremental `caption_ops`, `overlay_ops`, and `cue_ops` (`add`/`patch`/`remove`) over rewriting unchanged items. Set `proof: \"none\"` on pure text/typo patches when visual re-inspection is unnecessary.
- Only report an edit complete after `apply_edit` succeeds.");

const MAX_ROUNDS: usize = 24;
const MAX_CALLS: usize = 48;

#[derive(Clone)]
pub(crate) enum ChatMode {
    Standard,
    Codex(codex::Selection),
    // A saved connection disappeared or changed billing method. Don't send
    // project data to the next available provider without a new selection.
    Reselect,
}

#[derive(Clone)]
pub struct Provider {
    client: Client,
    endpoint: Url,
    key: Option<String>,
    pub model: String,
    pub image_model: String,
    pub(crate) chat: ChatMode,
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
        Ok(Self { client, endpoint, key, model, image_model, chat: ChatMode::Standard })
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
    if let ChatMode::Codex(choice) = &provider.chat {
        return codex::run(choice, &input, &tools, provider, engines, workspace, turn.id).await;
    }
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
            let arguments = call["arguments"].as_str().and_then(|raw| serde_json::from_str(raw).ok());
            let (_, content) = run_editor_tool(name, arguments, &tools, provider, engines, workspace, turn.id).await?;
            results.push(json!({"type": "function_call_output", "call_id": call_id, "output": content}));
        }
        input.extend(output);
        input.extend(results);
    }
    unreachable!("last round cannot schedule tools")
}

// Both direct runtimes are limited to the same four tools. Never dispatch a
// model-supplied name to an unadvertised Pi/CLI handler (e.g. media import).
async fn run_editor_tool(
    name: &str, mut arguments: Option<Value>, tools: &[Value], provider: &Provider,
    engines: &Engines, workspace: &Workspace, turn_id: Uuid,
) -> anyhow::Result<(bool, Vec<Value>)> {
    let step_id = Uuid::new_v4();
    workspace.start_step(turn_id, ToolStep {
        id: step_id, tool: name.into(), status: Status::Running, summary: String::new(), detail: None,
    }).await.context("无法保存工具记录")?;
    if let Some(Value::Object(obj)) = &mut arguments {
        obj.entry("compact").or_insert(json!(true));
    }
    let outcome = match arguments {
        _ if !tools.iter().any(|tool| tool["name"] == name) => Err(anyhow::anyhow!("此工具无法使用")),
        Some(args) => use_tool(name, args, provider, engines, workspace, turn_id).await,
        None => Err(anyhow::anyhow!("工具参数不是有效的 JSON")),
    };
    let success = outcome.is_ok();
    let (summary, content) = match outcome {
        Ok(outcome) => outcome.into_responses(),
        Err(error) => {
            let message = error.to_string();
            (message.clone(), vec![responses_text(json!({"ok": false, "error": message}))])
        }
    };
    let status = if success { Status::Done } else { Status::Failed };
    workspace.finish_step(turn_id, step_id, status, summary, None).await.context("无法保存工具结果")?;
    Ok((success, content))
}

fn format_selection_compact(project: &Project, selection: Selection) -> String {
    match selection {
        Selection::Source { asset_id, start_frame, end_frame } => {
            format!("source {} frames {start_frame}..{end_frame} (end exclusive)", project.asset_alias(asset_id))
        }
        Selection::Caption { revision_id, caption_id, start_frame, end_frame } => {
            let Ok(rev) = project.revision(revision_id) else { return "unavailable caption".into() };
            let Some((index, cap)) = rev.captions.iter().enumerate().find(|(_, c)| c.id == caption_id)
                else { return "unavailable caption".into() };
            format!("v{} caption cap{} {} at {start_frame}..{end_frame}. Target only this caption via caption_ops unless explicitly asked to cut video.",
                rev.number, index + 1, json!(cap.text))
        }
        Selection::Overlay { revision_id, overlay_id, start_frame, end_frame } => {
            let Ok(rev) = project.revision(revision_id) else { return "unavailable overlay".into() };
            let Some(index) = rev.overlays.iter().position(|o| o.id == overlay_id)
                else { return "unavailable overlay".into() };
            format!("v{} overlay ov{} at {start_frame}..{end_frame}. Target only this overlay via overlay_ops unless explicitly asked to cut video.",
                rev.number, index + 1)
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
    let selections: Vec<_> = turn.selections().collect();
    let mut context = match selections.as_slice() {
        [] => turn.user.clone(),
        [selection] => format!(
            "{}\n\n[Attached selection: {}]",
            turn.user,
            format_selection_compact(project, *selection)
        ),
        selections => {
            let mut text = format!("{}\n\n[Attached selections:", turn.user);
            for (index, selection) in selections.iter().enumerate() {
                let _ = write!(
                    text,
                    "\n{}. {}",
                    index + 1,
                    format_selection_compact(project, *selection)
                );
            }
            text.push(']');
            text
        }
    };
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
        "cur={:?}|rev={}|a={}|tr={tr_mask}|s={}|art={}|cov={}|ws={:?}|wsf={}",
        project.current,
        project.revisions.len(),
        project.assets.len(),
        project.sounds.len(),
        project.artwork.len(),
        project.covers.len(),
        project.workspace_dir,
        project.workspace_files.len(),
    )
}

/// Build an ultra-compact plain-text project digest using short IDs (`a1`, `c1`, `ov1`, `cap1`, `s1`, `img1`, `v1`).
pub fn compact_project_digest(workspace: &Workspace, project: &Project) -> String {
    crate::application::inspect::compact_project_digest(workspace, project)
}

pub fn format_revision_digest(project: &Project, rev: &Revision) -> String {
    crate::application::inspect::format_revision_digest(project, rev)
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
    crate::application::inspect::project_view(workspace, project)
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
        has_audio: info.has_audio, cuts, samples, external_path: None, workspace_rel: None,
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

pub(crate) async fn import_dropped_file(
    engines: &Engines,
    workspace: &Workspace,
    path: PathBuf,
) -> anyhow::Result<()> {
    anyhow::ensure!(path.is_absolute(), "请从本机文件夹拖入文件");
    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_ascii_lowercase();
    let kind = match ext.as_str() {
        "mp4" | "mov" | "mkv" | "webm" => ImportMediaKind::Video,
        "mp3" | "m4a" | "aac" | "wav" | "ogg" | "flac" => ImportMediaKind::Sound,
        "png" | "jpg" | "jpeg" => ImportMediaKind::Artwork,
        _ => anyhow::bail!("请选择视频、音频或图片；要导入文件夹，请在输入框下方选择工作区"),
    };
    import_media_file(engines, workspace, None, path, kind, None, true).await?;
    Ok(())
}

async fn import_local_media(
    engines: &Engines,
    workspace: &Workspace,
    turn_id: Uuid,
    req: ImportMediaRequest,
) -> anyhow::Result<Outcome> {
    let raw = PathBuf::from(req.path.trim());
    anyhow::ensure!(!raw.as_os_str().is_empty(), "请提供文件路径");
    let resolved = if raw.is_absolute() {
        raw
    } else {
        let in_work = workspace.work_dir().join(&raw);
        if in_work.is_file() {
            in_work
        } else if let Some(ws_dir) = workspace.snapshot().await.workspace_dir
            && ws_dir.join(&raw).is_file()
        {
            ws_dir.join(&raw)
        } else {
            in_work
        }
    };
    import_media_file(engines, workspace, Some(turn_id), resolved, req.kind, req.name, req.compact).await
}

async fn import_media_file(
    engines: &Engines,
    workspace: &Workspace,
    turn_id: Option<Uuid>,
    resolved: PathBuf,
    kind: ImportMediaKind,
    name: Option<String>,
    compact: bool,
) -> anyhow::Result<Outcome> {
    let meta = tokio::fs::metadata(&resolved).await.context("找不到文件或没有读取权限")?;
    anyhow::ensure!(meta.is_file(), "请选择普通文件");
    let file_name = resolved.file_name().and_then(|n| n.to_str()).unwrap_or("imported");
    let display_name: String = name.as_deref().unwrap_or(file_name)
        .chars().filter(|c| !c.is_control()).take(120).collect();
    anyhow::ensure!(!display_name.trim().is_empty(), "无效文件名");
    match kind {
        ImportMediaKind::Video => {
            anyhow::ensure!(workspace.read(|p| p.assets.len()).await < MAX_ASSETS, "每个项目最多导入 {MAX_ASSETS} 个素材");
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
            if compact {
                Ok(Outcome::plain(summary.clone(), format!("{alias}: \"{}\" ({}f, {}x{}, audio={})", asset.name, asset.frames, asset.width, asset.height, asset.has_audio)))
            } else {
                let path = workspace.source_path(&asset);
                Ok(Outcome::text(summary, json!({"ok": true, "kind": "video", "alias": alias, "asset_id": asset.id, "asset": asset, "path": path})))
            }
        }
        ImportMediaKind::Sound => {
            anyhow::ensure!(meta.len() > 0 && meta.len() <= audio::MAX_BYTES as u64, "音频不能为空或超过 64 MiB");
            let bytes = tokio::fs::read(&resolved).await.context("读取音频文件失败")?;
            let input = audio::Input { name: display_name, bytes, credit: None, synth: None, workspace_rel: None };
            let sound = audio::import(engines, workspace, input, turn_id).await?;
            let updated = workspace.snapshot().await;
            let alias = updated.sound_alias(sound.id);
            let summary = format!("导入声音 {alias} ({}) · {} ms", sound.name, sound.analysis.duration_ms);
            if compact {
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
            if compact {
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
    // `arguments` is still mutable because other tools normalize fields in place.
    let project = workspace.snapshot().await;
    match name {
        "inspect_project" => {
            let result = crate::application::inspect::inspect_project_value(
                crate::application::inspect::ProjectContext::new(workspace, &project),
                &arguments,
            )
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            Ok(match result.content {
                crate::application::inspect::InspectProjectContent::CompactText(text) => {
                    Outcome::plain(result.summary, text)
                }
                crate::application::inspect::InspectProjectContent::Json(value) => {
                    Outcome::text(result.summary, value)
                }
            })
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
            let mut payload: ApplyEditPayload = parse_legacy_edit_arguments(arguments, &project)?;

            // Expand high-level deterministic operations (keep_segments / cut_segments / trim_silences) into frame-exact Operations!
            expand_high_level_ops(engines, provider, workspace, &project, &mut payload).await?;

            let auto_captions = payload.auto_captions.take();
            let proof_mode = payload.proof;
            let compact = payload.compact;

            let turn = project.turns.last().filter(|turn| turn.id == turn_id).context("对话已切换")?;
            let mut revision = project::plan_base(
                &project,
                turn,
                Edit {
                    expected_revision: payload.expected_revision.take(),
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
                auto_captions.is_some(),
            )?;

            if let Some(spec) = &auto_captions {
                let transcripts =
                    preload_transcripts_for_revision(engines, provider, workspace, &project, &revision)
                        .await?;
                apply_generated_captions(&project, &mut revision, &transcripts, spec)?;
            }

            let view = render_edit_result(&project, project.current(), &revision, proof_mode, compact);
            let rev_id = revision.id;
            let rev_rate = revision.rate;
            let proof_frames = view.proof_frames.clone();
            let summary = view.summary;
            let mut result = match view.content {
                EditResultContent::CompactText(text) => Outcome::plain(summary, text),
                EditResultContent::Json(value) => Outcome::text(summary, value),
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

mod pi_speech {
    use super::*;
    use serde::de::Error as _;
    use std::fs as std_fs;

    const MAX_SPEECH_INDEX_PAGE_LIMIT: usize = 50;
    const DEFAULT_SPEECH_INDEX_PAGE_LIMIT: usize = 10;
    const MAX_SPEECH_CANDIDATE_PAGE_LIMIT: usize = 100;
    const DEFAULT_SPEECH_CANDIDATE_PAGE_LIMIT: usize = 20;
    const MAX_INLINE_ADOPTED_CANDIDATES: usize = 32;
    const MAX_INLINE_EVIDENCE_GAPS: usize = 64;
    const MAX_AUDIO_WINDOW_MS: u32 = 600_000;
    const AUTO_WINDOW_MS: u32 = 60_000;
    const AUTO_WINDOW_OVERLAP_MS: u32 = 2_000;
    const LOCAL_ACOUSTIC_PAUSE_CONFIDENCE: f32 = 0.95;

    #[derive(Debug, Clone)]
    pub struct ToolFailure {
        pub code: String,
        pub message: String,
        pub retryable: bool,
        pub details: Value,
        pub commit: Option<Value>,
    }

    impl ToolFailure {
        fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
            Self {
                code: code.into(),
                message: message.into(),
                retryable: false,
                details: json!({}),
                commit: None,
            }
        }

        fn retryable(mut self, retryable: bool) -> Self {
            self.retryable = retryable;
            self
        }

        fn details(mut self, details: Value) -> Self {
            self.details = details;
            self
        }

        fn with_commit(mut self, commit: Option<Value>) -> Self {
            self.commit = commit;
            self
        }

        fn cancelled() -> Self {
            Self::new("cancelled", "操作已中止")
                .retryable(true)
                .details(json!({"reason": "cancelled", "speech_code": "cancelled"}))
        }
    }

    impl fmt::Display for ToolFailure {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(&self.message)
        }
    }

    impl std::error::Error for ToolFailure {}

    fn invalid_request(message: impl Into<String>) -> ToolFailure {
        ToolFailure::new("invalid_request", message)
            .details(json!({"reason": "invalid_request", "speech_code": "invalid_request"}))
    }

    fn invalid_request_reason(message: impl Into<String>, reason: &str) -> ToolFailure {
        ToolFailure::new("invalid_request", message)
            .details(json!({"reason": reason, "speech_code": "invalid_request"}))
    }

    fn ensure_not_cancelled(cancel: Option<&CancellationToken>) -> Result<(), ToolFailure> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            Err(ToolFailure::cancelled())
        } else {
            Ok(())
        }
    }

    enum SpeechCommitAwait<T> {
        Finished(T),
        Cancelled,
    }

    /// Lock-free evidence for this exact request_id. Deliberately never takes
    /// the T07 directory lock (lookup_commit would deadlock against a pinned
    /// commit future that already holds that non-reentrant lock).
    fn commit_evidence_without_lock(workspace: &Workspace, request_id: &str) -> bool {
        let ledger_path = workspace.dir.join(session::COMMIT_LEDGER_FILE);
        match std_fs::symlink_metadata(&ledger_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return true,
            Ok(metadata) if !metadata.file_type().is_file() => return true,
            Ok(_) => match std_fs::read(&ledger_path) {
                Err(_) => return true,
                Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                    Ok(value) => {
                        let object = value.as_object();
                        let valid_envelope = object.is_some_and(|object| {
                            object.len() == 2
                                && object.contains_key("schema_version")
                                && object.contains_key("requests")
                                && object["schema_version"].as_u64()
                                    == Some(u64::from(session::COMMIT_LEDGER_SCHEMA_VERSION))
                                && object["requests"].is_object()
                        });
                        if !valid_envelope {
                            // Semantically malformed ledger: wait for T07's
                            // authoritative corrupt-ledger error.
                            return true;
                        }
                        let requests =
                            value["requests"].as_object().expect("validated object");
                        for (id, record) in requests {
                            if !valid_commit_record_shape(record) || session::validate_request_id(id).is_err() {
                                return true;
                            }
                            if id == request_id {
                                return true;
                            }
                        }
                    }
                    // Corrupt JSON ledger: wait for T07's authoritative error
                    // rather than cancelling around an uncertain commit state.
                    Err(_) => return true,
                },
            },
        }
        let journal_dir = workspace.dir.join(session::COMMIT_JOURNAL_DIR);
        match std_fs::symlink_metadata(&journal_dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
            Ok(metadata) if !metadata.file_type().is_dir() => return true,
            Ok(_) => {}
        }
        let entries = match std_fs::read_dir(&journal_dir) {
            Ok(entries) => entries,
            Err(_) => return true,
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return true;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Some(key) = name.strip_suffix(".json") else {
                return true;
            };
            let Ok(file_type) = entry.file_type() else {
                return true;
            };
            if !file_type.is_file() {
                return true;
            }
            let Ok(bytes) = std_fs::read(entry.path()) else {
                return true;
            };
            let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                return true;
            };
            let Some(object) = value.as_object() else {
                return true;
            };
            let valid_envelope = object.len() == 4
                && object.contains_key("schema_version")
                && object.contains_key("request_id")
                && object.contains_key("state")
                && object.contains_key("record")
                && object["schema_version"].as_u64()
                    == Some(u64::from(session::COMMIT_LEDGER_SCHEMA_VERSION))
                && matches!(object["state"].as_str(), Some("pending" | "committed"))
                && valid_commit_record_shape(&object["record"]);
            let Some(entry_request_id) = object.get("request_id").and_then(Value::as_str) else {
                return true;
            };
            if !valid_envelope
                || session::validate_request_id(entry_request_id).is_err()
                || session::request_id_key(entry_request_id) != key
            {
                // Any malformed journal entry makes load_commit_state return
                // corrupt/host-storage; keep the live future to report it.
                return true;
            }
            if entry_request_id == request_id {
                return true;
            }
        }
        false
    }

    fn valid_commit_record_shape(value: &Value) -> bool {
        let Some(object) = value.as_object() else {
            return false;
        };
        if object.len() != 4
            || !object.contains_key("parent")
            || !object.contains_key("content")
            || !object.contains_key("revision_id")
            || !object.contains_key("revision_number")
        {
            return false;
        }
        let parent_ok = object["parent"].is_null()
            || object["parent"]
                .as_str()
                .is_some_and(|parent| Uuid::parse_str(parent).is_ok());
        let revision_ok = object["revision_id"]
            .as_str()
            .is_some_and(|id| Uuid::parse_str(id).is_ok());
        let number_ok = object["revision_number"]
            .as_u64()
            .is_some_and(|number| number > 0 && usize::try_from(number).is_ok());
        parent_ok && object["content"].is_string() && revision_ok && number_ok
    }

    /// Mirror C06 K3 cancellation semantics around T07 without ever acquiring
    /// the directory lock while the pinned commit future may hold or wait for
    /// it. If lock-free evidence (our journal record, committed ledger entry,
    /// or corrupt ledger) proves the commit started/needs an authoritative
    /// result, keep awaiting the live future; otherwise return Cancelled and
    /// drop the not-yet-started future safely (T07 has no await between
    /// acquiring the directory lock and writing the pending journal, so a
    /// paused pre-journal future has written nothing).
    async fn await_speech_commit<T, F>(
        future: F,
        workspace: &Arc<Workspace>,
        request_id: &str,
        cancel: &CancellationToken,
    ) -> SpeechCommitAwait<T>
    where
        F: Future<Output = T>,
    {
        let mut future = Box::pin(future);
        loop {
            tokio::select! {
                biased;
                result = future.as_mut() => return SpeechCommitAwait::Finished(result),
                _ = cancel.cancelled() => {
                    if commit_evidence_without_lock(workspace, request_id) {
                        return SpeechCommitAwait::Finished(future.as_mut().await);
                    }
                    return SpeechCommitAwait::Cancelled;
                }
            }
        }
    }

    pub fn tool_is_speech_request(name: &str, arguments: &Value) -> bool {
        match name {
            "inspect_project" => arguments.get("speech").is_some_and(|value| !value.is_null()),
            "apply_edit" => {
                arguments.get("speech").is_some_and(|value| !value.is_null())
                    || arguments.get("schema").is_some_and(|value| !value.is_null())
            }
            _ => false,
        }
    }

    pub fn tool_requires_commit(name: &str, arguments: &Value) -> bool {
        if name != "apply_edit" {
            return false;
        }
        if arguments.get("schema").and_then(Value::as_str) == Some(speech_ir::SPEECH_EDIT_SCHEMA_V1) {
            return true;
        }
        arguments
            .get("speech")
            .and_then(|value| value.get("action"))
            .and_then(Value::as_str)
            == Some("apply_pause_candidate")
    }

    pub async fn use_tool(
        name: &str,
        arguments: Value,
        provider: &Provider,
        engines: &Engines,
        workspace: &Arc<Workspace>,
        turn_id: Uuid,
        cancel: CancellationToken,
    ) -> anyhow::Result<Outcome> {
        if tool_is_speech_request(name, &arguments) {
            // Speech commits use the application service instead of plan_base.
            if tool_requires_commit(name, &arguments) {
                workspace.read(|project| {
                    let turn = project.turns.last().filter(|turn| turn.id == turn_id).context("对话已切换")?;
                    turn.check_edit_references(project.current)
                }).await.map_err(|error| invalid_request_reason(error.to_string(), "edit_reference_conflict"))?;
            }
            return dispatch_speech(name, arguments, engines, workspace, cancel)
                .await
                .map_err(anyhow::Error::new);
        }
        if cancel.is_cancelled() {
            return Err(anyhow::Error::new(ToolFailure::cancelled()));
        }
        let legacy = super::use_tool(
            name,
            arguments,
            provider,
            engines,
            workspace.as_ref(),
            turn_id,
        );
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(anyhow::Error::new(ToolFailure::cancelled())),
            result = legacy => result,
        }
    }

    async fn dispatch_speech(
        name: &str,
        arguments: Value,
        engines: &Engines,
        workspace: &Arc<Workspace>,
        cancel: CancellationToken,
    ) -> Result<Outcome, ToolFailure> {
        ensure_not_cancelled(Some(&cancel))?;
        match name {
            "inspect_project" => {
                let (action, input, _compact) = parse_speech_action(
                    &arguments,
                    &["speech_index", "speech_candidates", "speech_review", "speech_audition"],
                    "inspect_project",
                )?;
                dispatch_speech_read(&action, input, engines, workspace, cancel).await
            }
            "apply_edit" => {
                if arguments.get("speech").is_some_and(|value| !value.is_null()) {
                    if arguments.get("schema").is_some_and(|value| !value.is_null()) {
                        return Err(invalid_request_reason(
                            "apply_edit 不能同时提交口播动作与 cutline.speech.v1",
                            "mixed_speech_protocol",
                        ));
                    }
                    let (action, input, compact) = parse_speech_action(
                        &arguments,
                        &[
                            "speech_index_build",
                            "speech_analyze",
                            "apply_pause_candidate",
                            "speech_preview_retry",
                        ],
                        "apply_edit",
                    )?;
                    dispatch_speech_write(&action, input, engines, workspace, cancel, compact).await
                } else {
                    handle_speech_apply_edit(&arguments, engines, workspace, cancel).await
                }
            }
            _ => Err(invalid_request(format!("工具 {name} 不支持口播请求"))),
        }
    }

    async fn dispatch_speech_read(
        action: &str,
        input: Value,
        engines: &Engines,
        workspace: &Arc<Workspace>,
        cancel: CancellationToken,
    ) -> Result<Outcome, ToolFailure> {
        match action {
            "speech_index" => handle_speech_index(&input, workspace, &cancel).await,
            "speech_candidates" => handle_speech_candidates(&input, workspace, &cancel).await,
            "speech_review" => handle_speech_review(&input, workspace, &cancel).await,
            "speech_audition" => handle_speech_audition(&input, engines, workspace, &cancel).await,
            _ => Err(invalid_request_reason(
                format!("inspect_project 不支持口播动作 {action}"),
                "speech_action_not_allowed",
            )),
        }
    }

    async fn dispatch_speech_write(
        action: &str,
        input: Value,
        engines: &Engines,
        workspace: &Arc<Workspace>,
        cancel: CancellationToken,
        outer_compact: bool,
    ) -> Result<Outcome, ToolFailure> {
        match action {
            "speech_index_build" => handle_speech_index_build(&input, workspace, &cancel).await,
            "speech_analyze" => handle_speech_analyze(&input, engines, workspace, &cancel).await,
            "apply_pause_candidate" => {
                handle_apply_pause_candidate(&input, engines, workspace, &cancel, outer_compact).await
            }
            "speech_preview_retry" => {
                handle_speech_preview_retry(&input, engines, workspace, &cancel).await
            }
            _ => Err(invalid_request_reason(
                format!("apply_edit 不支持口播动作 {action}"),
                "speech_action_not_allowed",
            )),
        }
    }

    fn parse_speech_action(
        arguments: &Value,
        allowed: &[&str],
        tool: &str,
    ) -> Result<(String, Value, bool), ToolFailure> {
        let object = arguments
            .as_object()
            .ok_or_else(|| invalid_request("工具参数需要对象"))?;
        let compact = match object.get("compact") {
            None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err(invalid_request("compact 必须是布尔值")),
        };
        for key in object.keys() {
            if key != "speech" && key != "compact" {
                return Err(invalid_request_reason(
                    format!("{tool} 口播请求不能混入手动字段 {key}"),
                    "mixed_manual_fields",
                ));
            }
        }
        let speech = object
            .get("speech")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid_request("speech 需要对象"))?;
        for key in speech.keys() {
            if key != "action" && key != "input" {
                return Err(invalid_request_reason(
                    format!("speech 含未知字段 {key}"),
                    "unknown_field",
                ));
            }
        }
        let action = speech
            .get("action")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| invalid_request("speech.action 需要非空字符串"))?
            .to_owned();
        if !allowed.contains(&action.as_str()) {
            return Err(invalid_request_reason(
                format!("{tool} 不支持口播动作 {action}"),
                "speech_action_not_allowed",
            ));
        }
        let mut input = match speech.get("input") {
            None => json!({}),
            Some(Value::Object(_)) => speech["input"].clone(),
            Some(_) => return Err(invalid_request("speech.input 需要对象")),
        };
        if action != "apply_pause_candidate"
            && let Some(object) = input.as_object_mut()
        {
            object.entry("compact").or_insert(json!(compact));
        }
        Ok((action, input, compact))
    }

    fn de_non_null_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match Option::<String>::deserialize(deserializer)? {
            Some(value) => Ok(Some(value)),
            None => Err(D::Error::custom("可选字段不能为 null；请省略该字段")),
        }
    }

    fn de_non_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
    where
        D: serde::Deserializer<'de>,
        T: Deserialize<'de>,
    {
        match Option::<T>::deserialize(deserializer)? {
            Some(value) => Ok(Some(value)),
            None => Err(D::Error::custom("可选字段不能为 null；请省略该字段")),
        }
    }

    fn default_index_limit() -> usize {
        DEFAULT_SPEECH_INDEX_PAGE_LIMIT
    }

    fn default_candidate_limit() -> usize {
        DEFAULT_SPEECH_CANDIDATE_PAGE_LIMIT
    }

    fn default_review_limit() -> usize {
        review_service::REVIEW_PAGE_DEFAULT_LIMIT
    }

    fn default_true() -> bool {
        true
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SpeechIndexBuildInput {
        #[serde(default, deserialize_with = "de_non_null_string")]
        project_id: Option<String>,
        expected_revision: Value,
        #[serde(default, deserialize_with = "de_non_null_string")]
        snapshot_id: Option<String>,
        #[serde(default, deserialize_with = "de_non_null_string")]
        language: Option<String>,
        #[serde(default)]
        compact: bool,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SpeechIndexInput {
        index_snapshot: String,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_index_limit")]
        limit: usize,
        #[serde(default, deserialize_with = "de_non_null_string")]
        clip_id: Option<String>,
        #[serde(default)]
        compact: bool,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SpeechAnalyzeInput {
        #[serde(default, deserialize_with = "de_non_null_string")]
        project_id: Option<String>,
        expected_revision: String,
        index_snapshot: String,
        #[serde(default, deserialize_with = "de_non_null_string")]
        mode: Option<String>,
        #[serde(default, deserialize_with = "de_non_null")]
        audio_windows: Option<Value>,
        #[serde(default, deserialize_with = "de_non_null")]
        recording_demo_ranges: Option<Value>,
        #[serde(default, deserialize_with = "de_non_null")]
        protected_ranges: Option<Value>,
        #[serde(default, deserialize_with = "de_non_null")]
        speaker_profiles: Option<Value>,
        #[serde(default, deserialize_with = "de_non_null")]
        pause_contexts: Option<Value>,
        #[serde(default, deserialize_with = "de_non_null")]
        policy: Option<Value>,
        #[serde(default = "default_true")]
        auto_audio: bool,
        #[serde(default)]
        compact: bool,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SpeechCandidatesInput {
        #[serde(default, deserialize_with = "de_non_null_string")]
        project_id: Option<String>,
        index_snapshot: String,
        #[serde(default, deserialize_with = "de_non_null_string")]
        analysis_id: Option<String>,
        #[serde(default, deserialize_with = "de_non_null_string")]
        kind: Option<String>,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_candidate_limit")]
        limit: usize,
        #[serde(default)]
        compact: bool,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ApplyPauseCandidateInput {
        project_id: String,
        expected_revision: String,
        index_snapshot: String,
        request_id: String,
        candidate_id: String,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SpeechReviewInput {
        version: String,
        #[serde(default, deserialize_with = "de_non_null_string")]
        project_id: Option<String>,
        #[serde(default, deserialize_with = "de_non_null_string")]
        seam_id: Option<String>,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_review_limit")]
        limit: usize,
        #[serde(default, deserialize_with = "de_non_null")]
        prior_review: Option<Value>,
        #[serde(default, deserialize_with = "de_non_null_string")]
        prior_review_fingerprint: Option<String>,
        #[serde(default, deserialize_with = "de_non_null")]
        audio: Option<Value>,
        #[serde(default)]
        compact: bool,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SpeechAuditionInput {
        version: String,
        #[serde(default, deserialize_with = "de_non_null_string")]
        project_id: Option<String>,
        seam_id: String,
        #[serde(default, deserialize_with = "de_non_null")]
        context_ms: Option<u32>,
        #[serde(default, deserialize_with = "de_non_null_string")]
        side: Option<String>,
        #[serde(default)]
        compact: bool,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SpeechPreviewRetryInput {
        version: String,
        #[serde(default, deserialize_with = "de_non_null_string")]
        project_id: Option<String>,
        #[serde(default)]
        compact: bool,
    }

    fn parse_typed<T: for<'de> Deserialize<'de>>(input: &Value, action: &str) -> Result<T, ToolFailure> {
        if !input.is_object() {
            return Err(invalid_request(format!("{action} 需要 input 对象")));
        }
        serde_json::from_value(input.clone())
            .map_err(|_| invalid_request(format!("{action} 的 input 参数无效")))
    }

    fn parse_nested<T: for<'de> Deserialize<'de>>(
        value: Option<&Value>,
        action: &str,
    ) -> Result<Option<T>, ToolFailure> {
        match value {
            None => Ok(None),
            Some(value) => serde_json::from_value(value.clone())
                .map(Some)
                .map_err(|_| invalid_request(format!("{action} 的嵌套参数无效"))),
        }
    }

    fn is_safe_identifier(raw: &str, max_bytes: usize) -> bool {
        !raw.is_empty()
            && raw.len() <= max_bytes
            && raw.trim() == raw
            && !raw.chars().any(char::is_control)
    }

    fn validate_snapshot_id(raw: &str, field: &str) -> Result<(), ToolFailure> {
        if !is_safe_identifier(raw, speech_app::MAX_SPEECH_IDENTIFIER_LEN) {
            return Err(invalid_request_reason(
                format!("{field} 不能为空、含首尾空白/控制字符或超过最大长度"),
                "invalid_identifier",
            ));
        }
        Ok(())
    }

    fn validate_fixed_revision_string(raw: &str, field: &str) -> Result<(), ToolFailure> {
        if raw.trim().is_empty()
            || raw.trim() != raw
            || raw.chars().any(char::is_control)
            || matches!(
                raw.to_ascii_lowercase().as_str(),
                "null" | "none" | "empty" | "current" | "latest"
            )
        {
            return Err(invalid_request_reason(
                format!("{field} 必须是固定版本号或版本 UUID；不接受空值、current/latest 或伪 null"),
                "non_fixed_expected_revision",
            ));
        }
        Ok(())
    }

    fn validate_expected_revision_value(
        value: &Value,
        field: &str,
        allow_null: bool,
    ) -> Result<(), ToolFailure> {
        match value {
            Value::Null if allow_null => Ok(()),
            Value::String(raw) => validate_fixed_revision_string(raw, field),
            _ => Err(invalid_request_reason(
                format!(
                    "{field} 必须是固定版本号/UUID{}",
                    if allow_null { " 或显式 JSON null（仅空时间线）" } else { "" }
                ),
                "invalid_expected_revision",
            )),
        }
    }

    fn validate_optional_project_id(
        project: &Project,
        raw: Option<&str>,
        field: &str,
    ) -> Result<(), ToolFailure> {
        if let Some(raw) = raw {
            let parsed = Uuid::parse_str(raw).map_err(|_| {
                invalid_request_reason(format!("{field} 需要有效的 UUID"), "invalid_project_uuid")
            })?;
            if parsed != project.id {
                return Err(ToolFailure::new(
                    ERR_PROJECT_MISMATCH,
                    "项目身份不匹配",
                )
                .details(json!({
                    "reason": "project_id_mismatch",
                    "field": field,
                    "speech_code": "project_mismatch",
                })));
            }
        }
        Ok(())
    }

    fn validate_required_project_id(
        project: &Project,
        raw: &str,
        field: &str,
    ) -> Result<(), ToolFailure> {
        validate_optional_project_id(project, Some(raw), field)
    }

    fn resolve_fixed_revision(
        project: &Project,
        raw: &str,
        field: &str,
    ) -> Result<Uuid, ToolFailure> {
        validate_fixed_revision_string(raw, field)?;
        project.resolve_revision_id(raw).map_err(|_| {
            ToolFailure::new("revision_not_found", "找不到指定的剪辑版本").details(json!({
                "reason": "revision_not_found",
                "field": field,
                "speech_code": "revision_not_found",
            }))
        })
    }

    fn safe_token(raw: &str, max_bytes: usize) -> Option<&str> {
        (!raw.is_empty()
            && raw.len() <= max_bytes
            && !raw.chars().any(char::is_control)
            && raw
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
        .then_some(raw)
    }

    fn copy_safe_scalar(target: &mut serde_json::Map<String, Value>, key: &str, value: &Value) {
        match value {
            Value::Bool(_) | Value::Null => {
                target.insert(key.to_owned(), value.clone());
            }
            Value::Number(number) if number.is_i64() || number.is_u64() => {
                target.insert(key.to_owned(), value.clone());
            }
            Value::String(text) if text.len() <= 256 && !text.chars().any(char::is_control) => {
                target.insert(key.to_owned(), value.clone());
            }
            _ => {}
        }
    }

    fn safe_frame_range(value: &Value) -> Option<Value> {
        let object = value.as_object()?;
        let start = object.get("start_frame")?.as_i64()?;
        let end = object.get("end_frame")?.as_i64()?;
        Some(json!({"start_frame": start, "end_frame": end}))
    }

    fn sanitize_speech_context(context: &Value) -> serde_json::Map<String, Value> {
        let mut details = serde_json::Map::new();
        let Some(object) = context.as_object() else {
            return details;
        };
        for key in [
            "reason",
            "state",
            "field",
            "candidate_id",
            "analysis_id",
            "snapshot_id",
            "request_id",
            "expected_revision",
            "resolved_revision_id",
            "snapshot_resolved_revision_id",
            "revision_id",
            "parent_revision_id",
            "revision_number",
            "available_versions",
            "project_unchanged",
            "retryable",
            "committed",
            "seams_repaired",
            "cache_code",
            "transcribe_code",
            "backend",
            "mode",
            "kind",
            "existing_kind",
            "existing_revision_id",
            "clip",
            "first",
            "last_inclusive",
            "join",
            "amount",
            "edit_index",
            "source_id",
            "asset_id",
            "snapshot_revision_id",
            "current_revision_id",
            "protection_code",
            "lock_id",
            "repairable",
            "repair_action",
            "source",
        ] {
            if let Some(value) = object.get(key) {
                copy_safe_scalar(&mut details, key, value);
            }
        }
        if let Some(reason) = details.get("reason").and_then(Value::as_str)
            && safe_token(reason, 96).is_none()
        {
            details.remove("reason");
        }
        for key in [
            "source_range",
            "timeline_range",
            "removed_source_range",
            "removed_timeline_range",
            "recoverable_source_range",
            "pause_source_range",
            "gap_source_range",
        ] {
            if let Some(value) = object.get(key).and_then(safe_frame_range) {
                details.insert(key.to_owned(), value);
            }
        }
        if let Some(value) = object.get("object").and_then(Value::as_object) {
            let mut safe = serde_json::Map::new();
            for key in [
                "kind",
                "id",
                "clip_id",
                "caption_id",
                "overlay_id",
                "source",
                "reason",
                "lock_id",
            ] {
                if let Some(item) = value.get(key) {
                    copy_safe_scalar(&mut safe, key, item);
                }
            }
            if !safe.is_empty() {
                details.insert("object".to_owned(), Value::Object(safe));
            }
        }
        details
    }

    fn speech_error_message(
        code: SpeechApplicationErrorCode,
        reason: Option<&str>,
    ) -> &'static str {
        match reason {
            Some("no_timeline") | Some("no_main_track_clips") => {
                "当前项目还没有可索引的时间线，请先建立初始明确版本或转写源素材"
            }
            Some("asset_without_audio") | Some("source_audio_missing") => {
                "源素材没有音频轨，无法转写或建立口播索引"
            }
            Some("cache_missing") | Some("legacy_cache_unverified") | Some("cache_incomplete") => {
                "没有可用的可信源转写，请先对源素材执行本地转写"
            }
            Some("cache_identity_mismatch") | Some("config_fingerprint_mismatch") => {
                "转写缓存身份或配置已变化，请重新转写后建立新索引"
            }
            Some("revision_not_current") | Some("revision_geometry_changed")
            | Some("source_changed") | Some("asset_frames_changed")
            | Some("transcript_digest_mismatch") | Some("cache_corrupt") => {
                "口播索引已过期或源/转写已变化，请对当前固定版本重新构建索引"
            }
            Some("missing_word_timing") => {
                "转写缺少词级时间，不能执行逐词删除；已保留原句并返回缺口原因"
            }
            Some("locked_region") => "目标位于锁定或人工保护区域，已拒绝修改",
            Some("parent_conflict") | Some("resolved_parent_mismatch") => {
                "版本已变化，请读取当前版本并用新的固定父版重试"
            }
            Some("request_id_reused_with_different_content") => "请求号已用于不同内容的编辑",
            Some("candidate_not_found") => "找不到指定的口播候选，请重新读取候选列表",
            Some("analysis_not_found") => "找不到指定的自然模式分析记录",
            Some("unknown_snapshot") | Some("analysis_not_found_snapshot") => {
                "找不到指定的口播索引快照，请先建立或读取索引"
            }
            _ => match code {
                SpeechApplicationErrorCode::UnknownSnapshot => "找不到指定的口播索引快照",
                SpeechApplicationErrorCode::InvalidSnapshot => "口播索引快照无效或缺少可信证据",
                SpeechApplicationErrorCode::InvalidTiming => "口播时间/词安全窗口不满足约束",
                SpeechApplicationErrorCode::InvalidRequest => "口播请求或候选无效",
                SpeechApplicationErrorCode::ProjectMismatch => "项目身份不匹配",
                SpeechApplicationErrorCode::RevisionNotFound => "找不到指定的剪辑版本",
                SpeechApplicationErrorCode::StaleRevision
                | SpeechApplicationErrorCode::StaleSnapshot => "口播索引或父版本已过期",
                SpeechApplicationErrorCode::LockedRegion => "目标位于锁定或人工保护区域",
                SpeechApplicationErrorCode::Conflict
                | SpeechApplicationErrorCode::SnapshotConflict => "口播状态或请求号冲突",
                SpeechApplicationErrorCode::StoreLocked => "Cutline 数据目录正被另一个进程使用",
                SpeechApplicationErrorCode::CorruptRecord => "口播记录损坏，已拒绝处理",
                SpeechApplicationErrorCode::Storage => "无法写入口播记录",
                SpeechApplicationErrorCode::InvalidPlan => "无法在项目上执行口播编辑",
                SpeechApplicationErrorCode::AssetMappingMissing
                | SpeechApplicationErrorCode::AssetMappingInvalid => "索引素材映射无效或缺失",
            },
        }
    }

    fn speech_error_to_failure(error: SpeechApplicationError) -> ToolFailure {
        let reason = error
            .context
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let retryable = error
            .context
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(matches!(
                error.code,
                SpeechApplicationErrorCode::Storage | SpeechApplicationErrorCode::StoreLocked
            ));
        let mut details = sanitize_speech_context(&error.context);
        details.insert("speech_code".into(), json!(error.code.as_str()));
        if !details.contains_key("reason") {
            details.insert("reason".into(), json!(error.code.as_str()));
        }
        if let Some(speech_error) = &error.speech_error {
            details.insert("speech_error_code".into(), json!(speech_error.code.as_str()));
            if speech_error.path.len() <= 128
                && !speech_error.path.chars().any(char::is_control)
            {
                details.insert("speech_error_path".into(), json!(speech_error.path));
            }
            for (key, value) in sanitize_speech_context(&speech_error.context) {
                details.entry(key).or_insert(value);
            }
        }
        let commit = if error
            .context
            .get("committed")
            .and_then(Value::as_bool)
            == Some(true)
        {
            let revision_id = error
                .context
                .get("revision_id")
                .and_then(Value::as_str)
                .and_then(|raw| Uuid::parse_str(raw).ok());
            let revision_number = error
                .context
                .get("revision_number")
                .and_then(Value::as_u64);
            let request_id = error
                .context
                .get("request_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            match (revision_id, revision_number, request_id) {
                (Some(revision_id), Some(revision_number), Some(request_id)) => Some(json!({
                    "request_id": request_id,
                    "committed": true,
                    "revision_id": revision_id,
                    "revision_number": revision_number,
                    "replayed": false,
                    "preview_state": "failed",
                })),
                _ => None,
            }
        } else {
            None
        };
        ToolFailure::new(
            error.code.as_str(),
            speech_error_message(error.code, reason.as_deref()),
        )
        .retryable(retryable)
        .details(Value::Object(details))
        .with_commit(commit)
    }

    fn review_error_to_failure(error: review_service::ReviewError) -> ToolFailure {
        let mut details = sanitize_speech_context(&error.context);
        let code = error.code.as_str().to_owned();
        details.insert("review_code".into(), json!(code));
        if !details.contains_key("reason") {
            details.insert("reason".into(), json!(error.code.as_str()));
        }
        ToolFailure::new(
            error.code.as_str(),
            error.code.safe_message(),
        )
        .retryable(error.retryable)
        .details(Value::Object(details))
    }

    fn preview_state_name(state: project::PreviewState) -> &'static str {
        match state {
            project::PreviewState::Saved => "saved",
            project::PreviewState::Pending => "pending",
            project::PreviewState::Generating => "generating",
            project::PreviewState::Playable => "playable",
            project::PreviewState::Failed => "failed",
        }
    }

    async fn settle_speech_preview(
        engines: &Engines,
        workspace: &Arc<Workspace>,
        revision_id: Uuid,
        replayed: bool,
        cancel: Option<&CancellationToken>,
    ) -> (String, Option<Value>) {
        let report = if replayed {
            preview_worker::inspect_preview(workspace, revision_id).await
        } else {
            preview_worker::generate_preview_cancellable(
                engines,
                workspace.clone(),
                revision_id,
                cancel.cloned().unwrap_or_default(),
            )
            .await
        };
        match report {
            Ok(report) => {
                let error = report.error.map(|error| {
                    json!({"code": error.code, "message": error.message})
                });
                (preview_state_name(report.state).to_owned(), error)
            }
            Err(_) => (
                "failed".to_owned(),
                Some(json!({"code": "preview_failed", "message": "预览生成失败"})),
            ),
        }
    }

    fn commit_json(
        request_id: &str,
        revision_id: Uuid,
        revision_number: usize,
        replayed: bool,
        preview_state: &str,
        preview_error: &Option<Value>,
    ) -> Value {
        let mut commit = json!({
            "request_id": request_id,
            "committed": true,
            "revision_id": revision_id,
            "revision_number": revision_number,
            "replayed": replayed,
            "preview_state": preview_state,
        });
        if let Some(error) = preview_error {
            commit["preview_error"] = error.clone();
        }
        commit
    }

    fn extract_speech_presentation(input: &Value) -> Result<(Value, bool), ToolFailure> {
        let Some(map) = input.as_object() else {
            return Err(invalid_request("apply_edit.input 需要对象"));
        };
        let mut stripped = map.clone();
        match stripped.remove("proof") {
            None => {}
            Some(Value::String(raw)) if matches!(raw.as_str(), "changed" | "overview" | "none") => {}
            Some(_) => {
                return Err(invalid_request_reason(
                    "apply_edit.proof 必须为 changed/overview/none",
                    "invalid_speech_presentation",
                ))
            }
        }
        let compact = match stripped.remove("compact") {
            None => false,
            Some(Value::Bool(flag)) => flag,
            Some(_) => return Err(invalid_request("apply_edit.compact 必须是布尔值")),
        };
        Ok((Value::Object(stripped), compact))
    }

    async fn handle_speech_apply_edit(
        input: &Value,
        engines: &Engines,
        workspace: &Arc<Workspace>,
        cancel: CancellationToken,
    ) -> Result<Outcome, ToolFailure> {
        ensure_not_cancelled(Some(&cancel))?;
        let snapshot = workspace.snapshot().await;
        let (strict_input, compact) = extract_speech_presentation(input)?;
        let parsed = speech_ir::parse_speech_request_value(&strict_input).map_err(|_| {
            invalid_request_reason(
                "口播请求无效或混入手动剪辑字段",
                "invalid_speech_request",
            )
        })?;
        let requested_project = Uuid::parse_str(&parsed.project_id).map_err(|_| {
            invalid_request_reason("project_id 需要有效的 UUID", "invalid_project_uuid")
        })?;
        if requested_project != snapshot.id {
            return Err(ToolFailure::new(ERR_PROJECT_MISMATCH, "项目身份不匹配").details(
                json!({"reason": "project_id_mismatch", "speech_code": "project_mismatch"}),
            ));
        }
        let revision_id =
            resolve_fixed_revision(&snapshot, &parsed.expected_revision, "expected_revision")?;
        validate_snapshot_id(&parsed.index_snapshot, "index_snapshot")?;
        session::validate_request_id(&parsed.request_id).map_err(|_| {
            invalid_request_reason("apply_edit.request_id 无效", "invalid_request_id")
        })?;
        let normalized = SpeechEditRequest {
            schema: parsed.schema,
            project_id: snapshot.id.to_string(),
            expected_revision: revision_id.to_string(),
            index_snapshot: parsed.index_snapshot,
            request_id: parsed.request_id,
            edits: parsed.edits,
        };
        let normalized_value = serde_json::to_value(&normalized)
            .map_err(|_| invalid_request("无法序列化口播请求"))?;
        let request_id = normalized.request_id.clone();
        ensure_not_cancelled(Some(&cancel))?;
        let outcome = match await_speech_commit(
            speech_app::submit_speech_edit_value(workspace, &normalized_value),
            workspace,
            &request_id,
            &cancel,
        )
        .await
        {
            SpeechCommitAwait::Finished(Ok(outcome)) => outcome,
            SpeechCommitAwait::Finished(Err(error)) => {
                return Err(speech_error_to_failure(error));
            }
            SpeechCommitAwait::Cancelled => return Err(ToolFailure::cancelled()),
        };
        let snapshot_after = workspace.snapshot().await;
        let revision = snapshot_after
            .revision(outcome.revision_id)
            .cloned()
            .map_err(|_| {
                let commit = commit_json(
                    &request_id,
                    outcome.revision_id,
                    outcome.revision_number,
                    outcome.replayed,
                    "failed",
                    &None,
                );
                ToolFailure::new("storage", "已提交版本无法在项目清单中读回")
                    .retryable(true)
                    .details(json!({
                        "committed": true,
                        "revision_id": outcome.revision_id,
                        "revision_number": outcome.revision_number,
                        "speech_code": "storage",
                        "reason": "committed_revision_unavailable",
                    }))
                    .with_commit(Some(commit))
            })?;
        let (preview_state, preview_error) =
            settle_speech_preview(engines, workspace, outcome.revision_id, outcome.replayed, Some(&cancel)).await;
        let commit = commit_json(
            &outcome.request_id,
            outcome.revision_id,
            outcome.revision_number,
            outcome.replayed,
            &preview_state,
            &preview_error,
        );
        let summary = format!(
            "口播剪辑 · 第 {} 版 · {} 帧{}{}",
            outcome.revision_number,
            revision.frames,
            if outcome.replayed { " · 重放原提交" } else { "" },
            if outcome.seams_repaired { " · 接缝记录已修复" } else { "" },
        );
        if preview_state == "failed" {
            return Err(ToolFailure::new(
                "preview_failed",
                format!("版本 {} 已提交，但预览生成失败", outcome.revision_id),
            )
            .retryable(true)
            .details(json!({
                "committed": true,
                "revision_id": outcome.revision_id,
                "revision_number": outcome.revision_number,
                "replayed": outcome.replayed,
                "preview_state": "failed",
                "preview_error": preview_error,
                "speech_code": "preview_failed",
                "reason": "preview_failed",
            }))
            .with_commit(Some(commit)));
        }
        let result = json!({
            "ok": true,
            "kind": "speech_edit",
            "schema": speech_ir::SPEECH_EDIT_SCHEMA_V1,
            "request_id": outcome.request_id,
            "project_id": outcome.project_id,
            "snapshot_id": outcome.snapshot_id,
            "parent_revision": outcome.parent_revision_id.to_string(),
            "parent_revision_id": outcome.parent_revision_id,
            "revision_id": outcome.revision_id,
            "revision_number": outcome.revision_number,
            "frames": revision.frames,
            "rate": revision.rate,
            "replayed": outcome.replayed,
            "seams_repaired": outcome.seams_repaired,
            "current_revision_id": outcome.current_revision_id,
            "version_count": outcome.version_count,
            "asset_map_digest": outcome.asset_map_digest,
            "operations": outcome.operations,
            "seam_records": outcome.seam_records,
            "join_records": outcome.join_records,
            "preview_state": preview_state,
            "preview_error": preview_error,
            "commit": commit,
        });
        if compact {
            Ok(Outcome::plain(
                summary,
                format!(
                    "speech_edit v{} frames={} revision_id={} revision_number={} request_id={} replayed={} seams={} joins={} preview_state={}",
                    outcome.revision_number,
                    revision.frames,
                    outcome.revision_id,
                    outcome.revision_number,
                    outcome.request_id,
                    outcome.replayed,
                    outcome.seam_records.len(),
                    outcome.join_records.len(),
                    preview_state,
                ),
            ))
        } else {
            Ok(Outcome::text(summary, result))
        }
    }

    async fn handle_speech_index_build(
        input: &Value,
        workspace: &Arc<Workspace>,
        cancel: &CancellationToken,
    ) -> Result<Outcome, ToolFailure> {
        ensure_not_cancelled(Some(cancel))?;
        let parsed: SpeechIndexBuildInput = parse_typed(input, "speech_index_build")?;
        validate_expected_revision_value(&parsed.expected_revision, "expected_revision", true)?;
        if let Some(snapshot_id) = &parsed.snapshot_id {
            validate_snapshot_id(snapshot_id, "snapshot_id")?;
        }
        if let Some(language) = &parsed.language
            && (language.trim().is_empty()
                || language.len() > 64
                || language.chars().any(char::is_control))
        {
            return Err(invalid_request("speech_index_build.language 无效"));
        }
        let snapshot = workspace.snapshot().await;
        validate_optional_project_id(&snapshot, parsed.project_id.as_deref(), "project_id")?;
        let resolved_revision_id = match &parsed.expected_revision {
            Value::Null => {
                if snapshot.revisions.is_empty() {
                    return Err(ToolFailure::new(
                        "revision_not_found",
                        "当前项目还没有时间线版本，请先转写源素材并建立明确的初始版本",
                    )
                    .details(json!({
                        "reason": "no_timeline",
                        "speech_code": "revision_not_found",
                        "available_versions": 0,
                        "project_unchanged": true,
                    })));
                }
                return Err(invalid_request_reason(
                    "当前项目已有时间线；请显式提供固定版本号或 UUID 构建口播索引",
                    "non_fixed_expected_revision",
                ));
            }
            Value::String(raw) => match snapshot.resolve_revision_id(raw) {
                Ok(id) => id,
                Err(_) => {
                    let reason = if snapshot.revisions.is_empty() {
                        "no_timeline"
                    } else {
                        "revision_not_found"
                    };
                    return Err(ToolFailure::new(
                        "revision_not_found",
                        if reason == "no_timeline" {
                            "当前项目还没有时间线版本，请先转写源素材并建立明确的初始版本"
                        } else {
                            "找不到指定的固定版本；请先读取项目当前版本"
                        },
                    )
                    .details(json!({
                        "reason": reason,
                        "speech_code": "revision_not_found",
                        "available_versions": snapshot.revisions.len(),
                        "project_unchanged": true,
                    })));
                }
            },
            _ => return Err(invalid_request("expected_revision 参数无效")),
        };
        let revision = snapshot
            .revision(resolved_revision_id)
            .cloned()
            .map_err(|_| ToolFailure::new("revision_not_found", "找不到指定的固定版本"))?;
        if revision.clips.is_empty() {
            return Err(ToolFailure::new(
                "revision_not_found",
                "当前版本没有主轨片段，不能建立口播索引；请先创建包含音频源素材的版本",
            )
            .details(json!({
                "reason": "no_main_track_clips",
                "speech_code": "invalid_snapshot",
                "revision_id": resolved_revision_id,
                "project_unchanged": true,
            })));
        }
        let snapshot_id = parsed.snapshot_id.clone().unwrap_or_else(|| {
            format!(
                "idx-v{}-{}",
                revision.number,
                &crate::session::publish::sha256_hex(resolved_revision_id.as_bytes())[..8]
            )
        });
        validate_snapshot_id(&snapshot_id, "snapshot_id")?;
        let mut language = parsed.language.clone();
        if language.is_none() {
            let mut inferred: Option<Option<String>> = None;
            let mut consistent = true;
            let mut seen_assets = std::collections::BTreeSet::new();
            for clip in &revision.clips {
                if !seen_assets.insert(clip.asset_id) {
                    continue;
                }
                let cache_path = workspace.asset_transcript_path(clip.asset_id);
                let Ok(bytes) = std_fs::read(cache_path) else {
                    continue;
                };
                let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                let entry_language = match value.get("key").and_then(|key| key.get("language")) {
                    Some(Value::String(text)) => Some(text.clone()),
                    Some(Value::Null) | None => None,
                    Some(_) => {
                        consistent = false;
                        break;
                    }
                };
                if let Some(previous) = &inferred {
                    if previous != &entry_language {
                        consistent = false;
                        break;
                    }
                } else {
                    inferred = Some(entry_language);
                }
            }
            if consistent {
                language = inferred.flatten();
            }
        }
        let request = SpeechIndexBuildRequest {
            snapshot_id: snapshot_id.clone(),
            project_id: snapshot.id,
            revision: resolved_revision_id.to_string(),
            language,
            policy: TranscribePolicy::local_only(),
            backend: LocalBackendConfig::from_env(),
        };
        let built = natural::build_and_register_natural_index(workspace, request)
            .await
            .map_err(speech_error_to_failure)?;
        ensure_not_cancelled(Some(cancel))?;
        let record = speech_app::load_speech_index(workspace, &snapshot_id)
            .map_err(speech_error_to_failure)?
            .ok_or_else(|| {
                ToolFailure::new("storage", "索引写入后无法重新读取")
                    .retryable(true)
                    .details(json!({"reason": "index_read_after_write_failed"}))
            })?;
        let (clips, sentences, words, degraded_sentences) = {
            let mut sentences = 0usize;
            let mut words = 0usize;
            let mut degraded = 0usize;
            for clip in &built.document.clips {
                for sentence in &clip.sentences {
                    sentences += 1;
                    if sentence.degraded {
                        degraded += 1;
                    }
                    words += sentence.words.len();
                }
            }
            (built.document.clips.len(), sentences, words, degraded)
        };
        let summary = format!(
            "口播索引 {} 已建立 · 版本 {} · {} 恢复候选",
            snapshot_id,
            revision.number,
            built.restore_candidates.candidates.len()
        );
        let result = json!({
            "snapshot_id": built.document.snapshot_id,
            "project_id": built.document.project_id,
            "revision_id": resolved_revision_id,
            "revision_number": revision.number,
            "revision_frames": record.binding.as_ref().map(|binding| binding.revision_frames),
            "rate": record.timing.rate,
            "binding_fingerprint": built.binding.fingerprint,
            "asset_map_digest": built.binding.asset_map_digest,
            "clips": clips,
            "sentences": sentences,
            "words": words,
            "degraded_sentences": degraded_sentences,
            "gap_count": built.document.gaps.len(),
            "joins": joins_summary(&built),
            "restore_candidate_count": built.restore_candidates.candidates.len(),
            "restore_candidates_verified": built.restore_candidates.committed_record_verified,
        });
        if parsed.compact {
            Ok(Outcome::plain(
                summary,
                format!(
                    "index={} revision_id={} version={} clips={} sentences={} words={} gaps={} restore_candidates={} binding={}",
                    built.document.snapshot_id,
                    resolved_revision_id,
                    revision.number,
                    clips,
                    sentences,
                    words,
                    built.document.gaps.len(),
                    built.restore_candidates.candidates.len(),
                    built.binding.fingerprint,
                ),
            ))
        } else {
            Ok(Outcome::text(summary, result))
        }
    }

    fn joins_summary(built: &speech_index::BuiltSpeechIndex) -> Value {
        Value::Array(
            built
                .snapshot
                .joins
                .iter()
                .map(|join| {
                    json!({
                        "id": join.id,
                        "left_source": join.left_source,
                        "right_source": join.right_source,
                        "breath_available": join.breath_available,
                        "state": join.state,
                        "locked": join.locked,
                        "protected": join.protected,
                    })
                })
                .collect(),
        )
    }

    fn joins_from_record(record: &speech_app::SpeechIndexRecord) -> Value {
        Value::Array(
            record
                .snapshot
                .joins
                .iter()
                .map(|join| {
                    let timing = record.timing.joins.iter().find(|item| item.id == join.id);
                    json!({
                        "id": join.id,
                        "left_source": join.left_source,
                        "right_source": join.right_source,
                        "breath_available": join.breath_available,
                        "state": join.state,
                        "locked": join.locked,
                        "protected": join.protected,
                        "timeline_frame": timing.map(|item| item.timeline_frame),
                        "left_source_frame": timing.map(|item| item.left_source_frame),
                        "right_source_frame": timing.map(|item| item.right_source_frame),
                        "recoverable_source_range": timing.map(|item| {
                            SpeechFrameRange::new(
                                item.recoverable_source_start_frame,
                                item.recoverable_source_end_frame,
                            )
                        }),
                    })
                })
                .collect(),
        )
    }

    async fn handle_speech_index(
        input: &Value,
        workspace: &Arc<Workspace>,
        cancel: &CancellationToken,
    ) -> Result<Outcome, ToolFailure> {
        ensure_not_cancelled(Some(cancel))?;
        let parsed: SpeechIndexInput = parse_typed(input, "speech_index")?;
        validate_snapshot_id(&parsed.index_snapshot, "index_snapshot")?;
        if parsed.limit == 0 || parsed.limit > MAX_SPEECH_INDEX_PAGE_LIMIT {
            return Err(invalid_request_reason(
                format!("speech_index.limit 需在 1..={MAX_SPEECH_INDEX_PAGE_LIMIT} 之间"),
                "invalid_page_limit",
            ));
        }
        if let Some(clip_id) = &parsed.clip_id
            && !is_safe_identifier(clip_id, speech_app::MAX_SPEECH_IDENTIFIER_LEN)
        {
            return Err(invalid_request("speech_index.clip_id 无效"));
        }
        let snapshot = workspace.snapshot().await;
        let record = speech_app::load_speech_index(workspace, &parsed.index_snapshot)
            .map_err(speech_error_to_failure)?
            .ok_or_else(|| {
                ToolFailure::new("unknown_snapshot", "找不到指定的口播索引快照").details(json!({
                    "reason": "unknown_snapshot",
                    "speech_code": "unknown_snapshot",
                    "snapshot_id": parsed.index_snapshot,
                }))
            })?;
        let request = SpeechIndexPageRequest {
            offset: parsed.offset,
            limit: parsed.limit,
            clip_id: parsed.clip_id.clone(),
        };
        let page = speech_index::read_speech_index_page(workspace, &parsed.index_snapshot, &request)
            .map_err(speech_error_to_failure)?;
        let freshness = match speech_index::validate_speech_index_freshness(
            workspace,
            &snapshot,
            &record,
        ) {
            Ok(freshness) => json!({
                "fresh": freshness.fresh,
                "state": freshness.state,
                "checked_transcripts": freshness.checked_transcripts,
                "binding_fingerprint": freshness.binding_fingerprint,
            }),
            Err(error)
                if matches!(
                    error.code,
                    SpeechApplicationErrorCode::StaleSnapshot
                        | SpeechApplicationErrorCode::StaleRevision
                ) =>
            {
                json!({
                    "fresh": false,
                    "state": "stale",
                    "code": error.code.as_str(),
                    "reason": error.context.get("reason").cloned().unwrap_or(Value::Null),
                    "message": speech_error_message(error.code, error.context.get("reason").and_then(Value::as_str)),
                })
            }
            Err(error) => return Err(speech_error_to_failure(error)),
        };
        let restore_candidates = speech_index::collect_restore_candidates(
            workspace,
            &snapshot,
            record.resolved_revision_id,
        )
        .map_err(speech_error_to_failure)?;
        let revision_number = snapshot
            .revision(record.resolved_revision_id)
            .ok()
            .map(|revision| revision.number);
        let mut result = serde_json::to_value(&page)
            .map_err(|_| ToolFailure::new("storage", "无法序列化索引分页"))?;
        if let Some(object) = result.as_object_mut() {
            object.insert("revision_number".into(), json!(revision_number));
            object.insert("freshness".into(), freshness.clone());
            object.insert("joins".into(), joins_from_record(&record));
            object.insert(
                "restore_candidates".into(),
                serde_json::to_value(&restore_candidates.candidates).unwrap_or_else(|_| json!([])),
            );
            object.insert(
                "restore_candidates_verified".into(),
                json!(restore_candidates.committed_record_verified),
            );
        }
        let summary = format!(
            "口播索引 {} · 第 {} 句起 {} 句（共 {} 句 / {} 词 / {} 缺口）",
            parsed.index_snapshot,
            page.offset,
            page.sentences.len(),
            page.total_sentences,
            page.total_words,
            page.total_gaps,
        );
        ensure_not_cancelled(Some(cancel))?;
        if parsed.compact {
            let mut text = format!(
                "index={} total_sentences={} total_words={} total_gaps={} next_offset={:?} fresh={}\n",
                parsed.index_snapshot,
                page.total_sentences,
                page.total_words,
                page.total_gaps,
                page.next_offset,
                freshness["fresh"],
            );
            for sentence in &page.sentences {
                let _ = writeln!(
                    text,
                    "s{} clip={} sentence={} words={}..{} display={} degraded={}",
                    sentence.ordinal,
                    sentence.clip_id,
                    sentence.sentence_id,
                    sentence.first_word_id.as_deref().unwrap_or("-"),
                    sentence.last_word_id.as_deref().unwrap_or("-"),
                    sentence.display_excerpt,
                    sentence.degraded,
                );
                if !sentence.words.is_empty() {
                    let words: Vec<String> = sentence
                        .words
                        .iter()
                        .map(|word| format!("{}:{}", word.word_id, word.text))
                        .collect();
                    let _ = writeln!(text, "  words {}", words.join(" "));
                }
            }
            for join in record.snapshot.joins.iter() {
                let _ = writeln!(
                    text,
                    "join={} breath={} locked={} protected={}",
                    join.id, join.breath_available, join.locked, join.protected
                );
            }
            Ok(Outcome::plain(summary, text.trim_end().to_owned()))
        } else {
            Ok(Outcome::text(summary, result))
        }
    }

    #[derive(Debug, Default)]
    struct AnalyzeOptions {
        mode: SpeechRhythmMode,
        audio_windows: Option<Vec<WindowedTranscriptInput>>,
        recording_demo_ranges: Vec<SpeechRecordingDemoRange>,
        protected_ranges: Vec<SpeechProtectedRange>,
        speaker_profiles: Option<Vec<SpeechSpeakerProfile>>,
        pause_contexts: Vec<SpeechPauseContext>,
        policy: SpeechRhythmPolicy,
    }

    fn parse_analyze_options(input: &SpeechAnalyzeInput) -> Result<AnalyzeOptions, ToolFailure> {
        let mode = match input.mode.as_deref() {
            None | Some("natural") => SpeechRhythmMode::Natural,
            Some("tight") => SpeechRhythmMode::Tight,
            Some("preserve_original") => SpeechRhythmMode::PreserveOriginal,
            _ => {
                return Err(invalid_request_reason(
                    "speech_analyze.mode 仅支持 natural/tight/preserve_original",
                    "invalid_analyze_mode",
                ))
            }
        };
        let audio_windows = match input.audio_windows.as_ref() {
            None => None,
            Some(value @ Value::Array(_)) => Some(
                serde_json::from_value::<Vec<WindowedTranscriptInput>>(value.clone())
                    .map_err(|_| invalid_request("speech_analyze.audio_windows 无效"))?,
            ),
            Some(_) => return Err(invalid_request("speech_analyze.audio_windows 必须是数组")),
        };
        let recording_demo_ranges = parse_nested::<Vec<SpeechRecordingDemoRange>>(
            input.recording_demo_ranges.as_ref(),
            "speech_analyze",
        )?
        .unwrap_or_default();
        let protected_ranges = parse_nested::<Vec<SpeechProtectedRange>>(
            input.protected_ranges.as_ref(),
            "speech_analyze",
        )?
        .unwrap_or_default();
        let speaker_profiles = parse_nested::<Vec<SpeechSpeakerProfile>>(
            input.speaker_profiles.as_ref(),
            "speech_analyze",
        )?;
        let pause_contexts = parse_nested::<Vec<SpeechPauseContext>>(
            input.pause_contexts.as_ref(),
            "speech_analyze",
        )?
        .unwrap_or_default();
        let policy = parse_nested::<SpeechRhythmPolicy>(input.policy.as_ref(), "speech_analyze")?
            .unwrap_or_default();
        Ok(AnalyzeOptions {
            mode,
            audio_windows,
            recording_demo_ranges,
            protected_ranges,
            speaker_profiles,
            pause_contexts,
            policy,
        })
    }

    fn frames_to_ms_checked(frames: i64, rate: Rate) -> Option<u32> {
        if frames <= 0 || rate.num == 0 || rate.den == 0 {
            return None;
        }
        let value = (i128::from(frames) * 1000 * i128::from(rate.den)
            + i128::from(rate.num) / 2)
            / i128::from(rate.num);
        u32::try_from(value).ok()
    }

    fn clip_span_to_window(window: SourceSpan, span: SourceSpan) -> Option<SourceSpan> {
        let start = window.start_ms.max(span.start_ms);
        let end = window.end_ms.min(span.end_ms);
        (start < end).then(|| SourceSpan::new(start, end))
    }

    fn public_analysis_error(
        reason: &'static str,
        code: SpeechApplicationErrorCode,
        message: &'static str,
    ) -> ToolFailure {
        ToolFailure::new(code.as_str(), message).details(json!({
            "reason": reason,
            "speech_code": code.as_str(),
            "project_unchanged": true,
        }))
    }

    async fn build_auto_audio_windows(
        engines: &Engines,
        workspace: &Arc<Workspace>,
        project: &Project,
        record: &speech_app::SpeechIndexRecord,
    ) -> Result<Vec<WindowedTranscriptInput>, ToolFailure> {
        let binding = record.binding.as_ref().ok_or_else(|| {
            public_analysis_error(
                "unbound_legacy_snapshot",
                SpeechApplicationErrorCode::StaleSnapshot,
                "自动音频窗口只支持已绑定可信转写的 schema 2 索引快照",
            )
        })?;
        if binding.transcripts.is_empty() {
            return Err(public_analysis_error(
                "missing_transcript_binding",
                SpeechApplicationErrorCode::InvalidSnapshot,
                "索引快照没有可用的源转写绑定",
            ));
        }
        let mut outputs = Vec::with_capacity(binding.transcripts.len());
        for entry in &binding.transcripts {
            let asset = project.asset(entry.asset_id).map_err(|_| {
                public_analysis_error(
                    "asset_not_found",
                    SpeechApplicationErrorCode::AssetMappingInvalid,
                    "索引绑定的源素材不在当前项目中",
                )
            })?;
            if !asset.has_audio {
                return Err(public_analysis_error(
                    "asset_without_audio",
                    SpeechApplicationErrorCode::InvalidSnapshot,
                    "源素材没有音频轨，无法转写或建立口播索引",
                ));
            }
            let duration_ms = frames_to_ms_checked(asset.frames, entry.rate).ok_or_else(|| {
                public_analysis_error(
                    "invalid_duration",
                    SpeechApplicationErrorCode::InvalidTiming,
                    "无法根据素材帧数和帧率计算音频时长",
                )
            })?;
            if duration_ms == 0 || duration_ms > MAX_AUDIO_WINDOW_MS {
                return Err(public_analysis_error(
                    "audio_analysis_duration_unsupported",
                    SpeechApplicationErrorCode::InvalidRequest,
                    "自动音频证据当前仅支持最长 600 秒素材；更长时间线请显式提供 audio_windows",
                ));
            }
            let transcript = crate::transcribe::load_verified_transcript(
                &workspace.asset_transcript_path(asset.id),
                &entry.cache_key,
            )
            .await
            .map_err(|error| {
                ToolFailure::new(
                    SpeechApplicationErrorCode::InvalidSnapshot.as_str(),
                    "没有可用的可信源转写，请先对源素材执行本地转写",
                )
                .details(json!({
                    "reason": error.code.as_str(),
                    "speech_code": "invalid_snapshot",
                    "cache_code": error.code.as_str(),
                    "asset_id": asset.id,
                    "project_unchanged": true,
                }))
            })?;
            let analysis = crate::audio::analyze(
                engines,
                &workspace.source_path(asset),
                0,
                duration_ms,
            )
            .await
            .map_err(|_| {
                public_analysis_error(
                    "audio_analysis_failed",
                    SpeechApplicationErrorCode::InvalidSnapshot,
                    "无法分析源素材音频（素材可能无音轨或无法解码）",
                )
            })?;
            let plan = plan_windows(&WindowPlanRequest {
                duration_ms,
                window_ms: AUTO_WINDOW_MS.min(duration_ms),
                overlap_ms: AUTO_WINDOW_OVERLAP_MS
                    .min(AUTO_WINDOW_MS.min(duration_ms).saturating_sub(1)),
            })
            .map_err(|_| {
                public_analysis_error(
                    "audio_window_plan_failed",
                    SpeechApplicationErrorCode::InvalidRequest,
                    "无法规划音频证据窗口",
                )
            })?;
            let mut windows = Vec::with_capacity(plan.windows.len());
            for planned in &plan.windows {
                let mut window = AnalysisWindow {
                    window_id: planned.window_id.clone(),
                    span: planned.span,
                    engine: Some(transcript.engine.clone()),
                    model: Some(entry.model_version.clone()),
                    language: transcript
                        .language
                        .clone()
                        .or_else(|| entry.language.clone()),
                    words: Vec::new(),
                    segments: Vec::new(),
                    events: Vec::new(),
                };
                for segment in &transcript.segments {
                    let segment_span = SourceSpan::new(segment.start_ms, segment.end_ms);
                    if let Some(clipped) = clip_span_to_window(planned.span, segment_span) {
                        if !segment.text.trim().is_empty()
                            && segment.text.chars().count() <= 256
                            && !segment.text.chars().any(char::is_control)
                        {
                            window.segments.push(crate::audio::windows::WindowSegment {
                                text: segment.text.clone(),
                                span: clipped,
                                confidence: None,
                            });
                        }
                    }
                    for word in &segment.words {
                        let word_span = SourceSpan::new(word.start_ms, word.end_ms);
                        let Some(clipped) = clip_span_to_window(planned.span, word_span) else {
                            continue;
                        };
                        if word.word.trim().is_empty()
                            || word.word.chars().count() > 256
                            || word.word.chars().any(char::is_control)
                        {
                            continue;
                        }
                        window.words.push(WindowWord {
                            text: word.word.clone(),
                            span: clipped,
                            confidence: None,
                        });
                    }
                }
                for &(start_ms, end_ms) in &analysis.quiet_ms {
                    let span = SourceSpan::new(start_ms, end_ms);
                    if let Some(clipped) = clip_span_to_window(planned.span, span) {
                        window.events.push(crate::audio::windows::WindowEvent {
                            kind: EventKind::Quiet,
                            span: clipped,
                            confidence: Some(LOCAL_ACOUSTIC_PAUSE_CONFIDENCE),
                        });
                    }
                }
                windows.push(window);
            }
            outputs.push(WindowedTranscriptInput {
                schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
                source_id: entry.source_id.clone(),
                duration_ms,
                windows,
            });
        }
        Ok(outputs)
    }

    fn default_speaker_profile(
        record: &speech_app::SpeechIndexRecord,
        project: &Project,
    ) -> SpeechSpeakerProfile {
        let rate = record
            .timing
            .rate
            .or(project.rate)
            .unwrap_or(Rate { num: 25, den: 1 });
        let fps = rate.native_fps().max(1.0);
        let median = ((0.48 * fps).round() as i64).max(1);
        let p90 = ((0.80 * fps).round() as i64).max(median);
        let min_breath = ((0.20 * fps).round() as i64).max(1).min(p90);
        let sentence_ids: Vec<String> = record
            .snapshot
            .clips
            .iter()
            .flat_map(|clip| clip.sentences.iter().map(|sentence| sentence.id.clone()))
            .collect();
        SpeechSpeakerProfile {
            speaker_id: "speaker-default".into(),
            sentence_ids,
            median_pause_frames: median,
            p90_pause_frames: p90,
            min_breath_frames: Some(min_breath),
            natural_keep_ratio: None,
            tight_keep_ratio: None,
            preserve_keep_ratio: None,
            confidence: Some(0.98),
        }
    }

    fn analysis_record_result(record: &NaturalAnalysisRecord, replayed: bool) -> Value {
        let word_total = record.adopted_word_candidates.len();
        let pause_total = record.adopted_pause_candidates.len();
        let gap_total = record.evidence_gaps.len();
        let word_candidates: Vec<Value> = record
            .adopted_word_candidates
            .iter()
            .take(MAX_INLINE_ADOPTED_CANDIDATES)
            .filter_map(|item| serde_json::to_value(item).ok())
            .collect();
        let pause_candidates: Vec<Value> = record
            .adopted_pause_candidates
            .iter()
            .take(MAX_INLINE_ADOPTED_CANDIDATES)
            .filter_map(|item| serde_json::to_value(item).ok())
            .collect();
        let gaps: Vec<Value> = record
            .evidence_gaps
            .iter()
            .take(MAX_INLINE_EVIDENCE_GAPS)
            .filter_map(|gap| serde_json::to_value(gap).ok())
            .collect();
        let truncated = word_total > MAX_INLINE_ADOPTED_CANDIDATES
            || pause_total > MAX_INLINE_ADOPTED_CANDIDATES
            || gap_total > MAX_INLINE_EVIDENCE_GAPS;
        json!({
            "analysis_id": record.analysis_id,
            "replayed": replayed,
            "project_id": record.project_id,
            "revision_id": record.revision_id,
            "snapshot_id": record.snapshot_id,
            "binding_fingerprint": record.binding_fingerprint,
            "protection_fingerprint": record.protection_fingerprint,
            "audio_evidence_digest": record.audio_evidence_digest,
            "mode": record.mode,
            "planning_only": record.planning_only,
            "counts": {
                "candidates": record.candidate_report.candidates.len(),
                "adopted_word_candidates": word_total,
                "adopted_pause_candidates": pause_total,
                "evidence_gaps": gap_total,
                "audio_sources": record.audio_sources.len(),
            },
            "audio_sources": record.audio_sources,
            "candidate_summary": record.candidate_report.summary,
            "adopted_word_candidates": word_candidates,
            "adopted_pause_candidates": pause_candidates,
            "evidence_gaps": gaps,
            "evidence_gaps_truncated": gap_total > MAX_INLINE_EVIDENCE_GAPS,
            "truncated": truncated,
            "record_checksum": record.checksum,
        })
    }

    fn compact_analysis_summary(record: &NaturalAnalysisRecord, replayed: bool) -> String {
        let mut text = format!(
            "analysis={} replayed={} mode={} planning_only={} revision={} snapshot={}\nwords={} pauses={} gaps={} candidates={}\n",
            record.analysis_id,
            replayed,
            record.mode.as_str(),
            record.planning_only,
            record.revision_id,
            record.snapshot_id,
            record.adopted_word_candidates.len(),
            record.adopted_pause_candidates.len(),
            record.evidence_gaps.len(),
            record.candidate_report.candidates.len(),
        );
        for candidate in record.adopted_word_candidates.iter().take(8) {
            let _ = writeln!(
                text,
                "word candidate={} clip={} words={}..{} source={:?} timeline={:?} conf={:.2}",
                candidate.candidate_id,
                candidate.clip_id,
                candidate.first_word_id,
                candidate.last_word_id,
                candidate.source_range,
                candidate.timeline_range,
                candidate.confidence.score,
            );
        }
        for candidate in record.adopted_pause_candidates.iter().take(8) {
            let _ = writeln!(
                text,
                "pause candidate={} clip={} pause={} removed_source={:?} removed_timeline={:?} conf={:.2}",
                candidate.candidate_id,
                candidate.clip_id,
                candidate.pause_id,
                candidate.removed_source_range,
                candidate.removed_timeline_range,
                candidate.confidence.score,
            );
        }
        for gap in record.evidence_gaps.iter().take(4) {
            let _ = writeln!(
                text,
                "gap reason={:?} clip={:?} pause={:?} detail={}",
                gap.reason, gap.clip_id, gap.pause_id, gap.detail
            );
        }
        text
    }

    async fn handle_speech_analyze(
        input: &Value,
        engines: &Engines,
        workspace: &Arc<Workspace>,
        cancel: &CancellationToken,
    ) -> Result<Outcome, ToolFailure> {
        ensure_not_cancelled(Some(cancel))?;
        let parsed: SpeechAnalyzeInput = parse_typed(input, "speech_analyze")?;
        validate_fixed_revision_string(&parsed.expected_revision, "expected_revision")?;
        validate_snapshot_id(&parsed.index_snapshot, "index_snapshot")?;
        let options = parse_analyze_options(&parsed)?;
        let snapshot = workspace.snapshot().await;
        validate_optional_project_id(&snapshot, parsed.project_id.as_deref(), "project_id")?;
        if snapshot.revisions.is_empty() {
            return Err(ToolFailure::new(
                "revision_not_found",
                "当前项目还没有时间线版本，请先转写源素材并建立明确的初始版本",
            )
            .details(json!({
                "reason": "no_timeline",
                "speech_code": "revision_not_found",
                "available_versions": 0,
                "project_unchanged": true,
            })));
        }
        let record = speech_app::load_speech_index(workspace, &parsed.index_snapshot)
            .map_err(speech_error_to_failure)?
            .ok_or_else(|| {
                ToolFailure::new("unknown_snapshot", "找不到指定的口播索引快照").details(json!({
                    "reason": "unknown_snapshot",
                    "speech_code": "unknown_snapshot",
                    "snapshot_id": parsed.index_snapshot,
                }))
            })?;
        let resolved_revision_id =
            resolve_fixed_revision(&snapshot, &parsed.expected_revision, "expected_revision")?;
        let audio_windows = match options.audio_windows {
            Some(explicit) => explicit,
            None if parsed.auto_audio => {
                build_auto_audio_windows(engines, workspace, &snapshot, &record).await?
            }
            None => Vec::new(),
        };
        let speaker_profiles = match options.speaker_profiles {
            Some(profiles) => profiles,
            None => vec![default_speaker_profile(&record, &snapshot)],
        };
        ensure_not_cancelled(Some(cancel))?;
        let request = NaturalAnalysisRequest {
            project_id: snapshot.id,
            expected_revision: resolved_revision_id.to_string(),
            index_snapshot: parsed.index_snapshot.clone(),
            mode: options.mode,
            audio_windows,
            recording_demo_ranges: options.recording_demo_ranges,
            protected_ranges: options.protected_ranges,
            speaker_profiles,
            pause_contexts: options.pause_contexts,
            policy: options.policy,
        };
        let outcome = natural::analyze_natural_speech(workspace, request)
            .await
            .map_err(speech_error_to_failure)?;
        ensure_not_cancelled(Some(cancel))?;
        let summary = format!(
            "自然模式分析 {} · 词候选 {} · 停顿候选 {} · 缺口 {}{}",
            outcome.analysis_id,
            outcome.record.adopted_word_candidates.len(),
            outcome.record.adopted_pause_candidates.len(),
            outcome.record.evidence_gaps.len(),
            if outcome.replayed { " · 重放" } else { "" },
        );
        if parsed.compact {
            Ok(Outcome::plain(
                summary,
                compact_analysis_summary(&outcome.record, outcome.replayed),
            ))
        } else {
            Ok(Outcome::text(
                summary,
                analysis_record_result(&outcome.record, outcome.replayed),
            ))
        }
    }

    async fn handle_speech_candidates(
        input: &Value,
        workspace: &Arc<Workspace>,
        cancel: &CancellationToken,
    ) -> Result<Outcome, ToolFailure> {
        ensure_not_cancelled(Some(cancel))?;
        let parsed: SpeechCandidatesInput = parse_typed(input, "speech_candidates")?;
        validate_snapshot_id(&parsed.index_snapshot, "index_snapshot")?;
        if let Some(analysis_id) = &parsed.analysis_id {
            validate_snapshot_id(analysis_id, "analysis_id")?;
        }
        if let Some(kind) = &parsed.kind
            && !matches!(kind.as_str(), "word" | "pause" | "all")
        {
            return Err(invalid_request_reason(
                "speech_candidates.kind 仅支持 word/pause/all",
                "invalid_candidate_kind",
            ));
        }
        if parsed.limit == 0 || parsed.limit > MAX_SPEECH_CANDIDATE_PAGE_LIMIT {
            return Err(invalid_request_reason(
                format!("speech_candidates.limit 需在 1..={MAX_SPEECH_CANDIDATE_PAGE_LIMIT} 之间"),
                "invalid_page_limit",
            ));
        }
        let snapshot = workspace.snapshot().await;
        validate_optional_project_id(&snapshot, parsed.project_id.as_deref(), "project_id")?;
        let record = speech_app::load_speech_index(workspace, &parsed.index_snapshot)
            .map_err(speech_error_to_failure)?
            .ok_or_else(|| {
                ToolFailure::new("unknown_snapshot", "找不到指定的口播索引快照").details(json!({
                    "reason": "unknown_snapshot",
                    "speech_code": "unknown_snapshot",
                    "snapshot_id": parsed.index_snapshot,
                }))
            })?;
        let analyses = natural::list_natural_analyses(workspace)
            .map_err(speech_error_to_failure)?;
        let mut selected = Vec::new();
        let mut found_analysis = parsed.analysis_id.is_none();
        let kind_filter = parsed.kind.as_deref().unwrap_or("all");
        for analysis in &analyses {
            if analysis.snapshot_id != parsed.index_snapshot {
                continue;
            }
            if let Some(analysis_id) = &parsed.analysis_id {
                if &analysis.analysis_id != analysis_id {
                    continue;
                }
                found_analysis = true;
            }
            if matches!(kind_filter, "word" | "all") {
                for candidate in &analysis.adopted_word_candidates {
                    selected.push((
                        format!("{}:{}", candidate.candidate_id, analysis.analysis_id),
                        json!({
                            "analysis_id": analysis.analysis_id,
                            "kind": "word",
                            "candidate": candidate,
                        }),
                    ));
                }
            }
            if matches!(kind_filter, "pause" | "all") {
                for candidate in &analysis.adopted_pause_candidates {
                    selected.push((
                        format!("{}:{}", candidate.candidate_id, analysis.analysis_id),
                        json!({
                            "analysis_id": analysis.analysis_id,
                            "kind": "pause",
                            "candidate": candidate,
                        }),
                    ));
                }
            }
        }
        if !found_analysis {
            return Err(invalid_request_reason(
                "找不到指定的自然模式分析记录",
                "analysis_not_found",
            )
            .details(json!({
                "reason": "analysis_not_found",
                "speech_code": "invalid_request",
                "analysis_id": parsed.analysis_id,
            })));
        }
        selected.sort_by(|left, right| left.0.cmp(&right.0));
        let total = selected.len();
        let start = parsed.offset.min(total);
        let end = start.saturating_add(parsed.limit).min(total);
        let items: Vec<Value> = selected[start..end].iter().map(|(_, value)| value.clone()).collect();
        let next_offset = (end < total).then_some(end);
        let summary = format!(
            "自然模式候选 {} 项 · 返回 {} 项",
            total,
            end.saturating_sub(start)
        );
        ensure_not_cancelled(Some(cancel))?;
        if parsed.compact {
            let mut text = format!(
                "candidates index={} total={} offset={} returned={} next={:?}\n",
                parsed.index_snapshot,
                total,
                start,
                items.len(),
                next_offset
            );
            for item in &items {
                let candidate_id = item["candidate"]["candidate_id"].as_str().unwrap_or("-");
                let clip = item["candidate"]["clip_id"].as_str().unwrap_or("-");
                let kind = item["kind"].as_str().unwrap_or("-");
                let _ = writeln!(
                    text,
                    "{} candidate={} clip={} analysis={}",
                    kind, candidate_id, clip, item["analysis_id"]
                );
            }
            Ok(Outcome::plain(summary, text.trim_end().to_owned()))
        } else {
            Ok(Outcome::text(
                summary,
                json!({
                    "index_snapshot": parsed.index_snapshot,
                    "project_id": record.project_id,
                    "revision_id": record.resolved_revision_id,
                    "offset": start,
                    "limit": parsed.limit,
                    "total": total,
                    "returned": items.len(),
                    "next_offset": next_offset,
                    "items": items,
                }),
            ))
        }
    }

    async fn handle_apply_pause_candidate(
        input: &Value,
        engines: &Engines,
        workspace: &Arc<Workspace>,
        cancel: &CancellationToken,
        outer_compact: bool,
    ) -> Result<Outcome, ToolFailure> {
        ensure_not_cancelled(Some(cancel))?;
        let parsed: ApplyPauseCandidateInput = parse_typed(input, "apply_pause_candidate")?;
        Uuid::parse_str(&parsed.project_id).map_err(|_| {
            invalid_request_reason("project_id 需要有效的 UUID", "invalid_project_uuid")
        })?;
        validate_fixed_revision_string(&parsed.expected_revision, "expected_revision")?;
        validate_snapshot_id(&parsed.index_snapshot, "index_snapshot")?;
        session::validate_request_id(&parsed.request_id).map_err(|_| {
            invalid_request_reason("apply_pause_candidate.request_id 无效", "invalid_request_id")
        })?;
        validate_snapshot_id(&parsed.candidate_id, "candidate_id")?;
        let snapshot = workspace.snapshot().await;
        validate_required_project_id(&snapshot, &parsed.project_id, "project_id")?;
        let parent_id =
            resolve_fixed_revision(&snapshot, &parsed.expected_revision, "expected_revision")?;
        let request = natural::PauseCandidateApplyRequest {
            project_id: snapshot.id,
            expected_revision: parent_id.to_string(),
            index_snapshot: parsed.index_snapshot,
            request_id: parsed.request_id.clone(),
            candidate_id: parsed.candidate_id,
        };
        let request_id = request.request_id.clone();
        ensure_not_cancelled(Some(cancel))?;
        let outcome = match await_speech_commit(
            natural::apply_pause_candidate(workspace, request),
            workspace,
            &request_id,
            cancel,
        )
        .await
        {
            SpeechCommitAwait::Finished(Ok(outcome)) => outcome,
            SpeechCommitAwait::Finished(Err(error)) => {
                return Err(speech_error_to_failure(error));
            }
            SpeechCommitAwait::Cancelled => return Err(ToolFailure::cancelled()),
        };
        let snapshot_after = workspace.snapshot().await;
        let revision = snapshot_after
            .revision(outcome.revision_id)
            .cloned()
            .map_err(|_| {
                let commit = commit_json(
                    &outcome.request_id,
                    outcome.revision_id,
                    outcome.revision_number,
                    outcome.replayed,
                    "failed",
                    &None,
                );
                ToolFailure::new("storage", "已提交停顿版本无法在项目清单中读回")
                    .retryable(true)
                    .details(json!({
                        "committed": true,
                        "revision_id": outcome.revision_id,
                        "revision_number": outcome.revision_number,
                        "speech_code": "storage",
                        "reason": "committed_revision_unavailable",
                    }))
                    .with_commit(Some(commit))
            })?;
        let (preview_state, preview_error) = settle_speech_preview(
            engines,
            workspace,
            outcome.revision_id,
            outcome.replayed,
            Some(cancel),
        )
        .await;
        let commit = commit_json(
            &outcome.request_id,
            outcome.revision_id,
            outcome.revision_number,
            outcome.replayed,
            &preview_state,
            &preview_error,
        );
        let summary = format!(
            "停顿候选缩短 · 第 {} 版 · {} 帧{}{}",
            outcome.revision_number,
            revision.frames,
            if outcome.replayed { " · 重放原提交" } else { "" },
            if outcome.seams_repaired { " · 接缝记录已修复" } else { "" },
        );
        if preview_state == "failed" {
            return Err(ToolFailure::new(
                "preview_failed",
                format!("版本 {} 已提交，但预览生成失败", outcome.revision_id),
            )
            .retryable(true)
            .details(json!({
                "committed": true,
                "revision_id": outcome.revision_id,
                "revision_number": outcome.revision_number,
                "replayed": outcome.replayed,
                "preview_state": "failed",
                "preview_error": preview_error,
                "speech_code": "preview_failed",
                "reason": "preview_failed",
            }))
            .with_commit(Some(commit)));
        }
        let result = json!({
            "ok": true,
            "kind": "pause_trim",
            "request_id": outcome.request_id,
            "project_id": outcome.project_id,
            "index_snapshot": outcome.index_snapshot,
            "parent_revision": outcome.parent_revision_id.to_string(),
            "parent_revision_id": outcome.parent_revision_id,
            "revision_id": outcome.revision_id,
            "revision_number": outcome.revision_number,
            "frames": revision.frames,
            "rate": revision.rate,
            "replayed": outcome.replayed,
            "seams_repaired": outcome.seams_repaired,
            "current_revision_id": outcome.current_revision_id,
            "version_count": outcome.version_count,
            "analysis_ids": outcome.analysis_ids,
            "candidate_ids": outcome.candidate_ids,
            "removed_source_range": outcome.removed_source_range,
            "removed_timeline_range": outcome.removed_timeline_range,
            "restored_source_range": outcome.restored_source_range,
            "restored_timeline_range": outcome.restored_timeline_range,
            "pause_seam": outcome.pause_seam,
            "record_checksum": outcome.record.checksum,
            "preview_state": preview_state,
            "preview_error": preview_error,
            "commit": commit,
        });
        if outer_compact {
            Ok(Outcome::plain(
                summary,
                format!(
                    "pause_trim v{} frames={} revision_id={} request_id={} candidates={} replayed={} preview_state={}",
                    outcome.revision_number,
                    revision.frames,
                    outcome.revision_id,
                    outcome.request_id,
                    outcome.candidate_ids.join(","),
                    outcome.replayed,
                    preview_state,
                ),
            ))
        } else {
            Ok(Outcome::text(summary, result))
        }
    }

    async fn handle_speech_review(
        input: &Value,
        workspace: &Arc<Workspace>,
        cancel: &CancellationToken,
    ) -> Result<Outcome, ToolFailure> {
        ensure_not_cancelled(Some(cancel))?;
        let parsed: SpeechReviewInput = parse_typed(input, "speech_review")?;
        validate_fixed_revision_string(&parsed.version, "version")?;
        if let Some(seam_id) = &parsed.seam_id
            && !is_safe_identifier(seam_id, 128)
        {
            return Err(invalid_request("speech_review.seam_id 无效"));
        }
        if parsed.limit == 0 || parsed.limit > review_service::REVIEW_PAGE_MAX_LIMIT {
            return Err(invalid_request_reason(
                format!(
                    "speech_review.limit 需在 1..={} 之间",
                    review_service::REVIEW_PAGE_MAX_LIMIT
                ),
                "invalid_page_limit",
            ));
        }
        if parsed.offset > 1_000_000 {
            return Err(invalid_request("speech_review.offset 过大"));
        }
        let prior_review: Option<SeamPriorReviewInput> = match parsed.prior_review.as_ref() {
            None => None,
            Some(value) => Some(
                serde_json::from_value(value.clone())
                    .map_err(|_| invalid_request("speech_review.prior_review 无效"))?,
            ),
        };
        let audio: Option<SeamAudioInput> = match parsed.audio.as_ref() {
            None => None,
            Some(value) => Some(
                serde_json::from_value(value.clone())
                    .map_err(|_| invalid_request("speech_review.audio 无效"))?,
            ),
        };
        if let Some(fingerprint) = &parsed.prior_review_fingerprint
            && (fingerprint.is_empty()
                || fingerprint.len() > 256
                || fingerprint.chars().any(char::is_control))
        {
            return Err(invalid_request("speech_review.prior_review_fingerprint 无效"));
        }
        let snapshot = workspace.snapshot().await;
        validate_optional_project_id(&snapshot, parsed.project_id.as_deref(), "project_id")?;
        let revision_id = review_service::resolve_fixed_revision(&snapshot, &parsed.version)
            .map_err(review_error_to_failure)?;
        let options = SeamReviewOptions {
            audio,
            prior_review,
            prior_review_fingerprint: parsed.prior_review_fingerprint.clone(),
            generated_for: None,
        };
        let report = if let Some(seam_id) = &parsed.seam_id {
            review_service::build_revision_seam_review_for_id(
                workspace,
                &snapshot,
                revision_id,
                seam_id,
                &options,
            )
        } else {
            review_service::build_revision_seam_review(
                workspace,
                &snapshot,
                revision_id,
                &options,
                parsed.offset,
                parsed.limit,
            )
        }
        .map_err(review_error_to_failure)?;
        ensure_not_cancelled(Some(cancel))?;
        let summary = format!(
            "接缝审片 v{} · {} 处接缝 · 返回 {} 条 · 高风险 {} · 未人工确认",
            report.revision_number,
            report.pagination.total_seams,
            report.pagination.returned,
            report.automatic_detection.summary.high_risk,
        );
        if parsed.compact {
            let text = format!(
                "{}\ncontent_fingerprint={}\nmanual_status={:?} confirmed_by_human={} auto_approved={}",
                report.text_evidence,
                report.content_fingerprint,
                report.manual_judgment.status,
                report.manual_judgment.confirmed_by_human,
                report.manual_judgment.auto_approved,
            );
            Ok(Outcome::plain(summary, text))
        } else {
            Ok(Outcome::text(
                summary,
                serde_json::to_value(&report)
                    .map_err(|_| ToolFailure::new("storage", "无法序列化风险报告"))?,
            ))
        }
    }

    async fn handle_speech_audition(
        input: &Value,
        engines: &Engines,
        workspace: &Arc<Workspace>,
        cancel: &CancellationToken,
    ) -> Result<Outcome, ToolFailure> {
        ensure_not_cancelled(Some(cancel))?;
        let parsed: SpeechAuditionInput = parse_typed(input, "speech_audition")?;
        validate_fixed_revision_string(&parsed.version, "version")?;
        if !is_safe_identifier(&parsed.seam_id, 128) {
            return Err(invalid_request("speech_audition.seam_id 无效"));
        }
        if let Some(context_ms) = parsed.context_ms
            && !(100..=30_000).contains(&context_ms)
        {
            return Err(invalid_request("speech_audition.context_ms 需在 100..=30000 之间"));
        }
        if let Some(side) = &parsed.side
            && !matches!(side.as_str(), "a" | "b")
        {
            return Err(invalid_request("speech_audition.side 仅支持 a/b"));
        }
        let snapshot = workspace.snapshot().await;
        validate_optional_project_id(&snapshot, parsed.project_id.as_deref(), "project_id")?;
        let revision_id = review_service::resolve_fixed_revision(&snapshot, &parsed.version)
            .map_err(review_error_to_failure)?;
        let outcome = review_service::ensure_seam_audition(
            engines,
            workspace,
            revision_id,
            &parsed.seam_id,
            parsed.context_ms,
        )
        .await
        .map_err(review_error_to_failure)?;
        ensure_not_cancelled(Some(cancel))?;
        let cache_key = outcome.manifest.cache_key.clone();
        let audio_references = json!([
            {
                "side": "a",
                "role": outcome.manifest.a.role,
                "revision_id": outcome.manifest.a.revision_id,
                "audio_url": outcome.manifest.a.audio_url,
                "workspace_relative_audio": format!("review/auditions/{cache_key}/a.m4a"),
                "artifact_sha256": outcome.manifest.a.artifact_sha256,
                "size_bytes": outcome.manifest.a.size_bytes,
                "codec": outcome.manifest.a.codec,
                "sample_rate": outcome.manifest.a.sample_rate,
                "channels": outcome.manifest.a.channels,
                "cut_marker_ms": outcome.manifest.a.cut_marker_ms,
                "window_start_ms": outcome.manifest.a.window_start_ms,
                "window_end_ms": outcome.manifest.a.window_end_ms,
                "window_duration_ms": outcome.manifest.a.window_duration_ms,
                "truncated_start": outcome.manifest.a.truncated_start,
                "truncated_end": outcome.manifest.a.truncated_end,
            },
            {
                "side": "b",
                "role": outcome.manifest.b.role,
                "revision_id": outcome.manifest.b.revision_id,
                "audio_url": outcome.manifest.b.audio_url,
                "workspace_relative_audio": format!("review/auditions/{cache_key}/b.m4a"),
                "artifact_sha256": outcome.manifest.b.artifact_sha256,
                "size_bytes": outcome.manifest.b.size_bytes,
                "codec": outcome.manifest.b.codec,
                "sample_rate": outcome.manifest.b.sample_rate,
                "channels": outcome.manifest.b.channels,
                "cut_marker_ms": outcome.manifest.b.cut_marker_ms,
                "window_start_ms": outcome.manifest.b.window_start_ms,
                "window_end_ms": outcome.manifest.b.window_end_ms,
                "window_duration_ms": outcome.manifest.b.window_duration_ms,
                "truncated_start": outcome.manifest.b.truncated_start,
                "truncated_end": outcome.manifest.b.truncated_end,
            }
        ]);
        let verified_audio = if let Some(side) = parsed.side.as_deref() {
            let label = SeamAuditionSideLabel::parse(side).ok_or_else(|| {
                invalid_request("speech_audition.side 仅支持 a/b")
            })?;
            let (_, audio) = review_service::load_seam_audition_audio(
                engines,
                workspace,
                revision_id,
                &parsed.seam_id,
                label,
                parsed.context_ms,
            )
            .await
            .map_err(review_error_to_failure)?;
            json!({
                "side": audio.side.as_str(),
                "revision_id": audio.revision_id,
                "seam_id": audio.seam_id,
                "cut_marker_ms": audio.cut_marker_ms,
                "input_fingerprint": audio.input_fingerprint,
                "content_sha256": audio.content_sha256,
                "size_bytes": audio.bytes.len(),
                "audio_note": "仅返回校验后的引用与摘要，不内联音频字节；用本机相对 audio_url 或工作区相对文件打开试听",
            })
        } else {
            Value::Null
        };
        let mut result = serde_json::to_value(&outcome)
            .map_err(|_| ToolFailure::new("storage", "无法序列化试听清单"))?;
        if let Some(object) = result.as_object_mut() {
            object.insert("audio_references".into(), audio_references);
            object.insert("verified_audio".into(), verified_audio);
            object.insert(
                "approval_note".into(),
                json!("试听生成不记录人工认可；approval 字段保持 false"),
            );
        }
        let summary = format!(
            "接缝试听 v{} · {} · 缓存{}",
            outcome.manifest.child_revision_number,
            parsed.seam_id,
            if outcome.cache.hit { "命中" } else { "生成" },
        );
        if parsed.compact {
            let a = &outcome.manifest.a;
            let b = &outcome.manifest.b;
            Ok(Outcome::plain(
                summary,
                format!(
                    "seam={} parent={} child={} context_ms={} hit={} cut_marker_ms={} a={} b={}",
                    parsed.seam_id,
                    outcome.manifest.parent_revision_id,
                    outcome.manifest.child_revision_id,
                    outcome.manifest.context_ms,
                    outcome.cache.hit,
                    outcome.manifest.a.cut_marker_ms,
                    a.audio_url,
                    b.audio_url,
                ),
            ))
        } else {
            Ok(Outcome::text(summary, result))
        }
    }

    async fn handle_speech_preview_retry(
        input: &Value,
        engines: &Engines,
        workspace: &Arc<Workspace>,
        cancel: &CancellationToken,
    ) -> Result<Outcome, ToolFailure> {
        ensure_not_cancelled(Some(cancel))?;
        let parsed: SpeechPreviewRetryInput = parse_typed(input, "speech_preview_retry")?;
        validate_fixed_revision_string(&parsed.version, "version")?;
        let snapshot = workspace.snapshot().await;
        validate_optional_project_id(&snapshot, parsed.project_id.as_deref(), "project_id")?;
        let revision_id = review_service::resolve_fixed_revision(&snapshot, &parsed.version)
            .map_err(review_error_to_failure)?;
        let outcome = review_service::retry_revision_preview(
            engines,
            workspace,
            snapshot.id,
            revision_id,
        )
        .await
        .map_err(review_error_to_failure)?;
        ensure_not_cancelled(Some(cancel))?;
        let summary = format!(
            "固定版本预览{} · v{} · 状态 {}",
            if outcome.preview_changed { "已重试" } else { "检查" },
            outcome.revision_number,
            preview_state_name(outcome.state),
        );
        if parsed.compact {
            Ok(Outcome::plain(
                summary,
                format!(
                    "revision={} number={} state={} outcome={} preview_changed={} new_version={} version_count={}",
                    outcome.revision_id,
                    outcome.revision_number,
                    preview_state_name(outcome.state),
                    outcome.outcome,
                    outcome.preview_changed,
                    outcome.new_version,
                    outcome.version_count,
                ),
            ))
        } else {
            Ok(Outcome::text(
                summary,
                serde_json::to_value(&outcome)
                    .map_err(|_| ToolFailure::new("storage", "无法序列化预览重试结果"))?,
            ))
        }
    }

    #[cfg(test)]
    mod commit_wait_tests {
        use super::*;

        async fn test_workspace(name: &str) -> (tempfile::TempDir, Arc<Workspace>) {
            let temp = tempfile::tempdir().expect("tempdir");
            let store = crate::store::Store::open(&temp.path().join("data")).expect("store");
            let project = store.create(name.to_owned()).await.expect("create");
            let workspace = store.get(project.id).await.expect("workspace");
            (temp, workspace)
        }


        fn write_valid_pending_journal(workspace: &Workspace, request_id: &str) {
            let journal_dir = workspace.dir.join(session::COMMIT_JOURNAL_DIR);
            std::fs::create_dir_all(&journal_dir).expect("journal dir");
            let path = journal_dir.join(format!("{}.json", session::request_id_key(request_id)));
            let value = json!({
                "schema_version": session::COMMIT_LEDGER_SCHEMA_VERSION,
                "request_id": request_id,
                "state": "pending",
                "record": {
                    "parent": null,
                    "content": "{}",
                    "revision_id": Uuid::new_v4().to_string(),
                    "revision_number": 1
                }
            });
            std::fs::write(path, serde_json::to_vec(&value).unwrap()).expect("write journal");
        }

        #[tokio::test]
        async fn pending_commit_future_cancelled_before_evidence_returns_cancelled() {
            let (_temp, workspace) = test_workspace("cancel-wait").await;
            let before = workspace.snapshot().await;
            let cancel = CancellationToken::new();
            cancel.cancel();
            let result: SpeechCommitAwait<Result<i32, ()>> = await_speech_commit(
                std::future::pending::<Result<i32, ()>>(),
                &workspace,
                "req-cancel-pending",
                &cancel,
            )
            .await;
            assert!(matches!(result, SpeechCommitAwait::Cancelled));
            let after = workspace.snapshot().await;
            assert_eq!(after.revisions.len(), before.revisions.len());
            assert_eq!(after.current, before.current);
        }

        #[tokio::test]
        async fn directory_lock_held_pending_future_cancel_returns_cancelled_without_deadlock() {
            let (_temp, workspace) = test_workspace("cancel-dir-lock-held").await;
            let cancel = CancellationToken::new();
            cancel.cancel();
            let holder = workspace.clone();
            let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
            let future = async move {
                let _guard = session::lock_protection_directory(&holder.dir).await;
                let _ = acquired_tx.send(());
                std::future::pending::<Result<i32, ()>>().await
            };
            let result = tokio::time::timeout(
                Duration::from_millis(500),
                await_speech_commit(future, &workspace, "req-dir-lock-held", &cancel),
            )
            .await
            .expect("must not deadlock while cancelled future holds the directory lock");
            assert!(matches!(result, SpeechCommitAwait::Cancelled));
            acquired_rx.await.expect("future acquired directory lock");
            let reacquired = tokio::time::timeout(
                Duration::from_millis(500),
                session::lock_protection_directory(&workspace.dir),
            )
            .await
            .expect("dropping cancelled future must release the directory lock");
            drop(reacquired);
        }

        #[tokio::test]
        async fn directory_lock_waiting_future_cancel_returns_cancelled_without_deadlock() {
            let (_temp, workspace) = test_workspace("cancel-dir-lock-wait").await;
            let held_guard = session::lock_protection_directory(&workspace.dir).await;
            let cancel = CancellationToken::new();
            cancel.cancel();
            let holder = workspace.clone();
            let future = async move {
                let _guard = session::lock_protection_directory(&holder.dir).await;
                let _ = std::future::pending::<()>().await;
                1i32
            };
            let result = tokio::time::timeout(
                Duration::from_millis(500),
                await_speech_commit(future, &workspace, "req-dir-lock-wait", &cancel),
            )
            .await
            .expect("cancelled future waiting for directory lock must not deadlock");
            assert!(matches!(result, SpeechCommitAwait::Cancelled));
            drop(held_guard);
        }

        #[tokio::test]
        async fn valid_journal_with_directory_lock_is_awaited_after_cancel() {
            let (_temp, workspace) = test_workspace("cancel-started").await;
            let cancel = CancellationToken::new();
            cancel.cancel();
            let request_id = "req-cancel-journal";
            let journal_dir = workspace.dir.join(session::COMMIT_JOURNAL_DIR);
            let marker_path =
                journal_dir.join(format!("{}.json", session::request_id_key(request_id)));
            let (tx, rx) = tokio::sync::oneshot::channel::<i32>();
            let holder = workspace.clone();
            let journal_for_future = marker_path.clone();
            let future = async move {
                let _guard = session::lock_protection_directory(&holder.dir).await;
                write_valid_pending_journal(&holder, "req-cancel-journal");
                assert_eq!(&journal_for_future, &holder.dir.join(session::COMMIT_JOURNAL_DIR)
                    .join(format!("{}.json", session::request_id_key("req-cancel-journal"))));
                rx.await.expect("authoritative result")
            };
            let marker_for_joiner = marker_path.clone();
            let joiner = tokio::spawn(async move {
                while !marker_for_joiner.is_file() {
                    tokio::task::yield_now().await;
                }
                let _ = tx.send(7);
            });
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                await_speech_commit(future, &workspace, request_id, &cancel),
            )
            .await
            .expect("valid journal evidence must be awaited without directory-lock deadlock");
            joiner.await.expect("joiner");
            assert!(matches!(result, SpeechCommitAwait::Finished(7)));
            // The journal written by this test is a legal pending record (not
            // corrupt): an unlocked lookup succeeds as Ok(None) after the lock
            // is released.
            let lookup = tokio::time::timeout(
                Duration::from_millis(500),
                session::lookup_commit(&workspace, request_id),
            )
            .await
            .expect("directory lock released after future completion");
            assert!(matches!(lookup, Ok(None)), "valid pending journal must not be corrupt: {lookup:?}");
        }

        #[tokio::test]
        async fn committed_ledger_request_is_evidence_and_awaits_replay_result_after_cancel() {
            let (_temp, workspace) = test_workspace("cancel-replay").await;
            let request_id = "req-cancel-replay";
            let rev_id = Uuid::new_v4();
            let revision = Revision {
                id: rev_id,
                number: 1,
                parent: None,
                actor: "test".into(),
                turn_id: Uuid::new_v4(),
                clips: Vec::new(),
                rate: Rate { num: 25, den: 1 },
                width: 0,
                height: 0,
                frames: 0,
                focus_frame: 0,
                mix: crate::audio::Mix {
                    source_gain_db: 0.0,
                    duck_music: false,
                    cues: Vec::new(),
                },
                overlays: Vec::new(),
                captions: Vec::new(),
            };
            workspace
                .update(|project| {
                    project.rate = Some(Rate { num: 25, den: 1 });
                    project.revisions.push(revision);
                    project.current = Some(rev_id);
                    Ok(())
                })
                .await
                .expect("seed committed revision");
            let ledger = json!({
                "schema_version": session::COMMIT_LEDGER_SCHEMA_VERSION,
                "requests": {
                    request_id: {
                        "parent": null,
                        "content": "{}",
                        "revision_id": rev_id.to_string(),
                        "revision_number": 1
                    }
                }
            });
            std::fs::write(
                workspace.dir.join(session::COMMIT_LEDGER_FILE),
                serde_json::to_vec(&ledger).unwrap(),
            )
            .expect("write ledger");
            let lookup = session::lookup_commit(&workspace, request_id)
                .await
                .expect("valid committed ledger");
            assert!(lookup.is_some());
            assert!(commit_evidence_without_lock(&workspace, request_id));
            let cancel = CancellationToken::new();
            cancel.cancel();
            let future = async {
                tokio::task::yield_now().await;
                42i32
            };
            let result = tokio::time::timeout(
                Duration::from_millis(500),
                await_speech_commit(future, &workspace, request_id, &cancel),
            )
            .await
            .expect("committed replay evidence must await the live future");
            assert!(matches!(result, SpeechCommitAwait::Finished(42)));
        }

        #[tokio::test]
        async fn semantically_malformed_ledger_is_conservative_evidence() {
            let (_temp, workspace) = test_workspace("cancel-bad-ledger-shape").await;
            std::fs::write(
                workspace.dir.join(session::COMMIT_LEDGER_FILE),
                b"{\"schema_version\":1,\"requests\":[]}",
            )
            .expect("write malformed ledger");
            assert!(commit_evidence_without_lock(&workspace, "req-bad-shape"));
            let cancel = CancellationToken::new();
            cancel.cancel();
            let future = async {
                tokio::task::yield_now().await;
                Err::<i32, &'static str>("authoritative-bad-shape")
            };
            let result = tokio::time::timeout(
                Duration::from_millis(500),
                await_speech_commit(future, &workspace, "req-bad-shape", &cancel),
            )
            .await
            .expect("malformed ledger must await the live future");
            assert!(matches!(
                result,
                SpeechCommitAwait::Finished(Err("authoritative-bad-shape"))
            ));
        }

        #[tokio::test]
        async fn unrelated_valid_pending_journal_does_not_block_cancel() {
            let (_temp, workspace) = test_workspace("cancel-other-journal").await;
            write_valid_pending_journal(&workspace, "req-someone-else");
            assert!(!commit_evidence_without_lock(&workspace, "req-ours"));
            let cancel = CancellationToken::new();
            cancel.cancel();
            let result: SpeechCommitAwait<Result<i32, ()>> = await_speech_commit(
                std::future::pending::<Result<i32, ()>>(),
                &workspace,
                "req-ours",
                &cancel,
            )
            .await;
            assert!(matches!(result, SpeechCommitAwait::Cancelled));
            // The unrelated legal journal remains untouched and loadable.
            let lookup = session::lookup_commit(&workspace, "req-someone-else")
                .await
                .expect("valid unrelated journal");
            assert!(lookup.is_none());
        }

        #[tokio::test]
        async fn corrupt_ledger_is_conservative_evidence_and_waits_for_authoritative_error() {
            let (_temp, workspace) = test_workspace("cancel-corrupt-ledger").await;
            std::fs::write(
                workspace.dir.join(session::COMMIT_LEDGER_FILE),
                b"{not valid ledger json",
            )
            .expect("write corrupt ledger");
            assert!(commit_evidence_without_lock(&workspace, "req-corrupt"));
            let cancel = CancellationToken::new();
            cancel.cancel();
            let future = async {
                tokio::task::yield_now().await;
                Err::<i32, &'static str>("authoritative-corrupt-ledger")
            };
            let result = tokio::time::timeout(
                Duration::from_millis(500),
                await_speech_commit(future, &workspace, "req-corrupt", &cancel),
            )
            .await
            .expect("corrupt ledger evidence must await the live future");
            assert!(matches!(result, SpeechCommitAwait::Finished(Err("authoritative-corrupt-ledger"))));
        }
    }
}

pub use pi_speech::ToolFailure;
pub use pi_speech::tool_is_speech_request;
pub use pi_speech::tool_requires_commit;
pub use pi_speech::use_tool as use_pi_tool;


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
                        "mode": {"type": "string", "enum": ["merge", "replace", "rebuild"]},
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

#[cfg(test)]
mod selection_context_tests {
    use super::*;
    use crate::{
        audio::Mix,
        cover::Design,
        project::{selection_fixture::fixture, MixDraft, Selection},
        store::Store,
    };
    use serde_json::json;

    #[tokio::test]
    async fn speech_commits_check_history_even_when_first_reference_is_a_source() {
        let f = fixture();
        let mut turn = Turn::new("缩短停顿".into(), Some(Selection::Source {
            asset_id: f.asset_id, start_frame: 0, end_frame: 10,
        }), Some("mock".into()));
        turn.additional_selections.push(Selection::Timeline {
            revision_id: f.old_id, start_frame: 10, end_frame: 30, clip_id: None,
        });
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(&temp.path().join("data")).unwrap();
        let created = store.create("speech".into()).await.unwrap();
        let workspace = store.get(created.id).await.unwrap();
        workspace.update(|stored| {
            *stored = f.project;
            stored.id = created.id;
            stored.turns.push(turn.clone());
            Ok(())
        }).await.unwrap();
        for args in [
            json!({"schema": speech_ir::SPEECH_EDIT_SCHEMA_V1}),
            json!({"speech": {"action": "apply_pause_candidate"}}),
        ] {
            let result = use_pi_tool("apply_edit", args, &Provider::from_env().unwrap(),
                &Engines::from_env(), &workspace, turn.id, CancellationToken::new()).await;
            let error = result.err().expect("historical selection must prevent a speech edit");
            let failure = error.downcast_ref::<ToolFailure>().unwrap();
            assert!(failure.message.contains("历史版本"), "{failure:?}");
        }
    }

    #[test]
    fn single_selection_keeps_legacy_model_text_with_cover_and_mix() {
        let f = fixture();
        let mut turn = Turn::new("改这句".into(), Some(Selection::Caption {
            revision_id: f.current_id, start_frame: 20, end_frame: 40, caption_id: f.caption_id,
        }), None);
        turn.cover = Some(serde_json::from_value::<Design>(json!({
            "background": {"kind": "source", "id": f.asset_id, "frame": 0}, "ratio": "16:9", "title": "标题"
        })).unwrap());
        turn.mix_draft = Some(MixDraft { revision_id: f.current_id, mix: Mix::default() });
        let selection_text = "v2 caption cap1 \"字\" at 20..40. Target only this caption via caption_ops unless explicitly asked to cut video.";
        let expected = format!(
            "改这句\n\n[Attached selection: {selection_text}]\n\n[Attached cover draft: {}]\n\n[Attached mix draft: {}]",
            json!(turn.cover.as_ref().unwrap()), json!(turn.mix_draft.as_ref().unwrap())
        );
        assert_eq!(user_message_text(&f.project, &turn), expected);
        assert_eq!(user_input(&f.project, &turn)["content"], json!(expected));
    }

    #[tokio::test]
    async fn multiple_selections_are_numbered_in_stable_order_for_responses_and_pi() {
        let f = fixture();
        let mut turn = Turn::new("一起看".into(), Some(Selection::Source {
            asset_id: f.asset_id, start_frame: 0, end_frame: 10,
        }), None);
        turn.additional_selections = vec![
            Selection::Timeline {
                revision_id: f.current_id, start_frame: 10, end_frame: 50, clip_id: Some(f.current_clip),
            },
            Selection::Caption {
                revision_id: f.current_id, start_frame: 20, end_frame: 40, caption_id: f.caption_id,
            },
            Selection::Overlay {
                revision_id: f.current_id, start_frame: 10, end_frame: 30, overlay_id: f.overlay_id,
            },
        ];
        let text = user_message_text(&f.project, &turn);
        let lines = [
            "1. source a1 frames 0..10 (end exclusive)",
            "2. timeline v2 (clip c1) frames 10..50 (end exclusive)",
            "3. v2 caption cap1 \"字\" at 20..40. Target only this caption via caption_ops unless explicitly asked to cut video.",
            "4. v2 overlay ov1 at 10..30. Target only this overlay via overlay_ops unless explicitly asked to cut video.",
        ];
        let mut last = text.find("[Attached selections:\n").unwrap();
        for line in lines {
            let at = text.find(line).unwrap_or_else(|| panic!("missing {line}: {text}"));
            assert!(at > last, "selection order must be stable: {text}");
            last = at;
        }
        assert_eq!(user_input(&f.project, &turn)["content"], json!(text));
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(&temp.path().join("data")).unwrap();
        let created = store.create("pi".into()).await.unwrap();
        let workspace = store.get(created.id).await.unwrap();
        let mut project = f.project;
        project.id = created.id;
        workspace.update(|stored| { *stored = project.clone(); Ok(()) }).await.unwrap();
        let (prompt, _) = format_pi_prompt(&workspace, &workspace.snapshot().await, &turn, None);
        assert!(prompt.contains(&format!("User request:\n{text}")), "{prompt}");
    }
}
