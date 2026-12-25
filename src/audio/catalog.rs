//! Openverse is a discoverable index, not a hard-coded playlist. Resolve IDs
//! server-side, retaining attribution alongside the actual audio we downloaded.
use std::time::Duration;

use anyhow::Context;
use reqwest::{Client, Response, Url};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Engines, Input, MAX_BYTES, MAX_MS, Sound, Workspace};

const INDEX: &str = "https://api.openverse.org/v1/audio/";

#[derive(Clone, Serialize, Deserialize)]
pub struct Credit {
    pub id: Uuid,
    pub creator: String,
    pub page: String,
    pub license: String,
    pub version: String,
    pub license_url: String,
    pub source: String,
}

#[derive(Serialize)]
pub struct Hit {
    pub name: String,
    pub duration_ms: Option<u32>,
    pub credit: Credit,
    pub tags: Vec<String>,
    #[serde(skip)]
    url: Url,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Search {
    query: String,
    page: Option<u16>,
    #[serde(default)]
    include_by: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Collect {
    pub id: Uuid,
}

fn client() -> anyhow::Result<Client> {
    Ok(Client::builder().user_agent("Cutline/0.1 (desktop video editor)")
        .redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(45)).build()?)
}

async fn read(response: reqwest::Result<Response>, max: usize) -> anyhow::Result<Vec<u8>> {
    let mut response = response.context("连接声音素材库失败，请检查网络或导入本地音频")?;
    anyhow::ensure!(response.status().is_success(), "声音素材库返回 HTTP {}，请稍后重试或更换素材", response.status().as_u16());
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.context("声音下载中断")? {
        anyhow::ensure!(bytes.len() + chunk.len() <= max, "声音素材超过大小限制");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn parse(item: &serde_json::Value) -> Option<Hit> {
    let text = |field: &str| item[field].as_str();
    let url = Url::parse(text("url")?).ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https" || url.port().is_some() || !url.username().is_empty() || url.password().is_some()
        || !(matches!(host, "cdn.freesound.org" | "upload.wikimedia.org") || host.ends_with(".storage.jamendo.com"))
        || !matches!(text("license")?, "cc0" | "by") || item["duration"].as_u64().is_some_and(|d| d > MAX_MS as u64)
        || item["filesize"].as_u64().is_some_and(|n| n > MAX_BYTES as u64) {
        return None;
    }
    let short = |s: &str| s.chars().filter(|c| !c.is_control()).take(120).collect::<String>();
    Some(Hit {
        name: short(text("title")?),
        duration_ms: item["duration"].as_u64().map(|d| d as u32),
        credit: Credit {
            id: text("id")?.parse().ok()?, creator: short(text("creator").unwrap_or("Unknown")),
            page: text("foreign_landing_url")?.into(), license: text("license")?.into(),
            version: text("license_version").unwrap_or_default().into(), license_url: text("license_url")?.into(),
            source: short(text("source")?),
        },
        tags: item["tags"].as_array().into_iter().flatten().filter_map(|t| t["name"].as_str())
            .take(8).map(short).collect(),
        url,
    })
}

pub async fn search(body: Search) -> anyhow::Result<Vec<Hit>> {
    let query = body.query.trim();
    let page = body.page.unwrap_or(1);
    anyhow::ensure!((1..=120).contains(&query.chars().count()) && (1..=20).contains(&page), "请提供有效的关键词和页码");
    let response = client()?.get(INDEX).query(&[
        ("q", query), ("license", if body.include_by { "cc0,by" } else { "cc0" }),
        ("page_size", "12"), ("page", &page.to_string()),
    ]).send().await;
    let parsed: serde_json::Value = serde_json::from_slice(&read(response, 1024 * 1024).await?)
        .context("无法读取声音搜索结果")?;
    Ok(parsed["results"].as_array().context("没有可读的声音列表")?.iter().filter_map(parse)
        .filter(|hit| body.include_by || hit.credit.license == "cc0").collect())
}

async fn download(id: Uuid) -> anyhow::Result<Input> {
    let client = client()?;
    let result = read(client.get(format!("{INDEX}{id}/")).send().await, 1024 * 1024).await?;
    let hit = parse(&serde_json::from_slice(&result)?).filter(|hit| hit.credit.id == id)
        .context("此素材缺少可用音频或授权信息，请更换一条")?;
    let bytes = read(client.get(hit.url).send().await, MAX_BYTES).await?;
    Ok(Input { bytes, name: hit.name, credit: Some(hit.credit), synth: None, workspace_rel: None })
}

pub async fn candidate(
    engines: &Engines, workspace: &Workspace, id: Uuid, preview: bool,
) -> anyhow::Result<(tempfile::TempPath, u32)> {
    super::prepare(engines, workspace, &download(id).await?, preview).await
}

pub async fn collect(
    engines: &Engines, workspace: &Workspace, id: Uuid, turn_id: Option<Uuid>,
) -> anyhow::Result<Sound> {
    if let Some(existing) = workspace.snapshot().await.sounds.into_iter()
        .find(|s| s.credit.as_ref().is_some_and(|credit| credit.id == id)) {
        return Ok(existing);
    }
    super::import(engines, workspace, download(id).await?, turn_id).await
}
