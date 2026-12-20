//! Thin local CLI client (`cutline import|audio|cover|export|tool ...`) used inside Pi's shell
//! so low-frequency capabilities (cover design, Openverse audio search, synth SFX, media import,
//! audio signal measurement, SRT/FCPXML export) require zero persistent tool-schema tokens.
use std::{env, path::PathBuf, time::Duration};

use anyhow::Context;
use reqwest::Client;
use serde_json::{Value, json};

pub fn is_subcommand(first_arg: &str) -> bool {
    matches!(
        first_arg,
        "help" | "--help" | "-h" | "import" | "audio" | "cover" | "export" | "tool"
    )
}

pub async fn run_cli(args: &[String]) -> anyhow::Result<()> {
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    match cmd {
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        "import" => cmd_import(&args[1..]).await,
        "audio" => cmd_audio(&args[1..]).await,
        "cover" => cmd_cover(&args[1..]).await,
        "export" => cmd_export(&args[1..]).await,
        "tool" => cmd_raw_tool(&args[1..]).await,
        other => anyhow::bail!("未知子命令「{other}」，运行 `cutline --help` 查看用法"),
    }
}

fn print_help() {
    println!(
        "\
Cutline CLI (Pi shell helper & local server)

Server mode:
  cutline [--open] [--desktop]

Project commands (inside Cutline Pi work/ shell):
  cutline import <video|sound|artwork> <path> [--name <title>]
  cutline audio analyze <source|timeline|original|sound|candidate> <id> [--start-ms N] [--duration-ms N]
  cutline audio search <query> [--page N] [--cc-by]
  cutline audio collect <credit_id>
  cutline audio synth <name> '<layers_json_array>'
  cutline audio audition <revision_id|current> '<mix_json>' [--start-ms N] [--duration-ms N]
  cutline cover preview '<design_json>' [--out preview.jpg]
  cutline cover create '<design_json>'
  cutline cover bg <ratio:16:9|9:16|1:1|3:4> <prompt>
  cutline export <srt|fcpxml> [output_path] [--version current|v1]
  cutline tool <tool_name> ['<json_args>']"
    );
}

async fn invoke_internal(tool: &str, arguments: Value) -> anyhow::Result<Value> {
    let base_url = env::var("CUTLINE_URL").context("缺少 CUTLINE_URL（请在 Cutline 会话内调用）")?;
    let project_id = env::var("CUTLINE_PROJECT_ID").context("缺少 CUTLINE_PROJECT_ID")?;
    let token = env::var("CUTLINE_INTERNAL_TOKEN").context("缺少 CUTLINE_INTERNAL_TOKEN")?;
    let url = format!("{base_url}/api/projects/{project_id}/internal/tool");

    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .build()?;
    let resp = client
        .post(url)
        .header("X-Cutline-Client", "local")
        .header("X-Cutline-Internal-Token", token)
        .json(&json!({ "tool": tool, "arguments": arguments }))
        .send()
        .await
        .context("连接本机 Cutline 服务失败")?;
    let status = resp.status();
    let payload: Value = resp.json().await.context("解析 Cutline 工具响应失败")?;
    if !status.is_success() || payload["ok"] != true {
        let msg = payload["error"].as_str().unwrap_or("Cutline 命令执行失败");
        anyhow::bail!("{msg}");
    }
    Ok(payload)
}

fn print_text_blocks(payload: &Value) {
    if let Some(blocks) = payload["content"].as_array() {
        for b in blocks {
            if b["type"] == "text"
                && let Some(t) = b["text"].as_str()
            {
                println!("{t}");
            }
        }
    } else if let Some(s) = payload["summary"].as_str() {
        println!("{s}");
    }
}

async fn cmd_import(args: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(args.len() >= 2, "用法: cutline import <video|sound|artwork> <path> [--name <名称>]");
    let kind = &args[0];
    let path = &args[1];
    let mut name: Option<String> = None;
    let mut i = 2;
    while i < args.len() {
        if args[i] == "--name" && i + 1 < args.len() {
            name = Some(args[i + 1].clone());
            i += 2;
        } else {
            anyhow::bail!("未知参数: {}", args[i]);
        }
    }
    let mut body = json!({ "kind": kind, "path": path, "compact": true });
    if let Some(n) = name {
        body["name"] = json!(n);
    }
    let res = invoke_internal("import_media", body).await?;
    print_text_blocks(&res);
    Ok(())
}

async fn cmd_audio(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match sub {
        "analyze" => {
            anyhow::ensure!(
                args.len() >= 3,
                "用法: cutline audio analyze <source|timeline|original|sound|candidate> <id> [--start-ms N] [--duration-ms N]"
            );
            let mut body = json!({ "target": args[1], "id": args[2], "compact": true });
            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--start-ms" if i + 1 < args.len() => {
                        body["start_ms"] = json!(args[i + 1].parse::<u32>()?);
                        i += 2;
                    }
                    "--duration-ms" if i + 1 < args.len() => {
                        body["duration_ms"] = json!(args[i + 1].parse::<u32>()?);
                        i += 2;
                    }
                    other => anyhow::bail!("未知参数: {other}"),
                }
            }
            let res = invoke_internal("analyze_audio", body).await?;
            print_text_blocks(&res);
        }
        "search" => {
            anyhow::ensure!(args.len() >= 2, "用法: cutline audio search <query> [--page N] [--cc-by]");
            let mut body = json!({ "query": args[1], "compact": true });
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--page" if i + 1 < args.len() => {
                        body["page"] = json!(args[i + 1].parse::<u16>()?);
                        i += 2;
                    }
                    "--cc-by" => {
                        body["include_by"] = json!(true);
                        i += 1;
                    }
                    other => anyhow::bail!("未知参数: {other}"),
                }
            }
            let res = invoke_internal("search_audio", body).await?;
            print_text_blocks(&res);
        }
        "collect" => {
            anyhow::ensure!(args.len() >= 2, "用法: cutline audio collect <credit_id>");
            let res = invoke_internal("collect_audio", json!({ "id": args[1], "compact": true })).await?;
            print_text_blocks(&res);
        }
        "synth" => {
            anyhow::ensure!(args.len() >= 3, "用法: cutline audio synth <name> '<layers_json_array>'");
            let layers: Value = serde_json::from_str(&args[2]).context("layers_json 必须是合法 JSON 数组")?;
            let res = invoke_internal("synthesize_audio", json!({ "name": args[1], "layers": layers, "compact": true })).await?;
            print_text_blocks(&res);
        }
        "audition" => {
            anyhow::ensure!(
                args.len() >= 3,
                "用法: cutline audio audition <revision_id|current> '<mix_json>' [--start-ms N] [--duration-ms N]"
            );
            let mix: Value = serde_json::from_str(&args[2]).context("mix_json 必须是合法 JSON 对象")?;
            let mut body = json!({ "revision_id": args[1], "mix": mix, "compact": true });
            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--start-ms" if i + 1 < args.len() => {
                        body["start_ms"] = json!(args[i + 1].parse::<u32>()?);
                        i += 2;
                    }
                    "--duration-ms" if i + 1 < args.len() => {
                        body["duration_ms"] = json!(args[i + 1].parse::<u32>()?);
                        i += 2;
                    }
                    other => anyhow::bail!("未知参数: {other}"),
                }
            }
            let res = invoke_internal("audition_mix", body).await?;
            print_text_blocks(&res);
        }
        _ => anyhow::bail!("用法: cutline audio <analyze|search|collect|synth|audition> ..."),
    }
    Ok(())
}

async fn cmd_cover(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match sub {
        "preview" | "create" => {
            anyhow::ensure!(args.len() >= 2, "用法: cutline cover {sub} '<design_json>' [--out preview.jpg]");
            let design: Value = serde_json::from_str(&args[1]).context("design_json 必须是合法 JSON 对象")?;
            let mut out_path: Option<PathBuf> = None;
            let mut i = 2;
            while i < args.len() {
                if args[i] == "--out" && i + 1 < args.len() {
                    out_path = Some(PathBuf::from(&args[i + 1]));
                    i += 2;
                } else {
                    anyhow::bail!("未知参数: {}", args[i]);
                }
            }
            let tool = if sub == "create" { "create_cover" } else { "preview_cover" };
            let res = invoke_internal(tool, design).await?;
            print_text_blocks(&res);
            if let Some(dest) = out_path
                && let Some(blocks) = res["content"].as_array()
                && let Some(img) = blocks.iter().find(|b| b["type"] == "image")
                && let Some(b64) = img["data"].as_str()
            {
                use base64::{Engine, engine::general_purpose::STANDARD};
                let bytes = STANDARD.decode(b64).context("封面图片解码失败")?;
                tokio::fs::write(&dest, bytes).await?;
                println!("Saved cover preview JPEG: {}", dest.display());
            }
        }
        "bg" => {
            anyhow::ensure!(args.len() >= 3, "用法: cutline cover bg <16:9|9:16|1:1|3:4> <prompt>");
            let ratio = &args[1];
            let prompt = args[2..].join(" ");
            let res = invoke_internal("generate_background", json!({ "ratio": ratio, "prompt": prompt })).await?;
            print_text_blocks(&res);
        }
        _ => anyhow::bail!("用法: cutline cover <preview|create|bg> ..."),
    }
    Ok(())
}

async fn cmd_export(args: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(!args.is_empty(), "用法: cutline export <srt|fcpxml> [output_path] [--version current|v1]");
    let format = &args[0];
    anyhow::ensure!(matches!(format.as_str(), "srt" | "fcpxml"), "导出格式仅支持 srt 或 fcpxml");
    let mut out_path: Option<PathBuf> = None;
    let mut version = String::from("current");
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--version" && i + 1 < args.len() {
            version = args[i + 1].clone();
            i += 2;
        } else if out_path.is_none() && !args[i].starts_with("--") {
            out_path = Some(PathBuf::from(&args[i]));
            i += 1;
        } else {
            anyhow::bail!("未知参数: {}", args[i]);
        }
    }
    let res = invoke_internal("export_timeline", json!({ "format": format, "id": version })).await?;
    let text = res["content"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|b| b["text"].as_str())
        .unwrap_or_default();
    if let Some(dest) = out_path {
        tokio::fs::write(&dest, text).await?;
        println!("Exported {format} to {}", dest.display());
    } else {
        print!("{text}");
    }
    Ok(())
}

async fn cmd_raw_tool(args: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(!args.is_empty(), "用法: cutline tool <tool_name> ['<json_args>']");
    let tool = &args[0];
    let arguments: Value = if let Some(raw) = args.get(1) {
        serde_json::from_str(raw).context("工具参数必须是合法 JSON")?
    } else {
        json!({})
    };
    let res = invoke_internal(tool, arguments).await?;
    print_text_blocks(&res);
    Ok(())
}
