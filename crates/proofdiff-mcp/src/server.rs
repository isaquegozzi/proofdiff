//! JSON-RPC 2.0 MCP stdio server for ProofDiff.
//!
//! Implements the Model Context Protocol (MCP) stdio lifecycle used by Claude Code,
//! Codex, Cursor, and Antigravity:
//! - `initialize`
//! - notifications (`notifications/initialized`, `notifications/cancelled`, etc. — no response)
//! - `ping`
//! - `tools/list`
//! - `tools/call` (`scan_diff_smells`, `mutate_diff`)

use crate::{MCP_TOOLS, McpBackend, MutateDiffRequest, ScanDiffSmellsRequest};
use proofdiff_core::DiffTarget;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;

const JSONRPC_VERSION: &str = "2.0";
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "proofdiff";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_MUTANTS_MIN: usize = 1;
const MAX_MUTANTS_MAX: usize = 200;

const ERR_PARSE_ERROR: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL_ERROR: i64 = -32603;

/// Handle a single JSON-RPC 2.0 message string and optionally return a serialized JSON response.
///
/// Returns `None` for valid JSON-RPC 2.0 notifications (messages without an `"id"` field).
pub fn handle_jsonrpc_message(raw: &str, backend: &dyn McpBackend) -> Option<String> {
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(err) => {
            return Some(serialize_error(
                Value::Null,
                ERR_PARSE_ERROR,
                &format!("Parse error: {err}"),
            ));
        }
    };

    let Some(obj) = parsed.as_object() else {
        return Some(serialize_error(
            Value::Null,
            ERR_INVALID_REQUEST,
            "Invalid Request: expected a JSON object",
        ));
    };

    let id_opt = match obj.get("id") {
        None => None,
        Some(v @ (Value::String(_) | Value::Number(_))) => Some(v.clone()),
        Some(_) => {
            return Some(serialize_error(
                Value::Null,
                ERR_INVALID_REQUEST,
                "Invalid Request: 'id' must be a string or number",
            ));
        }
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
        return Some(serialize_error(
            id_opt.unwrap_or(Value::Null),
            ERR_INVALID_REQUEST,
            "Invalid Request: 'jsonrpc' must be \"2.0\"",
        ));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(serialize_error(
            id_opt.unwrap_or(Value::Null),
            ERR_INVALID_REQUEST,
            "Invalid Request: 'method' must be a string",
        ));
    };

    if method.is_empty() {
        return Some(serialize_error(
            id_opt.unwrap_or(Value::Null),
            ERR_INVALID_REQUEST,
            "Invalid Request: 'method' must not be empty",
        ));
    }

    let params = obj.get("params");
    if let Some(p) = params
        && !matches!(p, Value::Object(_) | Value::Array(_) | Value::Null)
    {
        return Some(serialize_error(
            id_opt.unwrap_or(Value::Null),
            ERR_INVALID_REQUEST,
            "Invalid Request: 'params' must be an object, array, or null",
        ));
    }

    // Per JSON-RPC 2.0, notifications (messages omitting "id") MUST NOT receive a response.
    let id = id_opt?;

    let response = match method {
        "initialize" => handle_initialize(id, params),
        "ping" => handle_ping(id, params),
        "tools/list" => handle_tools_list(id, params),
        "tools/call" => handle_tools_call(id, params, backend),
        _ => serialize_error(
            id,
            ERR_METHOD_NOT_FOUND,
            &format!("Method not found: {method}"),
        ),
    };

    Some(response)
}

/// Serve MCP JSON-RPC 2.0 requests line-by-line over stdio streams until EOF.
///
/// Blank lines are ignored and every response is written as a single JSON line followed by `\n`
/// and flushed immediately, with zero extraneous stdout output.
pub fn serve_stdio<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    backend: &dyn McpBackend,
) -> std::io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = handle_jsonrpc_message(&line, backend) {
            writer.write_all(response.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

fn handle_initialize(id: Value, params: Option<&Value>) -> String {
    let protocol_version = match params {
        None | Some(Value::Null) => DEFAULT_PROTOCOL_VERSION.to_string(),
        Some(Value::Object(map)) => match map.get("protocolVersion") {
            None | Some(Value::Null) => DEFAULT_PROTOCOL_VERSION.to_string(),
            Some(Value::String(v)) if !v.trim().is_empty() => v.clone(),
            Some(_) => {
                return serialize_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "Invalid params: 'protocolVersion' must be a non-empty string",
                );
            }
        },
        Some(_) => {
            return serialize_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: 'initialize' expects an object",
            );
        }
    };

    serialize_result(
        id,
        json!({
            "protocolVersion": protocol_version,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION
            }
        }),
    )
}

fn handle_ping(id: Value, params: Option<&Value>) -> String {
    if !matches!(params, None | Some(Value::Null) | Some(Value::Object(_))) {
        return serialize_error(
            id,
            ERR_INVALID_PARAMS,
            "Invalid params: 'ping' expects an object or null",
        );
    }
    serialize_result(id, json!({}))
}

fn handle_tools_list(id: Value, params: Option<&Value>) -> String {
    if !matches!(params, None | Some(Value::Null) | Some(Value::Object(_))) {
        return serialize_error(
            id,
            ERR_INVALID_PARAMS,
            "Invalid params: 'tools/list' expects an object or null",
        );
    }

    let tools: Vec<Value> = MCP_TOOLS
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool_input_schema(tool.name),
            })
        })
        .collect();

    serialize_result(id, json!({ "tools": tools }))
}

fn tool_input_schema(tool_name: &str) -> Value {
    match tool_name {
        "scan_diff_smells" => json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "repo_path": {
                    "type": "string",
                    "description": "Path to the git repository root (defaults to current working directory)."
                },
                "mode": {
                    "type": "string",
                    "enum": ["working_tree", "staged", "base_ref"],
                    "default": "working_tree",
                    "description": "Git diff mode to scan."
                },
                "base": {
                    "type": "string",
                    "description": "Base git ref (e.g. origin/main) required when mode is 'base_ref'."
                }
            }
        }),
        "mutate_diff" => json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "repo_path": {
                    "type": "string",
                    "description": "Path to the git repository root (defaults to current working directory)."
                },
                "mode": {
                    "type": "string",
                    "enum": ["working_tree", "staged", "base_ref"],
                    "default": "working_tree",
                    "description": "Git diff mode to mutate."
                },
                "base": {
                    "type": "string",
                    "description": "Base git ref (e.g. origin/main) required when mode is 'base_ref'."
                },
                "max_mutants": {
                    "type": "integer",
                    "minimum": MAX_MUTANTS_MIN,
                    "maximum": MAX_MUTANTS_MAX,
                    "default": 24,
                    "description": "Maximum number of high-signal mutants to select and run (1..=200, default 24)."
                },
                "spec_ref": {
                    "type": "string",
                    "description": "Optional Issue/PR or specification reference included in the report."
                }
            }
        }),
        _ => json!({ "type": "object" }),
    }
}

fn handle_tools_call(id: Value, params: Option<&Value>, backend: &dyn McpBackend) -> String {
    let Some(map) = params.and_then(Value::as_object) else {
        return serialize_error(
            id,
            ERR_INVALID_PARAMS,
            "Invalid params: 'tools/call' expects an object",
        );
    };

    let Some(name) = map.get("name").and_then(Value::as_str) else {
        return serialize_error(
            id,
            ERR_INVALID_PARAMS,
            "Invalid params: missing string field 'name'",
        );
    };

    let empty_args = Map::new();
    let args = match map.get("arguments") {
        None | Some(Value::Null) => &empty_args,
        Some(Value::Object(args)) => args,
        Some(_) => {
            return serialize_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: 'arguments' must be an object",
            );
        }
    };

    match name {
        "scan_diff_smells" => match parse_scan_diff_smells_args(args) {
            Ok(req) => match backend.scan_diff_smells(req) {
                Ok(report) => serialize_tool_success(id, &report),
                Err(err) => serialize_tool_error(id, &err),
            },
            Err(msg) => serialize_error(id, ERR_INVALID_PARAMS, &msg),
        },
        "mutate_diff" => match parse_mutate_diff_args(args) {
            Ok(req) => match backend.mutate_diff(req) {
                Ok(report) => serialize_tool_success(id, &report),
                Err(err) => serialize_tool_error(id, &err),
            },
            Err(msg) => serialize_error(id, ERR_INVALID_PARAMS, &msg),
        },
        _ => serialize_error(id, ERR_INVALID_PARAMS, &format!("Unknown tool: {name}")),
    }
}

fn parse_scan_diff_smells_args(args: &Map<String, Value>) -> Result<ScanDiffSmellsRequest, String> {
    reject_unknown_keys(args, &["repo_path", "mode", "base"])?;
    let (repo_path, target) = parse_common_diff_args(args)?;
    Ok(ScanDiffSmellsRequest { repo_path, target })
}

fn parse_mutate_diff_args(args: &Map<String, Value>) -> Result<MutateDiffRequest, String> {
    reject_unknown_keys(
        args,
        &["repo_path", "mode", "base", "max_mutants", "spec_ref"],
    )?;
    let (repo_path, target) = parse_common_diff_args(args)?;

    let max_mutants = match args.get("max_mutants") {
        None | Some(Value::Null) => None,
        Some(Value::Number(num)) => {
            let Some(val) = num.as_u64() else {
                return Err(format!(
                    "Invalid params: 'max_mutants' must be an integer between {MAX_MUTANTS_MIN} and {MAX_MUTANTS_MAX}"
                ));
            };
            let Ok(as_usize) = usize::try_from(val) else {
                return Err(format!(
                    "Invalid params: 'max_mutants' must be between {MAX_MUTANTS_MIN} and {MAX_MUTANTS_MAX}"
                ));
            };
            if !(MAX_MUTANTS_MIN..=MAX_MUTANTS_MAX).contains(&as_usize) {
                return Err(format!(
                    "Invalid params: 'max_mutants' must be between {MAX_MUTANTS_MIN} and {MAX_MUTANTS_MAX}"
                ));
            }
            Some(as_usize)
        }
        Some(_) => {
            return Err(format!(
                "Invalid params: 'max_mutants' must be an integer between {MAX_MUTANTS_MIN} and {MAX_MUTANTS_MAX}"
            ));
        }
    };

    let spec_ref = match args.get("spec_ref") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => return Err("Invalid params: 'spec_ref' must be a string".to_string()),
    };

    Ok(MutateDiffRequest {
        repo_path,
        target,
        max_mutants,
        spec_ref,
    })
}

fn parse_common_diff_args(
    args: &Map<String, Value>,
) -> Result<(Option<PathBuf>, DiffTarget), String> {
    let repo_path = match args.get("repo_path") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                return Err("Invalid params: 'repo_path' must not be empty".to_string());
            }
            Some(PathBuf::from(s))
        }
        Some(_) => return Err("Invalid params: 'repo_path' must be a string".to_string()),
    };

    let mode = match args.get("mode") {
        None | Some(Value::Null) => "working_tree",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return Err(
                "Invalid params: 'mode' must be one of \"working_tree\", \"staged\", or \"base_ref\""
                    .to_string(),
            );
        }
    };

    let base = match args.get("base") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err("Invalid params: 'base' must be a string".to_string()),
    };

    let target = match mode {
        "working_tree" => {
            if base.is_some() {
                return Err(
                    "Invalid params: 'base' is only allowed when mode is \"base_ref\" (set \"mode\": \"base_ref\")"
                        .to_string(),
                );
            }
            DiffTarget::WorkingTree
        }
        "staged" => {
            if base.is_some() {
                return Err(
                    "Invalid params: 'base' is only allowed when mode is \"base_ref\"".to_string(),
                );
            }
            DiffTarget::Staged
        }
        "base_ref" => {
            let Some(base_ref) = base.map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(
                    "Invalid params: 'base' must be a non-empty string when mode is \"base_ref\""
                        .to_string(),
                );
            };
            if base_ref.starts_with('-')
                || base_ref
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace() || c == '\0')
            {
                return Err(
                    "Invalid params: 'base' must be a valid git ref (cannot start with '-' or contain whitespace/control chars)"
                        .to_string(),
                );
            }
            DiffTarget::BaseRef {
                base: base_ref.to_string(),
            }
        }
        other => {
            return Err(format!(
                "Invalid params: unsupported mode {other:?}; expected \"working_tree\", \"staged\", or \"base_ref\""
            ));
        }
    };

    Ok((repo_path, target))
}

fn reject_unknown_keys(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("Invalid params: unknown argument field '{key}'"));
        }
    }
    Ok(())
}

fn serialize_tool_success<T: Serialize>(id: Value, report: &T) -> String {
    let structured = match serde_json::to_value(report) {
        Ok(val) => val,
        Err(err) => {
            return serialize_error(
                id,
                ERR_INTERNAL_ERROR,
                &format!("Failed to serialize tool output: {err}"),
            );
        }
    };

    let pretty = match serde_json::to_string_pretty(&structured) {
        Ok(text) => text,
        Err(err) => {
            return serialize_error(
                id,
                ERR_INTERNAL_ERROR,
                &format!("Failed to format tool output: {err}"),
            );
        }
    };

    serialize_result(
        id,
        json!({
            "content": [
                {
                    "type": "text",
                    "text": pretty
                }
            ],
            "structuredContent": structured,
            "isError": false
        }),
    )
}

fn serialize_tool_error(id: Value, message: &str) -> String {
    serialize_result(
        id,
        json!({
            "content": [
                {
                    "type": "text",
                    "text": message
                }
            ],
            "isError": true
        }),
    )
}

fn serialize_result(id: Value, result: Value) -> String {
    let payload = json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": result,
    });
    serde_json::to_string(&payload).unwrap_or_else(|_| {
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"Internal serialization error"}}"#
            .to_string()
    })
}

fn serialize_error(id: Value, code: i64, message: &str) -> String {
    let payload = json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    });
    serde_json::to_string(&payload).unwrap_or_else(|_| {
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"Internal serialization error"}}"#
            .to_string()
    })
}
