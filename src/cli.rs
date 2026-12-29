//! Cutline CLI: thin local helper (`cutline import|audio|cover|export|tool ...`) used inside Pi's
//! shell for low-frequency capabilities (cover design, Openverse audio search, synth SFX, media
//! import, audio signal measurement, SRT/FCPXML export), plus standalone project commands
//! (`cutline project open|locate ...`, `cutline inspect ...`, T09-A) that never read the Pi
//! session environment (`CUTLINE_URL` / `CUTLINE_INTERNAL_TOKEN` / `CUTLINE_PROJECT_ID`).
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Context;
use reqwest::Client;
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application::{
    ApplicationError,
    inspect::InspectProjectContent,
    locate::{self, InspectOptions, ProjectSummary},
};

pub fn is_subcommand(first_arg: &str) -> bool {
    matches!(
        first_arg,
        "help"
            | "--help"
            | "-h"
            | "import"
            | "audio"
            | "cover"
            | "export"
            | "tool"
            | "project"
            | "inspect"
            | "mcp"
    )
}

pub async fn run_cli(args: &[String]) -> anyhow::Result<()> {
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    match cmd {
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        "project" => run_project_cli(&args[1..]).await,
        "inspect" => run_inspect_cli(&args[1..]).await,
        "mcp" => run_mcp_cli(&args[1..]).await,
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
  cutline [workspace_folder] [--open] [--desktop]

Standalone project commands (no running Cutline/Pi session required):
  cutline project open <folder> [--data <dir>]
  cutline project locate <folder> [--data <dir>]
  cutline inspect <folder> [--data <dir>] [--compact] [--detail json] [--project <uuid>]
  Output is one JSON object on stdout (success) or one JSON error object on stderr (failure).
  Exit codes: 0 success, 2 arguments/unauthorized directory, 3 project not found/mismatch, 1 other errors.

Standalone MCP stdio server (no running Cutline/Pi session required):
  cutline mcp serve [--data <dir>] [--verbose]
  cutline mcp --help
  Newline-delimited JSON-RPC 2.0 on stdin/stdout (stdout protocol only). EOF exits 0.
  project_task apply_edit requires an explicit fixed expected_revision (plus project_id and a
  stable request_id for retry-safe edits), returns a top-level commit credential, and replays
  the original revision without duplicate versions; see `cutline mcp --help`.
  Local owner routing: when a Cutline desktop/local service holds the data-directory .lock,
  standalone CLI locate/inspect and MCP tools reuse that service's existing Store/Workspace
  over the trusted local owner channel; without a service they run standalone. Legacy CLI
  project open against the same online data owner keeps the existing store_locked behavior.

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

// ---------------------------------------------------------------------------
// Standalone project commands (T09-A)
//
// Arguments:
//   cutline project open <folder> [--data <dir>]
//   cutline project locate <folder> [--data <dir>]
//   cutline inspect <folder> [--data <dir>] [--compact] [--detail json] [--project <uuid>]
// Only the `--flag value` form is accepted; duplicate value flags, unknown
// flags, extra positional arguments, blank folders, malformed UUIDs, and
// `--detail` values other than `json` fail with `invalid_arguments`. A folder
// whose name begins with `-` must be passed as `./-name`. Folder and `--data`
// paths keep their original bytes (leading/trailing spaces are significant);
// `trim()` is used only to decide whether an argument is blank.
// `--detail json` turns on JSON detail (and forces JSON content even if
// `--compact` is also present, mirroring `application::inspect::inspect_project`).
//
// Success (exit 0, stderr empty, stdout exactly one newline-terminated JSON line):
//   project.open:
//     {"ok":true,"command":"project.open","project":{"id","name","workspace_dir",
//      "version_count","current_revision","created"},"data_dir":"..."}
//   project.locate:
//     {"ok":true,"command":"project.locate","project":{"id","name","workspace_dir",
//      "version_count","current_revision"},"data_dir":"..."}
//   inspect:
//     {"ok":true,"command":"inspect","project":{"id","name","workspace_dir",
//      "version_count","current_revision"},"data_dir":"...","summary":"...",
//      "content":<project_view JSON object | compact digest string>}
//   `current_revision` is {"id":"<uuid>","number":N} or null. Keys are emitted
//   in the declaration order of the response structs above.
//
// Failure (exit code by category, stdout empty, stderr exactly one JSON line):
//   {"ok":false,"error":{"code":"<snake_case>","message":"..."}}
//   2 = invalid_arguments / unauthorized_directory
//   3 = project_not_found / project_mismatch
//   1 = store_locked / store_open / workspace_sync / workspace_busy / internal
// Messages are fixed strings; only unknown/duplicate argument errors echo the
// offending argument token (deterministic for the same input).
//
// These commands never call `invoke_internal`, never read `CUTLINE_URL`,
// `CUTLINE_INTERNAL_TOKEN`, or `CUTLINE_PROJECT_ID`, and never start a server.
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct CliErrorEnvelope {
    ok: bool,
    error: CliErrorBody,
}

#[derive(Serialize)]
struct CliErrorBody {
    code: &'static str,
    message: String,
}

#[derive(Serialize)]
struct ProjectEnvelope<'a> {
    ok: bool,
    command: &'static str,
    project: &'a ProjectSummary,
    data_dir: &'a Path,
}

#[derive(Serialize)]
struct InspectEnvelope<'a> {
    ok: bool,
    command: &'static str,
    project: &'a ProjectSummary,
    data_dir: &'a Path,
    summary: &'a str,
    content: InspectContent,
}

#[derive(Serialize)]
#[serde(untagged)]
enum InspectContent {
    Json(Value),
    Compact(String),
}

fn invalid_arguments(message: impl Into<String>) -> ApplicationError {
    ApplicationError::new(locate::ERR_INVALID_ARGUMENTS, message)
}

fn exit_code_for(code: &str) -> i32 {
    match code {
        locate::ERR_INVALID_ARGUMENTS | locate::ERR_UNAUTHORIZED_DIRECTORY => 2,
        locate::ERR_PROJECT_NOT_FOUND | locate::ERR_PROJECT_MISMATCH => 3,
        _ => 1,
    }
}

/// Write one JSON error line to stderr (stdout stays empty) and exit with the category code.
fn exit_with_error(error: &ApplicationError) -> ! {
    let payload = CliErrorEnvelope {
        ok: false,
        error: CliErrorBody {
            code: error.code,
            message: error.message.clone(),
        },
    };
    match serde_json::to_string(&payload) {
        Ok(text) => eprintln!("{text}"),
        Err(_) => eprintln!(
            r#"{{"ok":false,"error":{{"code":"internal","message":"无法序列化错误输出"}}}}"#
        ),
    }
    std::process::exit(exit_code_for(error.code));
}

fn print_json<T: Serialize>(payload: &T) {
    match serde_json::to_string(payload) {
        Ok(text) => println!("{text}"),
        Err(_) => exit_with_error(&ApplicationError::new(
            locate::ERR_INTERNAL,
            "无法序列化 JSON 输出",
        )),
    }
}

struct FolderDataArgs {
    folder: String,
    data: Option<String>,
}

struct InspectArgs {
    folder: String,
    data: Option<String>,
    compact: bool,
    detail: Option<String>,
    project: Option<Uuid>,
}

fn take_flag_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<String, ApplicationError> {
    let value = args
        .get(*index + 1)
        .ok_or_else(|| invalid_arguments(format!("{flag} 缺少参数值")))?;
    if value.trim().is_empty() || value.starts_with("--") {
        return Err(invalid_arguments(format!("{flag} 缺少参数值")));
    }
    let value = value.clone();
    *index += 2;
    Ok(value)
}

fn parse_folder_data(args: &[String]) -> Result<FolderDataArgs, ApplicationError> {
    let mut folder: Option<String> = None;
    let mut data: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--data" {
            if data.is_some() {
                return Err(invalid_arguments("参数重复: --data"));
            }
            data = Some(take_flag_value(args, &mut index, "--data")?);
        } else if arg.starts_with('-') {
            return Err(invalid_arguments(format!("未知参数: {arg}")));
        } else if arg.trim().is_empty() {
            return Err(invalid_arguments("缺少工作区目录参数"));
        } else if folder.is_some() {
            return Err(invalid_arguments("多余的位置参数"));
        } else {
            folder = Some(arg.clone());
            index += 1;
        }
    }
    let folder = folder.ok_or_else(|| invalid_arguments("缺少工作区目录参数"))?;
    Ok(FolderDataArgs { folder, data })
}

fn parse_inspect_args(args: &[String]) -> Result<InspectArgs, ApplicationError> {
    let mut folder: Option<String> = None;
    let mut data: Option<String> = None;
    let mut compact = false;
    let mut detail: Option<String> = None;
    let mut project: Option<Uuid> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--data" => {
                if data.is_some() {
                    return Err(invalid_arguments("参数重复: --data"));
                }
                data = Some(take_flag_value(args, &mut index, "--data")?);
            }
            "--compact" => {
                compact = true;
                index += 1;
            }
            "--detail" => {
                if detail.is_some() {
                    return Err(invalid_arguments("参数重复: --detail"));
                }
                let value = take_flag_value(args, &mut index, "--detail")?;
                if value.trim() != "json" {
                    return Err(invalid_arguments("--detail 仅支持 json"));
                }
                detail = Some("json".into());
            }
            "--project" => {
                if project.is_some() {
                    return Err(invalid_arguments("参数重复: --project"));
                }
                let value = take_flag_value(args, &mut index, "--project")?;
                let id = value
                    .trim()
                    .parse::<Uuid>()
                    .map_err(|_| invalid_arguments("--project 需要有效的项目 UUID"))?;
                project = Some(id);
            }
            _ if arg.starts_with('-') => {
                return Err(invalid_arguments(format!("未知参数: {arg}")));
            }
            _ if arg.trim().is_empty() => {
                return Err(invalid_arguments("缺少工作区目录参数"));
            }
            _ => {
                if folder.is_some() {
                    return Err(invalid_arguments("多余的位置参数"));
                }
                folder = Some(arg.clone());
                index += 1;
            }
        }
    }
    let folder = folder.ok_or_else(|| invalid_arguments("缺少工作区目录参数"))?;
    Ok(InspectArgs {
        folder,
        data,
        compact,
        detail,
        project,
    })
}

async fn run_project_cli(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    match sub {
        "open" => {
            let parsed = parse_folder_data(rest).unwrap_or_else(|error| exit_with_error(&error));
            let data_dir = locate::resolve_data_dir(parsed.data.as_deref())
                .unwrap_or_else(|error| exit_with_error(&error));
            let outcome = locate::open_project(&parsed.folder, &data_dir)
                .await
                .unwrap_or_else(|error| exit_with_error(&error));
            print_json(&ProjectEnvelope {
                ok: true,
                command: "project.open",
                project: &outcome.project,
                data_dir: &outcome.data_dir,
            });
            Ok(())
        }
        "locate" => {
            let parsed = parse_folder_data(rest).unwrap_or_else(|error| exit_with_error(&error));
            let data_dir = locate::resolve_data_dir(parsed.data.as_deref())
                .unwrap_or_else(|error| exit_with_error(&error));
            let outcome = locate::locate_project(&parsed.folder, &data_dir)
                .await
                .unwrap_or_else(|error| exit_with_error(&error));
            print_json(&ProjectEnvelope {
                ok: true,
                command: "project.locate",
                project: &outcome.project,
                data_dir: &outcome.data_dir,
            });
            Ok(())
        }
        "" | "help" | "--help" | "-h" => exit_with_error(&invalid_arguments(
            "用法: cutline project <open|locate> <folder> [--data <dir>]",
        )),
        other => exit_with_error(&invalid_arguments(format!(
            "未知 project 子命令: {other}（支持 open、locate）"
        ))),
    }
}

async fn run_inspect_cli(args: &[String]) -> anyhow::Result<()> {
    let parsed = parse_inspect_args(args).unwrap_or_else(|error| exit_with_error(&error));
    let data_dir = locate::resolve_data_dir(parsed.data.as_deref())
        .unwrap_or_else(|error| exit_with_error(&error));
    let options = InspectOptions {
        compact: parsed.compact,
        detail: parsed.detail,
        expected_project: parsed.project,
    };
    let outcome = locate::inspect_project_at(&parsed.folder, &data_dir, &options)
        .await
        .unwrap_or_else(|error| exit_with_error(&error));
    let content = match outcome.content {
        InspectProjectContent::Json(value) => InspectContent::Json(value),
        InspectProjectContent::CompactText(text) => InspectContent::Compact(text),
    };
    print_json(&InspectEnvelope {
        ok: true,
        command: "inspect",
        project: &outcome.project,
        data_dir: &outcome.data_dir,
        summary: &outcome.summary,
        content,
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Standalone MCP stdio server (T09-B)
//
// Usage:
//   cutline mcp serve [--data <dir>] [--verbose]
//   cutline mcp --help
//
// The data directory is resolved once at startup with the same precedence as
// T09-A (`--data`, non-empty CUTLINE_DATA, ./data) and is never overridden by
// tool arguments. stdout carries only newline-delimited JSON-RPC protocol
// messages; diagnostics go to stderr and are silent unless --verbose is used.
// ---------------------------------------------------------------------------

struct McpServeArgs {
    data: Option<String>,
    verbose: bool,
}

fn parse_mcp_serve_args(args: &[String]) -> Result<McpServeArgs, ApplicationError> {
    let mut data: Option<String> = None;
    let mut verbose = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--data" => {
                if data.is_some() {
                    return Err(invalid_arguments("参数重复: --data"));
                }
                data = Some(take_flag_value(args, &mut index, "--data")?);
            }
            "--verbose" => {
                verbose = true;
                index += 1;
            }
            other => return Err(invalid_arguments(format!("未知参数: {other}"))),
        }
    }
    Ok(McpServeArgs { data, verbose })
}

fn print_mcp_help() {
    println!(
        "{}",
        r##"Cutline MCP stdio server

Usage:
  cutline mcp serve [--data <dir>] [--verbose]
  cutline mcp --help

Transport:
  Newline-delimited JSON-RPC 2.0 on stdin/stdout (MCP stdio, UTF-8).
  stdout carries only protocol JSON; diagnostics go to stderr and are silent unless --verbose.
  EOF on stdin cancels active jobs and unstarted/queued request tasks, cleans up owned resources,
  and exits with status 0.
  Notifications (objects without id, including malformed params/method) never receive a response.
  JSON parse errors return -32700 id:null; invalid requests with id return -32600/-32602.
  Protocol-level unknown method/tool/action/parameter errors keep their JSON-RPC codes (-32601 for
  unknown method, -32602 for invalid tool/action/parameters, -32600 for invalid request) with fixed
  safe messages and do not echo client-supplied method/tool/action/parameter text.
  apply_edit business errors stay isError=true with structured error.code (project_mismatch,
  parent_conflict, request_conflict, revision_not_found, workspace_busy, preview_failed, etc.)
  and post-commit preview failures retain the top-level commit credential.
  JSON-RPC batch arrays are accepted only after initialize negotiates 2025-03-26 or 2024-11-05;
  2025-06-18, uninitialized and unknown versions reject arrays with -32600 id:null.

Data directory (fixed for the server session):
  --data <dir>  >  non-empty CUTLINE_DATA  >  ./data
  Tool arguments cannot override the data directory; workspace folders inside it are rejected.
  When a Cutline desktop/local service owns this data directory, tool calls route through the
  trusted local owner channel to that service's existing Store/Workspace (same application
  validation, commit ledger, preview and protection rules); without a service they run
  standalone. Job ids stay session-local, while job cancel, protocol cancellation and EOF
  propagate to the owner task; lost responses replay by request_id without a new version.
  Owner-channel results over capacity keep the small commit/result envelope with
  images_omitted=true plus retrieval, or a retryable structured result_too_large error.

Methods:
  initialize, notifications/initialized, ping, tools/list, tools/call,
  notifications/cancelled (cancels an in-flight request id)

Tools:
  project_open { folder }
    Opens/creates and binds a project. The first open of an unbound project syncs the workspace
    (may import/normalize media and generate poster/cover files; not pure read-only; creates no
    timeline revision). Reopening a bound project reuses the binding without rescanning or
    automatically importing original/delivered files; new media must use project_task
    action="import".
  project_locate { folder }
    Read-only lookup of an already-bound project; never scans or creates data/projects.
  inspect_project { folder, compact?, detail?, project_id? }
    Read-only timeline inspection (Store lock and interrupted running-turn recovery still apply).
  export_timeline { folder, format: "fcpxml"|"srt", version?, project_id?, job? }
    Read-only FCPXML 1.10 / SRT text export (no files written, no new revision); job=true resolves
    and pins the selected/default/current version to a fixed revision UUID at enqueue and returns
    a queryable job id. FCPXML output is not verified by importing into Final Cut Pro.
  project_task { folder, action, input?, job? }
    Restricted workflow for no-shell hosts. action: open | import | view_frames | transcribe |
    apply_edit | preview | export | speech_index_build | speech_index | speech_analyze |
    speech_candidates | apply_pause_candidate | speech_review | speech_audition |
    speech_preview_retry | job_status | job_cancel. import/export paths must stay inside
    the authorized workspace folder; no arbitrary shell commands or host filesystem reads are
    accepted. job=true is supported for import, transcribe, apply_edit, export,
    speech_index_build, speech_analyze and apply_pause_candidate; it returns a
    queryable job id, and export/transcribe selectors (default/current) are pinned to a fixed
    revision/asset UUID at enqueue before execution; speech actions require explicit fixed
    expected_revision/version values.
    Speech workflow (K5): apply_edit with input.schema="cutline.speech.v1" is split into the
    strict speech application layer (only schema/project_id/expected_revision/index_snapshot/
    request_id/edits; manual frame operations in the same input are rejected before any write).
    remove_words and restore_pause use short index IDs; speech_index_build builds sidecar
    evidence from a fixed revision's transcription without adding a version; speech_index,
    speech_candidates and speech_review are paginated read-only queries (review defaults to the
    top 3 risks); speech_analyze and apply_pause_candidate analyze/recover natural pause
    candidates using explicit or bounded local audio windows; speech_audition returns A/B
    relative audition references (no audio bytes or absolute paths); speech_preview_retry
    recovers a fixed revision preview via the B02 worker without adding a version. Reusing a
    request_id returns the same commit credential; unknown fields, stale indexes/parents,
    locked/protected regions and scope errors commit nothing. Speech actions are implemented
    and tested with synthetic/offline inputs; real human audio/ASR/models remain unverified.
    apply_edit input is strict: expected_revision is required and must be an explicit fixed
    version alias/UUID (or JSON null only for an empty timeline); missing values, string
    null/none/empty and current/latest aliases are rejected with -32602 before any turn/job/write.
    request_id requires the real project_id; unknown or mixed-protocol fields are -32602.
    One stable request_id replays the original committed revision (replayed=true) without a new
    turn, version or preview. Success, replay and post-commit preview failure include top-level
    commit {request_id, committed, revision_id, revision_number, replayed, preview_state} while
    preserving project/result/summary and image blocks; oversized image blocks are omitted with a
    small commit/result envelope and retrieval recipe. Replay with proof frames extracts the proof
    image read-only from the fixed revision's existing preview; if the preview is unavailable or
    extraction fails, images_omitted plus an executable retrieval recipe are returned instead.
    import input {kind: "video"|"sound"|"artwork", path, name?, compact?}; transcribe input
    {target?, id?, language?, force?, words_for?, compact?}; view_frames input
    {target?, id?, frames?, start_frame?, end_frame?, count?, cols?, compact?}; preview input
    {version?, project_id?, retry?}; export input
    {format: "srt"|"fcpxml"|"mp4", version?, project_id?, path?, overwrite?}.
  preview action input {version?, project_id?, retry?}: normal preview queries are read-only;
    preview retry=true recovers/generates preview for the fixed committed revision UUID. Preview five
    persisted states are saved/pending/generating/playable/failed; only a trusted regular
    non-symlink file inside the fixed revision directory whose persisted state is playable is
    served (legacy projects without preview records derive playable from a trusted regular file).
    failed/saved/pending/generating reject stale preview files without reading, exporting or
    transcribing; symlink/directory/special/outside targets report preview_missing or
    untrusted_preview_path and are never read; permission/IO errors fail closed as
    preview_permission_error/preview_io_error. Trusted preview bytes are copied to a private
    temp file before FFmpeg/frame/export/transcription reads to avoid TOCTOU and cleaned
    afterward; hard links remain a local revision-dir write trust boundary. Proof images that are
    unavailable/untrusted/oversized return images_omitted=true plus retrieval.
  project_task export: SRT/FCPXML are pure project/text exports that do not trigger the preview
    worker or FFmpeg and create no revision; MP4 only copies the fixed revision's trusted,
    playable preview without re-encoding and creates no new revision. Default target conflict
    returns output_exists without touching the old file. overwrite=true only permits replacing a
    known export previously recorded by this application whose recorded identity, size and
    SHA-256 digest are unchanged; it is not a general overwrite switch. Rejections leave old
    files/ledger/workspace unchanged; FCPXML remains unverified in Final Cut Pro.
  job_status { job_id }
    Query an export_timeline or project_task job in this server session (queued/running/completed/
    failed/cancelled, timestamps, result or structured error). Completed carries the success
    result or a commit-bearing error envelope (result.ok=false, result.error.code, result.commit,
    e.g. preview_failed) and must be read via result.ok/error.code/result.commit; failed carries
    error.code/message and no result; cancelled carries no result/error.
  job_cancel { job_id }
    Request cancellation of a job in this server session. A queued job cancels immediately with
    zero backend invocation, zero version and zero export. A running job cancels as cancelled
    only when its work can be confirmed uncommitted/unpublished; once an edit commit or export
    publish is authoritative, cancellation settles as completed with the real commit credential
    or actual fixed version/artifact (never falsely cancelled/null). While confirmation is
    unconfirmed, state stays running with cancel_requested=true and
    cancel_confirmation="pending_verification". Terminal jobs are immutable: completed/failed/
    cancelled states and finished_at never change, and repeated cancel is idempotent. For
    job=true, a post-commit preview failure is completed with result.ok=false,
    result.error.code="preview_failed" and result.commit preserved. job=true selectors using
    current/default are pinned at enqueue before execution.

Contracts and limits:
  Optional string fields (detail, project_id, version) are omitted or strings; explicit null is
  rejected with -32602. Unknown fields are rejected with -32602. For apply_edit, explicit
  expected_revision:null is accepted for an empty timeline (and rejected as parent_conflict once
  a version exists); other omitted/floating parent forms are rejected.
  Default limits: stdin line 2 MiB, output JSON value 32 MiB, job result 8 MiB, max 64 jobs.
  Output limits count compact JSON value bytes, not including the trailing newline.
  Oversized input lines return -32600 id:null; oversized output/tool results become structured
  errors; oversized job results fail as result_too_large; the job table evicts the oldest
  terminal job first and rejects new jobs with job_limit_exceeded when all 64 are active.
  Transcription uses a fixed local policy: only local ASR engines (faster-whisper/whisper-cli/
  whisper) are used; it will not call cloud transcription or download models automatically.
  Missing local engine/model returns structured failure local_backend_unavailable /
  local_model_unavailable (MCP business code action_failed). TranscribePolicy::explicit_cloud is
  only an explicit opt-in type definition and is not enabled by any current entry point.
  The top-level tool set remains exactly seven tools: project_open, project_locate,
  inspect_project, export_timeline, project_task, job_status, job_cancel.

Current coverage: project_open, project_locate, inspect_project, export_timeline,
project_task (restricted open/import/view evidence/transcribe/edit/preview/export/speech
index-build, analysis, candidates, pause-candidate, review, audition and preview retry + job
dispatch), job_status and job_cancel. project_task accepts only strict action inputs and
workspace-confined media/export paths; there is still no arbitrary shell/read/write tool and
FCPXML text output has not been validated by importing into Final Cut Pro."##
    );
}

async fn run_mcp_cli(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    match sub {
        "help" | "--help" | "-h" => {
            print_mcp_help();
            Ok(())
        }
        "serve" => {
            let parsed = parse_mcp_serve_args(rest).unwrap_or_else(|error| exit_with_error(&error));
            let data_dir = locate::resolve_data_dir(parsed.data.as_deref())
                .unwrap_or_else(|error| exit_with_error(&error));
            let server = std::sync::Arc::new(crate::mcp::McpServer::new(data_dir));
            server.serve_stdio(parsed.verbose).await
        }
        "" => exit_with_error(&invalid_arguments(
            "用法: cutline mcp serve [--data <dir>] [--verbose]（或 cutline mcp --help）",
        )),
        other => exit_with_error(&invalid_arguments(format!(
            "未知 mcp 子命令: {other}（支持 serve；cutline mcp --help 查看用法）"
        ))),
    }
}
