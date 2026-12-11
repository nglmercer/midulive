//! MCP por stdio. Cada llamada se envía a la instancia de Midulive abierta.

mod socket;
pub(crate) mod tools;

pub(crate) use socket::{Request, capture_on_start, listen};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, BufRead, Read, Write};
use tools::DEFINITIONS;

const PROTOCOL_VERSION: &str = "2025-11-25";
const MAX_REQUEST: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Capture,
    Full,
}

impl Access {
    fn allows(self, name: &str) -> bool {
        self == Self::Full || name == "capture_canvas"
    }
}

// Las respuestas JSON conservan su formato en el socket privado.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum ToolOutput {
    Png {
        png_base64: String,
        width: usize,
        height: usize,
        canvas: String,
    },
    Json(Value),
}

type ToolResult = std::result::Result<ToolOutput, String>;

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

#[cfg(test)]
fn handle(line: &str, call: impl FnOnce(&str, &Value) -> ToolResult) -> Option<Value> {
    handle_with_access(line, Access::Full, call)
}

fn handle_with_access(
    line: &str,
    access: Access,
    call: impl FnOnce(&str, &Value) -> ToolResult,
) -> Option<Value> {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return Some(rpc_error(&Value::Null, -32700, "Parse error"));
    };
    let id = &message["id"];
    let method = message["method"].as_str();
    if message["jsonrpc"] != "2.0" || method.is_none() {
        return Some(rpc_error(id, -32600, "Invalid request"));
    }
    message.get("id")?;
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return Some(rpc_error(&Value::Null, -32600, "Invalid request ID"));
    }
    let params = &message["params"];
    let result = match method? {
        "initialize" => {
            let Some(version) = params["protocolVersion"].as_str() else {
                return Some(rpc_error(id, -32602, "Expected protocolVersion"));
            };
            let version = match version {
                "2024-11-05" | "2025-03-26" | "2025-06-18" => version,
                _ => PROTOCOL_VERSION,
            };
            json!({
                "protocolVersion":version,"capabilities":{"tools":{}},
                "serverInfo":{"name":"midulive","version":env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => json!({}),
        "tools/list" => {
            let tools: Vec<_> = DEFINITIONS.iter()
                .filter(|tool| tool["name"].as_str().is_some_and(|name| access.allows(name)))
                .collect();
            json!({"tools":tools})
        }
        "tools/call" => {
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let Some(name) = params["name"].as_str().filter(|_| arguments.is_object()) else {
                return Some(rpc_error(
                    id,
                    -32602,
                    "Expected a tool name and an arguments object",
                ));
            };
            if !access.allows(name) || !DEFINITIONS.iter().any(|tool| tool["name"] == name) {
                return Some(rpc_error(id, -32602, "Unknown tool"));
            }
            match call(name, &arguments) {
                Ok(ToolOutput::Json(value)) => {
                    json!({"content":[{"type":"text","text":value.to_string()}]})
                }
                Ok(ToolOutput::Png {
                    png_base64,
                    width,
                    height,
                    canvas,
                }) => {
                    let description =
                        json!({"canvas":canvas,"width":width,"height":height}).to_string();
                    json!({"content":[
                        {"type":"image","data":png_base64,"mimeType":"image/png"},
                        {"type":"text","text":description}
                    ]})
                }
                Err(error) => json!({"content":[{"type":"text","text":error}],"isError":true}),
            }
        }
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

pub(crate) fn run_stdio(access: Access) -> Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = String::new();
    while read_request(&mut input, &mut line)? {
        if let Some(response) = handle_with_access(&line, access, socket::call) {
            writeln!(output, "{response}")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn read_request(input: &mut impl BufRead, line: &mut String) -> io::Result<bool> {
    line.clear();
    let size = input.take(MAX_REQUEST + 1).read_line(line)?;
    if size as u64 > MAX_REQUEST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MCP request exceeds 64 KiB",
        ));
    }
    Ok(size != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_only_stdio_advertises_only_capture_and_rejects_edits() {
        let no_call = |_: &str, _: &Value| panic!("unexpected app call");
        let list = handle_with_access(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            Access::Capture,
            no_call,
        ).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "capture_canvas");
        let edit = handle_with_access(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"set_scene","arguments":{"scene_id":"1"}}}"#,
            Access::Capture,
            no_call,
        ).unwrap();
        assert_eq!(edit["error"]["code"], -32602);
    }

    #[test]
    fn initializes_and_lists_tools_without_an_app_connection() {
        let local_only = |_: &str, _: &Value| panic!("unexpected app call");
        let response = handle(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            local_only,
        ).unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
        assert!(
            handle(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                local_only
            )
            .is_none()
        );
        let response = handle(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            local_only,
        )
        .unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 10);
        for name in [
            "update_sources",
            "reorder_sources",
            "get_info",
            "revert_changes",
            "capture_canvas",
        ] {
            assert!(tools.iter().any(|tool| tool["name"] == name));
        }
        let response = handle(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_state"}}"#,
            |_, _| Err("Midulive unavailable".into()),
        )
        .unwrap();
        assert_eq!(response["result"]["isError"], true);
    }
}
