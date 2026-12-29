//! Integration packaging and documentation contract tests for all supported hosts.
//!
//! Covers shared Skill/wrapper byte consistency (including executable bits),
//! WorkBuddy's standalone shop Skill format, manifest schemas, installed
//! wrapper data-directory/binary lookup rules, and the five B06 safe-retry
//! examples exercised through the real stdio MCP server.

use std::{
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use uuid::Uuid;

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read_json(path: &Path) -> Value {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

const SHARED_SKILL: &str = "integrations/shared/skills/cutline/SKILL.md";
const SHOP_SKILL: &str = "integrations/workbuddy/skill-marketplace/cutline/SKILL.md";

fn shared_skill_text() -> String {
    fs::read_to_string(repo().join(SHARED_SKILL)).expect("read shared SKILL.md")
}

fn fenced_json_blocks(markdown: &str) -> Vec<String> {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut blocks = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if lines[index].trim_start().starts_with("```json") {
            let start = index + 1;
            let mut end = start;
            while end < lines.len() && !lines[end].trim_start().starts_with("```") {
                end += 1;
            }
            assert!(end < lines.len(), "unclosed json fence at line {}", index + 1);
            blocks.push(lines[start..end].join("\n"));
            index = end + 1;
        } else {
            index += 1;
        }
    }
    blocks
}

fn marked_examples(markdown: &str, kind: &str) -> Vec<(String, Value)> {
    let marker = format!("<!-- {kind}: ");
    let lines: Vec<&str> = markdown.lines().collect();
    let mut examples = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(&marker) else {
            continue;
        };
        let name = rest
            .strip_suffix("-->")
            .unwrap_or_else(|| panic!("malformed example marker: {trimmed}"))
            .trim()
            .to_string();
        let mut cursor = index + 1;
        while cursor < lines.len() && lines[cursor].trim().is_empty() {
            cursor += 1;
        }
        assert!(
            cursor < lines.len() && lines[cursor].trim_start().starts_with("```json"),
            "example {name} must be followed by a json fence"
        );
        let start = cursor + 1;
        let mut end = start;
        while end < lines.len() && !lines[end].trim_start().starts_with("```") {
            end += 1;
        }
        assert!(end < lines.len(), "example {name} has an unclosed fence");
        let text = lines[start..end].join("\n");
        let value: Value = serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("example {name} is not valid JSON ({error}):\n{text}"));
        examples.push((name, value));
    }
    examples
}

fn find_example<'a>(examples: &'a [(String, Value)], name: &str) -> &'a Value {
    examples
        .iter()
        .find(|(label, _)| label == name)
        .map(|(_, value)| value)
        .unwrap_or_else(|| panic!("missing marked example {name}"))
}

fn is_fixed_parent(value: &Value) -> bool {
    match value.get("expected_revision") {
        Some(Value::Null) => true,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            !trimmed.is_empty()
                && !matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "null" | "none" | "empty" | "current" | "latest"
                )
        }
        _ => false,
    }
}

fn assert_local_transcription_document(name: &str, text: &str) {
    for needle in [
        "固定本地策略",
        "MCP/Agent/API/CLI",
        "只使用本机离线引擎",
        "不会因 `OPENAI_API_KEY` 自动回退云端或下载模型",
        "不会把素材音频、画面帧或转写文本外传",
        "结构化失败",
        "local_backend_unavailable",
        "local_model_unavailable",
        "TranscribePolicy::explicit_cloud()",
        "当前所有入口未启用",
        "显式 opt-in",
    ] {
        assert!(
            text.contains(needle),
            "{name}: missing fixed-local transcription policy sentence ({needle})"
        );
    }
    for forbidden in [
        "才可能回退云端",
        "时才回退云端",
        "才可能使用云端",
        "时才可能使用云端",
        "缺少本机引擎且配置密钥",
        "缺少本机引擎且配置 `OPENAI_API_KEY`",
        "未安装时平滑回退云端",
        "未安装时自动回退",
        "兼作生图与云端语音转写前缀",
        "云端语音转写密钥",
        "离线/云端语音转写",
        "多后端语音转写（faster-whisper / whisper-cli / whisper / 云端）",
        "回退云端 `/v1/audio/transcriptions`",
    ] {
        assert!(
            !text.contains(forbidden),
            "{name}: must not promise key-triggered or automatic cloud transcription fallback ({forbidden})"
        );
    }
}

fn assert_open_and_overwrite_document(name: &str, text: &str) {
    for needle in [
        "打开/重开语义",
        "重开复用现有绑定",
        "不重新扫描工作区新增文件",
        "不把导出文件自动导入",
        "新增素材必须显式调用",
        "project_task action=\"import\"",
        "导出覆盖语义",
        "默认拒绝覆盖已有目标",
        "output_exists",
        "仅允许替换此前由本应用成功导出并记账",
        "文件身份与内容摘要均未变的已知导出",
        "通用覆盖开关",
        "任意同扩展名的普通文件",
        "用户原始素材",
        "未绑定新文件",
        "用户替换或修改后的旧导出也不能被静默覆盖",
    ] {
        assert!(
            text.contains(needle),
            "{name}: missing MCP reopen/known-export overwrite policy text ({needle})"
        );
    }
    for forbidden in [
        "会扫描工作区文稿",
        "打开或创建绑定到授权工作区的项目并同步工作区",
        "打开/创建/同步项目",
        "project_open 会创建/同步项目",
        "project_open 会打开/创建项目并同步工作区",
        "或 `project_open` 工作区同步",
        "覆盖任意同扩展名",
        "任意同扩展名文件",
        "可覆盖任意",
        "允许覆盖任意",
        "支持覆盖任意",
        "覆盖同扩展名任意",
        "默认拒绝覆盖已有文件",
    ] {
        assert!(
            !text.contains(forbidden),
            "{name}: contains stale MCP reopen/overwrite claim ({forbidden})"
        );
    }
}

fn assert_no_stale_b05_g1_claim(name: &str, text: &str) {
    for forbidden in [
        "B05",
        "G1",
        "不保证“取消即无版本”",
        "不得宣称“取消即无版本”",
        "不得宣称取消即无版本",
        "不宣称取消即无版本",
        "取消即无版本",
        "后续跟进",
        "仍由 B05",
        "留 G1 核验",
        "留给 G1 核验",
        "终态文案",
        "后续调整失败终态",
        "未闭合",
        "取消语义仍由",
        "当前不保证",
    ] {
        assert!(
            !text.contains(forbidden),
            "{name}: contains stale B05/G1 cancellation or terminal-state claim ({forbidden})"
        );
    }
}

fn assert_frozen_async_terminal_document(name: &str, text: &str) {
    assert_no_stale_b05_g1_claim(name, text);
    for needle in [
        "pending_verification",
        "cancel_requested",
        "cancelled",
        "completed",
        "preview_failed",
        "result.commit",
        "result.ok=false",
        "finished_at",
        "job_not_found",
        "preview retry=true",
        "排队",
        "current",
        "排队期间新建版本不改变目标",
        "零后端",
        "零版本",
        "固定版本产物",
    ] {
        assert!(
            text.contains(needle),
            "{name}: missing frozen B05 async terminal/cancel policy text ({needle})"
        );
    }
}

fn assert_safe_edit_examples(markdown: &str, kind: &str) {
    let accepted = marked_examples(markdown, kind);
    let rejected = marked_examples(markdown, "b06-rejected-example");
    let required_accepted = [
        "empty_v1",
        "v1_delete",
        "replay_same_request",
        "stale_parent_conflict",
        "same_id_changed_content_conflict",
        "preview_fail_commit",
        "preview_retry",
    ];
    for name in required_accepted {
        find_example(&accepted, name);
    }
    let required_rejected = [
        "old_current",
        "omitted_parent",
        "pseudo_null_string",
        "request_id_without_project_id",
    ];
    for name in required_rejected {
        find_example(&rejected, name);
    }

    // Every JSON block in the document must be well-formed JSON.
    let all_blocks = fenced_json_blocks(markdown);
    assert!(!all_blocks.is_empty(), "documentation must contain JSON examples");
    for (index, block) in all_blocks.iter().enumerate() {
        serde_json::from_str::<Value>(block)
            .unwrap_or_else(|error| panic!("JSON block {index} is invalid ({error}):\n{block}"));
    }

    // Replayed request in the documentation must carry exactly the same
    // business arguments as the original v1 delete.
    assert_eq!(
        find_example(&accepted, "replay_same_request"),
        find_example(&accepted, "v1_delete"),
        "replay example must resend the same business request"
    );

    for (name, value) in &accepted {
        if name == "preview_retry" {
            continue;
        }
        assert_eq!(value["action"], json!("apply_edit"), "{name}: action");
        let input = value["input"]
            .as_object()
            .unwrap_or_else(|| panic!("{name}: input object required"));
        assert!(
            is_fixed_parent(&Value::Object(input.clone())),
            "{name}: expected_revision must be explicit JSON null or a fixed version/UUID"
        );
        assert!(
            input
                .get("project_id")
                .and_then(Value::as_str)
                .is_some_and(|raw| Uuid::parse_str(raw).is_ok()),
            "{name}: new examples require a real project_id UUID"
        );
        let request_id = input
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{name}: new examples require request_id"));
        assert!(!request_id.trim().is_empty(), "{name}: blank request_id");
    }
    let retry = find_example(&accepted, "preview_retry");
    assert_eq!(retry["action"], json!("preview"));
    assert_eq!(retry["input"]["retry"], json!(true));
    assert!(retry["input"]["project_id"].as_str().is_some_and(|raw| Uuid::parse_str(raw).is_ok()));

    // Rejected examples cover each legacy form that must still be refused.
    assert_eq!(
        find_example(&rejected, "old_current")["input"]["expected_revision"],
        json!("current")
    );
    assert!(
        find_example(&rejected, "omitted_parent")["input"]
            .get("expected_revision")
            .is_none()
    );
    assert_eq!(
        find_example(&rejected, "pseudo_null_string")["input"]["expected_revision"],
        json!("null")
    );
    assert!(
        find_example(&rejected, "request_id_without_project_id")["input"]
            .get("project_id")
            .is_none()
    );

    // No unmarked edit example (and no accepted example) may use a missing or
    // floating parent. `current` remains allowed for reads, not for apply_edit.
    for (index, block) in all_blocks.iter().enumerate() {
        let value: Value = serde_json::from_str(block).expect("validated above");
        if value["action"] != json!("apply_edit") || value.get("input").is_none() {
            continue;
        }
        let is_rejected_marker = rejected.iter().any(|(_, rejected_value)| rejected_value == &value);
        if !is_rejected_marker {
            assert!(
                is_fixed_parent(&value["input"]),
                "JSON block {index} looks like an accepted apply_edit example without a fixed parent:\n{block}"
            );
            assert!(
                value["input"]["request_id"].is_string() && value["input"]["project_id"].is_string(),
                "JSON block {index} looks like an accepted apply_edit example without request_id/project_id:\n{block}"
            );
        }
    }
}

#[test]
fn shared_skill_and_wrapper_are_identical_across_host_packages() {
    let canonical_skill = fs::read(repo().join(SHARED_SKILL)).expect("canonical skill");
    let skill = String::from_utf8(canonical_skill.clone()).expect("utf8 canonical skill");
    assert!(skill.starts_with("---\nname: cutline\n"));
    for needle in [
        "project_open",
        "project_locate",
        "inspect_project",
        "export_timeline",
        "project_task",
        "job_status",
        "job_cancel",
        "import_media",
        "view_frames",
        "transcribe",
        "apply_edit",
        "preview",
        "export",
        "Final Cut Pro",
        "不是纯只读",
        "expected_revision",
        "request_id",
        "project_id",
        "commit",
        "replayed",
        "preview_state",
        "parent_conflict",
        "request_conflict",
        "preview_failed",
        "preview_unavailable",
        "preview_retry",
        "images_omitted",
        "retrieval",
        "current",
        "MP4",
        "OPENAI_API_KEY",
        "CUTLINE_INTERNAL_TOKEN",
        "b06-example:",
        "b06-rejected-example:",
    ] {
        assert!(skill.contains(needle), "shared SKILL.md missing {needle}");
    }
    let ctx = include_str!("../integrations/shared/skills/cutline/SKILL.md");
    assert_eq!(skill, ctx);
    assert_safe_edit_examples(&skill, "b06-example");

    let skill_copies = [
        "integrations/codex/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/claude-code/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/qoder/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/dsh/skills/cutline/SKILL.md",
        "integrations/opencode/skills/cutline/SKILL.md",
        "integrations/workbuddy/connector/skills/cutline/SKILL.md",
    ];
    for copy in skill_copies {
        let bytes = fs::read(repo().join(copy)).unwrap_or_else(|error| panic!("read {copy}: {error}"));
        assert_eq!(bytes, canonical_skill, "{copy} drifted from shared SKILL.md");
    }

    let canonical_wrapper_path = repo().join("integrations/shared/bin/cutline-mcp");
    let canonical_wrapper = fs::read(&canonical_wrapper_path).expect("wrapper");
    let wrapper_text = String::from_utf8(canonical_wrapper.clone()).expect("utf8 wrapper");
    for needle in [
        "CUTLINE_BIN",
        "CUTLINE_DATA",
        "target/debug/cutline",
        "target/release/cutline",
        "exec \"$cutline_bin\" \"$@\"",
        "CODEX_HOME",
        "XDG_DATA_HOME",
        "Library/Application Support/Cutline",
        "LOCALAPPDATA",
        ".local/share}/cutline",
        "used_repo_binary",
    ] {
        assert!(wrapper_text.contains(needle), "wrapper missing {needle}");
    }
    assert!(!wrapper_text.contains("/Users/"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&canonical_wrapper_path)
            .expect("canonical wrapper metadata")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "shared wrapper must be executable");
    }
    let wrapper_copies = [
        "integrations/codex/plugins/cutline/bin/cutline-mcp",
        "integrations/claude-code/plugins/cutline/bin/cutline-mcp",
        "integrations/qoder/plugins/cutline/bin/cutline-mcp",
        "integrations/dsh/bin/cutline-mcp",
        "integrations/opencode/bin/cutline-mcp",
        "integrations/workbuddy/connector/bin/cutline-mcp",
    ];
    for copy in wrapper_copies {
        let path = repo().join(copy);
        let bytes = fs::read(&path).unwrap_or_else(|error| panic!("read {copy}: {error}"));
        assert_eq!(bytes, canonical_wrapper, "{copy} drifted from shared wrapper");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode();
            assert_ne!(mode & 0o111, 0, "{copy} must be executable");
        }
    }
}

#[test]
fn workbuddy_marketplace_skill_preserves_shop_format_while_syncing_protocol() {
    let shared = shared_skill_text();
    let shop = fs::read_to_string(repo().join(SHOP_SKILL)).expect("workbuddy marketplace skill");
    assert!(
        shop.starts_with("---\nname: cutline\ndisplay_name:"),
        "WorkBuddy standalone frontmatter/structure must be preserved"
    );
    for key in [
        "display_name:",
        "display_name_en:",
        "description_zh:",
        "description_en:",
        "version:",
        "author:",
        "examples_zh:",
        "examples_en:",
    ] {
        assert!(shop.contains(key), "standalone WorkBuddy skill missing {key}");
    }
    assert_ne!(shop, shared, "WorkBuddy shop skill must retain its dedicated format");
    for needle in [
        "expected_revision",
        "request_id",
        "project_id",
        "commit",
        "replayed",
        "preview_state",
        "parent_conflict",
        "request_conflict",
        "preview_failed",
        "preview_unavailable",
        "preview_retry",
        "images_omitted",
        "retrieval",
        "current",
        "MP4",
        "Final Cut Pro",
        "OPENAI_API_KEY",
        "b06-example:",
        "b06-rejected-example:",
    ] {
        assert!(shop.contains(needle), "standalone WorkBuddy skill missing {needle}");
    }
    assert_safe_edit_examples(&shop, "b06-example");
    // The shop-format examples are value-identical to the shared examples
    // exercised through the real MCP stdio server.
    for kind in ["b06-example", "b06-rejected-example"] {
        let shared_examples = marked_examples(&shared, kind);
        let shop_examples = marked_examples(&shop, kind);
        assert_eq!(
            shop_examples.len(),
            shared_examples.len(),
            "WorkBuddy shop {kind} count drifted from shared skill"
        );
        for (name, shared_value) in &shared_examples {
            assert_eq!(
                find_example(&shop_examples, name),
                shared_value,
                "WorkBuddy shop example {kind}/{name} drifted from the real-MCP-tested shared example"
            );
        }
    }
}

#[test]
fn docs_state_fixed_local_transcription_policy_without_cloud_fallback_promises() {
    let docs = [
        "README.md",
        "integrations/README.md",
        "integrations/shared/skills/cutline/SKILL.md",
        "integrations/codex/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/claude-code/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/qoder/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/dsh/skills/cutline/SKILL.md",
        "integrations/opencode/skills/cutline/SKILL.md",
        "integrations/workbuddy/connector/skills/cutline/SKILL.md",
        "integrations/workbuddy/skill-marketplace/cutline/SKILL.md",
        "integrations/workbuddy/connector/README.md",
        "integrations/codex/README.md",
        "integrations/claude-code/README.md",
        "integrations/qoder/README.md",
        "integrations/dsh/README.md",
        "integrations/opencode/README.md",
        "integrations/workbuddy/README.md",
    ];
    for path in docs {
        let text = fs::read_to_string(repo().join(path))
            .unwrap_or_else(|error| panic!("read {path}: {error}"));
        assert_local_transcription_document(path, &text);
    }
}

#[test]
fn docs_state_mcp_reopen_and_known_export_overwrite_policy() {
    let docs = [
        "README.md",
        "integrations/README.md",
        "integrations/shared/skills/cutline/SKILL.md",
        "integrations/codex/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/claude-code/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/qoder/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/dsh/skills/cutline/SKILL.md",
        "integrations/opencode/skills/cutline/SKILL.md",
        "integrations/workbuddy/connector/skills/cutline/SKILL.md",
        "integrations/workbuddy/skill-marketplace/cutline/SKILL.md",
        "integrations/workbuddy/connector/README.md",
        "integrations/codex/README.md",
        "integrations/claude-code/README.md",
        "integrations/qoder/README.md",
        "integrations/dsh/README.md",
        "integrations/opencode/README.md",
        "integrations/workbuddy/README.md",
    ];
    for path in docs {
        let text = fs::read_to_string(repo().join(path))
            .unwrap_or_else(|error| panic!("read {path}: {error}"));
        assert_open_and_overwrite_document(path, &text);
    }
    let codex_plugin = fs::read_to_string(
        repo().join("integrations/codex/plugins/cutline/.codex-plugin/plugin.json"),
    )
    .expect("codex plugin manifest");
    for needle in [
        "reopening an already-bound project reuses the binding",
        "without rescanning new workspace files or auto-importing exported files",
        "must be imported explicitly",
        "ledger-recorded known export",
        "never arbitrary same-extension files",
    ] {
        assert!(codex_plugin.contains(needle), "codex plugin description missing {needle}");
    }
    assert!(
        !codex_plugin.contains("project_open creates/binds a project and syncs its workspace"),
        "codex plugin description still has the old reopen sync claim"
    );
}

#[test]
fn docs_state_frozen_async_terminal_and_cancel_policy_without_stale_g1_claims() {
    let contract_docs = [
        "README.md",
        "integrations/README.md",
        "integrations/shared/skills/cutline/SKILL.md",
        "integrations/codex/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/claude-code/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/qoder/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/dsh/skills/cutline/SKILL.md",
        "integrations/opencode/skills/cutline/SKILL.md",
        "integrations/workbuddy/connector/skills/cutline/SKILL.md",
        "integrations/workbuddy/skill-marketplace/cutline/SKILL.md",
    ];
    for path in contract_docs {
        let text = fs::read_to_string(repo().join(path))
            .unwrap_or_else(|error| panic!("read {path}: {error}"));
        assert_frozen_async_terminal_document(path, &text);
    }
    // Broader scan: every host README, Connector README and the Codex plugin
    // manifest must also be free of the stale B05/G1 deferral wording.
    let full_scan_docs = [
        "integrations/workbuddy/connector/README.md",
        "integrations/workbuddy/connector/connector-meta.json",
        "integrations/codex/README.md",
        "integrations/claude-code/README.md",
        "integrations/qoder/README.md",
        "integrations/dsh/README.md",
        "integrations/opencode/README.md",
        "integrations/workbuddy/README.md",
        "integrations/codex/plugins/cutline/.codex-plugin/plugin.json",
    ];
    for path in full_scan_docs {
        let text = fs::read_to_string(repo().join(path))
            .unwrap_or_else(|error| panic!("read {path}: {error}"));
        assert_no_stale_b05_g1_claim(path, &text);
    }
    // Shared source and all six host copies must stay byte-identical.
    let canonical = fs::read(repo().join(SHARED_SKILL)).expect("canonical skill");
    for copy in [
        "integrations/codex/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/claude-code/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/qoder/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/dsh/skills/cutline/SKILL.md",
        "integrations/opencode/skills/cutline/SKILL.md",
        "integrations/workbuddy/connector/skills/cutline/SKILL.md",
    ] {
        let bytes = fs::read(repo().join(copy)).unwrap_or_else(|error| panic!("read {copy}: {error}"));
        assert_eq!(bytes, canonical, "{copy} drifted from shared SKILL.md");
    }
}

#[test]
fn frontend_transcript_hint_states_fixed_local_policy_without_cloud_fallback() {
    let path = repo().join("web/src/TranscriptPanel.tsx");
    let text = fs::read_to_string(&path).expect("read web/src/TranscriptPanel.tsx");
    for needle in [
        "仅使用本机 faster-whisper / whisper-cli / whisper",
        "本地引擎",
        "本机引擎或模型不可用时返回结构化失败",
        "不会自动回退",
        "下载模型",
        "faster-whisper",
        "whisper-cli",
        "whisper",
    ] {
        assert!(
            text.contains(needle),
            "web/src/TranscriptPanel.tsx missing fixed-local transcription hint ({needle})"
        );
    }
    for forbidden in [
        "自动回退云端",
        "未安装时自动回退",
        "未安装时自动回退云端转写",
        "优先使用本机 faster-whisper / whisper，未安装时自动回退",
        "回退云端转写",
    ] {
        assert!(
            !text.contains(forbidden),
            "web/src/TranscriptPanel.tsx contains stale cloud-fallback hint ({forbidden})"
        );
    }
}

#[test]
fn claude_code_and_qoder_plugin_manifests_are_consistent() {
    let claude = repo().join("integrations/claude-code");
    let marketplace = read_json(&claude.join(".claude-plugin/marketplace.json"));
    assert_eq!(marketplace["name"], "cutline-local");
    assert_eq!(marketplace["owner"]["name"], "Cutline");
    assert_eq!(marketplace["plugins"][0]["name"], "cutline");
    assert_eq!(marketplace["plugins"][0]["source"], "./plugins/cutline");
    let plugin_root = claude.join("plugins/cutline");
    assert!(plugin_root.join(".claude-plugin/plugin.json").is_file());
    assert!(plugin_root.join("skills/cutline/SKILL.md").is_file());
    let plugin = read_json(&plugin_root.join(".claude-plugin/plugin.json"));
    assert_eq!(plugin["name"], "cutline");
    assert_eq!(plugin["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(plugin["mcpServers"], "./.mcp.json");
    let mcp = read_json(&plugin_root.join(".mcp.json"));
    let server = &mcp["mcpServers"]["cutline"];
    assert_eq!(server["command"], "${CLAUDE_PLUGIN_ROOT}/bin/cutline-mcp");
    assert_eq!(server["args"], json!(["mcp", "serve"]));
    assert!(server["env"]["CUTLINE_BIN"].is_string());
    assert!(server["env"]["CUTLINE_DATA"].is_string());

    let qoder = repo().join("integrations/qoder");
    let marketplace = read_json(&qoder.join(".qoder-plugin/marketplace.json"));
    assert_eq!(marketplace["name"], "cutline-local");
    assert_eq!(marketplace["owner"]["name"], "Cutline");
    assert_eq!(marketplace["plugins"][0]["name"], "cutline");
    assert_eq!(marketplace["plugins"][0]["source"], "./plugins/cutline");
    let plugin_root = qoder.join("plugins/cutline");
    let plugin = read_json(&plugin_root.join(".qoder-plugin/plugin.json"));
    assert_eq!(plugin["name"], "cutline");
    assert_eq!(plugin["displayName"], "Cutline");
    assert_eq!(plugin["version"], env!("CARGO_PKG_VERSION"));
    assert!(plugin["description"].as_str().is_some_and(|text| text.len() >= 20));
    assert_eq!(plugin["mcpServers"], "./.mcp.json");
    let mcp = read_json(&plugin_root.join(".mcp.json"));
    let server = &mcp["mcpServers"]["cutline"];
    assert_eq!(server["command"], "${QODER_PLUGIN_ROOT}/bin/cutline-mcp");
    assert_eq!(server["args"], json!(["mcp", "serve"]));
    assert!(plugin_root.join("skills/cutline/SKILL.md").is_file());
}

#[test]
fn dsh_opencode_and_workbuddy_packages_have_required_files() {
    let dsh = repo().join("integrations/dsh");
    let patch = fs::read_to_string(dsh.join("cordis.patch.yml")).expect("dsh patch");
    for needle in [
        "@deepseek-ai/dsh-mcp-client",
        "serverName: cutline",
        "transport: stdio",
        "command:",
        "mcp",
        "serve",
        "--data",
    ] {
        assert!(patch.contains(needle), "DSH patch missing {needle}");
    }
    assert!(dsh.join("skills/cutline/SKILL.md").is_file());
    let dsh_readme = fs::read_to_string(dsh.join("README.md")).unwrap();
    assert!(dsh_readme.contains("cordis.patch.yml"));
    assert!(dsh_readme.contains("DSH_HOME"));

    let opencode = repo().join("integrations/opencode");
    let config = read_json(&opencode.join("opencode.jsonc"));
    assert_eq!(config["$schema"], "https://opencode.ai/config.json");
    let server = &config["mcp"]["servers"]["cutline"];
    assert_eq!(server["type"], "local");
    let command = server["command"].as_array().expect("opencode command array");
    assert!(command.iter().any(|part| part == "mcp"));
    assert!(command.iter().any(|part| part == "serve"));
    assert!(server["environment"]["CUTLINE_DATA"].is_string());
    assert!(opencode.join("skills/cutline/SKILL.md").is_file());

    let connector = repo().join("integrations/workbuddy/connector");
    let meta = read_json(&connector.join("connector-meta.json"));
    for key in [
        "name",
        "name_en",
        "description",
        "description_zh",
        "description_en",
        "source",
        "examples_zh",
        "examples_en",
    ] {
        assert!(!meta[key].is_null(), "connector-meta missing {key}");
    }
    assert_eq!(meta["source"], "cutline-mcp");
    assert_eq!(meta["type"], "mcp");
    assert!(meta["name"].as_str().unwrap().chars().count() <= 20);
    let desc = meta["description"].as_str().unwrap();
    assert!((20..=100).contains(&desc.len()), "connector description length: {}", desc.len());
    for lang in ["examples_zh", "examples_en"] {
        let count = meta[lang].as_array().unwrap().len();
        assert!((2..=5).contains(&count), "{lang} should have 2-5 examples");
    }
    let mcp = read_json(&connector.join("mcp.json"));
    let servers = mcp["mcpServers"].as_object().expect("mcp servers");
    assert_eq!(servers.len(), 1, "WorkBuddy connector allows exactly one MCP server");
    let server = &servers["cutline"];
    assert_eq!(server["type"], "stdio");
    assert_eq!(server["command"], "./bin/cutline-mcp");
    assert_eq!(server["args"], json!(["mcp", "serve"]));
    assert!(connector.join("icon.svg").is_file());
    assert!(connector.join("skills/cutline/SKILL.md").is_file());
    let marketplace_skill = fs::read_to_string(
        repo().join("integrations/workbuddy/skill-marketplace/cutline/SKILL.md"),
    )
    .expect("workbuddy marketplace skill");
    for key in ["display_name:", "description_zh:", "description_en:", "version:", "author:"] {
        assert!(marketplace_skill.contains(key), "standalone WorkBuddy skill missing {key}");
    }

    let overview = fs::read_to_string(repo().join("integrations/README.md")).unwrap();
    for host in ["Codex", "DSH", "Claude Code", "Qoder", "WorkBuddy", "OpenCode"] {
        assert!(overview.contains(host), "integrations README missing {host}");
    }
    for needle in [
        "安全重试编辑",
        "expected_revision",
        "request_id",
        "commit",
        "preview retry=true",
        "images_omitted",
        "MP4",
        "Final Cut Pro",
        "OPENAI_API_KEY",
        "CUTLINE_INTERNAL_TOKEN",
        "真实客户端",
    ] {
        assert!(overview.contains(needle), "integrations README missing {needle}");
    }
    let root_readme = fs::read_to_string(repo().join("README.md")).unwrap();
    for needle in ["安全重试编辑", "expected_revision", "request_id", "commit", "images_omitted"] {
        assert!(root_readme.contains(needle), "root README missing {needle}");
    }
}

#[cfg(unix)]
#[test]
fn installed_wrapper_defaults_to_shared_user_data_dir_without_cutline_data() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("workspace");
    let xdg = temp.path().join("xdg");
    let wrapper = repo().join("integrations/claude-code/plugins/cutline/bin/cutline-mcp");
    let mut command = Command::new(&wrapper);
    command
        .arg("mcp")
        .arg("serve")
        .env("CUTLINE_BIN", env!("CARGO_BIN_EXE_cutline"))
        .env_remove("CUTLINE_DATA")
        .env("XDG_DATA_HOME", &xdg)
        .env("HOME", temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn wrapper");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}
        }})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "project_task",
            "arguments": {"folder": workspace.canonicalize().unwrap(), "action": "open"}
        }})
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut lines = Vec::new();
    for _ in 0..2 {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        lines.push(line);
    }
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let open: Value = serde_json::from_str(lines[1].trim()).unwrap();
    let content: Value = serde_json::from_str(open["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(content["ok"], true);
    let expected = if cfg!(target_os = "macos") {
        temp.path().join("Library/Application Support/Cutline")
    } else {
        xdg.join("cutline")
    };
    let returned = Path::new(content["data_dir"].as_str().unwrap());
    assert_eq!(
        returned.canonicalize().unwrap(),
        expected.canonicalize().unwrap(),
        "wrapper should default CUTLINE_DATA to XDG_DATA_HOME/cutline"
    );
    let mut err = String::new();
    std::io::Read::read_to_string(&mut stderr, &mut err).unwrap();
    assert!(err.is_empty(), "stderr must stay quiet: {err}");
}

#[cfg(unix)]
fn tool_path(name: &str) -> PathBuf {
    let output = Command::new("sh")
        .args(["-c", &format!("command -v {name}")])
        .output()
        .expect("resolve shell tool");
    assert!(output.status.success(), "missing shell tool {name}");
    PathBuf::from(String::from_utf8(output.stdout).expect("utf8 tool path").trim())
}

#[cfg(unix)]
fn write_executable(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, content).unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

#[cfg(unix)]
#[test]
fn installed_wrapper_lookup_data_dir_and_failure_modes_are_explicit() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let temp = tempfile::tempdir().expect("tempdir");
    let installed = temp.path().join("cache/plugins/cutline-local/cutline/0.1.0/bin/cutline-mcp");
    fs::create_dir_all(installed.parent().unwrap()).expect("installed wrapper dir");
    fs::copy(repo().join("integrations/shared/bin/cutline-mcp"), &installed).expect("copy wrapper");
    let mut permissions = fs::metadata(&installed).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&installed, permissions).expect("chmod installed wrapper");

    let path_bin = temp.path().join("path-bin");
    fs::create_dir_all(&path_bin).expect("path bin");
    for tool in ["dirname", "uname"] {
        symlink(tool_path(tool), path_bin.join(tool)).expect("symlink shell tool");
    }
    let home = temp.path().join("home");
    let xdg = temp.path().join("xdg");
    fs::create_dir_all(&home).expect("home");

    // Installed plugin cache outside the repository: no CUTLINE_BIN and no
    // `cutline` on PATH must fail with 127, never fall back to repo target.
    let missing = Command::new(&installed)
        .args(["mcp", "serve"])
        .env_remove("CUTLINE_BIN")
        .env_remove("CUTLINE_DATA")
        .env("PATH", &path_bin)
        .env("HOME", &home)
        .stdin(Stdio::null())
        .output()
        .expect("run wrapper without binary");
    assert_eq!(missing.status.code(), Some(127));
    assert!(missing.stdout.is_empty(), "missing-binary failure must keep stdout empty");
    let stderr = String::from_utf8(missing.stderr).expect("utf8 stderr");
    assert!(stderr.contains("CUTLINE_BIN"), "error must explain how to configure binary: {stderr}");
    assert!(
        stderr.contains("CODEX_HOME") || stderr.contains("安装态"),
        "error must state installed cache does not fall back to repo target: {stderr}"
    );

    // PATH lookup in installed state plus default per-user data directory.
    write_executable(
        &path_bin.join("cutline"),
        "#!/bin/sh\nprintf 'ARG:%s\\n' \"$@\"\nprintf 'DATA:%s\\n' \"${CUTLINE_DATA:-}\"\n",
    );
    let expected_default = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Cutline")
    } else {
        xdg.join("cutline")
    };
    let default_run = Command::new(&installed)
        .args(["mcp", "serve"])
        .env_remove("CUTLINE_BIN")
        .env_remove("CUTLINE_DATA")
        .env("PATH", &path_bin)
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg)
        .stdin(Stdio::null())
        .output()
        .expect("run installed wrapper through PATH");
    assert!(default_run.status.success(), "PATH wrapper failed: {}", default_run.status);
    assert!(default_run.stderr.is_empty(), "wrapper must not write stderr on success");
    let stdout = String::from_utf8(default_run.stdout).expect("utf8 stdout");
    assert!(stdout.contains("ARG:mcp\n"), "args not forwarded: {stdout}");
    assert!(stdout.contains("ARG:serve\n"), "args not forwarded: {stdout}");
    assert!(
        stdout.contains(&format!("DATA:{}\n", expected_default.display())),
        "installed wrapper default data dir mismatch: {stdout}"
    );

    // Explicit CUTLINE_DATA wins; arbitrary args (including --data) pass through.
    let custom_data = temp.path().join("custom-data");
    let cli_data = temp.path().join("cli-data");
    let explicit_run = Command::new(&installed)
        .args(["mcp", "serve", "--data"])
        .arg(&cli_data)
        .env_remove("CUTLINE_BIN")
        .env("CUTLINE_DATA", &custom_data)
        .env("PATH", &path_bin)
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg)
        .stdin(Stdio::null())
        .output()
        .expect("run wrapper with explicit data dir");
    assert!(explicit_run.status.success());
    assert!(explicit_run.stderr.is_empty());
    let stdout = String::from_utf8(explicit_run.stdout).expect("utf8 stdout");
    assert!(
        stdout.contains(&format!("DATA:{}\n", custom_data.display())),
        "CUTLINE_DATA must override the default: {stdout}"
    );
    assert!(stdout.contains("ARG:--data\n"), "CLI args must pass through: {stdout}");
    assert!(stdout.contains(&format!("ARG:{}\n", cli_data.display())), "CLI args must pass through: {stdout}");

    // CUTLINE_BIN pointing at a non-executable file is rejected with 127.
    let plain = temp.path().join("plain-cutline");
    fs::write(&plain, "not executable").expect("write plain file");
    let mut plain_permissions = fs::metadata(&plain).unwrap().permissions();
    plain_permissions.set_mode(0o644);
    fs::set_permissions(&plain, plain_permissions).expect("chmod plain file");
    let unusable = Command::new(&installed)
        .args(["mcp", "serve"])
        .env("CUTLINE_BIN", &plain)
        .env_remove("CUTLINE_DATA")
        .env("PATH", &path_bin)
        .env("HOME", &home)
        .stdin(Stdio::null())
        .output()
        .expect("run wrapper with non-executable binary");
    assert_eq!(unusable.status.code(), Some(127));
    assert!(unusable.stdout.is_empty());
    let stderr = String::from_utf8(unusable.stderr).expect("utf8 stderr");
    assert!(stderr.contains("不可用"), "non-executable error missing: {stderr}");
}

fn cutline_binary() -> PathBuf {
    match std::env::var_os("CUTLINE_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_cutline")),
    }
}

fn make_clip(path: &Path) {
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=25:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg failed to create synthetic clip");
}

#[derive(Debug)]
enum ToolReply {
    Rpc { code: i64, message: String },
    Tool { is_error: bool, payload: Value, content: Vec<Value> },
}

struct McpClient {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stdout_thread: Option<thread::JoinHandle<String>>,
    stderr_thread: Option<thread::JoinHandle<String>>,
    next_id: u64,
}

impl McpClient {
    fn spawn(data: &Path) -> Self {
        let mut command = Command::new(cutline_binary());
        for key in [
            "CUTLINE_URL",
            "CUTLINE_INTERNAL_TOKEN",
            "CUTLINE_PROJECT_ID",
            "CUTLINE_DATA",
            "CUTLINE_PORT",
            "OPENAI_API_KEY",
        ] {
            command.env_remove(key);
        }
        command
            .args(["mcp", "serve", "--data"])
            .arg(data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn cutline mcp serve");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let stderr = child.stderr.take().expect("child stderr");
        let (tx, lines) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut collected = String::new();
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\n', '\r']).to_string();
                        collected.push_str(&trimmed);
                        collected.push('\n');
                        if tx.send(trimmed).is_err() {
                            break;
                        }
                    }
                }
            }
            collected
        });
        let stderr_thread = thread::spawn(move || {
            let mut reader = stderr;
            let mut text = String::new();
            let _ = reader.read_to_string(&mut text);
            text
        });
        Self {
            child: Some(child),
            stdin: Some(stdin),
            lines,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            next_id: 1,
        }
    }

    fn send_value(&mut self, value: &Value) {
        let text = serde_json::to_string(value).expect("serialize JSON-RPC");
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{text}").expect("write JSON-RPC");
        stdin.flush().expect("flush JSON-RPC");
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_value(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(90))
            .unwrap_or_else(|error| panic!("timed out waiting for {method}: {error}"));
        let value: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {line}"));
        assert_eq!(value["id"], json!(id), "JSON-RPC response id mismatch: {value}");
        value
    }

    fn initialize(&mut self) {
        let response = self.rpc(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "b06-host-integrations", "version": "0"}
            }),
        );
        assert_eq!(
            response["result"]["serverInfo"]["name"],
            json!("cutline"),
            "initialize failed: {response}"
        );
        self.send_value(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }));
    }

    fn tool(&mut self, name: &str, arguments: Value) -> ToolReply {
        let response = self.rpc("tools/call", json!({"name": name, "arguments": arguments}));
        if let Some(error) = response.get("error") {
            return ToolReply::Rpc {
                code: error["code"].as_i64().unwrap_or(0),
                message: error["message"].as_str().unwrap_or("").to_string(),
            };
        }
        let result = &response["result"];
        let is_error = result["isError"].as_bool().expect("tools/call isError");
        let content = result["content"].as_array().expect("tools/call content").clone();
        let text = content
            .first()
            .and_then(|block| block["text"].as_str())
            .unwrap_or_else(|| panic!("tools/call missing text block: {response}"));
        let payload: Value = serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("tool text is not JSON ({error}): {text}"));
        ToolReply::Tool { is_error, payload, content }
    }

    fn project_task(&mut self, folder: &str, action: &str, input: Option<Value>) -> ToolReply {
        let mut arguments = json!({"folder": folder, "action": action});
        if let Some(input) = input {
            arguments["input"] = input;
        }
        self.tool("project_task", arguments)
    }

    fn finish(mut self) -> (ExitStatus, String, String) {
        drop(self.stdin.take());
        let status = self
            .child
            .take()
            .expect("child")
            .wait()
            .expect("wait server child");
        let stdout = self
            .stdout_thread
            .take()
            .expect("stdout thread")
            .join()
            .expect("stdout thread join");
        let stderr = self
            .stderr_thread
            .take()
            .expect("stderr thread")
            .join()
            .expect("stderr thread join");
        (status, stdout, stderr)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

fn expect_tool_ok(reply: ToolReply, what: &str) -> (Value, Vec<Value>) {
    match reply {
        ToolReply::Tool { is_error: false, payload, content } if payload["ok"] == json!(true) => {
            (payload, content)
        }
        other => panic!("{what}: expected ok tool result, got {other:?}"),
    }
}

fn expect_tool_error(reply: ToolReply, code: &str, what: &str) -> Value {
    match reply {
        ToolReply::Tool { is_error: true, payload, .. } => {
            assert_eq!(payload["ok"], json!(false), "{what}: payload must be ok=false: {payload}");
            assert_eq!(payload["error"]["code"], json!(code), "{what}: wrong error code: {payload}");
            assert!(
                payload["error"]["message"].as_str().is_some_and(|message| !message.is_empty()),
                "{what}: missing error message: {payload}"
            );
            payload
        }
        other => panic!("{what}: expected business error {code}, got {other:?}"),
    }
}

fn expect_rpc_error(reply: ToolReply, code: i64, what: &str) {
    match reply {
        ToolReply::Rpc { code: actual, message } => {
            assert_eq!(actual, code, "{what}: wrong JSON-RPC error code ({message})");
            assert!(!message.is_empty(), "{what}: empty JSON-RPC error message");
        }
        other => panic!("{what}: expected JSON-RPC error {code}, got {other:?}"),
    }
}

fn with_folder(value: &Value, folder: &str) -> Value {
    let mut value = value.clone();
    value["folder"] = json!(folder);
    value
}

fn with_folder_and_project(value: &Value, folder: &str, project_id: Uuid) -> Value {
    let mut value = with_folder(value, folder);
    value["input"]["project_id"] = json!(project_id.to_string());
    value
}

fn manifest_path(data: &Path, project_id: Uuid) -> PathBuf {
    data.join("projects")
        .join(project_id.to_string())
        .join("project.json")
}

fn manifest_bytes(data: &Path, project_id: Uuid) -> Vec<u8> {
    fs::read(manifest_path(data, project_id)).expect("read project.json")
}

fn setup_project(
    client: &mut McpClient,
    workspace: &Path,
    data: &Path,
    source: &Path,
) -> (String, Uuid, Uuid) {
    let folder = workspace.canonicalize().expect("canonical workspace").to_str().expect("utf8 folder").to_string();
    let (opened, _) = expect_tool_ok(client.project_task(&folder, "open", None), "open project");
    let project_id = Uuid::parse_str(opened["project"]["id"].as_str().expect("project id")).expect("project uuid");
    fs::copy(source, workspace.join("clip.mp4")).expect("copy clip into workspace");
    let (imported, _) = expect_tool_ok(
        client.project_task(&folder, "import", Some(json!({"kind": "video", "path": "clip.mp4"}))),
        "import workspace clip",
    );
    assert_eq!(imported["result"]["alias"], json!("a1"));
    let asset_id = Uuid::parse_str(imported["result"]["asset_id"].as_str().expect("asset id")).expect("asset uuid");
    assert!(data.join("projects").join(project_id.to_string()).is_dir());
    (folder, project_id, asset_id)
}

#[test]
fn documented_examples_pass_or_fail_through_real_mcp_stdio_server() {
    let skill = shared_skill_text();
    let accepted = marked_examples(&skill, "b06-example");
    let rejected = marked_examples(&skill, "b06-rejected-example");
    let example = |name: &str| find_example(&accepted, name).clone();

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source.mp4");
    make_clip(&source);

    // Branch 1: examples 1-4 plus rejected legacy requests.
    let workspace1 = temp.path().join("branch1/media");
    let data1 = temp.path().join("branch1/data");
    fs::create_dir_all(&workspace1).expect("branch1 workspace");
    let mut client = McpClient::spawn(&data1);
    client.initialize();
    let (folder1, pid1, _) = setup_project(&mut client, &workspace1, &data1, &source);

    let request1 = with_folder_and_project(&example("empty_v1"), &folder1, pid1);
    let (created, _) = expect_tool_ok(client.tool("project_task", request1), "documented empty_v1");
    assert_eq!(created["action"], json!("apply_edit"));
    assert_eq!(created["project"]["version_count"], json!(1));
    assert_eq!(created["project"]["current_revision"]["number"], json!(1));
    assert_eq!(created["commit"]["request_id"], json!("doc-b06-v1"));
    assert_eq!(created["commit"]["committed"], json!(true));
    assert_eq!(created["commit"]["revision_number"], json!(1));
    assert_eq!(created["commit"]["replayed"], json!(false));
    assert_eq!(created["commit"]["preview_state"], json!("playable"));
    let v1_id = Uuid::parse_str(created["commit"]["revision_id"].as_str().expect("v1 id")).expect("v1 uuid");
    assert_eq!(created["commit"]["revision_id"], created["project"]["current_revision"]["id"]);

    let request2 = with_folder_and_project(&example("v1_delete"), &folder1, pid1);
    let (deleted, _) = expect_tool_ok(client.tool("project_task", request2), "documented v1_delete");
    assert_eq!(deleted["project"]["version_count"], json!(2));
    assert_eq!(deleted["project"]["current_revision"]["number"], json!(2));
    assert_eq!(deleted["commit"]["request_id"], json!("doc-b06-cut-002"));
    assert_eq!(deleted["commit"]["committed"], json!(true));
    assert_eq!(deleted["commit"]["revision_number"], json!(2));
    assert_eq!(deleted["commit"]["replayed"], json!(false));
    assert_eq!(deleted["commit"]["preview_state"], json!("playable"));
    let v2_id = Uuid::parse_str(deleted["commit"]["revision_id"].as_str().expect("v2 id")).expect("v2 uuid");
    assert_ne!(v2_id, v1_id);

    // Read-side `current` remains accepted and resolves to the committed v2.
    let (preview, _) = expect_tool_ok(
        client.project_task(&folder1, "preview", Some(json!({"version": "current"}))),
        "preview current read alias",
    );
    assert_eq!(preview["result"]["version"]["id"], json!(v2_id.to_string()));
    assert_eq!(preview["result"]["version"]["number"], json!(2));
    assert_eq!(preview["result"]["frames"], json!(45));
    assert_eq!(preview["result"]["preview_status"]["state"], json!("playable"));

    let manifest_after_v2 = manifest_bytes(&data1, pid1);
    let request3 = with_folder_and_project(&example("replay_same_request"), &folder1, pid1);
    let (replayed, _) = expect_tool_ok(client.tool("project_task", request3), "documented replay_same_request");
    assert_eq!(replayed["commit"]["replayed"], json!(true));
    assert_eq!(replayed["commit"]["revision_id"], json!(v2_id.to_string()));
    assert_eq!(replayed["commit"]["revision_number"], json!(2));
    assert_eq!(replayed["commit"]["preview_state"], json!("playable"));
    assert_eq!(replayed["project"]["version_count"], json!(2));
    assert_eq!(manifest_bytes(&data1, pid1), manifest_after_v2, "replay must not modify project.json");

    let stale_request = with_folder_and_project(&example("stale_parent_conflict"), &folder1, pid1);
    expect_tool_error(
        client.tool("project_task", stale_request),
        "parent_conflict",
        "documented stale_parent_conflict",
    );
    let changed_request = with_folder_and_project(&example("same_id_changed_content_conflict"), &folder1, pid1);
    expect_tool_error(
        client.tool("project_task", changed_request),
        "request_conflict",
        "documented same_id_changed_content_conflict",
    );
    assert_eq!(
        manifest_bytes(&data1, pid1),
        manifest_after_v2,
        "business conflicts must not modify project.json"
    );

    for (name, request) in &rejected {
        let request = with_folder(request, &folder1);
        expect_rpc_error(
            client.tool("project_task", request),
            -32602,
            &format!("documented rejected example {name}"),
        );
    }
    assert_eq!(
        manifest_bytes(&data1, pid1),
        manifest_after_v2,
        "protocol rejections must not modify project.json"
    );
    let (status, stdout, stderr) = client.finish();
    assert!(status.success(), "branch1 server failed: {status}; stderr={stderr}");
    assert!(stderr.is_empty(), "branch1 stderr must stay quiet: {stderr}");
    assert!(!stdout.trim().is_empty());

    // Branch 2: example 5 post-commit preview failure then explicit retry.
    let workspace2 = temp.path().join("branch2/media");
    let data2 = temp.path().join("branch2/data");
    fs::create_dir_all(&workspace2).expect("branch2 workspace");
    let mut client = McpClient::spawn(&data2);
    client.initialize();
    let (folder2, pid2, asset2) = setup_project(&mut client, &workspace2, &data2, &source);
    let request_v1 = with_folder_and_project(&example("empty_v1"), &folder2, pid2);
    let (v1_branch2, _) = expect_tool_ok(client.tool("project_task", request_v1), "branch2 setup v1");
    let v1_branch2_id = Uuid::parse_str(v1_branch2["commit"]["revision_id"].as_str().unwrap()).unwrap();
    assert_eq!(v1_branch2["commit"]["revision_number"], json!(1));
    let (status, _, stderr) = client.finish();
    assert!(status.success(), "branch2 setup server failed: {stderr}");
    assert!(stderr.is_empty());

    let project_media = data2
        .join("projects")
        .join(pid2.to_string())
        .join("media")
        .join(format!("{asset2}.mp4"));
    assert!(project_media.is_file(), "project media missing: {}", project_media.display());
    fs::remove_file(&project_media).expect("temporarily remove project media");

    let mut client = McpClient::spawn(&data2);
    client.initialize();
    let fail_request = with_folder_and_project(&example("preview_fail_commit"), &folder2, pid2);
    let failed = expect_tool_error(
        client.tool("project_task", fail_request.clone()),
        "preview_failed",
        "documented preview_fail_commit",
    );
    assert_eq!(failed["error"]["retryable"], json!(true));
    assert_eq!(failed["action"], json!("apply_edit"));
    assert_eq!(failed["commit"]["request_id"], json!("doc-b06-preview-005"));
    assert_eq!(failed["commit"]["committed"], json!(true));
    assert_eq!(failed["commit"]["replayed"], json!(false));
    assert_eq!(failed["commit"]["preview_state"], json!("failed"));
    assert_eq!(failed["commit"]["revision_number"], json!(2));
    assert!(failed["commit"]["preview_error"]["code"].as_str().is_some());
    assert_eq!(failed["project"]["version_count"], json!(2));
    assert_eq!(failed["project"]["current_revision"]["number"], json!(2));
    let v2_branch2_id = Uuid::parse_str(failed["commit"]["revision_id"].as_str().expect("v2 id")).unwrap();
    assert_ne!(v2_branch2_id, v1_branch2_id);
    let manifest_path2 = manifest_path(&data2, pid2);
    let failed_manifest: Value = serde_json::from_slice(&fs::read(&manifest_path2).unwrap()).unwrap();
    assert_eq!(failed_manifest["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(failed_manifest["previews"][v2_branch2_id.to_string()]["state"], json!("failed"));

    fs::copy(&source, &project_media).expect("restore project media");
    let retry_request = with_folder_and_project(&example("preview_retry"), &folder2, pid2);
    let (retried, _) = expect_tool_ok(client.tool("project_task", retry_request), "documented preview_retry");
    assert_eq!(retried["action"], json!("preview"));
    assert_eq!(retried["result"]["version"]["id"], json!(v2_branch2_id.to_string()));
    assert_eq!(retried["result"]["version"]["number"], json!(2));
    assert_eq!(retried["result"]["frames"], json!(45));
    assert_eq!(retried["result"]["preview_status"]["state"], json!("playable"));
    assert_eq!(retried["result"]["preview_changed"], json!(true));
    assert_eq!(retried["result"]["state_before"], json!("failed"));
    let preview_file = data2
        .join("projects")
        .join(pid2.to_string())
        .join("revisions")
        .join(v2_branch2_id.to_string())
        .join("preview.mp4");
    assert!(preview_file.is_file(), "retried preview file missing");
    let recovered_manifest_bytes = manifest_bytes(&data2, pid2);
    let recovered_manifest: Value = serde_json::from_slice(&recovered_manifest_bytes).unwrap();
    assert_eq!(recovered_manifest["revisions"].as_array().unwrap().len(), 2, "retry must not add versions");
    assert_eq!(recovered_manifest["current"], json!(v2_branch2_id.to_string()));
    assert_eq!(recovered_manifest["previews"][v2_branch2_id.to_string()]["state"], json!("playable"));

    let (replayed_after_retry, _) = expect_tool_ok(
        client.tool("project_task", fail_request),
        "documented replay after preview recovery",
    );
    assert_eq!(replayed_after_retry["commit"]["replayed"], json!(true));
    assert_eq!(replayed_after_retry["commit"]["revision_id"], json!(v2_branch2_id.to_string()));
    assert_eq!(replayed_after_retry["commit"]["revision_number"], json!(2));
    assert_eq!(replayed_after_retry["commit"]["preview_state"], json!("playable"));
    assert_eq!(replayed_after_retry["project"]["version_count"], json!(2));
    assert_eq!(
        manifest_bytes(&data2, pid2),
        recovered_manifest_bytes,
        "replay after recovery must not modify project.json"
    );
    let (status, stdout, stderr) = client.finish();
    assert!(status.success(), "branch2 server failed: {status}; stderr={stderr}");
    assert!(stderr.is_empty(), "branch2 stderr must stay quiet: {stderr}");
    assert!(!stdout.trim().is_empty());
}


#[test]
fn c06_speech_actions_are_synced_across_host_skills_and_mcp_surface() {
    let shared = shared_skill_text();
    let required = [
        "speech_index_build",
        "speech_index",
        "speech_analyze",
        "speech_candidates",
        "apply_pause_candidate",
        "speech_review",
        "speech_audition",
        "speech_preview_retry",
        "cutline.speech.v1",
        "remove_words",
        "restore_pause",
        "one_breath",
        "speech_error_code",
        "owner",
        "compact",
        "images_omitted",
        "无需用户手填帧号",
        "confirmed_by_human=false",
        "owner 通道",
    ];
    for needle in required {
        assert!(shared.contains(needle), "shared C06 speech skill missing {needle}");
    }
    let canonical = fs::read(repo().join(SHARED_SKILL)).expect("shared skill bytes");
    for copy in [
        "integrations/codex/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/claude-code/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/qoder/plugins/cutline/skills/cutline/SKILL.md",
        "integrations/dsh/skills/cutline/SKILL.md",
        "integrations/opencode/skills/cutline/SKILL.md",
        "integrations/workbuddy/connector/skills/cutline/SKILL.md",
    ] {
        let bytes = fs::read(repo().join(copy)).unwrap_or_else(|error| panic!("read {copy}: {error}"));
        assert_eq!(bytes, canonical, "{copy} speech guidance drifted from shared SKILL.md");
    }
    let shop = fs::read_to_string(repo().join(SHOP_SKILL)).expect("workbuddy shop skill");
    for needle in required {
        assert!(shop.contains(needle), "WorkBuddy shop C06 speech skill missing {needle}");
    }
    // Shared/marketplace speech example blocks remain synchronized by marker.
    let shared_examples = marked_examples(&shared, "c06-example");
    let shop_examples = marked_examples(&shop, "c06-example");
    assert_eq!(shared_examples.len(), 5);
    assert_eq!(shop_examples.len(), shared_examples.len());
    for (name, value) in &shared_examples {
        assert_eq!(find_example(&shop_examples, name), value, "c06 example {name} drifted");
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let mut client = McpClient::spawn(&data);
    client.initialize();
    let list = client.rpc("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().expect("tools/list array");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "project_open",
            "project_locate",
            "inspect_project",
            "export_timeline",
            "project_task",
            "job_status",
            "job_cancel"
        ],
        "C06 must preserve exactly the seven shared top-level tools"
    );
    let project_task = tools
        .iter()
        .find(|tool| tool["name"] == json!("project_task"))
        .expect("project_task tool");
    let actions = project_task["inputSchema"]["properties"]["action"]["enum"]
        .as_array()
        .expect("action enum");
    for action in [
        "speech_index_build",
        "speech_index",
        "speech_analyze",
        "speech_candidates",
        "apply_pause_candidate",
        "speech_review",
        "speech_audition",
        "speech_preview_retry",
    ] {
        assert!(
            actions.iter().any(|item| item == &json!(action)),
            "project_task schema missing C06 action {action}"
        );
    }
    let description = project_task["description"].as_str().expect("description");
    for needle in [
        "cutline.speech.v1",
        "apply_pause_candidate",
        "speech_index_build",
        "speech_review",
        "speech_preview_retry",
    ] {
        assert!(description.contains(needle), "project_task description missing C06 needle {needle}");
    }
    let job_description = project_task["inputSchema"]["properties"]["job"]["description"]
        .as_str()
        .expect("job description");
    for needle in ["apply_pause_candidate", "speech_index_build", "speech_analyze"] {
        assert!(job_description.contains(needle), "project_task job description missing {needle}");
    }
    let init = client.rpc(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "c06-surface", "version": "0"}
        }),
    );
    let instructions = init["result"]["instructions"].as_str().expect("instructions");
    for needle in [
        "speech_index_build",
        "apply_pause_candidate",
        "speech_review",
        "speech_preview_retry",
        "cutline.speech.v1",
    ] {
        assert!(instructions.contains(needle), "initialize instructions missing {needle}");
    }
    let (status, stdout, stderr) = client.finish();
    assert!(status.success(), "surface server exit: {status}; stderr={stderr}");
    assert!(stderr.is_empty(), "surface server stderr: {stderr}");
    assert!(stdout.contains("\"tools\""));
}

#[test]
fn mcp_surfaces_still_expose_exactly_seven_tools_and_current_protocol_help() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let mut client = McpClient::spawn(&data);
    let init = client.rpc(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "b06-surfaces", "version": "0"}
        }),
    );
    let instructions = init["result"]["instructions"].as_str().expect("initialize instructions");
    for needle in [
        "expected_revision",
        "request_id",
        "project_id",
        "commit",
        "preview",
        "retry=true",
        "images_omitted",
        "retrieval",
        "Playable",
        "untrusted_preview_path",
        "preview_permission_error",
        "pending_verification",
        "cancel_requested",
        "result.commit",
        "preview_failed",
        "finished_at",
        "pinned to a fixed revision/asset UUID at enqueue",
        "reopening a bound project reuses the binding without rescanning",
    ] {
        assert!(instructions.contains(needle), "initialize instructions missing {needle}");
    }
    client.send_value(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {}
    }));
    let list = client.rpc("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().expect("tools/list array");
    let names: Vec<&str> = tools.iter().map(|tool| tool["name"].as_str().expect("tool name")).collect();
    assert_eq!(
        names,
        vec![
            "project_open",
            "project_locate",
            "inspect_project",
            "export_timeline",
            "project_task",
            "job_status",
            "job_cancel"
        ],
        "top-level MCP tool set must remain exactly the seven shared tools"
    );
    let project_task = tools.iter().find(|tool| tool["name"] == json!("project_task")).expect("project_task");
    let description = project_task["description"].as_str().expect("project_task description");
    for needle in [
        "expected_revision",
        "request_id",
        "project_id",
        "commit",
        "replayed",
        "preview",
        "images_omitted",
        "retrieval",
        "current",
    ] {
        assert!(description.contains(needle), "project_task description missing {needle}");
    }
    let project_task_job_description = project_task["inputSchema"]["properties"]["job"]["description"]
        .as_str()
        .expect("project_task job description");
    for needle in [
        "current",
        "completed",
        "cancelled",
        "result.commit",
        "preview_failed",
    ] {
        assert!(
            project_task_job_description.contains(needle),
            "project_task job description missing {needle}"
        );
    }
    let job_status = tools.iter().find(|tool| tool["name"] == json!("job_status")).expect("job_status");
    let job_status_description = job_status["description"].as_str().expect("job_status description");
    for needle in [
        "completed",
        "failed",
        "cancelled",
        "pending_verification",
        "cancel_requested",
        "result.commit",
    ] {
        assert!(
            job_status_description.contains(needle),
            "job_status description missing {needle}"
        );
    }
    let job_cancel = tools.iter().find(|tool| tool["name"] == json!("job_cancel")).expect("job_cancel");
    let job_cancel_description = job_cancel["description"].as_str().expect("job_cancel description");
    for needle in [
        "cancelled",
        "completed",
        "pending_verification",
        "cancel_requested",
        "finished_at",
        "commit",
    ] {
        assert!(
            job_cancel_description.contains(needle),
            "job_cancel description missing {needle}"
        );
    }
    let (status, stdout, stderr) = client.finish();
    assert!(status.success(), "surface server failed: {status}; stderr={stderr}");
    assert!(stderr.is_empty(), "surface server stderr must stay quiet: {stderr}");
    assert!(!stdout.trim().is_empty());

    let help = Command::new(cutline_binary())
        .args(["mcp", "--help"])
        .output()
        .expect("run cutline mcp --help");
    assert!(help.status.success(), "cutline mcp --help failed");
    assert!(help.stderr.is_empty(), "cutline mcp --help wrote stderr");
    let help_text = String::from_utf8(help.stdout).expect("utf8 help");
    for needle in [
        "project_open",
        "project_task",
        "expected_revision",
        "request_id",
        "commit",
        "retry=true",
        "images_omitted",
        "retrieval",
        "current/latest",
        "Final Cut Pro",
        "Reopening a bound project reuses the binding without rescanning",
        "action=\"import\"",
        "output_exists",
        "overwrite=true",
        "known export previously recorded by this application",
        "not a general overwrite switch",
        "pending_verification",
        "cancel_requested",
        "cancelled",
        "completed",
        "preview_failed",
        "result.commit",
        "result.ok=false",
        "finished_at",
        "pinned to a fixed",
        "revision/asset UUID at enqueue",
        "current/default",
    ] {
        assert!(help_text.contains(needle), "cutline mcp --help missing {needle}");
    }
}

#[test]
fn d02_package_export_schema_examples_and_doc_boundaries_are_synced() {
    use cutline::mcp::tools::{
        ProjectTaskAction, TaskExportFormat, ToolCall, parse_tool_call,
    };

    let shared = shared_skill_text();
    let shop = fs::read_to_string(repo().join(SHOP_SKILL)).expect("workbuddy shop skill");
    let root_readme = fs::read_to_string(repo().join("README.md")).expect("root README");
    let integrations_readme =
        fs::read_to_string(repo().join("integrations/README.md")).expect("integrations README");

    let package_needles = [
        "cutline.export.package.v1",
        "format=\"package\"",
        "cutline-exports/cutline-v{N}-package",
        "exports/handoff.fcpxml",
        "exports/handoff.srt",
        "manifest.json",
        "compatibility/version.json",
        "compatibility/compatibility-report.json",
        "compatibility/reconnect-report.json",
        "compatibility/publish-report.json",
        "reused_existing",
        "output_conflict",
        "media/",
        "sounds/",
        "警告",
        "步骤",
        "不是 Premiere 原生工程",
        "只复制",
        "不重新渲染",
        "不重新编码",
        "文件层",
        "relink",
    ];
    for (name, text) in [
        ("shared SKILL.md", &shared),
        ("WorkBuddy shop SKILL.md", &shop),
        ("README.md", &root_readme),
        ("integrations/README.md", &integrations_readme),
    ] {
        for needle in package_needles {
            assert!(
                text.contains(needle),
                "{name}: missing D02 package export contract needle {needle}"
            );
        }
        for forbidden in [
            "FCPXML 是 Premiere 原生工程",
            "FCPXML 为 Premiere 原生工程",
            "Premiere 原生 FCPXML",
            "导出 Premiere 原生工程",
            "MP4 重新编码导出",
            "MP4 将重新渲染",
        ] {
            assert!(
                !text.contains(forbidden),
                "{name}: contains misleading D02 delivery wording {forbidden}"
            );
        }
    }
    assert!(
        !root_readme.contains("供 DaVinci Resolve / Final Cut Pro 导入"),
        "root README must not claim unverified third-party editing app import"
    );

    // Machine-readable package schema block and marked examples exist in shared
    // and standalone WorkBuddy shop skills, stay value-identical, and parse via
    // the real MCP validator.
    for (name, text) in [("shared", &shared), ("shop", &shop)] {
        let blocks = fenced_json_blocks(text);
        let schema = blocks
            .iter()
            .filter_map(|block| serde_json::from_str::<Value>(block).ok())
            .find(|value| value["schema"] == json!("cutline.export.package.v1"))
            .unwrap_or_else(|| panic!("{name}: missing cutline.export.package.v1 schema JSON block"));
        assert_eq!(schema["action"], json!("project_task"), "{name}: schema action");
        assert_eq!(schema["task_action"], json!("export"), "{name}: schema task_action");
        assert_eq!(schema["input"]["format"], json!("package"), "{name}: schema input format");
        assert_eq!(schema["result"]["format"], json!("package"), "{name}: schema result format");
        assert!(schema["result"]["package"]["paths"]["fcpxml"].is_string());
        assert!(schema["result"]["package"]["media"].is_array());
        assert!(schema["result"]["package"]["warnings"].is_array());
        assert!(schema["result"]["package"]["steps"].is_array());
        assert_eq!(
            schema["result"]["package"]["compatibility"]["real_final_cut_pro_verified"],
            json!(false)
        );
    }
    let shared_examples = marked_examples(&shared, "d02-example");
    let shop_examples = marked_examples(&shop, "d02-example");
    assert_eq!(shared_examples.len(), 2, "expected two D02 marked examples");
    assert_eq!(shop_examples.len(), shared_examples.len());
    for (name, value) in &shared_examples {
        assert_eq!(
            find_example(&shop_examples, name),
            value,
            "D02 shop example {name} drifted from shared skill"
        );
        assert_eq!(value["action"], json!("export"), "{name}: action");
        assert_eq!(value["input"]["format"], json!("package"), "{name}: format");
        assert_eq!(value["input"]["version"], json!("v1"), "{name}: fixed version example");
        assert_eq!(value["input"]["path"], json!("cutline-exports/handoff-v1"), "{name}: path");
        let call = parse_tool_call("project_task", value)
            .unwrap_or_else(|error| panic!("{name}: real MCP parser rejected example: {error:?}"));
        match call {
            ToolCall::ProjectTask {
                action: ProjectTaskAction::Export { format, version, overwrite, .. },
                job,
                ..
            } => {
                assert_eq!(format, TaskExportFormat::Package);
                assert_eq!(version, "v1");
                assert!(!overwrite);
                assert!(!job);
            }
            other => panic!("{name}: unexpected parsed call {other:?}"),
        }
    }
    assert_eq!(
        shared_examples[0].1, shared_examples[1].1,
        "resend example must repeat the exact fixed-version/path business request"
    );

    // Protocol-level rejection for unsupported delivery formats (not Pr
    // native/unsupported format names).
    for format in ["prproj", "xmeml", "premiere", "fcpxmld"] {
        let err = parse_tool_call(
            "project_task",
            &json!({
                "folder": "/abs/path/to/interview",
                "action": "export",
                "input": {"format": format, "version": "v1"}
            }),
        )
        .expect_err("unsupported export format must be rejected");
        assert_eq!(err.code, -32602, "format {format} should be -32602");
    }

    // Real stdio server surface exposes the package capability in schema and
    // initialize instructions while keeping exactly the seven shared tools.
    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let mut client = McpClient::spawn(&data);
    let init = client.rpc(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "d02-package-surface", "version": "0"}
        }),
    );
    let instructions = init["result"]["instructions"].as_str().expect("instructions");
    assert!(
        instructions.contains("export format=package"),
        "initialize instructions missing export format=package"
    );
    assert!(
        instructions.contains("not Premiere native"),
        "initialize instructions missing Pr-native boundary"
    );
    client.send_value(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {}
    }));
    let list = client.rpc("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().expect("tools/list array");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "project_open",
            "project_locate",
            "inspect_project",
            "export_timeline",
            "project_task",
            "job_status",
            "job_cancel"
        ],
        "D02 must preserve exactly the seven shared top-level tools"
    );
    let project_task = tools
        .iter()
        .find(|tool| tool["name"] == json!("project_task"))
        .expect("project_task tool");
    let description = project_task["description"].as_str().expect("description");
    for needle in [
        "cutline.export.package.v1",
        "format=\"package\"",
        "reused_existing=true",
        "不是 Premiere 原生工程",
        "只复制固定版本预览",
    ] {
        assert!(
            description.contains(needle),
            "project_task description missing D02 needle {needle}"
        );
    }
    let action_description = project_task["inputSchema"]["properties"]["action"]["description"]
        .as_str()
        .expect("action description");
    for needle in [
        "format:\"srt\"|\"fcpxml\"|\"mp4\"|\"package\"",
        "cutline.export.package.v1",
        "cutline-exports/cutline-vN-package",
        "reused_existing=true",
        "不是 Premiere 原生工程",
        "不重新编码",
    ] {
        assert!(
            action_description.contains(needle),
            "project_task action description missing D02 needle {needle}"
        );
    }
    let (status, stdout, stderr) = client.finish();
    assert!(status.success(), "surface server failed: {status}; stderr={stderr}");
    assert!(stderr.is_empty(), "surface server stderr: {stderr}");
    assert!(!stdout.trim().is_empty());
}
