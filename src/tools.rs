use glob::glob;
use regex::Regex;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BRIDGE_TIMEOUT_SECS_DEFAULT: u64 = 120;
const BRIDGE_TIMEOUT_SECS_MAX: u64 = 3600;
const VIDEO_CAPTURE_DEFAULT_DURATION_SECS: u64 = 6;
const VIDEO_CAPTURE_DEFAULT_FPS: u64 = 2;
const VIDEO_CAPTURE_MAX_DURATION_SECS: u64 = 120;
const VIDEO_CAPTURE_MAX_FPS: u64 = 10;
const VIDEO_KEYFRAMES_DEFAULT_MAX: usize = 12;
const VIDEO_KEYFRAMES_MAX: usize = 64;

#[derive(Debug, Clone, Default, Deserialize)]
struct BridgeRequest {
    /// Source code — interpreted as Python for ue5/blender/unity-python and
    /// as C# for unity-csharp actions. Optional because `action: "open"`
    /// and `action: "save"` need no source.
    #[serde(default)]
    script: String,
    /// Alias for `script` specifically meant for C# payloads, so the model
    /// can be explicit about language. If both are set, `csharp` wins.
    #[serde(default)]
    csharp: String,
    #[serde(default)]
    project: String,
    /// Unity-bridge dispatch keyword. Empty string = legacy "python" path.
    /// Supported: "" / "python" / "open" / "csharp" / "create_terrain" / "save".
    #[serde(default)]
    action: String,
    /// Optional terrain size as [x, y, z] in world units — only used by
    /// action: "create_terrain". Defaults to [500.0, 50.0, 500.0].
    #[serde(default)]
    size: Option<Vec<f32>>,
    /// Optional heightmap resolution (default 513) for create_terrain.
    #[serde(default)]
    heightmap_resolution: Option<u32>,
    /// Optional name for created GameObjects (default "AsiTerrain").
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct VideoCaptureRequest {
    #[serde(default)]
    duration_sec: Option<u64>,
    #[serde(default)]
    fps: Option<u64>,
    #[serde(default)]
    target: String,
    #[serde(default)]
    window_title: String,
    #[serde(default)]
    window_pid: Option<u64>,
    #[serde(default)]
    out_dir: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct VideoKeyframesRequest {
    #[serde(default)]
    dir: String,
    #[serde(default)]
    max_frames: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct UnitySceneProbeRequest {
    #[serde(default)]
    project: String,
    #[serde(default)]
    max_objects: Option<usize>,
    #[serde(default)]
    include_inactive: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolResult {
    pub ok: bool,
    pub output: String,
}

pub trait ToolRunner: std::fmt::Debug + Send + Sync {
    fn run(&self, name: &str, args: &str) -> ToolResult;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultToolRunner;

impl ToolRunner for DefaultToolRunner {
    fn run(&self, name: &str, args: &str) -> ToolResult {
        run_tool(name, args)
    }
}

impl ToolResult {
    fn ok(output: impl Into<String>) -> Self {
        Self {
            ok: true,
            output: output.into(),
        }
    }
    fn err(output: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: output.into(),
        }
    }
}

fn parse_arxiv_search_args(args: &str) -> (String, usize) {
    let trimmed = args.trim();
    let named_query = extract_json_string_arg(trimmed, &["query", "arxiv_query"])
        .or_else(|| extract_key_value_string_arg(trimmed, &["query", "arxiv_query"]));
    let named_max_results = extract_json_usize_arg(trimmed, &["max_results"])
        .or_else(|| extract_key_value_usize_arg(trimmed, &["max_results"]));
    if let Some(query) = named_query {
        return (query, named_max_results.unwrap_or(5));
    }

    let (first, rest) = match trimmed.chars().next() {
        Some(quote @ ('"' | '\'')) => trimmed[1..]
            .find(quote)
            .map(|end| (&trimmed[..end + 2], trimmed[end + 2..].trim()))
            .unwrap_or(("", "")),
        _ => ("", ""),
    };
    if !first.is_empty()
        && (first.starts_with('"') || first.starts_with('\''))
        && !rest.is_empty()
    {
        if let Ok(max_results) = rest.parse::<usize>() {
            return (strip_surrounding_quotes(first).to_string(), max_results);
        }
    }
    (strip_surrounding_quotes(trimmed).to_string(), named_max_results.unwrap_or(5))
}

pub fn run_tool(name: &str, args: &str) -> ToolResult {
    match name {
        "read_file" => {
            let trimmed = args.trim();
            // Accept both snake_case and camelCase aliases. DeepSeek v4 Pro
            // sometimes hallucinates `filePath`/`fileName` in tool-call JSON
            // even though our schema declares `path`; we forgive that here
            // rather than failing the call.
            let path = extract_json_string_arg(trimmed, &["path", "file_path", "filePath", "fileName", "filename"])
                .or_else(|| extract_key_value_string_arg(trimmed, &["path", "file_path", "filePath", "fileName", "filename"]));
            if let Some(path) = path {
                let start_line = extract_json_usize_arg(trimmed, &["start_line"])
                    .or_else(|| extract_key_value_usize_arg(trimmed, &["start_line"]));
                let max_lines = extract_json_usize_arg(trimmed, &["max_lines"])
                    .or_else(|| extract_key_value_usize_arg(trimmed, &["max_lines"]));
                if let (Some(start_line), Some(max_lines)) = (start_line, max_lines) {
                    read_file_range(&path, start_line, max_lines.clamp(1, MAX_READ_FILE_LINES))
                } else {
                    read_file(&path)
                }
            } else {
                let (path, range) = parse_read_file_args(trimmed);
                if let Some((start_line, max_lines)) = range {
                    read_file_range(path, start_line, max_lines)
                } else {
                    read_file(path)
                }
            }
        }
        "write_file" => {
            let trimmed = args.trim();
            let named_shape = looks_like_named_args(
                trimmed,
                &["path", "file_path", "filePath", "fileName", "filename", "content"],
            );
            let path = extract_json_string_arg(trimmed, &["path", "file_path", "filePath", "fileName", "filename"])
                .or_else(|| extract_key_value_string_arg(trimmed, &["path", "file_path", "filePath", "fileName", "filename"]));
            let content = extract_json_string_arg(trimmed, &["content", "fileContent", "text", "body"])
                .or_else(|| {
                    extract_key_value_string_arg(trimmed, &["content", "fileContent", "text", "body"])
                        .map(|v| decode_key_value_text_value(&v))
                });
            if let (Some(path), Some(content)) = (path, content) {
                write_file(&path, &content)
            } else if named_shape {
                if let Some((path, content)) = parse_named_write_args_lossy(trimmed) {
                    write_file(&path, &content)
                } else {
                    ToolResult::err(
                        "write_file requires both path and content (named-arg format detected)"
                            .to_string(),
                    )
                }
            } else {
                let (path, content) = parse_delimited_write(args);
                write_file(&path, &content)
            }
        }
        "edit_file" => {
            let trimmed = args.trim();
            let named_shape = looks_like_named_args(
                trimmed,
                &[
                    "path", "file_path", "filePath", "fileName", "filename",
                    "old_text", "new_text", "oldText", "newText",
                    "old_string", "new_string", "oldString", "newString",
                ],
            );
            let path = extract_json_string_arg(trimmed, &["path", "file_path", "filePath", "fileName", "filename"])
                .or_else(|| extract_key_value_string_arg(trimmed, &["path", "file_path", "filePath", "fileName", "filename"]));
            let old_text = extract_json_string_arg(trimmed, &["old_text", "oldText", "old_string", "oldString"])
                .or_else(|| {
                    extract_key_value_string_arg(trimmed, &["old_text", "oldText", "old_string", "oldString"])
                        .map(|v| decode_key_value_text_value(&v))
                });
            let new_text = extract_json_string_arg(trimmed, &["new_text", "newText", "new_string", "newString"])
                .or_else(|| {
                    extract_key_value_string_arg(trimmed, &["new_text", "newText", "new_string", "newString"])
                        .map(|v| decode_key_value_text_value(&v))
                });
            if let (Some(path), Some(old_text), Some(new_text)) = (path, old_text, new_text) {
                edit_file(&path, &old_text, &new_text)
            } else if named_shape {
                if let Some((path, old_text, new_text)) = parse_named_edit_args_lossy(trimmed) {
                    edit_file(&path, &old_text, &new_text)
                } else {
                    ToolResult::err(
                        "edit_file requires path, old_text, and new_text (named-arg format detected)"
                            .to_string(),
                    )
                }
            } else {
                let parsed = parse_delimited_edit(args);
                edit_file(&parsed.0, &parsed.1, &parsed.2)
            }
        }
        "glob_search" => {
            let pattern = extract_json_string_arg(args.trim(), &["pattern"])
                .or_else(|| extract_key_value_string_arg(args.trim(), &["pattern"]))
                .unwrap_or_else(|| strip_surrounding_quotes(args.trim()).to_string());
            glob_search(&pattern)
        }
        "grep_search" => {
            let pattern = extract_json_string_arg(args.trim(), &["regex", "pattern"])
                .or_else(|| extract_key_value_string_arg(args.trim(), &["regex", "pattern"]));
            if let Some(pattern) = pattern {
                let base = extract_json_string_arg(args.trim(), &["base_path", "path"])
                    .or_else(|| extract_key_value_string_arg(args.trim(), &["base_path", "path"]))
                    .unwrap_or_else(|| ".".to_string());
                grep_search(&pattern, &base)
            } else {
                let normalized = normalize_grep_search_args(args);
                let (pattern, base) = split_two_default(&normalized, ".");
                grep_search(pattern, base)
            }
        }
        "web_search" => {
            let query = extract_json_string_arg(args.trim(), &["query", "q"])
                .or_else(|| extract_key_value_string_arg(args.trim(), &["query", "q"]))
                .unwrap_or_else(|| strip_surrounding_quotes(args.trim()).to_string());
            web_search(&query)
        }
        "web_fetch" => {
            let url = extract_json_string_arg(args.trim(), &["url"])
                .or_else(|| extract_key_value_string_arg(args.trim(), &["url"]))
                .unwrap_or_else(|| strip_surrounding_quotes(args.trim()).to_string());
            web_fetch(&url)
        }
        "arxiv_search" => {
            let (query, max_results) = parse_arxiv_search_args(args);
            match crate::arxiv::search(&query, max_results) {
                Ok(output) => ToolResult::ok(output),
                Err(error) => ToolResult::err(error),
            }
        }
        "arxiv_fetch" => {
            let paper_id = extract_json_string_arg(args.trim(), &["paper_id", "id", "url"])
                .or_else(|| extract_key_value_string_arg(args.trim(), &["paper_id", "id", "url"]))
                .unwrap_or_else(|| strip_surrounding_quotes(args.trim()).to_string());
            match crate::arxiv::fetch(&paper_id) {
                Ok(output) => ToolResult::ok(output),
                Err(error) => ToolResult::err(error),
            }
        }
        "bash" => {
            let cmd = extract_json_string_arg(args.trim(), &["command", "cmd", "shell", "script"])
                .or_else(|| extract_key_value_string_arg(args.trim(), &["command", "cmd", "shell", "script"]))
                .unwrap_or_else(|| normalize_bash_args(args));
            // Models sometimes wrap internal tool invocations in shell
            // blocks ("write_file path <<<CONTENT ..." inside a ```bash
            // fence). Shelling those out fails with "'write_file' is not
            // recognized" and burns retry rounds. Re-dispatch to the real
            // tool instead.
            if let Some((inner_tool, inner_args)) = split_internal_tool_invocation(&cmd) {
                return run_tool(&inner_tool, &inner_args);
            }
            bash(&cmd)
        }
        "screenshot" => screenshot(),
        "find_window" => {
            let title = extract_json_string_arg(
                args.trim(),
                &["title", "query", "window_title", "windowTitle", "name"],
            )
            .or_else(|| {
                extract_key_value_string_arg(
                    args.trim(),
                    &["title", "query", "window_title", "windowTitle", "name"],
                )
            })
            .unwrap_or_else(|| strip_surrounding_quotes(args.trim()).to_string());
            find_window(&title)
        }
        "click" | "mouse_click" => {
            let text = extract_json_string_arg(args.trim(), &["text", "label", "name", "button"])
                .or_else(|| {
                    extract_key_value_string_arg(
                        args.trim(),
                        &["text", "label", "name", "button"],
                    )
                });
            if let Some(label) = text {
                click_text(&label)
            } else {
                let x = extract_json_i32_arg(args.trim(), &["x"])
                    .or_else(|| extract_key_value_i32_arg(args.trim(), &["x"]));
                let y = extract_json_i32_arg(args.trim(), &["y"])
                    .or_else(|| extract_key_value_i32_arg(args.trim(), &["y"]));
                match (x, y) {
                    (Some(px), Some(py)) => mouse_click(px, py),
                    _ => match parse_click_xy_args(args.trim()) {
                        Some((px, py)) => mouse_click(px, py),
                        None => ToolResult::err(
                            "click requires either coordinates (`x y`) or a text label (`text=\"Save\"`)",
                        ),
                    },
                }
            }
        }
        "click_text" => {
            let text = extract_json_string_arg(args.trim(), &["text", "label", "name", "button"])
                .or_else(|| {
                    extract_key_value_string_arg(
                        args.trim(),
                        &["text", "label", "name", "button"],
                    )
                })
                .unwrap_or_else(|| strip_surrounding_quotes(args.trim()).to_string());
            click_text(&text)
        }
        "type" | "type_text" => {
            let text = extract_json_string_arg(args.trim(), &["text", "content", "input"])
                .or_else(|| extract_key_value_string_arg(args.trim(), &["text", "content", "input"]))
                .unwrap_or_else(|| strip_surrounding_quotes(args.trim()).to_string());
            // Optional focus target: prefer PID (most precise), then window
            // title substring. If neither is provided, SendKeys fires at
            // whatever window currently has foreground focus — which is
            // almost always the terminal, NOT the app the user wanted.
            let window_pid =
                extract_json_usize_arg(args.trim(), &["window_pid", "pid", "target_pid"])
                    .or_else(|| {
                        extract_key_value_usize_arg(
                            args.trim(),
                            &["window_pid", "pid", "target_pid"],
                        )
                    });
            let window_title = extract_json_string_arg(
                args.trim(),
                &["window_title", "window", "target", "target_title"],
            )
            .or_else(|| {
                extract_key_value_string_arg(
                    args.trim(),
                    &["window_title", "window", "target", "target_title"],
                )
            });
            type_text_into(&text, window_pid, window_title.as_deref())
        }
        "read_screen_text" => read_screen_text(),
        "ue5_bridge" => ue5_bridge(args),
        "ue5_scene_probe" => ue5_scene_probe(args),
        "blender_bridge" => blender_bridge(args),
        "blender_scene_probe" => blender_scene_probe(args),
        "unity_bridge" => unity_bridge(args),
        "unity_scene_probe" => unity_scene_probe(args),
        "probe_diff" => probe_diff(args),
        "video_capture" => video_capture(args),
        "video_keyframes" => video_keyframes(args),
        _ => ToolResult::err(format!("Unknown tool: {}", name)),
    }
}

fn extract_json_string_arg(raw: &str, keys: &[&str]) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let obj = parsed.as_object()?;
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(s) = v.as_str() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn extract_json_usize_arg(raw: &str, keys: &[&str]) -> Option<usize> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let obj = parsed.as_object()?;
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_u64() {
                return Some(n as usize);
            }
            if let Some(s) = v.as_str() {
                if let Ok(parsed) = s.parse::<usize>() {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

fn extract_json_i32_arg(raw: &str, keys: &[&str]) -> Option<i32> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let obj = parsed.as_object()?;
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_i64() {
                if n >= i32::MIN as i64 && n <= i32::MAX as i64 {
                    return Some(n as i32);
                }
            }
            if let Some(s) = v.as_str() {
                if let Ok(parsed) = s.parse::<i32>() {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

pub(crate) fn extract_key_value_string_arg(raw: &str, keys: &[&str]) -> Option<String> {
    let pairs = parse_key_value_args(raw)?;
    for key in keys {
        if let Some((_, value)) = pairs
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(key))
        {
            return Some(value.clone());
        }
    }
    None
}

fn extract_key_value_usize_arg(raw: &str, keys: &[&str]) -> Option<usize> {
    extract_key_value_string_arg(raw, keys)?
        .trim()
        .parse::<usize>()
        .ok()
}

fn extract_key_value_i32_arg(raw: &str, keys: &[&str]) -> Option<i32> {
    extract_key_value_string_arg(raw, keys)?
        .trim()
        .parse::<i32>()
        .ok()
}

fn parse_key_value_args(raw: &str) -> Option<Vec<(String, String)>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('{') || !trimmed.contains('=') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }

        let key_start = idx;
        while idx < bytes.len()
            && (bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'_' || bytes[idx] == b'-')
        {
            idx += 1;
        }
        if key_start == idx {
            return None;
        }
        let key_end = idx;

        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b'=' {
            return None;
        }
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }

        let (value, next_idx) = parse_key_value_value(trimmed, idx)?;
        out.push((trimmed[key_start..key_end].to_ascii_lowercase(), value));
        idx = next_idx;
    }

    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn parse_key_value_value(raw: &str, start_idx: usize) -> Option<(String, usize)> {
    if start_idx >= raw.len() {
        return Some((String::new(), start_idx));
    }
    let rest = &raw[start_idx..];
    let Some(first) = rest.chars().next() else {
        return Some((String::new(), start_idx));
    };

    if first == '"' || first == '\'' {
        let quote = first;
        let mut value = String::new();
        let mut escaped = false;
        for (off, ch) in rest.char_indices().skip(1) {
            if escaped {
                match ch {
                    '\\' => value.push('\\'),
                    '"' if quote == '"' => value.push('"'),
                    '\'' if quote == '\'' => value.push('\''),
                    _ => {
                        value.push('\\');
                        value.push(ch);
                    }
                }
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == quote {
                let next_idx = start_idx + off + ch.len_utf8();
                return Some((value, next_idx));
            }
            value.push(ch);
        }
        if escaped {
            value.push('\\');
        }
        return Some((value, raw.len()));
    }

    let mut end_idx = raw.len();
    for (off, ch) in rest.char_indices() {
        if ch.is_whitespace() {
            end_idx = start_idx + off;
            break;
        }
    }
    Some((rest[..end_idx - start_idx].to_string(), end_idx))
}

fn decode_key_value_text_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            match ch {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                _ => {
                    out.push('\\');
                    out.push(ch);
                }
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    if escaped {
        out.push('\\');
    }
    out
}

/// Escape decoding for FILE PATH arguments. Unlike
/// `decode_key_value_text_value`, this must NOT turn `\t`/`\n`/`\r` into
/// control characters: on Windows a perfectly normal path like
/// `D:\test_code\new_file.py` contains those two-character sequences as
/// "backslash + directory initial". Decoding them corrupts the path
/// (`D:<TAB>est_code...`) and every file tool then fails with os error 123
/// ("filename, directory name, or volume label syntax is incorrect") —
/// observed in the wild as models retrying edit_file repeatedly until the
/// failure circuit breaker killed the whole run. Only `\\` and quote
/// escapes are meaningful in paths; everything else stays literal.
fn decode_path_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            match ch {
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                _ => {
                    out.push('\\');
                    out.push(ch);
                }
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    if escaped {
        out.push('\\');
    }
    out
}

/// Detect a shell command that is actually an INTERNAL tool invocation the
/// model mistakenly routed through bash (e.g. `write_file D:\x\a.py` inside
/// a ```bash fence). Returns (tool_name, args) so the caller can re-dispatch
/// to the real tool. Only fires for our own tool names that are not real
/// shell executables, so legitimate commands never match.
fn split_internal_tool_invocation(cmd: &str) -> Option<(String, String)> {
    let trimmed = cmd.trim();
    // Multi-line shell scripts (without heredoc markers) are left alone.
    if trimmed.lines().count() > 1 && !trimmed.contains("<<<") {
        return None;
    }
    let first = trimmed.split_whitespace().next()?;
    let name = first.to_ascii_lowercase();
    let internal = matches!(
        name.as_str(),
        "write_file"
            | "edit_file"
            | "read_file"
            | "glob_search"
            | "grep_search"
            | "web_search"
            | "web_fetch"
            | "arxiv_search"
            | "arxiv_fetch"
    );
    if !internal {
        return None;
    }
    let rest = trimmed[first.len()..].trim_start().to_string();
    Some((name, rest))
}

fn looks_like_named_args(raw: &str, keys: &[&str]) -> bool {
    let lower = raw.to_ascii_lowercase();
    keys.iter().any(|key| {
        lower.contains(&format!("{}=", key)) || lower.contains(&format!("{} =", key))
    })
}

#[derive(Clone, Debug)]
struct NamedArgPos {
    key_start: usize,
    value_start: usize,
}

fn find_named_arg_pos(raw: &str, keys: &[&str], start_idx: usize) -> Option<NamedArgPos> {
    if start_idx >= raw.len() {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut idx = start_idx;

    while idx < bytes.len() {
        if idx > 0 && !bytes[idx - 1].is_ascii_whitespace() {
            idx += 1;
            continue;
        }
        if !(bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'_' || bytes[idx] == b'-') {
            idx += 1;
            continue;
        }

        let key_start = idx;
        while idx < bytes.len()
            && (bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'_' || bytes[idx] == b'-')
        {
            idx += 1;
        }
        let key_end = idx;
        let key = raw[key_start..key_end].to_ascii_lowercase();
        let is_target = keys.iter().any(|candidate| key.eq_ignore_ascii_case(candidate));

        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b'=' {
            idx = key_end.saturating_add(1);
            continue;
        }
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }

        if is_target {
            return Some(NamedArgPos {
                key_start,
                value_start: idx,
            });
        }
    }

    None
}

fn strip_one_outer_quote(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        let first = bytes[0];
        let last = bytes[trimmed.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &trimmed[1..trimmed.len() - 1];
        }
    }
    trimmed
}

fn parse_named_path_value_lossy(raw: &str, keys: &[&str], value_end: usize) -> Option<String> {
    let pos = find_named_arg_pos(raw, keys, 0)?;
    let end = value_end.max(pos.value_start).min(raw.len());
    let value = raw[pos.value_start..end].trim();
    if value.is_empty() {
        return None;
    }
    Some(strip_one_outer_quote(value).to_string())
}

fn parse_named_write_args_lossy(raw: &str) -> Option<(String, String)> {
    let content_pos = find_named_arg_pos(raw, &["content"], 0)?;
    let path = parse_named_path_value_lossy(raw, &["path", "file_path"], content_pos.key_start)?;
    let content_raw = raw[content_pos.value_start..].trim();
    let content = decode_key_value_text_value(strip_one_outer_quote(content_raw));
    Some((path, content))
}

fn parse_named_edit_args_lossy(raw: &str) -> Option<(String, String, String)> {
    let old_pos = find_named_arg_pos(raw, &["old_text"], 0)?;
    let new_pos = find_named_arg_pos(raw, &["new_text"], old_pos.value_start)?;
    let path = parse_named_path_value_lossy(raw, &["path", "file_path"], old_pos.key_start)?;
    let old_raw = raw[old_pos.value_start..new_pos.key_start].trim();
    let new_raw = raw[new_pos.value_start..].trim();
    let old_text = decode_key_value_text_value(strip_one_outer_quote(old_raw));
    let new_text = decode_key_value_text_value(strip_one_outer_quote(new_raw));
    Some((path, old_text, new_text))
}

fn normalize_grep_search_args(args: &str) -> String {
    let trimmed = args.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return trimmed.to_string();
    }
    let parsed: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return trimmed.to_string(),
    };
    let Some(obj) = parsed.as_object() else {
        return trimmed.to_string();
    };
    let pattern = obj
        .get("regex")
        .or_else(|| obj.get("pattern"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let base = obj
        .get("base_path")
        .or_else(|| obj.get("path"))
        .and_then(|v| v.as_str())
        .unwrap_or(".");
    format!("{} {}", pattern, base)
}

fn strip_surrounding_quotes(s: &str) -> &str {
    let trimmed = s.trim();
    if trimmed.len() >= 4 {
        if trimmed.starts_with("\\\"") && trimmed.ends_with("\\\"") {
            return &trimmed[2..trimmed.len() - 2];
        }
        if trimmed.starts_with("\\'") && trimmed.ends_with("\\'") {
            return &trimmed[2..trimmed.len() - 2];
        }
    }
    if trimmed.len() >= 2 {
        let b = trimmed.as_bytes();
        let quoted = (b[0] == b'"' && b[trimmed.len() - 1] == b'"')
            || (b[0] == b'\'' && b[trimmed.len() - 1] == b'\'');
        if quoted {
            return &trimmed[1..trimmed.len() - 1];
        }
    }
    trimmed
}

fn normalize_bash_args(args: &str) -> String {
    let mut out = normalize_wrapped_bash_command(args.trim());
    // Some models emit JSON-escaped shell fragments such as:
    //   \"D:\\path\" or \"import sys\"
    // Unescape these common forms before handing off to PowerShell.
    if out.contains("\\\"") || out.contains("\\'") || out.contains("\\\\") {
        out = out.replace("\\\"", "\"");
        out = out.replace("\\'", "'");
        out = out.replace("\\\\", "\\");
    }
    out
}

fn normalize_wrapped_bash_command(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let first = match trimmed.chars().next() {
        Some(c @ '"') | Some(c @ '\'') => c,
        _ => return strip_surrounding_quotes(trimmed).trim().to_string(),
    };
    let mut escaped = false;
    for (idx, ch) in trimmed.char_indices().skip(1) {
        if first == '"' && ch == '\\' && !escaped {
            escaped = true;
            continue;
        }
        if ch == first && !escaped {
            let inner = &trimmed[1..idx];
            let tail = trimmed[idx + ch.len_utf8()..].trim();
            if tail.is_empty() {
                return inner.trim().to_string();
            }
            let lower_tail = tail.to_ascii_lowercase();
            if lower_tail.starts_with("2>&1")
                || lower_tail.starts_with("|")
                || lower_tail.starts_with(";")
            {
                return format!("{} {}", inner.trim(), tail);
            }
            break;
        }
        escaped = false;
    }
    strip_surrounding_quotes(trimmed).trim().to_string()
}

fn rewrite_python_herestring_for_powershell(command: &str) -> String {
    // Convert bash-style here-string, but only for python invocations that
    // directly contain `<<< ...` in the same command segment. Prefix capture
    // ensures we bind to the closest python after start/; /&& /||.
    let re = match Regex::new(
        r#"(?i)(^|(?:&&|\|\||;)\s*)(python(?:3|\.exe)?(?:\s+(?:"[^"]*"|'[^']*'|[^|;&\s]+))*)\s*<<<\s*('(?:[^']*)'|"(?:[^"]*)")"#,
    ) {
        Ok(v) => v,
        Err(_) => return command.to_string(),
    };
    re.replace_all(command, |caps: &regex::Captures| {
        let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let lhs = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");
        let rhs = caps.get(3).map(|m| m.as_str().trim()).unwrap_or("");
        format!("{}{} | {}", prefix, rhs, lhs)
    })
    .to_string()
}

fn rewrite_python_dash_c_single_quoted_script(command: &str) -> String {
    // PowerShell can mangle nested escaped quotes in:
    //   python -c '...\"...\"...'
    // Rewrite to double-quoted -c payload with PowerShell-safe escaping.
    let re = match Regex::new(r#"(?i)\b(python(?:3|\.exe)?)\s+-c\s+'([^']*)'"#) {
        Ok(v) => v,
        Err(_) => return command.to_string(),
    };
    re.replace_all(command, |caps: &regex::Captures| {
        let py = caps.get(1).map(|m| m.as_str()).unwrap_or("python");
        let script_raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let script = script_raw.replace("\\\"", "\"");
        let escaped = escape_powershell_double_quoted(&script);
        format!(r#"{py} -c "{}""#, escaped)
    })
    .to_string()
}

fn rewrite_bash_group_pipe_python_for_powershell(command: &str) -> String {
    // Convert Bash group input pattern:
    //   { echo +; echo 10; echo 5; echo q; } | python3 main.py
    // into PowerShell-native:
    //   @('+', '10', '5', 'q') | python3 main.py
    let re = match Regex::new(
        r#"(?i)\{\s*((?:echo\s+[^;{}|]+;\s*)+)\}\s*\|\s*(python(?:3|\.exe)?(?:\s+(?:"[^"]*"|'[^']*'|[^|;&\s]+))*)"#,
    ) {
        Ok(v) => v,
        Err(_) => return command.to_string(),
    };

    re.replace_all(command, |caps: &regex::Captures| {
        let echoes = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let py_cmd = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("python");
        let item_re = match Regex::new(r#"(?i)echo\s+([^;{}|]+)\s*;"#) {
            Ok(v) => v,
            Err(_) => return caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string(),
        };
        let mut items = Vec::new();
        for cap in item_re.captures_iter(echoes) {
            let raw = cap.get(1).map(|m| m.as_str()).unwrap_or("").trim();
            if raw.is_empty() {
                continue;
            }
            let token = strip_surrounding_quotes(raw);
            let escaped = token.replace('\'', "''");
            items.push(format!("'{}'", escaped));
        }

        if items.is_empty() {
            caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
        } else {
            format!("@({}) | {}", items.join(", "), py_cmd)
        }
    })
    .to_string()
}

fn split_shell_words(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;

    for ch in input.chars() {
        if let Some(q) = quote {
            cur.push(ch);
            if q == '"' && ch == '\\' && !escape {
                escape = true;
                continue;
            }
            if ch == q && !escape {
                quote = None;
            } else {
                escape = false;
            }
            continue;
        }

        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                cur.push(ch);
            }
            c if c.is_whitespace() => {
                let token = cur.trim();
                if !token.is_empty() {
                    out.push(token.to_string());
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }

    let token = cur.trim();
    if !token.is_empty() {
        out.push(token.to_string());
    }

    out
}

fn extract_parenthesized_pattern(input: &str) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    if bytes.first().copied()? != b'(' {
        return None;
    }
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;

    for (idx, ch) in input.char_indices() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            if escape {
                escape = false;
                continue;
            }
            if ch == '\\' {
                escape = true;
                continue;
            }
            if ch == '"' {
                in_double = false;
            }
            continue;
        }

        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let body = input[1..idx].trim().to_string();
                    return Some((body, idx + 1));
                }
            }
            _ => {}
        }
    }

    None
}

fn rewrite_grep_pipe_for_powershell(command: &str) -> String {
    let re = match Regex::new(r"(?i)\|\s*grep(?:\s+(-E|-e))?\s+") {
        Ok(v) => v,
        Err(_) => return command.to_string(),
    };

    let mut out = String::with_capacity(command.len() + 32);
    let mut cursor = 0usize;

    while let Some(mat) = re.find(&command[cursor..]) {
        let start = cursor + mat.start();
        let end = cursor + mat.end();
        out.push_str(&command[cursor..start]);

        let rem = command[end..].trim_start();
        let mut consumed = command[end..].len() - rem.len();

        let (pattern, used) = if let Some((p, used)) = extract_parenthesized_pattern(rem) {
            (p, used)
        } else if rem.starts_with('"') || rem.starts_with('\'') {
            let quote = rem.chars().next().unwrap_or('"');
            let mut esc = false;
            let mut close_idx = None;
            for (idx, ch) in rem.char_indices().skip(1) {
                if quote == '"' && ch == '\\' && !esc {
                    esc = true;
                    continue;
                }
                if ch == quote && !esc {
                    close_idx = Some(idx);
                    break;
                }
                esc = false;
            }
            if let Some(idx) = close_idx {
                (rem[1..idx].to_string(), idx + 1)
            } else {
                (rem.to_string(), rem.len())
            }
        } else {
            let mut token_end = rem.len();
            for sep in [" |", ";", "&&", "||"] {
                if let Some(idx) = rem.find(sep) {
                    token_end = token_end.min(idx);
                }
            }
            (rem[..token_end].trim().to_string(), token_end)
        };

        out.push_str("| Select-String -Pattern ");
        out.push('\'');
        out.push_str(&pattern.replace('\'', "''"));
        out.push('\'');

        consumed += used;
        cursor = end + consumed;
    }

    out.push_str(&command[cursor..]);
    out
}

fn rewrite_unix_shell_operators_outside_strings(command: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        SingleQuoted,
        DoubleQuoted,
        SingleHereString,
        DoubleHereString,
    }

    let chars: Vec<char> = command.chars().collect();
    let mut output = String::new();
    let mut state = State::Normal;
    let mut at_line_start = false;
    let mut index = 0;

    while index < chars.len() {
        match state {
            State::Normal => {
                if index + 1 < chars.len() && chars[index] == '@' {
                    if chars[index + 1] == '\'' {
                        output.extend(['@', '\'']);
                        index += 2;
                        state = State::SingleHereString;
                        at_line_start = false;
                        continue;
                    }
                    if chars[index + 1] == '"' {
                        output.extend(['@', '"']);
                        index += 2;
                        state = State::DoubleHereString;
                        at_line_start = false;
                        continue;
                    }
                }
                if chars[index] == '\'' {
                    output.push('\'');
                    state = State::SingleQuoted;
                    index += 1;
                } else if chars[index] == '"' {
                    output.push('"');
                    state = State::DoubleQuoted;
                    index += 1;
                } else if index + 1 < chars.len()
                    && chars[index] == '&'
                    && chars[index + 1] == '&'
                {
                    output.push(';');
                    index += 2;
                } else if index + 1 < chars.len()
                    && chars[index] == '|'
                    && chars[index + 1] == '|'
                {
                    output.push(';');
                    index += 2;
                } else {
                    output.push(chars[index]);
                    index += 1;
                }
            }
            State::SingleQuoted => {
                output.push(chars[index]);
                if chars[index] == '\'' {
                    if index + 1 < chars.len() && chars[index + 1] == '\'' {
                        output.push(chars[index + 1]);
                        index += 2;
                    } else {
                        state = State::Normal;
                        index += 1;
                    }
                } else {
                    index += 1;
                }
            }
            State::DoubleQuoted => {
                output.push(chars[index]);
                if chars[index] == '`' && index + 1 < chars.len() {
                    output.push(chars[index + 1]);
                    index += 2;
                } else if chars[index] == '"' {
                    state = State::Normal;
                    index += 1;
                } else {
                    index += 1;
                }
            }
            State::SingleHereString => {
                if at_line_start
                    && index + 1 < chars.len()
                    && chars[index] == '\''
                    && chars[index + 1] == '@'
                {
                    output.push_str("'@");
                    index += 2;
                    state = State::Normal;
                    at_line_start = false;
                } else {
                    output.push(chars[index]);
                    at_line_start = chars[index] == '\n';
                    index += 1;
                }
            }
            State::DoubleHereString => {
                if at_line_start
                    && index + 1 < chars.len()
                    && chars[index] == '"'
                    && chars[index + 1] == '@'
                {
                    output.push_str("\"@");
                    index += 2;
                    state = State::Normal;
                    at_line_start = false;
                } else {
                    output.push(chars[index]);
                    at_line_start = chars[index] == '\n';
                    index += 1;
                }
            }
        }
    }

    output
}

fn normalize_windows_shell_command(command: &str) -> String {
    let mut cmd = command.trim().to_string();
    if cmd.is_empty() {
        return cmd;
    }

    cmd = rewrite_python_herestring_for_powershell(&cmd);
    cmd = rewrite_python_dash_c_single_quoted_script(&cmd);
    cmd = rewrite_bash_group_pipe_python_for_powershell(&cmd);
    cmd = rewrite_grep_pipe_for_powershell(&cmd);

    cmd = rewrite_unix_shell_operators_outside_strings(&cmd);

    if let Ok(re) = Regex::new(r#"(?i)\becho\s+-e\s+('([^']*)'|"((?:[^"\\]|\\.)*)")"#) {
        cmd = re
            .replace_all(&cmd, |caps: &regex::Captures| {
                let raw = caps
                    .get(2)
                    .or_else(|| caps.get(3))
                    .map(|m| m.as_str())
                    .unwrap_or("");
                let decoded = decode_echo_dash_e_escapes(raw);
                let escaped = escape_powershell_double_quoted(&decoded);
                format!("Write-Output \"{}\"", escaped)
            })
            .to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)\becho\s+-e\b") {
        // PowerShell `echo` alias does not support `-e`.
        cmd = re.replace_all(&cmd, "echo").to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)(^|;)\s*mkdir\s+-p\s+([^;|]+)") {
        cmd = re
            .replace_all(&cmd, |caps: &regex::Captures| {
                let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let path_expr = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");
                let paths = split_shell_words(path_expr);
                let normalized_path_expr = if paths.len() <= 1 {
                    path_expr.to_string()
                } else {
                    paths.join(", ")
                };
                let spacer = if prefix.is_empty() { "" } else { " " };
                format!(
                    "{}{}New-Item -ItemType Directory -Force -Path {} | Out-Null",
                    prefix, spacer, normalized_path_expr
                )
            })
            .to_string();
    }

    // Common Unix aliases/patterns produced by LLMs.
    if let Ok(re) = Regex::new(r"(?i)\bls\s+-la\b|\bls\s+-al\b") {
        cmd = re.replace_all(&cmd, "Get-ChildItem -Force").to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)\|\s*head\s*-\s*(\d+)") {
        cmd = re
            .replace_all(&cmd, "| Select-Object -First $1")
            .to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)\|\s*head\b") {
        cmd = re
            .replace_all(&cmd, "| Select-Object -First 10")
            .to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)\|\s*tail\s*-\s*(\d+)") {
        cmd = re
            .replace_all(&cmd, "| Select-Object -Last $1")
            .to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)\|\s*tail\b") {
        cmd = re
            .replace_all(&cmd, "| Select-Object -Last 10")
            .to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)\bcurl\s+-s\b") {
        // Force native curl binary instead of PowerShell alias.
        cmd = re.replace_all(&cmd, "curl.exe -s").to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)\bnpm(?:\.cmd)?\b") {
        // Avoid npm.ps1 execution-policy failures in PowerShell.
        cmd = re.replace_all(&cmd, "npm.cmd").to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)\bnpx(?:\.cmd)?\b") {
        cmd = re.replace_all(&cmd, "npx.cmd").to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)\bpnpm(?:\.cmd)?\b") {
        cmd = re.replace_all(&cmd, "pnpm.cmd").to_string();
    }
    if let Ok(re) = Regex::new(r"(?i)\s+2>&1\b") {
        // This tool already captures stdout/stderr separately on Windows, so
        // explicit `2>&1` is usually redundant and can trigger PowerShell
        // parser/runtime quirks (for example after if/else blocks).
        cmd = re.replace_all(&cmd, "").to_string();
    }

    cmd
}

fn with_windows_utf8_preamble(command: &str) -> String {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    format!(
        "$OutputEncoding = [System.Text.UTF8Encoding]::new($false); [Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false); [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); {}",
        trimmed
    )
}

fn decode_echo_dash_e_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('\'') => out.push('\''),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn escape_powershell_double_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '`' => out.push_str("``"),
            '"' => out.push_str("`\""),
            '$' => out.push_str("`$"),
            _ => out.push(ch),
        }
    }
    out
}

fn windows_missing_yarn_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    (lower.contains("yarn") && lower.contains("commandnotfoundexception"))
        || lower.contains("yarn : the term 'yarn' is not recognized as the name of a cmdlet")
        || lower.contains("'yarn' is not recognized as an internal or external command")
}

fn windows_shell_error_hint(output: &str) -> Option<&'static str> {
    if windows_missing_yarn_error(output) {
        return Some(
            "[hint] Detected missing `yarn`. Install manually with `npm.cmd install -g yarn` (or `corepack enable`) and retry. To allow automatic install for this CLI, set `ASI_AUTO_INSTALL_YARN=1`.",
        );
    }
    if windows_connect_timeout_error(output) {
        return Some(
            "[hint] Detected outbound network timeout while downloading remote assets. This is usually a network/proxy/firewall issue (not a script-syntax issue). Check connectivity/proxy (HTTP_PROXY/HTTPS_PROXY), then retry.",
        );
    }

    None
}

fn auto_install_yarn_enabled() -> bool {
    std::env::var("ASI_AUTO_INSTALL_YARN")
        .ok()
        .map(|v| {
            let s = v.trim().to_ascii_lowercase();
            !matches!(s.as_str(), "0" | "false" | "no" | "off")
        })
        .unwrap_or(false)
}

fn should_auto_recover_yarn(shell_command: &str, output: &str) -> bool {
    if !windows_missing_yarn_error(output) {
        return false;
    }
    let cmd = shell_command.to_ascii_lowercase();
    if cmd.contains("npm run") || cmd.contains("npm.cmd run") {
        return true;
    }
    if cmd.contains("yarn") {
        if cmd.contains("yarn --version")
            || cmd.contains("yarn -v")
            || cmd.contains("yarn --help")
        {
            return false;
        }
        return true;
    }
    false
}

fn append_block(out: &mut String, title: &str, body: &str) {
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(title);
    if !body.trim().is_empty() {
        out.push('\n');
        out.push_str(body.trim());
    }
}

const YARN_AUTOFIX_GUARD_ENV: &str = "ASI_BASH_YARN_AUTOFIX_ACTIVE";
const PYTHON_ALIAS_AUTOFIX_GUARD_ENV: &str = "ASI_BASH_PY_ALIAS_AUTOFIX_ACTIVE";
const CACHE_DIR_AUTOFIX_GUARD_ENV: &str = "ASI_BASH_CACHE_DIR_AUTOFIX_ACTIVE";
fn ensure_windows_npm_cache_dir() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("npm_config_cache") {
        let path = PathBuf::from(raw);
        if fs::create_dir_all(&path).is_ok() {
            return Some(path);
        }
    }

    let cwd = std::env::current_dir().ok()?;
    let fallback = cwd.join(".asi").join("npm-cache");
    if fs::create_dir_all(&fallback).is_ok() {
        Some(fallback)
    } else {
        None
    }
}
fn windows_permission_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("eperm")
        || lower.contains("operation not permitted")
        || lower.contains("access is denied")
        || lower.contains("permission denied")
}

fn windows_connect_timeout_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("und_err_connect_timeout")
        || lower.contains("connecttimeouterror")
        || lower.contains("etimedout")
        || (lower.contains("fetch failed") && lower.contains("timeout"))
}

fn windows_file_exists_path(output: &str) -> Option<String> {
    let re = Regex::new(r"(?i)fileexistserror:\s*\[winerror\s*183\][^\r\n]*?:\s*'([^']+)'").ok()?;
    let caps = re.captures(output)?;
    Some(caps.get(1)?.as_str().to_string())
}

fn windows_missing_path_error_path(output: &str) -> Option<String> {
    let re1 = Regex::new(r"(?i)could not find a part of the path '([^']+)'").ok()?;
    if let Some(caps) = re1.captures(output) {
        if let Some(m) = caps.get(1) {
            return Some(m.as_str().to_string());
        }
    }
    let re2 = Regex::new(r"(?i)cannot find path '([^']+)'").ok()?;
    let caps = re2.captures(output)?;
    Some(caps.get(1)?.as_str().to_string())
}

fn is_autoresearch_cache_path(path: &str) -> bool {
    let mut normalized = String::with_capacity(path.len());
    let mut in_sep = false;
    for ch in path.chars() {
        if ch == '\\' || ch == '/' {
            if !in_sep {
                normalized.push('\\');
                in_sep = true;
            }
        } else {
            in_sep = false;
            normalized.push(ch);
        }
    }
    let lower = normalized.to_ascii_lowercase();
    lower.contains("\\.cache\\autoresearch\\")
}

fn should_auto_recover_windows_cache_dir(shell_command: &str, output: &str) -> Option<String> {
    let lower_cmd = shell_command.to_ascii_lowercase();
    if lower_cmd.contains("prepare.py")
        || lower_cmd.contains("train.py")
        || lower_cmd.contains("python ")
        || lower_cmd.contains("python3 ")
    {
        let path = windows_file_exists_path(output)?;
        if is_autoresearch_cache_path(&path) {
            return Some(path);
        }
    }
    if lower_cmd.contains("copy ")
        || lower_cmd.contains("copy-item")
        || lower_cmd.contains("cp ")
        || lower_cmd.contains("mkdir ")
    {
        let path = windows_missing_path_error_path(output)?;
        let file_name = path.rsplit(|ch| ch == '\\' || ch == '/').next()?;
        let target = if Path::new(file_name).extension().is_some() {
            path.rfind(|ch| ch == '\\' || ch == '/')
                .map(|separator| {
                    let parent = &path[..separator];
                    if parent.len() > 3 {
                        parent
                            .trim_end_matches(|ch| ch == '\\' || ch == '/')
                            .to_string()
                    } else {
                        parent.to_string()
                    }
                })
                .unwrap_or(path)
        } else {
            path
        };
        if is_autoresearch_cache_path(&target) {
            return Some(target);
        }
    }
    None
}

fn escape_powershell_single_quoted(input: &str) -> String {
    input.replace('\'', "''")
}

fn build_windows_cache_dir_repair_command(path: &str) -> String {
    let escaped = escape_powershell_single_quoted(path);
    format!(
        "$p='{escaped}'; \
if (Test-Path -LiteralPath $p) {{ \
  $item = Get-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue; \
  if ($item -and ((-not $item.PSIsContainer) -or (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0))) {{ \
    Remove-Item -LiteralPath $p -Force -Recurse -ErrorAction SilentlyContinue; \
  }} \
}}; \
New-Item -ItemType Directory -Force -Path $p | Out-Null; \
Write-Output ('[auto-fix] ensured directory: ' + $p)"
    )
}

fn windows_python_alias_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    let alias_path = lower.contains("windowsapps") && lower.contains("pythonsoftwarefoundation.python");
    let invalid_executable = lower.contains("oserror: [errno 22] invalid argument");
    let launcher_failed = lower.contains("unable to create process using");
    (alias_path && invalid_executable) || launcher_failed
}

fn should_auto_recover_python_alias(shell_command: &str, output: &str) -> bool {
    if !windows_python_alias_error(output) {
        return false;
    }
    let has_python = Regex::new(r"(?i)\bpython\b")
        .map(|re| re.is_match(shell_command))
        .unwrap_or(false);
    let has_python3 = Regex::new(r"(?i)\bpython3\b")
        .map(|re| re.is_match(shell_command))
        .unwrap_or(false);
    let lower = shell_command.to_ascii_lowercase();
    let has_explicit_venv_python =
        lower.contains(".venv\\scripts\\python.exe") || lower.contains(".venv/scripts/python.exe");
    (has_python || has_python3) && !has_explicit_venv_python
}

fn rewrite_python_command_to_python3(shell_command: &str) -> Option<String> {
    let re = Regex::new(r"(?i)\bpython\b").ok()?;
    if !re.is_match(shell_command) {
        return None;
    }
    Some(re.replace_all(shell_command, "python3").to_string())
}

fn rewrite_python_command_to_py_launcher(shell_command: &str) -> Option<String> {
    let re = Regex::new(r"(?i)\bpython\b").ok()?;
    if !re.is_match(shell_command) {
        return None;
    }
    Some(re.replace_all(shell_command, "py -3").to_string())
}

fn rewrite_python_command_to_venv_python(shell_command: &str) -> Option<String> {
    let re = Regex::new(r"(?i)\bpython\b").ok()?;
    if !re.is_match(shell_command) {
        return None;
    }
    Some(
        re.replace_all(shell_command, r".\.venv\Scripts\python.exe")
            .to_string(),
    )
}

fn rewrite_python3_command_to_venv_python(shell_command: &str) -> Option<String> {
    let re = Regex::new(r"(?i)\bpython3\b").ok()?;
    if !re.is_match(shell_command) {
        return None;
    }
    Some(
        re.replace_all(shell_command, r".\.venv\Scripts\python.exe")
            .to_string(),
    )
}

fn parse_delimited_write(args: &str) -> (String, String) {
    let trimmed = args.trim();

    // Generic heredoc support:
    // /toolcall write_file <path> <<<EOF\n...\nEOF
    // /toolcall write_file <path> <<<CONTENT\n...\n<<<END
    if let Some(idx) = trimmed.find("<<<") {
        let path = strip_surrounding_quotes(trimmed[..idx].trim()).to_string();
        let after = &trimmed[idx + 3..];
        let mut parts = after.splitn(2, '\n');
        let marker = parts.next().unwrap_or("").trim();
        let body = parts.next().unwrap_or("");

        let mut lines = Vec::new();
        for line in body.lines() {
            let t = line.trim_end_matches('\r');
            if t == "<<<END" || (!marker.is_empty() && t == marker) {
                break;
            }
            lines.push(line);
        }

        return (path, lines.join("\n"));
    }

    // Fallback: first token is path, rest is content. Decode common backslash
    // escapes (\n, \t, \", ...) so positional `write_file <path> "<content>"`
    // calls with embedded escapes produce real newlines on disk instead of the
    // literal two characters `\` and `n`. Without this, models that emit the
    // shape `write_file solution.py "def f():\n    return 1"` write a single-
    // line file with a literal backslash-n in it, which then fails py_compile.
    let (path, content) = split_two(trimmed);
    (
        decode_path_value(strip_surrounding_quotes(path)),
        decode_key_value_text_value(strip_surrounding_quotes(content)),
    )
}

/// Parse edit_file args supporting both:
///   /toolcall edit_file <path> <<<OLD\n...\n<<<NEW\n...\n<<<END
///   /toolcall edit_file <path> <old> <new>  (legacy single-line)
fn parse_delimited_edit(args: &str) -> (String, String, String) {
    let trimmed = args.trim();

    // Check for <<<OLD delimiter
    if let Some(old_idx) = trimmed.find("<<<OLD") {
        let path = strip_surrounding_quotes(trimmed[..old_idx].trim()).to_string();
        let rest = &trimmed[old_idx + "<<<OLD".len()..];
        let rest = rest.strip_prefix('\n').unwrap_or(rest);

        if let Some(new_idx) = rest.find("<<<NEW") {
            let old_text = rest[..new_idx].trim_end_matches('\n').to_string();
            let after_new = &rest[new_idx + "<<<NEW".len()..];
            let after_new = after_new.strip_prefix('\n').unwrap_or(after_new);
            let new_text = if let Some(end_idx) = after_new.rfind("<<<END") {
                after_new[..end_idx].trim_end_matches('\n').to_string()
            } else {
                after_new.to_string()
            };
            return (path, old_text, new_text);
        }

        // Only <<<OLD without <<<NEW - treat rest as old, new is empty
        let old_text = if let Some(end_idx) = rest.rfind("<<<END") {
            rest[..end_idx].trim_end_matches('\n').to_string()
        } else {
            rest.to_string()
        };
        return (path, old_text, String::new());
    }

    // Legacy fallback: path old new (space-separated). Decode common
    // backslash escapes so positional edit_file calls with embedded `\n`
    // produce real newlines.
    let (path, rest) = split_two(trimmed);
    let (old, new) = split_two(rest);
    (
        decode_path_value(strip_surrounding_quotes(path)),
        decode_key_value_text_value(strip_surrounding_quotes(old)),
        decode_key_value_text_value(strip_surrounding_quotes(new)),
    )
}

fn split_two(s: &str) -> (&str, &str) {
    let trimmed = s.trim();
    // Support quoted first argument with either quote type.
    if let Some(quote) = trimmed.chars().next().filter(|c| *c == '"' || *c == '\'') {
        if let Some(end) = trimmed[1..].find(quote) {
            let first = &trimmed[1..end + 1];
            let rest = trimmed[end + 2..].trim();
            return (first, rest);
        }
    }
    let mut it = trimmed.splitn(2, ' ');
    let first = it.next().unwrap_or("");
    let second = it.next().unwrap_or("");
    (first, second)
}

fn split_two_default<'a>(s: &'a str, default_second: &'a str) -> (&'a str, &'a str) {
    let trimmed = s.trim();
    // Support quoted first argument with either quote type.
    if let Some(quote) = trimmed.chars().next().filter(|c| *c == '"' || *c == '\'') {
        if let Some(end) = trimmed[1..].find(quote) {
            let first = &trimmed[1..end + 1];
            let rest = trimmed[end + 2..].trim();
            if rest.is_empty() {
                return (first, default_second);
            }
            return (first, rest);
        }
    }
    let mut it = trimmed.splitn(2, ' ');
    let first = it.next().unwrap_or("");
    let second = it.next().unwrap_or(default_second);
    (first, second)
}

const DEFAULT_READ_FILE_LINES: usize = 300;
const MAX_READ_FILE_LINES: usize = 2000;
const MEDIUM_FILE_FULL_READ_MAX_LINES: usize = 1200;

fn parse_read_file_args(args: &str) -> (&str, Option<(usize, usize)>) {
    let (path, rest) = split_two(args.trim());
    let mut it = rest.split_whitespace();
    let start = it.next().and_then(|v| v.parse::<usize>().ok());
    let count = it.next().and_then(|v| v.parse::<usize>().ok());
    match (start, count) {
        (Some(s), Some(c)) => (path, Some((s, c.clamp(1, MAX_READ_FILE_LINES)))),
        _ => (path, None),
    }
}

pub fn read_file(path: &str) -> ToolResult {
    // For plain `read_file <path>` calls, auto-expand medium files to full
    // content to reduce follow-up paging churn.
    read_file_range_with_policy(path, 1, DEFAULT_READ_FILE_LINES, true)
}

pub fn read_file_range(path: &str, start_line: usize, max_lines: usize) -> ToolResult {
    // For explicit ranged reads, always honor requested pagination.
    read_file_range_with_policy(path, start_line, max_lines, false)
}

fn read_file_range_with_policy(
    path: &str,
    start_line: usize,
    max_lines: usize,
    allow_medium_file_auto_expand: bool,
) -> ToolResult {
    if path.is_empty() {
        return ToolResult::err("path is empty");
    }

    let text = match fs::read_to_string(path) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e.to_string()),
    };

    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return ToolResult::ok(format!("[read_file:{} lines 0-0 of 0]\n", path));
    }

    let start_idx = if start_line > 0 { start_line - 1 } else { 0 };
    if start_idx >= lines.len() {
        return ToolResult::ok(format!(
            "[read_file:{} lines {}-{} of {}]\n",
            path,
            lines.len(),
            lines.len(),
            lines.len()
        ));
    }

    // Only auto-return full content for non-ranged reads.
    let safe_count = if allow_medium_file_auto_expand
        && lines.len() <= MEDIUM_FILE_FULL_READ_MAX_LINES
        && start_idx == 0
    {
        lines.len()
    } else {
        max_lines.clamp(1, MAX_READ_FILE_LINES)
    };

    let end_idx = (start_idx + safe_count).min(lines.len());
    let body = lines[start_idx..end_idx].join("\n");

    let mut out = format!(
        "[read_file:{} lines {}-{} of {}]\n{}",
        path,
        start_idx + 1,
        end_idx,
        lines.len(),
        body
    );

    if end_idx < lines.len() {
        out.push_str(&format!(
            "\n\n[truncated: next call should use start_line={} to continue reading; batch multiple read_file calls in one response when possible]",
            end_idx + 1
        ));
    }

    ToolResult::ok(out)
}

pub fn write_file(path: &str, content: &str) -> ToolResult {
    let p = Path::new(path);
    if let Some(parent) = p.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return ToolResult::err(e.to_string());
        }
    }
    let (previous, read_error) = match fs::read_to_string(path) {
        Ok(text) => (Some(text), None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(e) => (None, Some(e.to_string())),
    };
    match fs::write(path, content) {
        Ok(_) => {
            let mut output = format!("Wrote {} chars to {}", content.len(), path);
            output.push_str("\n\n[unified diff]\n");
            if let Some(error) = read_error {
                output.push_str(&format!(
                    "[diff unavailable: could not read previous file: {}]\n",
                    error
                ));
            } else {
                output.push_str(&generate_file_diff(previous.as_deref(), content));
            }
            if let Ok(preview) = render_file_preview(path, 120, 5000) {
                output.push_str("\n\n[preview]\n");
                output.push_str(&preview);
            }
            ToolResult::ok(output)
        }
        Err(e) => ToolResult::err(e.to_string()),
    }
}

fn generate_file_diff(previous: Option<&str>, updated: &str) -> String {
    const CONTEXT_LINES: usize = 2;
    const MAX_DIFF_CHARS: usize = 12_000;

    let old_lines: Vec<&str> = previous.unwrap_or_default().lines().collect();
    let new_lines: Vec<&str> = updated.lines().collect();
    let mut prefix = 0;
    while prefix < old_lines.len().min(new_lines.len()) && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0;
    while suffix < old_lines.len().saturating_sub(prefix)
        && suffix < new_lines.len().saturating_sub(prefix)
        && old_lines[old_lines.len() - suffix - 1] == new_lines[new_lines.len() - suffix - 1]
    {
        suffix += 1;
    }

    if previous.is_some() && prefix == old_lines.len() && prefix == new_lines.len() {
        return "  (no textual changes)\n".to_string();
    }

    let context_start = prefix.saturating_sub(CONTEXT_LINES);
    let old_changed_end = old_lines.len().saturating_sub(suffix);
    let new_changed_end = new_lines.len().saturating_sub(suffix);
    let old_hunk_end = (old_changed_end + CONTEXT_LINES).min(old_lines.len());
    let new_hunk_end = (new_changed_end + CONTEXT_LINES).min(new_lines.len());
    let old_hunk_count = old_hunk_end.saturating_sub(context_start);
    let new_hunk_count = new_hunk_end.saturating_sub(context_start);

    let mut diff = if previous.is_none() {
        format!("@@ -0,0 +1,{} @@\n", new_lines.len())
    } else {
        let old_start = if old_hunk_count == 0 {
            context_start
        } else {
            context_start + 1
        };
        let new_start = if new_hunk_count == 0 {
            context_start
        } else {
            context_start + 1
        };
        format!(
            "@@ -{},{} +{},{} @@\n",
            old_start, old_hunk_count, new_start, new_hunk_count
        )
    };
    for line in &old_lines[context_start..prefix] {
        diff.push_str(&format!("  {}\n", line));
    }
    for line in &old_lines[prefix..old_changed_end] {
        diff.push_str(&format!("- {}\n", line));
        if diff.len() >= MAX_DIFF_CHARS {
            diff.push_str("... (diff truncated)\n");
            return diff;
        }
    }
    for line in &new_lines[prefix..new_changed_end] {
        diff.push_str(&format!("+ {}\n", line));
        if diff.len() >= MAX_DIFF_CHARS {
            diff.push_str("... (diff truncated)\n");
            return diff;
        }
    }
    for line in &old_lines[old_changed_end..old_hunk_end] {
        diff.push_str(&format!("  {}\n", line));
    }
    diff
}

/// Generate a unified diff showing the change with context lines.
fn generate_unified_diff(file_content: &str, old_text: &str, new_text: &str) -> String {
    // Find the position of old_text in the file
    if let Some(start_byte) = file_content.find(old_text) {
        // Calculate line numbers
        let lines_before = file_content[..start_byte].lines().count();
        let line_start = lines_before + 1; // 1-based line number

        // Count lines in old and new text
        let old_lines_count = old_text.lines().count();
        let new_lines_count = new_text.lines().count();

        // Get context lines before and after the change
        let context_lines = 2; // Show 2 lines before and after

        // Build the diff header
        let mut diff = format!(
            "@@ -{},{} +{},{} @@\n",
            line_start, old_lines_count, line_start, new_lines_count
        );

        // Add context before
        let lines: Vec<&str> = file_content.lines().collect();
        let context_start = if line_start > context_lines {
            line_start - context_lines - 1
        } else {
            0
        };
        for i in context_start..(line_start - 1).min(lines.len()) {
            diff.push_str(&format!("  {}\n", lines[i]));
        }

        // Add removed lines (old text)
        for line in old_text.lines() {
            diff.push_str(&format!("- {}\n", line));
        }

        // Add added lines (new text)
        for line in new_text.lines() {
            diff.push_str(&format!("+ {}\n", line));
        }

        // Add context after
        let after_start = line_start - 1 + old_lines_count;
        let after_end = (after_start + context_lines).min(lines.len());
        for i in after_start..after_end {
            diff.push_str(&format!("  {}\n", lines[i]));
        }

        diff
    } else {
        // Fallback to simple diff if old text not found (should not happen)
        let mut diff = String::from("--- old\n+++ new\n");
        for line in old_text.lines() {
            diff.push_str(&format!("- {}\n", line));
        }
        for line in new_text.lines() {
            diff.push_str(&format!("+ {}\n", line));
        }
        diff
    }
}

pub fn edit_file(path: &str, old: &str, new: &str) -> ToolResult {
    let text = match fs::read_to_string(path) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e.to_string()),
    };
    if old.is_empty() {
        return ToolResult::err("old text is empty — read the file first to get exact text");
    }
    if old == new {
        return ToolResult::err("old text and new text are identical — no edit was made");
    }

    let file_prefers_crlf = prefers_crlf(&text);

    // Pass 1: exact match. Pass 2: same text with line endings converted to
    // the file's dominant style. Only the matched region is rewritten, so
    // untouched lines keep their original endings (mixed files stay mixed).
    let mut candidates = vec![old.to_string()];
    let old_in_file_style = with_line_endings(old, file_prefers_crlf);
    if old_in_file_style != old {
        candidates.push(old_in_file_style);
    }

    let mut matched: Option<String> = None;
    for candidate in &candidates {
        let count = text.matches(candidate.as_str()).count();
        if count == 1 {
            matched = Some(candidate.clone());
            break;
        }
        if count > 1 {
            let lines = match_line_numbers(&text, candidate);
            return ToolResult::err(format!(
                "old text found {} times (at lines {}) — provide more surrounding context to make it unique",
                count,
                lines
                    .iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }

    let Some(old_for_diff) = matched else {
        let mut msg = "old text not found in file — make sure it matches exactly (including whitespace/newlines)".to_string();
        if let Some(hint) = not_found_hint(&text, old) {
            msg.push_str("\n");
            msg.push_str(&hint);
        }
        return ToolResult::err(msg);
    };

    // New text follows the line-ending style of the region it replaces.
    let region_is_crlf = if old_for_diff.contains('\n') {
        old_for_diff.contains("\r\n")
    } else {
        file_prefers_crlf
    };
    let new_for_diff = with_line_endings(new, region_is_crlf);
    let updated = text.replacen(&old_for_diff, &new_for_diff, 1);

    match fs::write(path, &updated) {
        Ok(_) => {
            let mut output = format!("Edited {}", path);
            // Show unified diff with context
            output.push_str("\n\n[unified diff]\n");
            output.push_str(&generate_unified_diff(&text, &old_for_diff, &new_for_diff));
            if let Ok(preview) = render_file_preview(path, 60, 3000) {
                output.push_str("\n[preview]\n");
                output.push_str(&preview);
            }
            ToolResult::ok(output)
        }
        Err(e) => ToolResult::err(e.to_string()),
    }
}

/// True when CRLF line endings outnumber bare LF endings.
fn prefers_crlf(text: &str) -> bool {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count();
    crlf > 0 && crlf * 2 >= lf
}

fn with_line_endings(s: &str, crlf: bool) -> String {
    let lf = s.replace("\r\n", "\n");
    if crlf {
        lf.replace('\n', "\r\n")
    } else {
        lf
    }
}

/// 1-based line numbers where each occurrence of `needle` starts.
fn match_line_numbers(text: &str, needle: &str) -> Vec<usize> {
    text.match_indices(needle)
        .map(|(offset, _)| text[..offset].matches('\n').count() + 1)
        .collect()
}

/// Explain the most likely reason an edit's old text did not match, e.g.
/// a line that exists with different indentation or trailing whitespace.
fn not_found_hint(text: &str, old: &str) -> Option<String> {
    let first = old.lines().map(str::trim).find(|l| !l.is_empty())?;
    let hits: Vec<usize> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| l.trim() == first)
        .map(|(i, _)| i + 1)
        .take(5)
        .collect();
    if hits.is_empty() {
        return None;
    }
    let lines = hits.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ");
    Some(format!(
        "hint: the line `{}` exists at line(s) {} but surrounding text, indentation, or trailing whitespace differs — re-read that range and copy it exactly",
        clip_for_hint(first, 80),
        lines
    ))
}

fn clip_for_hint(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(max).collect::<String>())
    }
}

fn render_file_preview(path: &str, max_lines: usize, max_chars: usize) -> Result<String, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    if text.is_empty() {
        return Ok("(empty file)\n".to_string());
    }

    let mut out = String::new();
    for (idx, line) in text.lines().take(max_lines).enumerate() {
        out.push_str(&format!("{:>4} | {}\n", idx + 1, line));
        if out.len() >= max_chars {
            out.push_str("... (truncated)\n");
            return Ok(out);
        }
    }

    if text.lines().count() > max_lines {
        out.push_str("... (truncated)\n");
    }
    Ok(out)
}

pub fn glob_search(pattern: &str) -> ToolResult {
    let explicit = glob_literal_segments(pattern);
    let mut lines = Vec::new();
    let mut visited = 0usize;
    let mut hit_visit_cap = false;
    if let Ok(entries) = glob(pattern) {
        for e in entries.flatten() {
            visited += 1;
            if visited > GLOB_MAX_ENTRIES_VISITED {
                hit_visit_cap = true;
                break;
            }
            // Skip generated/vendored trees and ASI's own state so they do
            // not crowd real project files out of the result cap.
            if glob_entry_is_pruned(&e, &explicit) {
                continue;
            }
            if lines.len() >= 300 {
                break;
            }
            lines.push(e.display().to_string());
        }
    }
    if hit_visit_cap {
        lines.push(format!(
            "[glob truncated after visiting {} entries; use a narrower pattern]",
            GLOB_MAX_ENTRIES_VISITED
        ));
    }
    if lines.is_empty() {
        ToolResult::ok("No matches")
    } else {
        ToolResult::ok(lines.join("\n"))
    }
}

/// Maximum number of matching lines collected per grep invocation.
const GREP_MAX_MATCHES: usize = 300;
/// Maximum number of files visited per grep invocation. Stops a runaway
/// walk when the model passes a base_path that is far too broad (e.g. "/"
/// or a drive root).
const GREP_MAX_FILES_VISITED: usize = 5_000;
/// Maximum file size (in bytes) the grep tool will read. Larger files are
/// skipped to keep memory and latency bounded.
const GREP_MAX_FILE_BYTES: u64 = 1_048_576;
/// Directory names that almost never contain user-meaningful matches and
/// commonly hide tens of thousands of generated files. Skipping them is
/// the difference between "instant" and "scans all of D:\" for a regex.
const GREP_PRUNE_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    ".venv",
    "venv",
    "env",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".idea",
    ".vscode",
    ".next",
    ".nuxt",
    ".cache",
    "coverage",
    ".asi",
    ".asi-rust-temp",
    ".codex",
    ".claude",
    "bench_reports",
];

/// Shared prune rule for grep_search and glob_search. `sessions` is only
/// pruned when it is ASI Code's session store (holds the checkpoint file),
/// so a user's own `sessions/` package stays searchable.
fn is_pruned_search_dir(path: &Path, name_lower: &str) -> bool {
    if name_lower == "sessions" {
        return path.join("_checkpoint_latest.json").is_file();
    }
    GREP_PRUNE_DIRS.iter().any(|p| *p == name_lower)
}

/// Upper bound on entries a glob may enumerate before giving up.
const GLOB_MAX_ENTRIES_VISITED: usize = 50_000;

/// Lowercased literal (wildcard-free) path segments of a glob pattern.
/// A pruned directory named explicitly in the pattern is searched anyway.
fn glob_literal_segments(pattern: &str) -> Vec<String> {
    pattern
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && !s.contains(['*', '?', '[', '{']))
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

fn glob_entry_is_pruned(path: &Path, explicit: &[String]) -> bool {
    path.ancestors().enumerate().any(|(i, dir)| {
        // The entry itself only counts when it is a directory.
        if i == 0 && !dir.is_dir() {
            return false;
        }
        let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
            return false;
        };
        let lower = name.to_ascii_lowercase();
        !explicit.contains(&lower) && is_pruned_search_dir(dir, &lower)
    })
}

pub fn grep_search(pattern: &str, base: &str) -> ToolResult {
    let regex = match Regex::new(pattern) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e.to_string()),
    };
    let base_path = Path::new(base);
    let mut out = Vec::new();
    let mut files_visited: usize = 0;
    if base_path.is_file() {
        search_file(base_path, &regex, &mut out, &mut files_visited);
    } else {
        walk(base_path, &regex, &mut out, &mut files_visited);
    }
    let truncated = files_visited >= GREP_MAX_FILES_VISITED && out.len() < GREP_MAX_MATCHES;
    if out.is_empty() {
        let msg = if truncated {
            format!(
                "No matches (search truncated after visiting {} files)",
                GREP_MAX_FILES_VISITED
            )
        } else {
            "No matches".to_string()
        };
        ToolResult::ok(msg)
    } else if truncated {
        let mut joined = out.join("\n");
        joined.push_str(&format!(
            "\n[grep_search: search truncated after visiting {} files]",
            GREP_MAX_FILES_VISITED
        ));
        ToolResult::ok(joined)
    } else {
        ToolResult::ok(out.join("\n"))
    }
}

fn looks_like_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|b| *b == 0)
}

fn search_file(path: &Path, regex: &Regex, out: &mut Vec<String>, files_visited: &mut usize) {
    if out.len() >= GREP_MAX_MATCHES || !path.is_file() {
        return;
    }
    *files_visited += 1;
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > GREP_MAX_FILE_BYTES {
            return;
        }
    }
    let bytes = match fs::read(path) {
        Ok(v) => v,
        Err(_) => return,
    };
    if looks_like_binary(&bytes) {
        return;
    }
    let text = match String::from_utf8(bytes) {
        Ok(v) => v,
        Err(_) => return,
    };
    for (i, line) in text.lines().enumerate() {
        if regex.is_match(line) {
            out.push(format!("{}:{}:{}", path.display(), i + 1, line));
            if out.len() >= GREP_MAX_MATCHES {
                return;
            }
        }
    }
}

fn walk(dir: &Path, regex: &Regex, out: &mut Vec<String>, files_visited: &mut usize) {
    if out.len() >= GREP_MAX_MATCHES || *files_visited >= GREP_MAX_FILES_VISITED {
        return;
    }
    let rd = match fs::read_dir(dir) {
        Ok(v) => v,
        Err(_) => return,
    };
    for e in rd.flatten() {
        if out.len() >= GREP_MAX_MATCHES || *files_visited >= GREP_MAX_FILES_VISITED {
            return;
        }
        let path = e.path();
        if path.is_dir() {
            let dir_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if is_pruned_search_dir(&path, &dir_name) {
                continue;
            }
            walk(&path, regex, out, files_visited);
            continue;
        }
        if !path.is_file() {
            continue;
        }
        // Matches would echo secret values to the model provider; ASI's own
        // audit log is bookkeeping, not project content.
        let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if file_name.eq_ignore_ascii_case(".asi_audit.jsonl") {
            continue;
        }
        if crate::security::is_secret_file_path(&path.to_string_lossy())
            && !crate::security::secret_files_allowed_by_env()
        {
            continue;
        }
        search_file(&path, regex, out, files_visited);
    }
}

/// Default browser-style User-Agent used by web_search backends. Some search
/// pages (Bing especially) serve a stripped or captcha-only layout to bare
/// HTTP clients with no UA, so we always send something realistic.
const WEB_SEARCH_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

pub fn web_search(query: &str) -> ToolResult {
    if query.is_empty() {
        return ToolResult::err("query is empty");
    }
    // Default backend is Bing because it is reachable from mainland China,
    // where DuckDuckGo is blocked. Override with ASI_SEARCH_BACKEND=duckduckgo
    // (or `ddg`) to restore the previous behavior.
    let backend = std::env::var("ASI_SEARCH_BACKEND")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "bing".to_string());
    match backend.as_str() {
        "bing" => web_search_bing(query),
        "ddg" | "duckduckgo" => web_search_ddg(query),
        other => ToolResult::err(format!(
            "unknown ASI_SEARCH_BACKEND {:?} (expected: bing | duckduckgo)",
            other
        )),
    }
}

/// Bing HTML scraper. Targets `cn.bing.com` because:
///   - it is reachable on Chinese networks where `duckduckgo.com` is blocked;
///   - it serves the same `<li class="b_algo">` result layout as bing.com.
/// To use the international layout instead, set `ASI_BING_HOST=bing.com`.
fn web_search_bing(query: &str) -> ToolResult {
    let host = std::env::var("ASI_BING_HOST")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "cn.bing.com".to_string());
    let encoded = simple_url_encode(query);
    let url = format!("https://{}/search?q={}", host, encoded);

    let client = match Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => return ToolResult::err(format!("http client build: {}", e)),
    };
    let body = match client
        .get(&url)
        .header("User-Agent", WEB_SEARCH_USER_AGENT)
        .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.6")
        .header("Accept", "text/html,application/xhtml+xml")
        .send()
    {
        Ok(resp) => match resp.text() {
            Ok(v) => v,
            Err(e) => return ToolResult::err(e.to_string()),
        },
        Err(e) => return ToolResult::err(e.to_string()),
    };

    // Bing wraps each organic result in `<li class="b_algo">`. Within each
    // result, the title link sits in `<h2><a href="URL">TITLE</a></h2>` and
    // the snippet is usually `<p class="b_lineclamp..."> ... </p>` (sometimes
    // nested inside `<div class="b_caption">`).
    let item_re = match Regex::new(r#"<li class="b_algo"[^>]*>([\s\S]*?)</li>"#) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e.to_string()),
    };
    let title_re = match Regex::new(
        r#"<h2[^>]*>\s*<a[^>]*href="([^"]+)"[^>]*>([\s\S]*?)</a>\s*</h2>"#,
    ) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e.to_string()),
    };
    let snippet_re = match Regex::new(
        r#"<p[^>]*class="[^"]*b_lineclamp[^"]*"[^>]*>([\s\S]*?)</p>"#,
    ) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e.to_string()),
    };
    let snippet_alt_re = match Regex::new(r#"<div class="b_caption"[^>]*>[\s\S]*?<p[^>]*>([\s\S]*?)</p>"#) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e.to_string()),
    };
    let tag_re = Regex::new(r"<[^>]+>").unwrap_or_else(|_| Regex::new("$").expect("regex"));

    let mut lines = Vec::new();
    for cap in item_re.captures_iter(&body).take(8) {
        let block = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let Some(title_cap) = title_re.captures(block) else {
            continue;
        };
        let href = title_cap.get(1).map(|m| m.as_str()).unwrap_or("").trim();
        if href.is_empty() {
            continue;
        }
        let title_html = title_cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let title = decode_html_entities_minimal(&tag_re.replace_all(title_html, "").to_string())
            .trim()
            .to_string();
        let snippet = snippet_re
            .captures(block)
            .or_else(|| snippet_alt_re.captures(block))
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
            .map(|s| {
                decode_html_entities_minimal(&tag_re.replace_all(&s, "").to_string())
                    .trim()
                    .to_string()
            })
            .unwrap_or_default();
        if snippet.is_empty() {
            lines.push(format!("- {}\n  {}", title, href));
        } else {
            lines.push(format!("- {}\n  {}\n  {}", title, snippet, href));
        }
    }

    if lines.is_empty() {
        // Either Bing returned a captcha/empty layout, or the regex needs to
        // be widened. Surface a hint so the agent can decide what to do.
        ToolResult::ok(format!(
            "No Bing search results parsed for {:?}. The response may be a captcha or a layout change. Try ASI_BING_HOST=bing.com or ASI_SEARCH_BACKEND=duckduckgo.",
            query
        ))
    } else {
        ToolResult::ok(lines.join("\n"))
    }
}

/// DuckDuckGo HTML scraper (legacy default; opt-in via ASI_SEARCH_BACKEND).
fn web_search_ddg(query: &str) -> ToolResult {
    let encoded = simple_url_encode(query);
    let url = format!("https://duckduckgo.com/html/?q={}", encoded);
    let client = match Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => return ToolResult::err(format!("http client build: {}", e)),
    };
    let body = match client
        .get(url)
        .header("User-Agent", WEB_SEARCH_USER_AGENT)
        .send()
    {
        Ok(resp) => match resp.text() {
            Ok(v) => v,
            Err(e) => return ToolResult::err(e.to_string()),
        },
        Err(e) => return ToolResult::err(e.to_string()),
    };

    let link_re =
        match Regex::new(r#"<a[^>]*class=\"result__a\"[^>]*href=\"([^\"]+)\"[^>]*>(.*?)</a>"#) {
            Ok(v) => v,
            Err(e) => return ToolResult::err(e.to_string()),
        };

    let tag_re = Regex::new(r"<[^>]+>").unwrap_or_else(|_| Regex::new("$").expect("regex"));

    let mut lines = Vec::new();
    for cap in link_re.captures_iter(&body).take(8) {
        let href = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let title_html = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let title = tag_re.replace_all(title_html, "").to_string();
        lines.push(format!("- {}\n  {}", title, href));
    }

    if lines.is_empty() {
        ToolResult::ok("No search results parsed")
    } else {
        ToolResult::ok(lines.join("\n"))
    }
}

/// Decode the small set of HTML entities that show up most often in search
/// result titles and snippets. Anything else is left as-is.
fn decode_html_entities_minimal(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

pub fn web_fetch(url: &str) -> ToolResult {
    if url.is_empty() {
        return ToolResult::err("url is empty");
    }
    let text = match Client::new().get(url).send() {
        Ok(resp) => match resp.text() {
            Ok(v) => v,
            Err(e) => return ToolResult::err(e.to_string()),
        },
        Err(e) => return ToolResult::err(e.to_string()),
    };

    let mut out = text;
    if out.len() > 12000 {
        out.truncate(12000);
    }
    ToolResult::ok(out)
}

fn simple_url_encode(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(ch),
            ' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", ch as u32)),
        }
    }
    out
}

fn parse_click_xy_args(args: &str) -> Option<(i32, i32)> {
    let trimmed = strip_surrounding_quotes(args.trim());
    let mut it = trimmed.split_whitespace();
    let x = it.next()?.parse::<i32>().ok()?;
    let y = it.next()?.parse::<i32>().ok()?;
    Some((x, y))
}

fn powershell_escape_single_quoted(input: &str) -> String {
    input.replace('\'', "''")
}

fn run_windows_gui_powershell(script: &str) -> ToolResult {
    if !cfg!(target_os = "windows") {
        return ToolResult::err("computer-control tools are currently supported on Windows only");
    }

    let mut cmd = Command::new("powershell");
    cmd.arg("-NoProfile")
        .arg("-Command")
        .arg(with_windows_utf8_preamble(script))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = match cmd.output() {
        Ok(v) => v,
        Err(e) => return ToolResult::err(format!("failed to run powershell: {}", e)),
    };

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let mut merged = String::new();
    if !stdout.is_empty() {
        merged.push_str(&stdout);
    }
    if !stderr.is_empty() {
        if !merged.is_empty() {
            merged.push('\n');
        }
        merged.push_str(&stderr);
    }
    if merged.is_empty() {
        merged = format!("exit={}", output.status.code().unwrap_or(-1));
    }

    ToolResult {
        ok: output.status.success(),
        output: merged,
    }
}

pub fn screenshot() -> ToolResult {
    let script = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

$bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
$bmp = New-Object System.Drawing.Bitmap $bounds.Width, $bounds.Height
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $bmp.Size)
$ms = New-Object System.IO.MemoryStream
$bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
$bytes = $ms.ToArray()
$b64 = [System.Convert]::ToBase64String($bytes)
$g.Dispose()
$bmp.Dispose()
$ms.Dispose()

$obj = [ordered]@{
  format = "png"
  width = $bounds.Width
  height = $bounds.Height
  left = $bounds.Left
  top = $bounds.Top
  image_base64 = $b64
}
$obj | ConvertTo-Json -Compress -Depth 4
"#;
    run_windows_gui_powershell(script)
}

pub fn find_window(title: &str) -> ToolResult {
    let esc_title = powershell_escape_single_quoted(title);
    let script = format!(
        r#"
$query = '{query}'
$procs = Get-Process | Where-Object {{ $_.MainWindowHandle -ne 0 -and $_.MainWindowTitle }}
if ($query) {{
  $procs = $procs | Where-Object {{ $_.MainWindowTitle -like "*$query*" }}
}}
$rows = $procs | Select-Object Id, ProcessName, MainWindowTitle, MainWindowHandle
$obj = [ordered]@{{
  query = $query
  count = @($rows).Count
  windows = @($rows | ForEach-Object {{
    [ordered]@{{
      pid = $_.Id
      process = $_.ProcessName
      title = $_.MainWindowTitle
      handle = $_.MainWindowHandle
    }}
  }})
}}
$obj | ConvertTo-Json -Compress -Depth 5
"#,
        query = esc_title
    );
    run_windows_gui_powershell(&script)
}

pub fn mouse_click(x: i32, y: i32) -> ToolResult {
    let script = format!(
        r#"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class WinMouse {{
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int X, int Y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, IntPtr dwExtraInfo);
}}
"@

[WinMouse]::SetCursorPos({x}, {y}) | Out-Null
[WinMouse]::mouse_event(0x0002, 0, 0, 0, [IntPtr]::Zero) # left down
[WinMouse]::mouse_event(0x0004, 0, 0, 0, [IntPtr]::Zero) # left up

[ordered]@{{ x = {x}; y = {y}; clicked = $true }} | ConvertTo-Json -Compress
"#,
        x = x,
        y = y
    );
    run_windows_gui_powershell(&script)
}

pub fn click_text(text: &str) -> ToolResult {
    if text.trim().is_empty() {
        return ToolResult::err("click_text requires a non-empty text label");
    }
    let esc = powershell_escape_single_quoted(text.trim());
    let script = format!(
        r#"
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

$label = '{label}'
$root = [System.Windows.Automation.AutomationElement]::RootElement
$cond = New-Object System.Windows.Automation.AndCondition(
  (New-Object System.Windows.Automation.PropertyCondition(
    [System.Windows.Automation.AutomationElement]::NameProperty, $label
  )),
  (New-Object System.Windows.Automation.PropertyCondition(
    [System.Windows.Automation.AutomationElement]::IsEnabledProperty, $true
  ))
)
$node = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
if ($null -eq $node) {{
  throw "No enabled UI element found with exact name: $label"
}}

$inv = $node.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
if ($null -eq $inv) {{
  throw "Element found but does not support InvokePattern: $label"
}}
[System.Windows.Automation.InvokePattern]$inv | ForEach-Object {{ $_.Invoke() }}

[ordered]@{{ text = $label; clicked = $true }} | ConvertTo-Json -Compress
"#,
        label = esc
    );
    run_windows_gui_powershell(&script)
}

/// Send synthetic keystrokes to a target window via `SendKeys::SendWait`.
///
/// `SendKeys` posts to the foreground window only — it does NOT take a
/// window handle. If we don't activate the target first, keys go to
/// whatever window currently has focus, which in agent-driven use is
/// almost always the terminal running asi-code, NOT the application the
/// user wanted to type into. This produces the silent-failure pattern
/// "type_text returns ok with length=N but Notepad stays empty."
///
/// Strategy: when `pid` or `title_substring` is provided, locate the
/// matching window handle via `Process.MainWindowHandle` lookup, call
/// `SetForegroundWindow` to activate it, briefly sleep so focus actually
/// transfers, then send keys. Always echo back which target was activated
/// in the JSON result so callers can verify.
///
/// If neither pid nor title is provided, behavior matches the legacy
/// "send to current foreground" form — caveat emptor, see warning above.
pub fn type_text_into(
    text: &str,
    pid: Option<usize>,
    title_substring: Option<&str>,
) -> ToolResult {
    if text.is_empty() {
        return ToolResult::err("type_text requires non-empty text");
    }
    let esc_text = powershell_escape_single_quoted(text);
    let esc_title = title_substring
        .map(powershell_escape_single_quoted)
        .unwrap_or_default();
    let pid_literal = pid
        .map(|p| p.to_string())
        .unwrap_or_else(|| "$null".to_string());

    let script = format!(
        r#"
Add-Type -AssemblyName System.Windows.Forms

# Win32: SetForegroundWindow + ShowWindow are needed to reliably yank
# focus to a background window before SendKeys posts to it.
if (-not ('Asi.NativeWin' -as [type])) {{
  Add-Type -Namespace Asi -Name NativeWin -MemberDefinition @"
[System.Runtime.InteropServices.DllImport(\"user32.dll\")]
public static extern bool SetForegroundWindow(System.IntPtr hWnd);
[System.Runtime.InteropServices.DllImport(\"user32.dll\")]
public static extern bool ShowWindow(System.IntPtr hWnd, int nCmdShow);
[System.Runtime.InteropServices.DllImport(\"user32.dll\")]
public static extern bool IsIconic(System.IntPtr hWnd);
"@
}}

$targetHandle = [System.IntPtr]::Zero
$targetPid = {pid_literal}
$targetTitleSubstr = '{title}'

if ($null -ne $targetPid) {{
  $proc = Get-Process -Id $targetPid -ErrorAction SilentlyContinue
  if ($proc -and $proc.MainWindowHandle -ne 0) {{
    $targetHandle = $proc.MainWindowHandle
  }}
}} elseif ($targetTitleSubstr -and $targetTitleSubstr.Length -gt 0) {{
  $match = Get-Process | Where-Object {{
    $_.MainWindowHandle -ne 0 -and $_.MainWindowTitle -and $_.MainWindowTitle.ToLower().Contains($targetTitleSubstr.ToLower())
  }} | Select-Object -First 1
  if ($match) {{
    $targetHandle = $match.MainWindowHandle
  }}
}}

$activated = $false
if ($targetHandle -ne [System.IntPtr]::Zero) {{
  if ([Asi.NativeWin]::IsIconic($targetHandle)) {{
    # Restore if the window is minimized (SW_RESTORE = 9).
    [void][Asi.NativeWin]::ShowWindow($targetHandle, 9)
  }}
  $activated = [Asi.NativeWin]::SetForegroundWindow($targetHandle)
  # Small settle delay so Windows can actually finish the focus swap
  # before keystrokes pasting begins.
  Start-Sleep -Milliseconds 150
}}

# Paste via clipboard rather than SendKeys character-by-character.
# Reasons:
#   * Windows 11 Notepad (and other WinAppSDK apps) drops some characters
#     from rapid SendKeys input, notably spaces — the silent bug we hit
#     ("AI is writing this" -> "AIiswritingthis").
#   * Special SendKeys chars (+ ^ % ~ ( ) {{ }}) need escaping; clipboard
#     paste sidesteps the entire escape regime.
#   * Non-ASCII (CJK, emoji) round-trips reliably through the clipboard.
# We preserve the user's existing clipboard contents and restore them
# after the paste so the tool is non-destructive to the user's clipboard.
$text = '{text}'
$prevClip = $null
try {{ $prevClip = Get-Clipboard -Raw -ErrorAction SilentlyContinue }} catch {{ $prevClip = $null }}

Set-Clipboard -Value $text
Start-Sleep -Milliseconds 30
[System.Windows.Forms.SendKeys]::SendWait('^v')
Start-Sleep -Milliseconds 80

if ($null -ne $prevClip) {{
  try {{ Set-Clipboard -Value $prevClip }} catch {{ }}
}}

$obj = [ordered]@{{
  typed = $true
  length = $text.Length
  target_window_activated = $activated
  target_handle = ($targetHandle.ToString())
  method = 'clipboard_paste'
}}
$obj | ConvertTo-Json -Compress
"#,
        text = esc_text,
        title = esc_title,
        pid_literal = pid_literal,
    );
    run_windows_gui_powershell(&script)
}

pub fn read_screen_text() -> ToolResult {
    let script = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

$bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
$tmpPng = [System.IO.Path]::Combine([System.IO.Path]::GetTempPath(), ("asi_ocr_" + [System.Guid]::NewGuid().ToString("N") + ".png"))

$bmp = New-Object System.Drawing.Bitmap $bounds.Width, $bounds.Height
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $bmp.Size)
$bmp.Save($tmpPng, [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose()
$bmp.Dispose()

$tesseract = Get-Command tesseract -ErrorAction SilentlyContinue
if ($null -eq $tesseract) {
  Remove-Item -LiteralPath $tmpPng -Force -ErrorAction SilentlyContinue
  throw "tesseract not found in PATH; install Tesseract OCR to enable read_screen_text"
}

$ocr = & tesseract $tmpPng stdout 2>$null
$text = ($ocr | Out-String).Trim()

Remove-Item -LiteralPath $tmpPng -Force -ErrorAction SilentlyContinue

$obj = [ordered]@{
  text = $text
  length = $text.Length
}
$obj | ConvertTo-Json -Compress -Depth 4
"#;
    run_windows_gui_powershell(script)
}

fn parse_bridge_request(args: &str) -> Result<BridgeRequest, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Err("bridge call requires JSON args".to_string());
    }

    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        let parsed: BridgeRequest =
            serde_json::from_str(trimmed).map_err(|e| format!("invalid bridge JSON args: {}", e))?;
        return Ok(parsed);
    }

    // Bare-string form: treat as a script payload (legacy behavior).
    let script = strip_surrounding_quotes(trimmed).to_string();
    Ok(BridgeRequest {
        script,
        ..BridgeRequest::default()
    })
}

fn parse_video_capture_request(args: &str) -> Result<VideoCaptureRequest, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Ok(VideoCaptureRequest::default());
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid video_capture JSON args: {}", e))
    } else {
        let dir = strip_surrounding_quotes(trimmed).to_string();
        Ok(VideoCaptureRequest {
            out_dir: dir,
            ..VideoCaptureRequest::default()
        })
    }
}

fn parse_video_keyframes_request(args: &str) -> Result<VideoKeyframesRequest, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Err("video_keyframes requires args with `dir`".to_string());
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid video_keyframes JSON args: {}", e))
    } else {
        let mut out = VideoKeyframesRequest::default();
        let mut parts = trimmed.split_whitespace();
        out.dir = strip_surrounding_quotes(parts.next().unwrap_or("")).to_string();
        if let Some(raw) = parts.next() {
            out.max_frames = raw.parse::<usize>().ok();
        }
        Ok(out)
    }
}

fn parse_unity_scene_probe_request(args: &str) -> Result<UnitySceneProbeRequest, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Err("unity_scene_probe requires args with `project`".to_string());
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid unity_scene_probe JSON args: {}", e))
    } else {
        Ok(UnitySceneProbeRequest {
            project: strip_surrounding_quotes(trimmed).to_string(),
            ..UnitySceneProbeRequest::default()
        })
    }
}

/// Validate that a request carries a non-empty script for engines that
/// can only operate in batch mode (UE5, Blender). Each engine wraps this
/// check at its dispatch site because the validation was previously
/// inside parse_bridge_request — moving it lets Unity accept action-
/// based requests that legitimately have no script (open/save).
fn require_script(req: &BridgeRequest, engine: &str) -> Result<String, String> {
    let script = req.script.trim();
    if script.is_empty() {
        return Err(format!("{} requires non-empty `script`", engine));
    }
    Ok(script.to_string())
}

fn bridge_timeout_secs() -> u64 {
    std::env::var("ASI_BRIDGE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|v| v.clamp(1, BRIDGE_TIMEOUT_SECS_MAX))
        .unwrap_or(BRIDGE_TIMEOUT_SECS_DEFAULT)
}

fn now_nonce() -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("{}_{}", std::process::id(), ts)
}

fn unique_capture_dir() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("asi_capture_{}", now_nonce()));
    p
}

fn serde_from_file_or_inline_json(args: &str, key: &str) -> Result<serde_json::Value, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Err(format!("{} requires JSON args", key));
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return serde_json::from_str(trimmed).map_err(|e| format!("invalid JSON args: {}", e));
    }
    let inline = strip_surrounding_quotes(trimmed);
    let path = Path::new(inline);
    let content = fs::read_to_string(path)
        .map_err(|e| format!("failed to read JSON file '{}': {}", path.display(), e))?;
    serde_json::from_str(&content).map_err(|e| {
        format!(
            "invalid JSON in file '{}': {}",
            path.display(),
            e
        )
    })
}

fn json_value_number_or_string_to_f64(v: &serde_json::Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(n);
    }
    v.as_str()?.parse::<f64>().ok()
}

fn json_pointer_escape(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

fn unique_bridge_file(engine: &str, ext: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let pid = std::process::id();
    p.push(format!("asi_{}_{}_{}.{}", engine, pid, ts, ext));
    p
}

fn finalize_bridge_result(tool_name: &str, ok: bool, output: String) -> ToolResult {
    let payload = serde_json::json!({
        "tool": tool_name,
        "ok": ok,
        "output": output
    });
    ToolResult {
        ok,
        output: payload.to_string(),
    }
}

fn run_bridge_command(
    tool_name: &str,
    mut cmd: Command,
    timeout_secs: u64,
) -> ToolResult {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return finalize_bridge_result(tool_name, false, format!("failed to spawn bridge process: {}", e)),
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel::<(bool, String)>();

    let out_tx = tx.clone();
    let out_handle = thread::spawn(move || {
        if let Some(out) = stdout {
            let reader = BufReader::new(out);
            for line in reader.lines().map_while(Result::ok) {
                let _ = out_tx.send((true, line));
            }
        }
    });

    let err_tx = tx.clone();
    let err_handle = thread::spawn(move || {
        if let Some(err) = stderr {
            let reader = BufReader::new(err);
            for line in reader.lines().map_while(Result::ok) {
                let _ = err_tx.send((false, line));
            }
        }
    });
    drop(tx);

    let start = Instant::now();
    let timeout = Duration::from_secs(timeout_secs.clamp(1, BRIDGE_TIMEOUT_SECS_MAX));
    let mut status_code = -1;
    let mut timed_out = false;
    let mut out_lines: Vec<String> = Vec::new();
    let mut err_lines: Vec<String> = Vec::new();

    loop {
        while let Ok((is_stdout, line)) = rx.try_recv() {
            if is_stdout {
                out_lines.push(line);
            } else {
                err_lines.push(line);
            }
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                status_code = status.code().unwrap_or(-1);
                break;
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                thread::sleep(Duration::from_millis(80));
            }
            Err(e) => {
                return finalize_bridge_result(
                    tool_name,
                    false,
                    format!("bridge process wait error: {}", e),
                )
            }
        }
    }

    let _ = out_handle.join();
    let _ = err_handle.join();
    while let Ok((is_stdout, line)) = rx.try_recv() {
        if is_stdout {
            out_lines.push(line);
        } else {
            err_lines.push(line);
        }
    }

    let mut merged = String::new();
    if !out_lines.is_empty() {
        merged.push_str(&out_lines.join("\n"));
    }
    if !err_lines.is_empty() {
        if !merged.is_empty() {
            merged.push('\n');
        }
        merged.push_str(&err_lines.join("\n"));
    }
    if timed_out {
        if !merged.is_empty() {
            merged.push('\n');
        }
        merged.push_str(&format!(
            "bridge process timed out after {}s",
            timeout.as_secs()
        ));
    }
    if merged.is_empty() {
        merged = format!("exit={}", status_code);
    }

    finalize_bridge_result(tool_name, status_code == 0 && !timed_out, merged)
}

pub fn ue5_bridge(args: &str) -> ToolResult {
    let req = match parse_bridge_request(args) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e),
    };
    let script = match require_script(&req, "ue5_bridge") {
        Ok(s) => s,
        Err(e) => return ToolResult::err(e),
    };
    let script_file = unique_bridge_file("ue5", "py");
    if let Err(e) = fs::write(&script_file, script) {
        return finalize_bridge_result(
            "ue5_bridge",
            false,
            format!("failed to write temporary UE5 script file: {}", e),
        );
    }

    let editor = std::env::var("ASI_UE5_EDITOR")
        .or_else(|_| std::env::var("UE5_EDITOR"))
        .unwrap_or_else(|_| "UnrealEditor-Cmd.exe".to_string());
    let mut cmd = Command::new(editor);
    if !req.project.trim().is_empty() {
        cmd.arg(req.project.trim());
    }
    cmd.arg("-Unattended")
        .arg("-NoSplash")
        .arg("-NoSound")
        .arg("-NullRHI")
        .arg(format!(
            "-ExecutePythonScript={}",
            script_file.to_string_lossy()
        ));

    let res = run_bridge_command("ue5_bridge", cmd, bridge_timeout_secs());
    let _ = fs::remove_file(&script_file);
    res
}

pub fn ue5_scene_probe(args: &str) -> ToolResult {
    let parsed = match serde_from_file_or_inline_json(args, "ue5_scene_probe") {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e),
    };
    let project = parsed
        .get("project")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let max_objects = parsed
        .get("max_objects")
        .and_then(serde_json::Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(500)
        .clamp(1, 5000);

    let mut script = String::new();
    script.push_str(
        r#"
import json
import unreal

max_objects = "#,
    );
    script.push_str(&max_objects.to_string());
    script.push_str(
        r#"

actors = unreal.EditorLevelLibrary.get_all_level_actors()
objects = []
for actor in actors[:max_objects]:
    cls = ""
    try:
        cls = actor.get_class().get_name()
    except Exception:
        cls = ""

    location = actor.get_actor_location()
    rotation = actor.get_actor_rotation()
    scale = actor.get_actor_scale3d()
    origin, box_extent = actor.get_actor_bounds(False)

    static_mesh = None
    materials = []
    has_static_mesh = False
    try:
        smcs = actor.get_components_by_class(unreal.StaticMeshComponent)
    except Exception:
        smcs = []
    if smcs:
        comp = smcs[0]
        has_static_mesh = True
        try:
            mesh_obj = comp.static_mesh
            if mesh_obj:
                static_mesh = mesh_obj.get_name()
        except Exception:
            static_mesh = None
        try:
            count = int(comp.get_num_materials())
            for idx in range(count):
                mat = comp.get_material(idx)
                materials.append(mat.get_name() if mat else None)
        except Exception:
            materials = []

    objects.append({
        "name": actor.get_actor_label(),
        "class": cls,
        "location": [round(float(location.x), 6), round(float(location.y), 6), round(float(location.z), 6)],
        "rotation": [round(float(rotation.roll), 6), round(float(rotation.pitch), 6), round(float(rotation.yaw), 6)],
        "scale": [round(float(scale.x), 6), round(float(scale.y), 6), round(float(scale.z), 6)],
        "bounds_origin": [round(float(origin.x), 6), round(float(origin.y), 6), round(float(origin.z), 6)],
        "bounds_extent": [round(float(box_extent.x), 6), round(float(box_extent.y), 6), round(float(box_extent.z), 6)],
        "folder": str(actor.get_folder_path()),
        "has_static_mesh": bool(has_static_mesh),
        "static_mesh": static_mesh,
        "materials": materials,
    })

world = unreal.EditorLevelLibrary.get_editor_world()
level_name = None
if world is not None:
    try:
        level_name = world.get_name()
    except Exception:
        level_name = None

result = {
    "probe_version": 1,
    "engine": "ue5",
    "level": level_name,
    "counts": {
        "objects": len(objects),
        "actors_total": len(actors),
        "actors_sampled": len(objects),
        "truncated": len(actors) > len(objects),
    },
    "objects": objects,
}
print(json.dumps(result, ensure_ascii=False))
"#,
    );

    let req = serde_json::json!({
        "script": script,
        "project": project,
    });
    ue5_bridge(&req.to_string())
}

pub fn blender_bridge(args: &str) -> ToolResult {
    let req = match parse_bridge_request(args) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e),
    };
    let script = match require_script(&req, "blender_bridge") {
        Ok(s) => s,
        Err(e) => return ToolResult::err(e),
    };
    let script_file = unique_bridge_file("blender", "py");
    if let Err(e) = fs::write(&script_file, script) {
        return finalize_bridge_result(
            "blender_bridge",
            false,
            format!("failed to write temporary Blender script file: {}", e),
        );
    }

    let blender_bin = std::env::var("ASI_BLENDER_BIN")
        .or_else(|_| std::env::var("BLENDER_BIN"))
        .unwrap_or_else(|_| "blender".to_string());
    let mut cmd = Command::new(blender_bin);
    cmd.arg("--background")
        .arg("--python")
        .arg(script_file.to_string_lossy().to_string());

    let res = run_bridge_command("blender_bridge", cmd, bridge_timeout_secs());
    let _ = fs::remove_file(&script_file);
    res
}

pub fn blender_scene_probe(args: &str) -> ToolResult {
    let req = match parse_bridge_request(args) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e),
    };
    let mut script = String::new();
    script.push_str(
        r#"
import bpy
import json
import math
import os

def _vec3(v):
    return [round(float(v[0]), 6), round(float(v[1]), 6), round(float(v[2]), 6)]

def _quat(q):
    return [round(float(q.w), 6), round(float(q.x), 6), round(float(q.y), 6), round(float(q.z), 6)]

def _bounds_world(obj):
    try:
        pts = [obj.matrix_world @ bpy.types.Vector(corner) for corner in obj.bound_box]
    except Exception:
        try:
            pts = [obj.matrix_world @ bpy.mathutils.Vector(corner) for corner in obj.bound_box]
        except Exception:
            return None
    xs = [p.x for p in pts]
    ys = [p.y for p in pts]
    zs = [p.z for p in pts]
    return {
        "min": [round(float(min(xs)), 6), round(float(min(ys)), 6), round(float(min(zs)), 6)],
        "max": [round(float(max(xs)), 6), round(float(max(ys)), 6), round(float(max(zs)), 6)],
    }

scene = bpy.context.scene
objects = []
for obj in scene.objects:
    mats = []
    if hasattr(obj.data, "materials") and obj.data and obj.data.materials:
        mats = [m.name for m in obj.data.materials if m]
    action_name = None
    if obj.animation_data and obj.animation_data.action:
        action_name = obj.animation_data.action.name
    objects.append({
        "name": obj.name,
        "type": obj.type,
        "parent": obj.parent.name if obj.parent else None,
        "visible": bool(obj.visible_get()),
        "location": _vec3(obj.location),
        "rotation_mode": obj.rotation_mode,
        "rotation_euler": _vec3(obj.rotation_euler) if obj.rotation_mode != "QUATERNION" else None,
        "rotation_quaternion": _quat(obj.rotation_quaternion) if obj.rotation_mode == "QUATERNION" else None,
        "scale": _vec3(obj.scale),
        "dimensions": _vec3(obj.dimensions),
        "bounds_world": _bounds_world(obj),
        "vertex_count": int(len(obj.data.vertices)) if obj.type == "MESH" and obj.data else None,
        "face_count": int(len(obj.data.polygons)) if obj.type == "MESH" and obj.data else None,
        "material_slots": mats,
        "action": action_name,
    })

cameras = []
for obj in scene.objects:
    if obj.type == "CAMERA" and obj.data:
        cam = obj.data
        cameras.append({
            "name": obj.name,
            "lens_mm": round(float(cam.lens), 6),
            "clip_start": round(float(cam.clip_start), 6),
            "clip_end": round(float(cam.clip_end), 6),
            "sensor_width": round(float(cam.sensor_width), 6),
            "sensor_height": round(float(cam.sensor_height), 6),
            "location": _vec3(obj.location),
            "rotation_euler": _vec3(obj.rotation_euler),
        })

lights = []
for obj in scene.objects:
    if obj.type == "LIGHT" and obj.data:
        light = obj.data
        lights.append({
            "name": obj.name,
            "light_type": light.type,
            "energy": round(float(light.energy), 6),
            "color": [round(float(light.color[0]), 6), round(float(light.color[1]), 6), round(float(light.color[2]), 6)],
            "location": _vec3(obj.location),
        })

animations = []
for action in bpy.data.actions:
    start, end = action.frame_range
    animations.append({
        "name": action.name,
        "frame_start": round(float(start), 3),
        "frame_end": round(float(end), 3),
        "fcurve_count": int(len(action.fcurves)),
    })

world_name = scene.world.name if scene.world else None
result = {
    "probe_version": 1,
    "engine": "blender",
    "scene": scene.name,
    "blend_file": bpy.data.filepath,
    "frame_current": int(scene.frame_current),
    "frame_start": int(scene.frame_start),
    "frame_end": int(scene.frame_end),
    "fps": float(scene.render.fps) / float(scene.render.fps_base),
    "unit_system": scene.unit_settings.system,
    "unit_scale": float(scene.unit_settings.scale_length),
    "world": world_name,
    "counts": {
        "objects": len(objects),
        "meshes": len([o for o in objects if o["type"] == "MESH"]),
        "cameras": len(cameras),
        "lights": len(lights),
        "actions": len(animations),
    },
    "active_camera": scene.camera.name if scene.camera else None,
    "objects": objects,
    "cameras": cameras,
    "lights": lights,
    "animations": animations,
}
print(json.dumps(result, ensure_ascii=False))
"#,
    );
    if !req.script.trim().is_empty() {
        script.push_str("\n# user_append\n");
        script.push_str(req.script.trim());
        script.push('\n');
    }
    let args_json = serde_json::json!({
        "script": script,
        "project": req.project,
    })
    .to_string();
    blender_bridge(&args_json)
}

pub fn unity_scene_probe(args: &str) -> ToolResult {
    let req = match parse_unity_scene_probe_request(args) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e),
    };
    let project = req.project.trim();
    if project.is_empty() {
        return ToolResult::err("unity_scene_probe requires non-empty `project`");
    }
    let max_objects = req.max_objects.unwrap_or(1000).clamp(1, 10000);
    let include_inactive = req.include_inactive.unwrap_or(true);
    let include_inactive_literal = if include_inactive { "true" } else { "false" };
    let csharp = format!(
        r#"
var scene = UnityEngine.SceneManagement.SceneManager.GetActiveScene();

string F(double value) {{
    return value.ToString("0.######", System.Globalization.CultureInfo.InvariantCulture);
}}
string B(bool value) {{
    return value ? "true" : "false";
}}
string E(string value) {{
    if (value == null) {{
        return "";
    }}
    return value.Replace("\\", "\\\\").Replace("\"", "\\\"");
}}

var sb = new System.Text.StringBuilder();
sb.Append("{{");
sb.Append("\"probe_version\":1,");
sb.Append("\"engine\":\"unity\",");
sb.Append("\"scene\":\"").Append(E(scene.name)).Append("\",");
sb.Append("\"scene_path\":\"").Append(E(scene.path)).Append("\",");

var roots = scene.GetRootGameObjects();
var queue = new System.Collections.Generic.Queue<UnityEngine.Transform>();
foreach (var root in roots) {{
    if (root != null) {{
        queue.Enqueue(root.transform);
    }}
}}

var objectCount = 0;
var firstObject = true;
sb.Append("\"objects\":[");

while (queue.Count > 0 && objectCount < {max_objects}) {{
    var t = queue.Dequeue();
    if (t == null) {{
        continue;
    }}
    var go = t.gameObject;

    for (int i = 0; i < t.childCount; i++) {{
        queue.Enqueue(t.GetChild(i));
    }}

    if (!{include_inactive_literal} && !go.activeInHierarchy) {{
        continue;
    }}

    var pos = t.position;
    var rot = t.rotation.eulerAngles;
    var scl = t.lossyScale;
    var comps = go.GetComponents<UnityEngine.Component>();

    if (!firstObject) {{
        sb.Append(",");
    }}
    firstObject = false;

    sb.Append("{{");
    sb.Append("\"name\":\"").Append(E(go.name)).Append("\",");
    sb.Append("\"active_self\":").Append(B(go.activeSelf)).Append(",");
    sb.Append("\"active_in_hierarchy\":").Append(B(go.activeInHierarchy)).Append(",");
    sb.Append("\"layer\":").Append(go.layer).Append(",");
    sb.Append("\"tag\":\"").Append(E(go.tag)).Append("\",");
    sb.Append("\"child_count\":").Append(t.childCount).Append(",");
    sb.Append("\"position\":[").Append(F(pos.x)).Append(",").Append(F(pos.y)).Append(",").Append(F(pos.z)).Append("],");
    sb.Append("\"rotation\":[").Append(F(rot.x)).Append(",").Append(F(rot.y)).Append(",").Append(F(rot.z)).Append("],");
    sb.Append("\"scale\":[").Append(F(scl.x)).Append(",").Append(F(scl.y)).Append(",").Append(F(scl.z)).Append("],");
    sb.Append("\"components\":[");
    for (int ci = 0; ci < comps.Length; ci++) {{
        if (ci > 0) {{
            sb.Append(",");
        }}
        var c = comps[ci];
        var cname = c == null ? "Missing" : c.GetType().Name;
        sb.Append("\"").Append(E(cname)).Append("\"");
    }}
    sb.Append("]");
    sb.Append("}}");

    objectCount += 1;
}}

sb.Append("],");
sb.Append("\"counts\":{{");
sb.Append("\"roots\":").Append(roots.Length).Append(",");
sb.Append("\"objects\":").Append(objectCount).Append(",");
sb.Append("\"truncated\":").Append(B(queue.Count > 0));
sb.Append("}}");
sb.Append("}}");

UnityEngine.Debug.Log(sb.ToString());
"#,
        max_objects = max_objects,
        include_inactive_literal = include_inactive_literal
    );

    let payload = serde_json::json!({
        "project": project,
        "action": "csharp",
        "csharp": csharp,
    });
    unity_bridge(&payload.to_string())
}

fn diff_values(
    before: &serde_json::Value,
    after: &serde_json::Value,
    path: &str,
    modified: &mut Vec<serde_json::Value>,
    tolerance: f64,
) {
    match (before, after) {
        (serde_json::Value::Object(bo), serde_json::Value::Object(ao)) => {
            for (k, bv) in bo {
                if let Some(av) = ao.get(k) {
                    let next = format!("{}/{}", path, json_pointer_escape(k));
                    diff_values(bv, av, &next, modified, tolerance);
                }
            }
        }
        (serde_json::Value::Array(ba), serde_json::Value::Array(aa)) => {
            let common = ba.len().min(aa.len());
            for idx in 0..common {
                let next = format!("{}/{}", path, idx);
                diff_values(&ba[idx], &aa[idx], &next, modified, tolerance);
            }
        }
        _ => {
            let mut changed = before != after;
            if changed {
                if let (Some(bn), Some(an)) = (
                    json_value_number_or_string_to_f64(before),
                    json_value_number_or_string_to_f64(after),
                ) {
                    changed = (bn - an).abs() > tolerance;
                }
            }
            if changed {
                modified.push(serde_json::json!({
                    "path": path,
                    "before": before,
                    "after": after,
                }));
            }
        }
    }
}

pub fn probe_diff(args: &str) -> ToolResult {
    let parsed = match serde_from_file_or_inline_json(args, "probe_diff") {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e),
    };
    let before = parsed.get("before");
    let after = parsed.get("after");
    let (Some(before_obj), Some(after_obj)) = (before, after) else {
        return ToolResult::err("probe_diff requires JSON with `before` and `after` objects");
    };
    let before_objects = before_obj
        .get("objects")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let after_objects = after_obj
        .get("objects")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();

    let tolerance = parsed
        .get("numeric_tolerance")
        .and_then(json_value_number_or_string_to_f64)
        .unwrap_or(0.0001)
        .abs();

    let mut before_map = std::collections::BTreeMap::<String, serde_json::Value>::new();
    let mut after_map = std::collections::BTreeMap::<String, serde_json::Value>::new();
    for item in before_objects {
        if let Some(name) = item.get("name").and_then(serde_json::Value::as_str) {
            before_map.insert(name.to_string(), item);
        }
    }
    for item in after_objects {
        if let Some(name) = item.get("name").and_then(serde_json::Value::as_str) {
            after_map.insert(name.to_string(), item);
        }
    }

    let mut added: Vec<serde_json::Value> = Vec::new();
    let mut removed: Vec<serde_json::Value> = Vec::new();
    let mut modified_objects: Vec<serde_json::Value> = Vec::new();

    for (name, after_item) in &after_map {
        if !before_map.contains_key(name) {
            added.push(serde_json::json!({
                "name": name,
                "object": after_item,
            }));
        }
    }
    for (name, before_item) in &before_map {
        if !after_map.contains_key(name) {
            removed.push(serde_json::json!({
                "name": name,
                "object": before_item,
            }));
        }
    }
    for (name, before_item) in &before_map {
        let Some(after_item) = after_map.get(name) else {
            continue;
        };
        let mut fields = Vec::<serde_json::Value>::new();
        diff_values(before_item, after_item, "", &mut fields, tolerance);
        if !fields.is_empty() {
            modified_objects.push(serde_json::json!({
                "name": name,
                "fields_changed": fields,
            }));
        }
    }

    let summary = serde_json::json!({
        "probe_version": 1,
        "ok": true,
        "numeric_tolerance": tolerance,
        "counts": {
            "before_objects": before_map.len(),
            "after_objects": after_map.len(),
            "added": added.len(),
            "removed": removed.len(),
            "modified": modified_objects.len(),
        },
        "added": added,
        "removed": removed,
        "modified": modified_objects,
    });
    ToolResult::ok(summary.to_string())
}

pub fn video_capture(args: &str) -> ToolResult {
    if !cfg!(target_os = "windows") {
        return ToolResult::err("video_capture is currently supported on Windows only");
    }

    let req = match parse_video_capture_request(args) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e),
    };

    let duration = req
        .duration_sec
        .unwrap_or(VIDEO_CAPTURE_DEFAULT_DURATION_SECS)
        .clamp(1, VIDEO_CAPTURE_MAX_DURATION_SECS);
    let fps = req
        .fps
        .unwrap_or(VIDEO_CAPTURE_DEFAULT_FPS)
        .clamp(1, VIDEO_CAPTURE_MAX_FPS);
    let frame_count = (duration * fps).clamp(1, 1200);
    let interval_ms = (1000u64 / fps).max(1);

    let out_dir = if req.out_dir.trim().is_empty() {
        unique_capture_dir()
    } else {
        PathBuf::from(req.out_dir.trim())
    };
    if let Err(e) = fs::create_dir_all(&out_dir) {
        return ToolResult::err(format!(
            "failed to create output directory '{}': {}",
            out_dir.display(),
            e
        ));
    }

    let target = req.target.trim().to_ascii_lowercase();
    let target_value = if target.is_empty() {
        "window".to_string()
    } else {
        target
    };
    let window_title = req.window_title.trim();
    let window_pid = req.window_pid.unwrap_or(0);
    let out_dir_ps = powershell_escape_single_quoted(&out_dir.to_string_lossy());
    let title_ps = powershell_escape_single_quoted(window_title);

    let script = format!(
        r#"
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class AsiWinRect {{
  [StructLayout(LayoutKind.Sequential)]
  public struct RECT {{ public int Left; public int Top; public int Right; public int Bottom; }}
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
}}
"@

$durationSec = {duration}
$fps = {fps}
$frameCount = {frame_count}
$intervalMs = {interval_ms}
$target = '{target}'
$windowTitle = '{title}'
$windowPid = [int64]{pid}
$outDir = '{out_dir}'

if (-not (Test-Path -LiteralPath $outDir)) {{
  New-Item -ItemType Directory -Path $outDir | Out-Null
}}

function Get-AsiTargetRect([string]$target, [string]$windowTitle, [int64]$windowPid) {{
  if ($target -eq 'fullscreen') {{
    $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
    return [ordered]@{{ left=$b.Left; top=$b.Top; width=$b.Width; height=$b.Height; mode='fullscreen'; title=$null; pid=$null }}
  }}
  $procs = Get-Process | Where-Object {{ $_.MainWindowHandle -ne 0 -and $_.MainWindowTitle }}
  if ($windowPid -gt 0) {{
    $procs = $procs | Where-Object {{ $_.Id -eq $windowPid }}
  }}
  if ($windowTitle) {{
    $procs = $procs | Where-Object {{ $_.MainWindowTitle -like "*$windowTitle*" }}
  }}
  $targetProc = $procs | Select-Object -First 1
  if ($null -eq $targetProc) {{
    return $null
  }}
  $rect = New-Object AsiWinRect+RECT
  $ok = [AsiWinRect]::GetWindowRect($targetProc.MainWindowHandle, [ref]$rect)
  if (-not $ok) {{
    return $null
  }}
  $w = [Math]::Max(1, $rect.Right - $rect.Left)
  $h = [Math]::Max(1, $rect.Bottom - $rect.Top)
  return [ordered]@{{ left=$rect.Left; top=$rect.Top; width=$w; height=$h; mode='window'; title=$targetProc.MainWindowTitle; pid=$targetProc.Id }}
}}

$firstRect = Get-AsiTargetRect -target $target -windowTitle $windowTitle -windowPid $windowPid
if ($null -eq $firstRect) {{
  throw "video_capture could not resolve capture target; set target=fullscreen or provide a valid window_pid/window_title"
}}

$frames = New-Object System.Collections.Generic.List[object]
for ($i = 0; $i -lt $frameCount; $i++) {{
  $rect = Get-AsiTargetRect -target $target -windowTitle $windowTitle -windowPid $windowPid
  if ($null -eq $rect) {{
    $rect = $firstRect
  }}
  $bmp = New-Object System.Drawing.Bitmap $rect.width, $rect.height
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($rect.left, $rect.top, 0, 0, $bmp.Size)
$name = ('frame_{{0:D4}}.png' -f ($i + 1))
  $path = [System.IO.Path]::Combine($outDir, $name)
  $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
  $g.Dispose()
  $bmp.Dispose()
  $item = [ordered]@{{
    index = $i + 1
    timestamp_ms = [int]($i * $intervalMs)
    path = $path
    width = $rect.width
    height = $rect.height
  }}
  [void]$frames.Add($item)
  Start-Sleep -Milliseconds $intervalMs
}}

$obj = [ordered]@{{
  capture_version = 1
  target = $firstRect.mode
  window_title = $firstRect.title
  window_pid = $firstRect.pid
  out_dir = $outDir
  duration_sec = $durationSec
  fps = $fps
  frame_count = $frames.Count
  frames = @($frames)
}}
$obj | ConvertTo-Json -Compress -Depth 7
"#,
        duration = duration,
        fps = fps,
        frame_count = frame_count,
        interval_ms = interval_ms,
        target = target_value,
        title = title_ps,
        pid = window_pid,
        out_dir = out_dir_ps
    );

    run_windows_gui_powershell(&script)
}

pub fn video_keyframes(args: &str) -> ToolResult {
    let req = match parse_video_keyframes_request(args) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e),
    };
    let dir = req.dir.trim();
    if dir.is_empty() {
        return ToolResult::err("video_keyframes requires non-empty `dir`");
    }
    if !cfg!(target_os = "windows") {
        return ToolResult::err("video_keyframes is currently supported on Windows only");
    }
    let max_frames = req
        .max_frames
        .unwrap_or(VIDEO_KEYFRAMES_DEFAULT_MAX)
        .clamp(1, VIDEO_KEYFRAMES_MAX);
    let dir_ps = powershell_escape_single_quoted(dir);

    let script = format!(
        r#"
Add-Type -AssemblyName System.Drawing

$dir = '{dir}'
$maxFrames = {max_frames}
if (-not (Test-Path -LiteralPath $dir)) {{
  throw "video_keyframes directory not found: $dir"
}}

$files = Get-ChildItem -LiteralPath $dir -Filter '*.png' | Sort-Object Name
if ($files.Count -eq 0) {{
  throw "video_keyframes found no PNG frames in: $dir"
}}

function Get-AsiFrameMetric([string]$path) {{
  $bmp = [System.Drawing.Bitmap]::FromFile($path)
  try {{
    $w = $bmp.Width
    $h = $bmp.Height
    $stepX = [Math]::Max(1, [int]($w / 32))
    $stepY = [Math]::Max(1, [int]($h / 32))
    $sum = 0.0
    $count = 0
    for ($y = 0; $y -lt $h; $y += $stepY) {{
      for ($x = 0; $x -lt $w; $x += $stepX) {{
        $c = $bmp.GetPixel($x, $y)
        $l = (0.2126 * $c.R) + (0.7152 * $c.G) + (0.0722 * $c.B)
        $sum += $l
        $count += 1
      }}
    }}
    if ($count -le 0) {{
      return 0.0
    }}
    return [double]($sum / $count)
  }} finally {{
    $bmp.Dispose()
  }}
}}

$rows = New-Object System.Collections.Generic.List[object]
$prevMetric = $null
$idx = 0
foreach ($f in $files) {{
  $idx += 1
  $metric = Get-AsiFrameMetric $f.FullName
  $delta = 0.0
  if ($null -ne $prevMetric) {{
    $delta = [Math]::Abs([double]$metric - [double]$prevMetric)
  }}
  $prevMetric = $metric
  [void]$rows.Add([ordered]@{{
    index = $idx
    name = $f.Name
    path = $f.FullName
    brightness_metric = [Math]::Round($metric, 6)
    delta_from_prev = [Math]::Round($delta, 6)
  }})
}}

$selected = New-Object System.Collections.Generic.List[object]
$seen = @{{}}

function Add-AsiSelected($row) {{
  if ($null -eq $row) {{ return }}
  if ($seen.ContainsKey($row.path)) {{ return }}
  $seen[$row.path] = $true
  [void]$selected.Add($row)
}}

Add-AsiSelected($rows[0])
if ($rows.Count -gt 1) {{
  Add-AsiSelected($rows[$rows.Count - 1])
}}

$topChanged = $rows | Sort-Object delta_from_prev -Descending
foreach ($r in $topChanged) {{
  if ($selected.Count -ge $maxFrames) {{ break }}
  Add-AsiSelected($r)
}}

if ($selected.Count -lt $maxFrames) {{
  $step = [Math]::Max(1, [int][Math]::Floor($rows.Count / [Math]::Max(1, $maxFrames)))
  for ($i = 0; $i -lt $rows.Count -and $selected.Count -lt $maxFrames; $i += $step) {{
    Add-AsiSelected($rows[$i])
  }}
}}

$selected = $selected | Sort-Object index | Select-Object -First $maxFrames
$obj = [ordered]@{{
  keyframes_version = 1
  dir = $dir
  total_frames = $rows.Count
  selected_frames = @($selected)
  selected_count = @($selected).Count
}}
$obj | ConvertTo-Json -Compress -Depth 8
"#,
        dir = dir_ps,
        max_frames = max_frames
    );
    run_windows_gui_powershell(&script)
}

pub fn unity_bridge(args: &str) -> ToolResult {
    let req = match parse_bridge_request(args) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e),
    };
    let project = req.project.trim();
    if project.is_empty() {
        return finalize_bridge_result(
            "unity_bridge",
            false,
            "unity_bridge requires `project` in args JSON".to_string(),
        );
    }
    let action = req.action.trim().to_ascii_lowercase();
    match action.as_str() {
        "" | "python" => unity_bridge_python(&req, project),
        "open" => unity_bridge_open(project),
        "csharp" | "c#" | "execute_csharp" => unity_bridge_csharp(&req, project),
        "create_terrain" => unity_bridge_create_terrain(&req, project),
        "save" => unity_bridge_save(project),
        other => finalize_bridge_result(
            "unity_bridge",
            false,
            format!(
                "unknown unity_bridge action: {} (expected: python | open | csharp | create_terrain | save)",
                other
            ),
        ),
    }
}

fn unity_bin() -> String {
    std::env::var("ASI_UNITY_EDITOR")
        .or_else(|_| std::env::var("UNITY_EDITOR"))
        .unwrap_or_else(|_| "Unity".to_string())
}

fn unity_bridge_python(req: &BridgeRequest, project: &str) -> ToolResult {
    let script = match require_script(req, "unity_bridge action=python") {
        Ok(s) => s,
        Err(e) => return ToolResult::err(e),
    };
    let script_file = unique_bridge_file("unity", "py");
    if let Err(e) = fs::write(&script_file, script) {
        return finalize_bridge_result(
            "unity_bridge",
            false,
            format!("failed to write temporary Unity Python script file: {}", e),
        );
    }

    let mut cmd = Command::new(unity_bin());
    cmd.arg("-batchmode")
        .arg("-nographics")
        .arg("-quit")
        .arg("-projectPath")
        .arg(project)
        .arg("-executeMethod")
        .arg("PythonRunner.RunFile")
        .arg("-pythonFile")
        .arg(script_file.to_string_lossy().to_string());

    let res = run_bridge_command("unity_bridge", cmd, bridge_timeout_secs());
    let _ = fs::remove_file(&script_file);
    res
}

/// `action: "open"` — spawn the Unity Editor for `project` and return
/// immediately without waiting. If Unity is already running (and Unity
/// Hub is active), Hub will focus the existing instance instead of
/// launching a duplicate. Useful as a "just bring the editor up" call
/// before other tools poke at the project.
fn unity_bridge_open(project: &str) -> ToolResult {
    let mut cmd = Command::new(unity_bin());
    cmd.arg("-projectPath").arg(project);
    // Detach: don't pipe stdio, don't wait.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(child) => finalize_bridge_result(
            "unity_bridge",
            true,
            format!(
                "launched Unity for project '{}' (pid={}); editor will appear shortly",
                project,
                child.id()
            ),
        ),
        Err(e) => finalize_bridge_result(
            "unity_bridge",
            false,
            format!("failed to launch Unity (set ASI_UNITY_EDITOR to override binary path): {}", e),
        ),
    }
}

/// `action: "csharp"` — execute a snippet of C# inside the **already-
/// running** Unity Editor. Approach: write a tiny Editor script to
/// `<project>/Assets/Editor/AsiOneshot_<NONCE>.cs` that uses
/// `[InitializeOnLoadMethod]` so Unity auto-compiles and invokes it
/// after the next domain reload. The script writes "OK\n<msg>" or
/// "ERR\n<exception>" to a unique result file, which this function
/// polls until present or timeout.
///
/// This is the only way to drive the live editor without an extra IPC
/// daemon: Unity's own asset pipeline is the IPC channel.
fn unity_bridge_csharp(req: &BridgeRequest, project: &str) -> ToolResult {
    let user_code = if !req.csharp.trim().is_empty() {
        req.csharp.trim().to_string()
    } else if !req.script.trim().is_empty() {
        req.script.trim().to_string()
    } else {
        return ToolResult::err(
            "unity_bridge action=csharp requires `csharp` or `script` with C# source".to_string(),
        );
    };
    run_unity_csharp_oneshot(project, &user_code)
}

/// `action: "create_terrain"` — convenience wrapper that generates the
/// C# to spawn a Terrain GameObject in the active scene and dispatches
/// to `unity_bridge_csharp`. Defaults to 500x50x500 with heightmap
/// resolution 513, all configurable via the request.
fn unity_bridge_create_terrain(req: &BridgeRequest, project: &str) -> ToolResult {
    let size = req.size.clone().unwrap_or_else(|| vec![500.0, 50.0, 500.0]);
    let (sx, sy, sz) = match size.as_slice() {
        [x, y, z] => (*x, *y, *z),
        _ => return ToolResult::err(
            "unity_bridge action=create_terrain requires `size` as [x,y,z] (or omit for default)"
                .to_string(),
        ),
    };
    let resolution = req.heightmap_resolution.unwrap_or(513).clamp(33, 4097);
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("AsiTerrain");
    let cs_escaped_name = name.replace('\\', "\\\\").replace('"', "\\\"");
    let csharp = format!(
        r#"
var go = new GameObject("{name}");
var td = new TerrainData();
td.heightmapResolution = {res};
td.size = new Vector3({sx}f, {sy}f, {sz}f);
var terrain = go.AddComponent<Terrain>();
terrain.terrainData = td;
var collider = go.AddComponent<TerrainCollider>();
collider.terrainData = td;
UnityEditor.Selection.activeGameObject = go;
UnityEditor.SceneManagement.EditorSceneManager.MarkSceneDirty(
    UnityEngine.SceneManagement.SceneManager.GetActiveScene());
UnityEngine.Debug.Log("AsiTerrain created: name={name} size=({sx},{sy},{sz}) res={res}");
"#,
        name = cs_escaped_name,
        res = resolution,
        sx = sx,
        sy = sy,
        sz = sz,
    );
    run_unity_csharp_oneshot(project, &csharp)
}

/// `action: "save"` — saves the active scene + AssetDatabase. Useful
/// after a chain of create_terrain / csharp calls so the changes are
/// durable on disk.
fn unity_bridge_save(project: &str) -> ToolResult {
    let csharp = r#"
UnityEditor.SceneManagement.EditorSceneManager.SaveOpenScenes();
UnityEditor.AssetDatabase.SaveAssets();
UnityEditor.AssetDatabase.Refresh();
UnityEngine.Debug.Log("Asi save: open scenes saved + asset db refreshed");
"#;
    run_unity_csharp_oneshot(project, csharp)
}

/// Build the `Assets/Editor/AsiOneshot_<NONCE>.cs` script that wraps
/// `user_code` in an `[InitializeOnLoadMethod]` hook, drop it into the
/// project so Unity's running compiler picks it up, and poll for the
/// result marker file the generated script writes.
///
/// The generated script self-cleans via `EditorApplication.delayCall`
/// after writing the result file so the project doesn't accumulate
/// AsiOneshot_*.cs entries across calls.
fn run_unity_csharp_oneshot(project: &str, user_code: &str) -> ToolResult {
    let editor_dir = Path::new(project).join("Assets").join("Editor");
    if let Err(e) = fs::create_dir_all(&editor_dir) {
        return finalize_bridge_result(
            "unity_bridge",
            false,
            format!(
                "failed to ensure Assets/Editor exists under '{}': {}",
                project, e
            ),
        );
    }

    // Unique class name AND unique result file per call. Use process id +
    // millis since epoch; same scheme as unique_bridge_file but inlined
    // because we need the bare nonce string for the C# class name.
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let pid = std::process::id();
    let nonce = format!("{}_{}", pid, ts);
    let class_name = format!("AsiOneshot_{}", nonce);
    let script_path = editor_dir.join(format!("{}.cs", class_name));
    let result_path = std::env::temp_dir().join(format!("asi_unity_csharp_{}.txt", nonce));

    // Build the C# file. Escape user-code-unsafe sequences? The user
    // code is C# source verbatim — we inject it inside a `try` block.
    // The result_path is encoded as a verbatim string literal (@"...")
    // with embedded double-quotes doubled per C# rules.
    let result_path_lit = result_path
        .to_string_lossy()
        .replace('"', "\"\"");
    let script_path_for_delete = format!("Assets/Editor/{}.cs", class_name);
    let cs = format!(
        r#"// Auto-generated by ASI Code unity_bridge. Safe to delete.
using UnityEditor;
using UnityEngine;
using System.IO;

[InitializeOnLoad]
public static class {class_name} {{
    static {class_name}() {{
        var resultPath = @"{result_lit}";
        try {{
            {user_code}
            File.WriteAllText(resultPath, "OK\n");
        }} catch (System.Exception e) {{
            File.WriteAllText(resultPath, "ERR\n" + e.ToString());
        }}
        EditorApplication.delayCall += () => {{
            try {{ AssetDatabase.DeleteAsset("{asset_path}"); }} catch {{ }}
        }};
    }}
}}
"#,
        class_name = class_name,
        result_lit = result_path_lit,
        user_code = user_code,
        asset_path = script_path_for_delete,
    );

    if let Err(e) = fs::write(&script_path, cs) {
        return finalize_bridge_result(
            "unity_bridge",
            false,
            format!(
                "failed to write oneshot C# script '{}': {}",
                script_path.display(),
                e
            ),
        );
    }

    // Poll. The Editor needs time to notice the new file, queue
    // compilation, finish the domain reload, and let our static
    // constructor run. Default budget 60s; override with
    // ASI_BRIDGE_TIMEOUT_SECS.
    let timeout = Duration::from_secs(bridge_timeout_secs());
    let started = Instant::now();
    let poll_interval = Duration::from_millis(500);
    let body = loop {
        if result_path.exists() {
            match fs::read_to_string(&result_path) {
                Ok(text) => break Some(text),
                Err(e) => break Some(format!("ERR\nfailed to read result file: {}", e)),
            }
        }
        if started.elapsed() >= timeout {
            break None;
        }
        thread::sleep(poll_interval);
    };

    // Cleanup result file (script file is cleaned by the Editor via
    // delayCall; if Unity isn't running we attempt a best-effort
    // delete here too so we don't leak compile-errors into the project).
    let _ = fs::remove_file(&result_path);

    match body {
        Some(text) => {
            let ok = text.starts_with("OK");
            finalize_bridge_result("unity_bridge", ok, text.trim().to_string())
        }
        None => {
            // Timed out. We intentionally leave the dropped .cs in
            // place: if Unity wasn't running yet, opening it later will
            // still trigger compilation, run our [InitializeOnLoad]
            // hook, and the hook's own EditorApplication.delayCall
            // self-deletes the file. Removing the .cs here would
            // discard that recovery path. Trade-off: a stale script
            // sits at <project>/Assets/Editor/AsiOneshot_<NONCE>.cs
            // until Unity opens the project. That's a known artifact
            // and is documented in the timeout message below.
            finalize_bridge_result(
                "unity_bridge",
                false,
                format!(
                    "C# oneshot timed out after {}s; verify the Unity Editor is open on '{}' (run unity_bridge action=open first) and that compilation isn't blocked by errors in Assets/. The script was dropped at '{}' and will run on next Editor load.",
                    timeout.as_secs(),
                    project,
                    script_path.display(),
                ),
            )
        }
    }
}

pub fn bash(command: &str) -> ToolResult {
    let timeout_secs = std::env::var("ASI_BASH_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|v| v.clamp(1, 3600))
        .unwrap_or(900);
    let stream_output = std::env::var("ASI_BASH_STREAM_OUTPUT")
        .ok()
        .map(|v| {
            let s = v.trim().to_ascii_lowercase();
            matches!(s.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or_else(|| std::io::stderr().is_terminal());
    let max_capture_lines = std::env::var("ASI_BASH_CAPTURE_MAX_LINES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map(|v| v.clamp(100, 50000))
        .unwrap_or(4000);
    let mut streamed_lines = 0usize;
    let mut stream_truncation_notified = false;

    let shell_command = if cfg!(target_os = "windows") {
        normalize_windows_shell_command(command)
    } else {
        command.to_string()
    };
    let exec_shell_command = if cfg!(target_os = "windows") {
        with_windows_utf8_preamble(&shell_command)
    } else {
        shell_command.clone()
    };

    let backend = crate::sandbox::exec::ExecBackend::from_env();
    let mut cmd = match &backend {
        crate::sandbox::exec::ExecBackend::Docker(docker) => {
            // Inside the container the shell is POSIX sh, so use the raw
            // command rather than the PowerShell-normalized form.
            crate::sandbox::exec::docker_command(
                docker,
                &crate::sandbox::exec::current_workspace(),
                command,
            )
        }
        crate::sandbox::exec::ExecBackend::Local if cfg!(target_os = "windows") => {
            let mut c = Command::new("powershell");
            c.arg("-NoProfile").arg("-Command").arg(&exec_shell_command);
            c
        }
        crate::sandbox::exec::ExecBackend::Local => {
            let mut c = Command::new("sh");
            c.arg("-lc").arg(&exec_shell_command);
            c
        }
    };

    if cfg!(target_os = "windows") && backend == crate::sandbox::exec::ExecBackend::Local {
        if let Some(cache_dir) = ensure_windows_npm_cache_dir() {
            cmd.env("npm_config_cache", cache_dir);
        }
    }

    let spawn_res = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match spawn_res {
        Ok(c) => c,
        Err(e) => return ToolResult::err(e.to_string()),
    };
    // Contain the whole process tree so a timeout (or the tool returning)
    // can never leave orphaned descendants running.
    let tree_guard = match crate::sandbox::exec::ProcessTreeGuard::attach(
        &child,
        crate::sandbox::exec::ProcessLimits::from_env(),
    ) {
        Ok(g) => Some(g),
        Err(e) => {
            eprintln!("WARN sandbox: process-tree containment unavailable: {}", e);
            None
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel::<String>();

    let out_tx = tx.clone();
    let out_handle = thread::spawn(move || {
        if let Some(out) = stdout {
            let reader = BufReader::new(out);
            for line in reader.lines().map_while(Result::ok) {
                let _ = out_tx.send(line);
            }
        }
    });

    let err_tx = tx.clone();
    let err_handle = thread::spawn(move || {
        if let Some(err) = stderr {
            let reader = BufReader::new(err);
            for line in reader.lines().map_while(Result::ok) {
                let _ = err_tx.send(line);
            }
        }
    });

    drop(tx);

    let start = Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let mut next_heartbeat = Duration::from_secs(10);
    let mut status_code = -1;
    let mut timed_out = false;
    let mut lines = Vec::new();
    let mut truncated_lines = 0usize;

    loop {
        while let Ok(line) = rx.try_recv() {
            if stream_output {
                if should_stream_bash_line(&mut streamed_lines) {
                    eprintln!("BASH | {}", line);
                } else if !stream_truncation_notified {
                    eprintln!(
                        "INFO bash output streaming paused after {} lines; the tool result contains captured output (subject to its existing limit).",
                        BASH_STREAM_MAX_LINES
                    );
                    stream_truncation_notified = true;
                }
            }
            if lines.len() < max_capture_lines {
                lines.push(line);
            } else {
                truncated_lines += 1;
            }
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                status_code = status.code().unwrap_or(-1);
                break;
            }
            Ok(None) => {
                let elapsed = start.elapsed();
                if stream_output && elapsed >= next_heartbeat {
                    eprintln!(
                        "INFO bash still running ({}s elapsed): {}",
                        elapsed.as_secs(),
                        shell_command
                    );
                    next_heartbeat += Duration::from_secs(10);
                }
                if elapsed >= timeout {
                    timed_out = true;
                    if let Some(g) = &tree_guard {
                        g.terminate();
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                thread::sleep(Duration::from_millis(120));
            }
            Err(e) => return ToolResult::err(e.to_string()),
        }
    }

    // Closing the job kills any descendants that outlived the shell; they
    // would otherwise hold the output pipes open and block the readers.
    // ASI_SANDBOX_KEEP_BACKGROUND=1 keeps intentional background servers
    // alive by leaking the job handle instead of closing it.
    if crate::sandbox::exec::keep_background_processes() {
        std::mem::forget(tree_guard);
    } else {
        drop(tree_guard);
    }
    let _ = out_handle.join();
    let _ = err_handle.join();

    while let Ok(line) = rx.try_recv() {
        if stream_output {
            if should_stream_bash_line(&mut streamed_lines) {
                eprintln!("BASH | {}", line);
            } else if !stream_truncation_notified {
                eprintln!(
                    "INFO bash output streaming paused after {} lines; the tool result contains captured output (subject to its existing limit).",
                    BASH_STREAM_MAX_LINES
                );
                stream_truncation_notified = true;
            }
        }
        if lines.len() < max_capture_lines {
            lines.push(line);
        } else {
            truncated_lines += 1;
        }
    }
    let mut text = lines.join("\n");
    if truncated_lines > 0 {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!(
            "[bash-output-truncated] dropped {} line(s); set ASI_BASH_CAPTURE_MAX_LINES to keep more output.",
            truncated_lines
        ));
    }

    if timed_out {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!(
            "[bash-timeout] command exceeded {}s; set ASI_BASH_TIMEOUT_SECS=1800 to allow longer runs.",
            timeout_secs
        ));
        return ToolResult {
            ok: false,
            output: text,
        };
    }

    if cfg!(target_os = "windows") && status_code != 0 {
        let auto_fix_guarded = std::env::var_os(YARN_AUTOFIX_GUARD_ENV).is_some();
        if !auto_fix_guarded
            && auto_install_yarn_enabled()
            && should_auto_recover_yarn(&shell_command, &text)
        {
            std::env::set_var(YARN_AUTOFIX_GUARD_ENV, "1");
            let global_install_result = bash("npm.cmd install -g yarn");
            let mut install_ok = global_install_result.ok;
            let mut merged = String::new();
            append_block(&mut merged, "[auto-fix] original command output", &text);
            append_block(
                &mut merged,
                "[auto-fix] running: npm.cmd install -g yarn",
                &global_install_result.output,
            );

            if !install_ok && windows_permission_error(&global_install_result.output) {
                let local_install_result = bash("npm.cmd install --save-dev yarn");
                append_block(
                    &mut merged,
                    "[auto-fix] fallback: npm.cmd install --save-dev yarn",
                    &local_install_result.output,
                );
                install_ok = local_install_result.ok;
            }

            let retry_result = if install_ok {
                Some(bash(&shell_command))
            } else {
                None
            };
            std::env::remove_var(YARN_AUTOFIX_GUARD_ENV);

            if let Some(retry) = retry_result {
                append_block(
                    &mut merged,
                    "[auto-fix] retrying original command",
                    &retry.output,
                );
                if !retry.ok {
                    if let Some(hint) = windows_shell_error_hint(&retry.output) {
                        append_block(&mut merged, "[auto-fix] hint", hint);
                    }
                }
                return ToolResult {
                    ok: retry.ok,
                    output: merged,
                };
            }

            if let Some(hint) = windows_shell_error_hint(&text) {
                append_block(&mut merged, "[auto-fix] hint", hint);
            }
            return ToolResult {
                ok: false,
                output: merged,
            };
        }

        let python_alias_fix_guarded = std::env::var_os(PYTHON_ALIAS_AUTOFIX_GUARD_ENV).is_some();
        if !python_alias_fix_guarded && should_auto_recover_python_alias(&shell_command, &text) {
            std::env::set_var(PYTHON_ALIAS_AUTOFIX_GUARD_ENV, "1");
            let mut merged = String::new();
            append_block(&mut merged, "[auto-fix] original command output", &text);

            let mut attempts: Vec<String> = Vec::new();
            if let Some(cmd) = rewrite_python_command_to_python3(&shell_command) {
                attempts.push(cmd);
            }
            if let Some(cmd) = rewrite_python_command_to_py_launcher(&shell_command) {
                if !attempts.iter().any(|x| x.eq_ignore_ascii_case(&cmd)) {
                    attempts.push(cmd);
                }
            }
            if let Some(cmd) = rewrite_python_command_to_venv_python(&shell_command) {
                if !attempts.iter().any(|x| x.eq_ignore_ascii_case(&cmd)) {
                    attempts.push(cmd);
                }
            }
            if let Some(cmd) = rewrite_python3_command_to_venv_python(&shell_command) {
                if !attempts.iter().any(|x| x.eq_ignore_ascii_case(&cmd)) {
                    attempts.push(cmd);
                }
            }

            for retry_command in attempts {
                let retry = bash(&retry_command);
                append_block(
                    &mut merged,
                    &format!("[auto-fix] retrying with python fallback: {}", retry_command),
                    &retry.output,
                );
                if retry.ok {
                    std::env::remove_var(PYTHON_ALIAS_AUTOFIX_GUARD_ENV);
                    return ToolResult {
                        ok: true,
                        output: merged,
                    };
                }
                if !windows_python_alias_error(&retry.output) {
                    std::env::remove_var(PYTHON_ALIAS_AUTOFIX_GUARD_ENV);
                    if let Some(hint) = windows_shell_error_hint(&retry.output) {
                        append_block(&mut merged, "[auto-fix] hint", hint);
                    }
                    return ToolResult {
                        ok: retry.ok,
                        output: merged,
                    };
                }
            }
            std::env::remove_var(PYTHON_ALIAS_AUTOFIX_GUARD_ENV);

            if let Some(hint) = windows_shell_error_hint(&text) {
                append_block(&mut merged, "[auto-fix] hint", hint);
            }
            return ToolResult {
                ok: false,
                output: merged,
            };
        }

        let cache_dir_fix_guarded = std::env::var_os(CACHE_DIR_AUTOFIX_GUARD_ENV).is_some();
        if !cache_dir_fix_guarded {
            if let Some(cache_path) = should_auto_recover_windows_cache_dir(&shell_command, &text) {
                std::env::set_var(CACHE_DIR_AUTOFIX_GUARD_ENV, "1");
                let repair_command = build_windows_cache_dir_repair_command(&cache_path);
                let repair = bash(&repair_command);
                let retry = if repair.ok {
                    Some(bash(&shell_command))
                } else {
                    None
                };
                std::env::remove_var(CACHE_DIR_AUTOFIX_GUARD_ENV);

                let mut merged = String::new();
                append_block(&mut merged, "[auto-fix] original command output", &text);
                append_block(
                    &mut merged,
                    "[auto-fix] repairing broken cache directory",
                    &repair.output,
                );
                if let Some(retry_result) = retry {
                    append_block(
                        &mut merged,
                        "[auto-fix] retrying original command",
                        &retry_result.output,
                    );
                    if !retry_result.ok {
                        if let Some(hint) = windows_shell_error_hint(&retry_result.output) {
                            append_block(&mut merged, "[auto-fix] hint", hint);
                        }
                    }
                    return ToolResult {
                        ok: retry_result.ok,
                        output: merged,
                    };
                }
                if let Some(hint) = windows_shell_error_hint(&text) {
                    append_block(&mut merged, "[auto-fix] hint", hint);
                }
                return ToolResult {
                    ok: false,
                    output: merged,
                };
            }
        }

        if let Some(hint) = windows_shell_error_hint(&text) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(hint);
        }
    }

    if text.is_empty() {
        text = format!("exit={}", status_code);
    }

    ToolResult {
        ok: status_code == 0,
        output: text,
    }
}

const BASH_STREAM_MAX_LINES: usize = 100;

fn should_stream_bash_line(streamed_lines: &mut usize) -> bool {
    if *streamed_lines >= BASH_STREAM_MAX_LINES {
        return false;
    }
    *streamed_lines += 1;
    true
}

pub fn tool_index() -> String {
    [
        "- read_file <path> [start_line] [max_lines]",
        "- write_file <path> <content>",
        "- edit_file <path> <old> <new>",
        "- glob_search <pattern>",
        "- grep_search <regex> [base_path]",
        "- web_search <query>",
        "- web_fetch <url>",
        "- arxiv_search <query> [max_results]",
        "- arxiv_fetch <arxiv_id_or_url>",
        "- bash <command>",
        "- screenshot",
        "- find_window <title>",
        "- click <x> <y>",
        "- click_text <text>",
        "- type <text>",
        "- read_screen_text",
        "- ue5_bridge <json:{script,project?}>",
        "- ue5_scene_probe <json:{project,max_objects?}>",
        "- blender_bridge <json:{script,project?}>",
        "- blender_scene_probe <json:{project?,script?}>",
        "- unity_bridge <json:{script,project}>",
        "- unity_scene_probe <json:{project,max_objects?,include_inactive?}>",
        "- probe_diff <json:{before,after,numeric_tolerance?}>",
        "- video_capture <json:{duration_sec?,fps?,target?,window_title?,window_pid?,out_dir?}>",
        "- video_keyframes <json:{dir,max_frames?}>",
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::{
        build_windows_cache_dir_repair_command, edit_file, is_autoresearch_cache_path, write_file,
        glob_search, grep_search,
        decode_key_value_text_value,
        decode_path_value,
        split_internal_tool_invocation,
        normalize_bash_args, normalize_grep_search_args, normalize_windows_shell_command,
        extract_json_usize_arg, extract_key_value_string_arg, extract_key_value_usize_arg,
        parse_click_xy_args,
        rewrite_python_dash_c_single_quoted_script, rewrite_python_herestring_for_powershell,
        rewrite_bash_group_pipe_python_for_powershell,
        run_tool,
        parse_delimited_edit,
        parse_delimited_write, rewrite_python3_command_to_venv_python,
        read_file_range,
        rewrite_python_command_to_py_launcher, rewrite_python_command_to_python3,
        rewrite_python_command_to_venv_python, should_auto_recover_python_alias,
        should_auto_recover_windows_cache_dir, should_auto_recover_yarn,
        windows_connect_timeout_error, windows_file_exists_path, windows_missing_path_error_path,
        windows_missing_yarn_error, windows_permission_error, extract_json_string_arg,
        windows_python_alias_error, windows_shell_error_hint,
        parse_bridge_request, require_script, unity_bridge, BridgeRequest,
        parse_video_capture_request, parse_video_keyframes_request,
        parse_unity_scene_probe_request,
        parse_arxiv_search_args, probe_diff, should_stream_bash_line, BASH_STREAM_MAX_LINES,
    };
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn bash_streaming_stops_after_a_bounded_number_of_lines() {
        let mut streamed = 0;
        for _ in 0..BASH_STREAM_MAX_LINES {
            assert!(should_stream_bash_line(&mut streamed));
        }
        assert!(!should_stream_bash_line(&mut streamed));
        assert_eq!(streamed, BASH_STREAM_MAX_LINES);
    }

    #[test]
    fn arxiv_tool_dispatch_validates_arguments_before_network_access() {
        let empty_query = run_tool("arxiv_search", r#"{"query":"  ","max_results":3}"#);
        assert!(!empty_query.ok);
        assert!(empty_query.output.contains("query is empty"));

        let invalid_id = run_tool(
            "arxiv_fetch",
            r#"{"paper_id":"https://example.com/2401.12345"}"#,
        );
        assert!(!invalid_id.ok);
        assert!(invalid_id.output.contains("invalid arXiv paper ID"));
    }

    #[test]
    fn arxiv_search_accepts_positional_and_named_arguments() {
        assert_eq!(
            parse_arxiv_search_args(r#""large language models" 7"#),
            ("large language models".to_string(), 7)
        );
        assert_eq!(
            parse_arxiv_search_args(r#"{"query":"cat:cs.AI","max_results":3}"#),
            ("cat:cs.AI".to_string(), 3)
        );
        assert_eq!(
            parse_arxiv_search_args(r#""machine learning""#),
            ("machine learning".to_string(), 5)
        );
    }

    // End-to-end smoke test for the engine bridges. We can't assume the
    // user has UE5 / Blender / Unity installed (they're huge), so we spawn
    // a tiny Python "fake engine" that mimics the `--python <file>` CLI
    // contract Blender uses. This validates the full pipeline:
    //   parse JSON args -> write temp .py -> spawn subprocess
    //   -> capture stdout -> clean up -> structured result back.
    //
    // The test is windows-gated only because the wrapper uses `.cmd` for
    // a portable way to invoke `python` regardless of where it lives on
    // PATH. The same shape works on Unix with a `.sh` wrapper.
    // Gated behind ASI_RUN_BRIDGE_E2E=1 because it mutates ASI_BLENDER_BIN
    // in-process; if cargo test runs in parallel (default), other tests
    // reading that env var can race. Run explicitly:
    //   $env:ASI_RUN_BRIDGE_E2E="1"; cargo test --release --bin asi blender_bridge_runs_user_python -- --test-threads=1
    #[cfg(target_os = "windows")]
    #[test]
    fn blender_bridge_runs_user_python_via_fake_engine_wrapper() {
        if env::var("ASI_RUN_BRIDGE_E2E").ok().as_deref() != Some("1") {
            eprintln!(
                "skipping: set ASI_RUN_BRIDGE_E2E=1 to run the bridge end-to-end smoke test"
            );
            return;
        }
        let tmp = env::temp_dir();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros())
            .unwrap_or(0);
        let wrapper_cmd = tmp.join(format!("asi_fake_blender_{}.cmd", ts));
        let wrapper_py = tmp.join(format!("asi_fake_blender_{}.py", ts));

        // Minimal Python stand-in for `blender --background --python X`.
        // Asi-code calls: <bin> --background --python <tempfile>
        let py_body = r#"
import os, runpy, sys
argv = sys.argv[1:]
if "--python" not in argv:
    print("fake_blender: missing --python", file=sys.stderr)
    raise SystemExit(2)
i = argv.index("--python")
script = argv[i + 1]
if not os.path.exists(script):
    print("fake_blender: missing script", file=sys.stderr)
    raise SystemExit(2)
runpy.run_path(script, run_name="__bridge__")
"#;
        fs::write(&wrapper_py, py_body).expect("write wrapper py");

        // Windows .cmd that forwards args verbatim to python and the .py.
        let cmd_body = format!(
            "@echo off\r\npython \"{}\" %*\r\n",
            wrapper_py.display()
        );
        fs::write(&wrapper_cmd, cmd_body).expect("write wrapper cmd");

        // Wire the bridge to our wrapper and call run_tool just like the
        // production agent loop would.
        env::set_var("ASI_BLENDER_BIN", wrapper_cmd.to_string_lossy().to_string());
        let result = run_tool(
            "blender_bridge",
            r#"{"script":"print('BRIDGE_MARKER_HELLO')"}"#,
        );

        // Clean up wrappers regardless of outcome.
        let _ = fs::remove_file(&wrapper_py);
        let _ = fs::remove_file(&wrapper_cmd);
        env::remove_var("ASI_BLENDER_BIN");

        assert!(
            result.ok,
            "blender_bridge end-to-end pipeline should succeed, got: {}",
            result.output
        );
        assert!(
            result.output.contains("BRIDGE_MARKER_HELLO"),
            "bridge stdout should include the script's print output, got: {}",
            result.output
        );
    }

    #[test]
    fn parse_delimited_write_supports_eof_marker() {
        let args = "\"a.md\" <<<EOF\nline1\nline2\nEOF\n";
        let (path, content) = parse_delimited_write(args);
        assert_eq!(path, "a.md");
        assert_eq!(content, "line1\nline2");
    }

    #[test]
    fn parse_delimited_write_supports_content_end_marker() {
        let args = "\"a.md\" <<<CONTENT\nline1\nline2\n<<<END\n";
        let (path, content) = parse_delimited_write(args);
        assert_eq!(path, "a.md");
        assert_eq!(content, "line1\nline2");
    }

    #[test]
    fn parse_delimited_write_legacy_fallback_strips_wrapping_quotes() {
        // Legacy positional fallback now decodes common backslash escapes
        // (\t, \n, ...) so models that emit `write_file <path> "<body>"`
        // with embedded escapes produce real whitespace on disk.
        let args = "\"results.tsv\" \"a\\tb\\tc\"";
        let (path, content) = parse_delimited_write(args);
        assert_eq!(path, "results.tsv");
        assert_eq!(content, "a\tb\tc");
    }

    #[test]
    fn parse_delimited_write_legacy_fallback_decodes_newlines() {
        // Regression: when a model emits the shape
        //   write_file solution.py "def f():\n    return 1"
        // the positional fallback used to strip the outer quotes but leave
        // `\n` as the literal two characters `\` `n`, producing a single-
        // line file that fails py_compile. After the fix it produces a real
        // newline.
        let args = "\"solution.py\" \"def f():\\n    return 1\\n\"";
        let (path, content) = parse_delimited_write(args);
        assert_eq!(path, "solution.py");
        assert_eq!(content, "def f():\n    return 1\n");
    }

    #[test]
    fn parse_delimited_edit_supports_old_new_end_blocks() {
        let args = "\"a.md\" <<<OLD\nold text\n<<<NEW\nnew text\n<<<END\n";
        let (path, old_text, new_text) = parse_delimited_edit(args);
        assert_eq!(path, "a.md");
        assert_eq!(old_text, "old text");
        assert_eq!(new_text, "new text");
    }

    #[test]
    fn parse_delimited_edit_strips_quotes_in_legacy_fallback() {
        let args = "\"requirements.txt\" \"old line\" \"new line\"";
        let (path, old_text, new_text) = parse_delimited_edit(args);
        assert_eq!(path, "requirements.txt");
        assert_eq!(old_text, "old line");
        assert_eq!(new_text, "new line");
    }

    #[test]
    fn normalize_bash_args_strips_wrapping_quotes() {
        assert_eq!(normalize_bash_args("\"pwd 2>&1\""), "pwd 2>&1");
        assert_eq!(normalize_bash_args("'pwd 2>&1'"), "pwd 2>&1");
        assert_eq!(normalize_bash_args("pwd 2>&1"), "pwd 2>&1");
    }

    #[test]
    fn normalize_bash_args_unescapes_json_style_windows_snippets() {
        let raw = r#"cd \"D:\\test_code\" ; python -c \"import sys; print('ok')\""#;
        let got = normalize_bash_args(raw);
        assert_eq!(got, "cd \"D:\\test_code\" ; python -c \"import sys; print('ok')\"");
    }

    #[test]
    fn normalize_bash_args_keeps_inner_quotes_and_trailing_redirect_after_outer_quote() {
        let raw =
            "\"cd D:\\test_code\\autoresearch ; python -c \\\"import os; print(os.getcwd())\\\"\" 2>&1";
        let got = normalize_bash_args(raw);
        assert_eq!(
            got,
            "cd D:\\test_code\\autoresearch ; python -c \"import os; print(os.getcwd())\" 2>&1"
        );
    }

    #[test]
    fn normalize_bash_args_keeps_single_quoted_wrapper_with_trailing_redirect() {
        let raw =
            "'cd D:\\test_code\\autoresearch ; python -c \"import sys; print(sys.version)\"' 2>&1";
        let got = normalize_bash_args(raw);
        assert_eq!(
            got,
            "cd D:\\test_code\\autoresearch ; python -c \"import sys; print(sys.version)\" 2>&1"
        );
    }

    #[test]
    fn extract_json_string_arg_reads_expected_key() {
        let raw = r#"{"command":"dir","other":1}"#;
        let got = extract_json_string_arg(raw, &["command"]).expect("command key");
        assert_eq!(got, "dir");
        assert!(extract_json_string_arg(raw, &["missing"]).is_none());
    }

    #[test]
    fn extract_key_value_string_arg_supports_quoted_payloads() {
        let raw = r#"file_path="D:\test-cli\demo.txt" content="line1\nline2""#;
        let path = extract_key_value_string_arg(raw, &["file_path"]).expect("path");
        let content = extract_key_value_string_arg(raw, &["content"]).expect("content");
        assert_eq!(path, r"D:\test-cli\demo.txt");
        assert_eq!(content, r"line1\nline2");
    }

    #[test]
    fn decode_key_value_text_value_decodes_common_escapes() {
        let got = decode_key_value_text_value(r#"line1\nline2\tok\\done"#);
        assert_eq!(got, "line1\nline2\tok\\done");
    }

    #[test]
    fn decode_path_value_keeps_windows_path_segments_literal() {
        // A Windows path whose directory names start with t/n/r must NOT be
        // escape-decoded into control characters (regression: os error 123).
        let got = decode_path_value(r"D:\test_code\new_dir\readme.md");
        assert_eq!(got, r"D:\test_code\new_dir\readme.md");
        // Doubled backslashes still collapse, and quotes still unescape.
        assert_eq!(decode_path_value(r"D:\\x\\y.txt"), r"D:\x\y.txt");
    }

    #[test]
    fn split_internal_tool_invocation_detects_write_file_routed_through_bash() {
        let got = split_internal_tool_invocation(r#"write_file D:\x\a.py "print(1)""#);
        assert_eq!(
            got,
            Some(("write_file".to_string(), r#"D:\x\a.py "print(1)""#.to_string()))
        );
    }

    #[test]
    fn split_internal_tool_invocation_ignores_real_shell_commands() {
        assert_eq!(split_internal_tool_invocation("python -m pytest -q 2>&1"), None);
        assert_eq!(split_internal_tool_invocation("Get-ChildItem -Name"), None);
        assert_eq!(
            split_internal_tool_invocation("echo hi\nGet-Date"),
            None
        );
    }

    #[test]
    fn parse_delimited_write_preserves_windows_path_with_t_segment() {
        let (path, content) =
            parse_delimited_write(r#""D:\test_code\a.py" "print('x')""#);
        assert_eq!(path, r"D:\test_code\a.py");
        assert_eq!(content, "print('x')");
    }

    #[test]
    fn parse_delimited_edit_preserves_windows_path_with_t_segment() {
        let (path, old, new) =
            parse_delimited_edit(r#""D:\test_code\a.py" "old text" "new text""#);
        assert_eq!(path, r"D:\test_code\a.py");
        assert_eq!(old, "old text");
        assert_eq!(new, "new text");
    }

    #[test]
    fn parse_click_xy_args_supports_plain_and_quoted_forms() {
        assert_eq!(parse_click_xy_args("100 200"), Some((100, 200)));
        assert_eq!(parse_click_xy_args("\"300 400\""), Some((300, 400)));
        assert_eq!(parse_click_xy_args("x=1 y=2"), None);
    }

    #[test]
    fn run_tool_write_file_supports_file_path_key_value_shape() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut path = std::env::temp_dir();
        path.push(format!("asi_kv_write_{}.txt", ts));
        let path_str = path.to_string_lossy().replace('\\', "\\\\");
        let args = format!(r#"file_path="{}" content="hello\nworld""#, path_str);

        let result = run_tool("write_file", &args);
        assert!(result.ok, "{}", result.output);
        let text = fs::read_to_string(&path).expect("read written file");
        assert_eq!(text, "hello\nworld");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn write_file_reports_added_and_removed_lines() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut path = std::env::temp_dir();
        path.push(format!("asi_write_diff_{}.txt", ts));
        fs::write(&path, "before\nkeep\n").expect("write fixture");

        let result = write_file(path.to_str().unwrap(), "after\nkeep\n");
        assert!(result.ok, "{}", result.output);
        assert!(result.output.contains("[unified diff]"));
        assert!(result.output.contains("- before\n"));
        assert!(result.output.contains("+ after\n"));
        assert!(result.output.contains("  keep\n"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn write_file_reports_new_file_lines_as_added() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut path = std::env::temp_dir();
        path.push(format!("asi_write_new_diff_{}.txt", ts));

        let result = write_file(path.to_str().unwrap(), "first\nsecond\n");
        assert!(result.ok, "{}", result.output);
        assert!(result.output.contains("@@ -0,0 +1,2 @@"));
        assert!(result.output.contains("+ first\n"));
        assert!(result.output.contains("+ second\n"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn run_tool_bash_supports_command_key_value_shape() {
        let result = run_tool("bash", r#"command="echo KV_OK""#);
        assert!(result.ok, "{}", result.output);
        assert!(result.output.contains("KV_OK"), "{}", result.output);
    }

    #[test]
    fn run_tool_edit_file_supports_key_value_shape() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut path = std::env::temp_dir();
        path.push(format!("asi_kv_edit_{}.txt", ts));
        fs::write(&path, "alpha\nbeta\n").expect("write fixture");

        let path_str = path.to_string_lossy().replace('\\', "\\\\");
        let args = format!(
            r#"path="{}" old_text="alpha" new_text="gamma""#,
            path_str
        );
        let result = run_tool("edit_file", &args);
        assert!(result.ok, "{}", result.output);
        let text = fs::read_to_string(&path).expect("read edited file");
        assert!(text.contains("gamma"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn run_tool_write_file_named_shape_with_unescaped_inner_quotes_does_not_fall_back_to_path_literal() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut path = std::env::temp_dir();
        path.push(format!("asi_kv_write_lossy_{}.py", ts));
        let path_str = path.to_string_lossy().replace('\\', "\\\\");
        let args = format!(
            r#"path="{}" content="print("hello")
name='asi'
""#,
            path_str
        );

        let result = run_tool("write_file", &args);
        assert!(result.ok, "{}", result.output);
        let text = fs::read_to_string(&path).expect("read written file");
        assert!(text.contains("print(\"hello\")"), "{}", text);
        assert!(text.contains("name='asi'"), "{}", text);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn normalize_grep_search_args_supports_json_shape() {
        let raw = r#"{"regex":"TODO","base_path":"src"}"#;
        let got = normalize_grep_search_args(raw);
        assert_eq!(got, "TODO src");
    }

    #[test]
    fn read_file_range_honors_explicit_range_for_medium_file() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut path = std::env::temp_dir();
        path.push(format!("asi_read_range_{}.txt", ts));

        let mut content = String::new();
        for i in 1..=600 {
            content.push_str(&format!("line {}\n", i));
        }
        fs::write(&path, content).unwrap();

        let got = read_file_range(path.to_str().unwrap(), 1, 10);
        assert!(got.ok);
        assert!(got.output.contains("lines 1-10 of 600"));
        assert!(!got.output.contains("line 600"));

        let _ = fs::remove_file(path);
    }

    #[test]
    fn grep_search_supports_single_file_base_path() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut dir = std::env::temp_dir();
        dir.push(format!("asi_grep_file_{}", ts));
        fs::create_dir_all(&dir).unwrap();

        let mut file: PathBuf = dir.clone();
        file.push("demo.txt");
        fs::write(&file, "alpha\nbeta\ngamma\n").unwrap();

        let got = grep_search("beta", file.to_str().unwrap());
        assert!(got.ok);
        assert!(got.output.contains("demo.txt:2:beta"));

        let _ = fs::remove_file(file);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn normalize_windows_shell_command_rewrites_common_unix_style() {
        let cmd =
            r#"cd D:\repo && ls -la && curl -s http://localhost:3000 | head -20 && npm run dev"#;
        let got = normalize_windows_shell_command(cmd);
        assert!(got.contains("cd D:\\repo ; Get-ChildItem -Force ;"));
        assert!(got.contains("curl.exe -s http://localhost:3000 | Select-Object -First 20"));
        assert!(got.contains("npm.cmd run dev"));
    }

    #[test]
    fn normalize_windows_shell_command_preserves_operators_in_quoted_strings() {
        let cmd = r#"$js = "if (a && b || c)"; python -c "print(a || b)""#;
        let got = normalize_windows_shell_command(cmd);
        assert!(got.contains(r#"$js = "if (a && b || c)""#));
        assert!(got.contains(r#"python -c "print(a || b)""#));
    }

    #[test]
    fn normalize_windows_shell_command_preserves_operators_in_here_strings() {
        let cmd = "cd D:\\repo && $js = @'\nconst AC = window.AudioContext || window.webkitAudioContext;\nif (a && b) { c(); }\n'@";
        let got = normalize_windows_shell_command(cmd);
        assert!(got.contains("cd D:\\repo ;"));
        assert!(got.contains("window.AudioContext || window.webkitAudioContext"));
        assert!(got.contains("if (a && b)"));
    }

    #[test]
    fn normalize_windows_shell_command_rewrites_or_tail_and_if_redirection() {
        let cmd =
            "if (Test-Path ~/.cache/autoresearch/data) { echo 'ok' } else { echo 'missing' } 2>&1 || echo 'fallback' | tail -20";
        let got = normalize_windows_shell_command(cmd);
        assert!(!got.contains("||"));
        assert!(!got.contains("} 2>&1"));
        assert!(got.contains("; echo 'fallback' | Select-Object -Last 20"));
    }

    #[test]
    fn normalize_windows_shell_command_rewrites_plain_tail_pipe() {
        let cmd = "Get-Content log.txt | tail";
        let got = normalize_windows_shell_command(cmd);
        assert!(got.contains("| Select-Object -Last 10"));
    }

    #[test]
    fn normalize_windows_shell_command_strips_redundant_stderr_redirect() {
        let cmd = "git status 2>&1 ; echo done 2>&1";
        let got = normalize_windows_shell_command(cmd);
        assert!(!got.contains("2>&1"));
        assert!(got.contains("git status"));
        assert!(got.contains("echo done"));
    }

    #[test]
    fn normalize_windows_shell_command_rewrites_echo_dash_e_with_tabs() {
        let cmd = r#"echo -e 'run_tag\tval_bpb\ttimestamp' > results.tsv"#;
        let got = normalize_windows_shell_command(cmd);
        assert!(got.contains("Write-Output"));
        assert!(!got.contains("echo -e"));
        assert!(got.contains("run_tag\tval_bpb\ttimestamp"));
        assert!(got.contains("> results.tsv"));
    }

    #[test]
    fn normalize_windows_shell_command_rewrites_mkdir_dash_p() {
        let cmd = "cd D:\\repo ; mkdir -p ~/.cache/autoresearch/data ; python prepare.py";
        let got = normalize_windows_shell_command(cmd);
        assert!(!got.contains("mkdir -p"));
        assert!(
            got.contains(
                "New-Item -ItemType Directory -Force -Path ~/.cache/autoresearch/data | Out-Null"
            )
        );
    }

    #[test]
    fn normalize_windows_shell_command_rewrites_mkdir_dash_p_multiple_paths() {
        let cmd = "mkdir -p templates static";
        let got = normalize_windows_shell_command(cmd);
        assert!(!got.contains("mkdir -p"));
        assert!(got.contains("New-Item -ItemType Directory -Force -Path templates, static | Out-Null"));
    }

    #[test]
    fn rewrite_python_herestring_for_powershell_converts_bash_syntax() {
        let cmd = "python main.py <<< 'q'";
        let got = rewrite_python_herestring_for_powershell(cmd);
        assert_eq!(got, "'q' | python main.py");
    }

    #[test]
    fn rewrite_python_dash_c_single_quoted_script_unescapes_inner_double_quotes() {
        let cmd = r#"python -c 'from main import add; print(\"ok\")'"#;
        let got = rewrite_python_dash_c_single_quoted_script(cmd);
        assert_eq!(got, r#"python -c "from main import add; print(`"ok`")""#);
    }

    #[test]
    fn normalize_windows_shell_command_rewrites_python_herestring_and_dash_c_quote_form() {
        let cmd = r#"python -c 'print(\"ok\")' && python main.py <<< 'q'"#;
        let got = normalize_windows_shell_command(cmd);
        assert!(got.contains(r#"python -c "print(`"ok`")""#));
        assert!(got.contains("; 'q' | python main.py"));
        assert!(!got.contains("<<<"));
        assert!(!got.contains("&&"));
    }

    #[test]
    fn rewrite_bash_group_pipe_python_for_powershell_converts_echo_group() {
        let cmd = "{ echo +; echo 10; echo 5; echo q; } | python3 main.py";
        let got = rewrite_bash_group_pipe_python_for_powershell(cmd);
        assert_eq!(got, "@('+', '10', '5', 'q') | python3 main.py");
    }

    #[test]
    fn normalize_windows_shell_command_rewrites_bash_group_pipe_python_pattern() {
        let cmd = "{ echo +; echo 10; echo 5; echo q; } | python3 main.py 2>&1";
        let got = normalize_windows_shell_command(cmd);
        assert_eq!(got, "@('+', '10', '5', 'q') | python3 main.py");
    }

    #[test]
    fn normalize_windows_shell_command_rewrites_grep_pipe_simple() {
        let cmd = "pip list 2>&1 | grep -E '(torch|numpy)' 2>&1";
        let got = normalize_windows_shell_command(cmd);
        assert!(!got.contains("grep -E"));
        assert!(got.contains("| Select-String -Pattern '(torch|numpy)'"));
    }

    #[test]
    fn windows_missing_yarn_error_detects_known_signatures() {
        let msg = "yarn : The term 'yarn' is not recognized as the name of a cmdlet. FullyQualifiedErrorId : CommandNotFoundException";
        assert!(windows_missing_yarn_error(msg));
    }

    #[test]
    fn should_auto_recover_yarn_requires_relevant_command() {
        let msg = "'yarn' is not recognized as an internal or external command";
        assert!(should_auto_recover_yarn("npm run dev", msg));
        assert!(should_auto_recover_yarn("npm.cmd run dev", msg));
        assert!(should_auto_recover_yarn("yarn dev", msg));
        assert!(!should_auto_recover_yarn("yarn --version", msg));
        assert!(!should_auto_recover_yarn("python app.py", msg));
    }

    #[test]
    fn windows_permission_error_detects_eperm_and_denied() {
        assert!(windows_permission_error("npm ERR! code EPERM"));
        assert!(windows_permission_error("Access is denied"));
        assert!(!windows_permission_error("network timeout"));
    }
    #[test]
    fn windows_shell_error_hint_detects_missing_yarn() {
        let msg = "yarn : The term 'yarn' is not recognized as the name of a cmdlet. FullyQualifiedErrorId : CommandNotFoundException";
        let hint = windows_shell_error_hint(msg);
        assert!(hint.is_some());
        assert!(hint.unwrap().contains("npm.cmd install -g yarn"));
    }

    #[test]
    fn windows_shell_error_hint_returns_none_for_other_errors() {
        let msg = "npm ERR! code E401";
        assert!(windows_shell_error_hint(msg).is_none());
    }

    #[test]
    fn windows_connect_timeout_error_detects_signatures() {
        assert!(windows_connect_timeout_error("UND_ERR_CONNECT_TIMEOUT"));
        assert!(windows_connect_timeout_error(
            "ConnectTimeoutError: Connect Timeout Error"
        ));
        assert!(windows_connect_timeout_error(
            "TypeError: fetch failed ... timeout"
        ));
        assert!(!windows_connect_timeout_error("npm ERR! code E401"));
    }

    #[test]
    fn windows_shell_error_hint_detects_network_timeout() {
        let msg =
            "TypeError: fetch failed; ConnectTimeoutError: Connect Timeout Error; code: UND_ERR_CONNECT_TIMEOUT";
        let hint = windows_shell_error_hint(msg);
        assert!(hint.is_some());
        assert!(hint.unwrap().contains("network/proxy/firewall"));
    }

    #[test]
    fn windows_python_alias_error_detects_known_signatures() {
        let msg = "OSError: [Errno 22] Invalid argument: 'C:\\Users\\u\\AppData\\Local\\Microsoft\\WindowsApps\\PythonSoftwareFoundation.Python.3.13_qbz5n2kfra8p0\\python.exe'";
        assert!(windows_python_alias_error(msg));
        assert!(windows_python_alias_error(
            "Unable to create process using '...python3.13.exe' --version"
        ));
        assert!(!windows_python_alias_error("python: can't open file"));
    }

    #[test]
    fn should_auto_recover_python_alias_requires_plain_python_command() {
        let msg = "Unable to create process using '...python3.13.exe' --version";
        assert!(should_auto_recover_python_alias("python train.py", msg));
        assert!(should_auto_recover_python_alias("cd D:\\repo ; python -m pip list", msg));
        assert!(should_auto_recover_python_alias("python3 train.py", msg));
        assert!(!should_auto_recover_python_alias(
            ".\\.venv\\Scripts\\python.exe train.py",
            msg
        ));
        assert!(!should_auto_recover_python_alias("Get-ChildItem", msg));
    }

    #[test]
    fn rewrite_python_command_to_python3_rewrites_whole_word_only() {
        let got = rewrite_python_command_to_python3("python train.py").expect("expected rewrite");
        assert_eq!(got, "python3 train.py");
        let got = rewrite_python_command_to_python3("cd D:\\repo ; python -m pip list")
            .expect("expected rewrite");
        assert_eq!(got, "cd D:\\repo ; python3 -m pip list");
        assert!(rewrite_python_command_to_python3("python3 train.py").is_none());
    }

    #[test]
    fn rewrite_python_fallback_commands_cover_py_and_venv() {
        let py = rewrite_python_command_to_py_launcher("python train.py").expect("py fallback");
        assert_eq!(py, "py -3 train.py");

        let venv = rewrite_python_command_to_venv_python("python train.py").expect("venv fallback");
        assert_eq!(venv, ".\\.venv\\Scripts\\python.exe train.py");

        let venv_from_python3 =
            rewrite_python3_command_to_venv_python("python3 train.py").expect("venv fallback");
        assert_eq!(venv_from_python3, ".\\.venv\\Scripts\\python.exe train.py");
    }

    #[test]
    fn windows_file_exists_path_extracts_path() {
        let msg = "FileExistsError: [WinError 183] Cannot create a file when that file already exists.: 'C:\\\\Users\\\\me\\\\.cache\\\\autoresearch\\\\data'";
        let got = windows_file_exists_path(msg).expect("expected cache path");
        assert_eq!(got, r"C:\\Users\\me\\.cache\\autoresearch\\data");
    }

    #[test]
    fn windows_missing_path_error_path_extracts_path() {
        let msg = "copy : Could not find a part of the path 'C:\\\\Users\\\\me\\\\.cache\\\\autoresearch\\\\data\\\\shard_00000.parquet'.";
        let got = windows_missing_path_error_path(msg).expect("expected missing path");
        assert_eq!(
            got,
            r"C:\\Users\\me\\.cache\\autoresearch\\data\\shard_00000.parquet"
        );
    }

    #[test]
    fn is_autoresearch_cache_path_matches_expected_variants() {
        assert!(is_autoresearch_cache_path(
            r"C:\\Users\\me\\.cache\\autoresearch\\data"
        ));
        assert!(is_autoresearch_cache_path(
            "C:/Users/me/.cache/autoresearch/tokenizer"
        ));
        assert!(!is_autoresearch_cache_path(r"D:\\repo\\data"));
    }

    #[test]
    fn should_auto_recover_windows_cache_dir_returns_path_for_prepare_py() {
        let cmd = "python prepare.py";
        let out = "FileExistsError: [WinError 183] ...: 'C:\\\\Users\\\\me\\\\.cache\\\\autoresearch\\\\data'";
        let got = should_auto_recover_windows_cache_dir(cmd, out).expect("expected recovery");
        assert_eq!(got, r"C:\\Users\\me\\.cache\\autoresearch\\data");
    }

    #[test]
    fn should_auto_recover_windows_cache_dir_for_copy_missing_target_parent() {
        let cmd = "copy base_data\\*.parquet ~/.cache/autoresearch/data\\";
        let out = "copy : Could not find a part of the path 'C:\\\\Users\\\\me\\\\.cache\\\\autoresearch\\\\data\\\\shard_00000.parquet'.";
        let got = should_auto_recover_windows_cache_dir(cmd, out).expect("expected recovery");
        assert_eq!(got, r"C:\\Users\\me\\.cache\\autoresearch\\data");
    }

    #[test]
    fn build_windows_cache_dir_repair_command_embeds_literal_path() {
        let path = r"C:\\Users\\me\\.cache\\autoresearch\\data";
        let cmd = build_windows_cache_dir_repair_command(path);
        assert!(cmd.contains("$p='C:\\\\Users\\\\me\\\\.cache\\\\autoresearch\\\\data'"));
        assert!(cmd.contains("New-Item -ItemType Directory -Force -Path $p"));
    }

    #[test]
    fn edit_file_allows_lf_old_against_crlf_file() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock issue")
            .as_nanos();
        let path = env::temp_dir().join(format!("asi_tools_edit_{}.txt", nonce));
        fs::write(&path, "a\r\nb\r\nc\r\n").expect("write fixture failed");

        let res = edit_file(path.to_string_lossy().as_ref(), "b\nc", "x\ny");
        assert!(res.ok, "{}", res.output);

        let updated = fs::read_to_string(&path).expect("read updated failed");
        assert!(updated.contains("a\r\nx\r\ny\r\n"));

        let _ = fs::remove_file(path);
    }

    #[test]
    fn edit_file_not_found_message_mentions_newlines() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock issue")
            .as_nanos();
        let path = env::temp_dir().join(format!("asi_tools_edit_missing_{}.txt", nonce));
        fs::write(&path, "hello\nworld\n").expect("write fixture failed");

        let res = edit_file(path.to_string_lossy().as_ref(), "not-there", "x");
        assert!(!res.ok);
        assert!(res.output.contains("whitespace/newlines"));

        let _ = fs::remove_file(path);
    }

    fn search_fixture() -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock issue")
            .as_nanos();
        let root = env::temp_dir().join(format!("asi_search_prune_{}", nonce));
        for dir in ["src", ".asi-rust-temp/blender", ".asi", "target/debug", "sessions", "app/sessions"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("src/main.py"), "NEEDLE = 1\n").unwrap();
        fs::write(root.join(".asi-rust-temp/blender/lib.py"), "NEEDLE = 2\n").unwrap();
        fs::write(root.join(".asi/probe.py"), "NEEDLE = 3\n").unwrap();
        fs::write(root.join("target/debug/gen.py"), "NEEDLE = 4\n").unwrap();
        // ASI session store (has the checkpoint) vs. a user package.
        fs::write(root.join("sessions/_checkpoint_latest.json"), "{\"NEEDLE\": 5}").unwrap();
        fs::write(root.join("app/sessions/store.py"), "NEEDLE = 6\n").unwrap();
        root
    }

    #[test]
    fn glob_search_skips_asi_state_and_generated_trees() {
        let root = search_fixture();
        let pattern = format!("{}/**/*", root.display()).replace('\\', "/");
        let out = glob_search(&pattern).output.replace('\\', "/");
        assert!(out.contains("src/main.py"), "{}", out);
        assert!(out.contains("app/sessions/store.py"), "user sessions package must stay: {}", out);
        for hidden in [".asi-rust-temp", "/.asi", "target/", "_checkpoint_latest"] {
            assert!(!out.contains(hidden), "{} should be pruned: {}", hidden, out);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn glob_search_still_searches_explicitly_named_pruned_dir() {
        let root = search_fixture();
        let pattern = format!("{}/target/**/*.py", root.display()).replace('\\', "/");
        let out = glob_search(&pattern).output;
        assert!(out.contains("gen.py"), "{}", out);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn grep_search_uses_same_prune_rules() {
        let root = search_fixture();
        fs::write(root.join(".env"), "NEEDLE_SECRET=1\n").unwrap();
        fs::write(root.join(".asi_audit.jsonl"), "{\"args_preview\":\"NEEDLE\"}\n").unwrap();
        let out = grep_search("NEEDLE", &root.to_string_lossy()).output.replace('\\', "/");
        assert!(!out.contains("NEEDLE_SECRET"), "secret file must not be searched: {}", out);
        assert!(!out.contains(".asi_audit.jsonl"), "audit log must not be searched: {}", out);
        assert!(out.contains("src/main.py"), "{}", out);
        assert!(out.contains("app/sessions/store.py"), "{}", out);
        assert!(!out.contains(".asi-rust-temp") && !out.contains("_checkpoint_latest"), "{}", out);
        let _ = fs::remove_dir_all(root);
    }

    fn edit_fixture(tag: &str, content: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock issue")
            .as_nanos();
        let path = env::temp_dir().join(format!("asi_tools_edit_{}_{}.txt", tag, nonce));
        fs::write(&path, content).expect("write fixture failed");
        path
    }

    #[test]
    fn edit_file_crlf_file_gets_crlf_for_inserted_lines() {
        let path = edit_fixture("crlf_insert", "fn a() {}\r\nfn b() {}\r\n");
        let res = edit_file(path.to_string_lossy().as_ref(), "fn a() {}", "fn a() {}\nfn a2() {}");
        assert!(res.ok, "{}", res.output);
        let updated = fs::read_to_string(&path).unwrap();
        assert_eq!(updated, "fn a() {}\r\nfn a2() {}\r\nfn b() {}\r\n");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn edit_file_mixed_endings_only_touch_edited_region() {
        let path = edit_fixture("mixed", "a\r\nb\r\nc\nd\n");
        let res = edit_file(path.to_string_lossy().as_ref(), "a\nb", "x\ny");
        assert!(res.ok, "{}", res.output);
        let updated = fs::read_to_string(&path).unwrap();
        assert_eq!(updated, "x\r\ny\r\nc\nd\n");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn edit_file_lf_file_with_crlf_old_text() {
        let path = edit_fixture("lf_file", "one\ntwo\nthree\n");
        let res = edit_file(path.to_string_lossy().as_ref(), "one\r\ntwo", "1\r\n2");
        assert!(res.ok, "{}", res.output);
        assert_eq!(fs::read_to_string(&path).unwrap(), "1\n2\nthree\n");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn edit_file_multiple_matches_reports_line_numbers_and_leaves_file() {
        let original = "let x = 1;\nfoo();\nlet x = 1;\n";
        let path = edit_fixture("multi", original);
        let res = edit_file(path.to_string_lossy().as_ref(), "let x = 1;", "let x = 2;");
        assert!(!res.ok);
        assert!(res.output.contains("found 2 times"), "{}", res.output);
        assert!(res.output.contains("lines 1, 3"), "{}", res.output);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn edit_file_not_found_hints_indentation_mismatch() {
        let path = edit_fixture("indent", "fn main() {\n    println!(\"hi\");\n}\n");
        let res = edit_file(path.to_string_lossy().as_ref(), "println!(\"hi\");\n  }", "x");
        assert!(!res.ok);
        assert!(res.output.contains("line(s) 2"), "{}", res.output);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn edit_file_rejects_identical_old_and_new() {
        let path = edit_fixture("noop", "same\n");
        let res = edit_file(path.to_string_lossy().as_ref(), "same", "same");
        assert!(!res.ok);
        assert!(res.output.contains("identical"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn edit_file_preserves_utf8_bom_and_multibyte_text() {
        // Multi-byte CJK comment written as escapes to keep the source ASCII.
        let path = edit_fixture("bom", "\u{feff}// \u{6ce8}\u{91ca}\nlet v = 1;\n");
        let res = edit_file(path.to_string_lossy().as_ref(), "let v = 1;", "let v = 2;");
        assert!(res.ok, "{}", res.output);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}// \u{6ce8}\u{91ca}\nlet v = 2;\n"
        );
        let _ = fs::remove_file(path);
    }

    // Regression: type_text dispatch must accept window_pid / window_title
    // alongside text in both JSON and key=value shapes. Without these, the
    // SendKeys call fires at the foreground window (usually the terminal),
    // and Notepad/browser stays empty even though the tool reports success.
    #[test]
    fn type_text_args_extract_window_pid_from_json_shape() {
        let raw = r#"{"text":"hi","window_pid":12345}"#;
        let pid = extract_json_usize_arg(raw, &["window_pid", "pid", "target_pid"]);
        assert_eq!(pid, Some(12345));
    }

    #[test]
    fn type_text_args_extract_window_pid_from_key_value_shape() {
        let raw = r#"text="hi" window_pid=12345"#;
        let pid = extract_key_value_usize_arg(raw, &["window_pid", "pid", "target_pid"]);
        assert_eq!(pid, Some(12345));
    }

    #[test]
    fn type_text_args_extract_window_title_aliases() {
        let raw = r#"{"text":"hi","target":"Notepad"}"#;
        let title = extract_json_string_arg(
            raw,
            &["window_title", "window", "target", "target_title"],
        );
        assert_eq!(title.as_deref(), Some("Notepad"));

        let kv = r#"text="hi" window="Untitled - Notepad""#;
        let title2 = extract_key_value_string_arg(
            kv,
            &["window_title", "window", "target", "target_title"],
        );
        assert_eq!(title2.as_deref(), Some("Untitled - Notepad"));
    }

    // unity_bridge action dispatch — these cover the parser surface and
    // the error paths we can hit without an actual Unity install.

    #[test]
    fn parse_bridge_request_no_longer_requires_script_for_action_open() {
        let raw = r#"{"project":"D:/u/p","action":"open"}"#;
        let req = parse_bridge_request(raw).expect("parse ok");
        assert_eq!(req.action, "open");
        assert_eq!(req.project, "D:/u/p");
        assert!(req.script.is_empty());
    }

    #[test]
    fn parse_bridge_request_accepts_csharp_alias_field() {
        let raw = r#"{"project":"D:/u/p","action":"csharp","csharp":"Debug.Log(\"hi\");"}"#;
        let req = parse_bridge_request(raw).expect("parse ok");
        assert_eq!(req.action, "csharp");
        assert_eq!(req.csharp, "Debug.Log(\"hi\");");
    }

    #[test]
    fn parse_bridge_request_carries_terrain_size_array() {
        let raw = r#"{"project":"D:/u/p","action":"create_terrain","size":[600,40,600]}"#;
        let req = parse_bridge_request(raw).expect("parse ok");
        assert_eq!(req.size.as_deref(), Some(&[600.0, 40.0, 600.0][..]));
    }

    #[test]
    fn parse_video_capture_request_defaults_when_empty() {
        let req = parse_video_capture_request("").expect("parse");
        assert_eq!(req.duration_sec, None);
        assert_eq!(req.fps, None);
        assert!(req.target.is_empty());
    }

    #[test]
    fn parse_video_capture_request_accepts_json_shape() {
        let req = parse_video_capture_request(
            r#"{"duration_sec":8,"fps":2,"target":"window","window_title":"Unreal Editor","window_pid":1234}"#,
        )
        .expect("parse");
        assert_eq!(req.duration_sec, Some(8));
        assert_eq!(req.fps, Some(2));
        assert_eq!(req.target, "window");
        assert_eq!(req.window_title, "Unreal Editor");
        assert_eq!(req.window_pid, Some(1234));
    }

    #[test]
    fn parse_video_keyframes_request_accepts_json_shape() {
        let req = parse_video_keyframes_request(r#"{"dir":"C:/temp/cap","max_frames":9}"#)
            .expect("parse");
        assert_eq!(req.dir, "C:/temp/cap");
        assert_eq!(req.max_frames, Some(9));
    }

    #[test]
    fn parse_unity_scene_probe_request_accepts_json_shape() {
        let req = parse_unity_scene_probe_request(
            r#"{"project":"D:/Unity/P","max_objects":256,"include_inactive":false}"#,
        )
        .expect("parse");
        assert_eq!(req.project, "D:/Unity/P");
        assert_eq!(req.max_objects, Some(256));
        assert_eq!(req.include_inactive, Some(false));
    }

    #[test]
    fn probe_diff_detects_added_removed_and_modified() {
        let args = r#"{
  "before": {
    "objects": [
      {"name":"Cube","location":[0,0,0],"scale":[1,1,1]},
      {"name":"Camera","location":[0,-5,2]}
    ]
  },
  "after": {
    "objects": [
      {"name":"Cube","location":[1,0,0],"scale":[1,1,1]},
      {"name":"Light","location":[2,2,4]}
    ]
  }
}"#;
        let res = probe_diff(args);
        assert!(res.ok, "{}", res.output);
        let parsed: serde_json::Value = serde_json::from_str(&res.output).expect("json");
        assert_eq!(
            parsed
                .get("counts")
                .and_then(|v| v.get("added"))
                .and_then(|v| v.as_u64()),
            Some(1)
        );
        assert_eq!(
            parsed
                .get("counts")
                .and_then(|v| v.get("removed"))
                .and_then(|v| v.as_u64()),
            Some(1)
        );
        assert_eq!(
            parsed
                .get("counts")
                .and_then(|v| v.get("modified"))
                .and_then(|v| v.as_u64()),
            Some(1)
        );
    }

    #[test]
    fn require_script_rejects_empty_for_batch_engines() {
        let req = BridgeRequest::default();
        let err = require_script(&req, "blender_bridge").unwrap_err();
        assert!(err.contains("blender_bridge"));
        assert!(err.contains("non-empty"));
    }

    #[test]
    fn unity_bridge_rejects_missing_project() {
        // No `project` -> early error, regardless of action.
        let res = unity_bridge(r#"{"action":"open"}"#);
        assert!(!res.ok);
        assert!(res.output.contains("project"));
    }

    #[test]
    fn unity_bridge_rejects_unknown_action() {
        let res = unity_bridge(
            r#"{"project":"D:/u/p","action":"deploy_to_steam"}"#,
        );
        assert!(!res.ok);
        assert!(
            res.output.contains("unknown unity_bridge action"),
            "{}",
            res.output
        );
        assert!(res.output.contains("deploy_to_steam"), "{}", res.output);
    }

    #[test]
    fn unity_bridge_csharp_requires_source() {
        let res = unity_bridge(r#"{"project":"D:/u/p","action":"csharp"}"#);
        assert!(!res.ok);
        assert!(res.output.contains("csharp"), "{}", res.output);
    }

    // create_terrain with default size shouldn't error on arg validation —
    // it'll only fail later when it tries to write into a real project
    // path. So we point at a temp dir that we create.
    #[test]
    fn unity_bridge_create_terrain_writes_oneshot_script_into_assets_editor() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project = env::temp_dir().join(format!("asi_unity_fake_{}", ts));
        fs::create_dir_all(&project).expect("mkdir project");

        // Set a 2s timeout — Unity won't be running on this fake project,
        // so the call will time out, but the .cs file should have been
        // written to Assets/Editor/ before the timeout.
        env::set_var("ASI_BRIDGE_TIMEOUT_SECS", "2");

        let args = format!(
            r#"{{"project":"{}","action":"create_terrain","size":[100,10,100],"name":"TestTerrain"}}"#,
            project.to_string_lossy().replace('\\', "/")
        );
        let res = unity_bridge(&args);

        // Timed out as expected. Check the script was written.
        assert!(!res.ok, "expected timeout result: {}", res.output);
        let editor_dir = project.join("Assets").join("Editor");
        assert!(editor_dir.exists(), "Assets/Editor should be created");
        let entries: Vec<_> = fs::read_dir(&editor_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            entries.iter().any(|e| e
                .file_name()
                .to_string_lossy()
                .starts_with("AsiOneshot_")
                && e.file_name().to_string_lossy().ends_with(".cs")),
            "expected AsiOneshot_*.cs in {}, found: {:?}",
            editor_dir.display(),
            entries.iter().map(|e| e.file_name()).collect::<Vec<_>>()
        );

        // Verify the generated C# contains the user-facing identifiers
        // and the terrain dimensions we requested.
        let cs_entry = entries
            .iter()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("AsiOneshot_")
            })
            .unwrap();
        let cs_text = fs::read_to_string(cs_entry.path()).unwrap();
        assert!(cs_text.contains("TestTerrain"), "C# missing name");
        assert!(cs_text.contains("100f"), "C# missing terrain x size");
        assert!(cs_text.contains("InitializeOnLoad"), "C# missing trigger attr");
        assert!(cs_text.contains("new Terrain"), "C# missing Terrain construction");

        // Cleanup.
        env::remove_var("ASI_BRIDGE_TIMEOUT_SECS");
        let _ = fs::remove_dir_all(&project);
    }
}
