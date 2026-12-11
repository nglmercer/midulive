//! MCP por stdio y puente privado hacia la instancia de Midulive abierta.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

const PROTOCOL_VERSION: &str = "2025-11-25";
const MAX_REQUEST: u64 = 64 * 1024;
const SETUP_HINT: &str = "Open Midulive with --enable-mcp on the same profile.";
static TOOLS: LazyLock<[Value; 5]> = LazyLock::new(tools);

pub type ToolResult = std::result::Result<Value, String>;
pub struct Request {
    pub name: String,
    pub arguments: Value,
    pub reply: std::sync::mpsc::Sender<ToolResult>,
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object", "properties":properties, "required":required, "additionalProperties":false})
}

fn tools() -> [Value; 5] {
    let layout = schema(
        json!({
            "canvas":{"type":"string","enum":["main","vertical"],"default":"main"},
            "x":{"type":"number","minimum":-32768,"maximum":32768},
            "y":{"type":"number","minimum":-32768,"maximum":32768},
            "width":{"type":"number","minimum":1,"maximum":32768},
            "height":{"type":"number","minimum":1,"maximum":32768},
            "visible":{"type":"boolean"}
        }),
        &[],
    );
    let content = json!({"type":"object", "oneOf":[
        schema(json!({"kind":{"enum":["camera"]},"device_id":{"type":"string","description":"ID from list_cameras. Empty or omitted selects the system default."}}), &["kind"]),
        schema(json!({"kind":{"enum":["image"]},"path":{"type":"string","description":"Absolute path to a local image."}}), &["kind","path"]),
        schema(json!({"kind":{"enum":["text"]},"text":{"type":"string","maxLength":1000}}), &["kind","text"]),
        schema(json!({"kind":{"enum":["color"]},"rgb":{"type":"integer","minimum":0,"maximum":0xffffff}}), &["kind","rgb"])
    ]});
    let tool = |name, description, input_schema| json!({"name":name,"description":description,"inputSchema":input_schema});
    [
        tool(
            "get_state",
            "List scenes, the active scene, sources and their layouts in canvas pixels.",
            schema(json!({}), &[]),
        ),
        tool(
            "list_cameras",
            "List local camera device IDs, including the system default.",
            schema(json!({}), &[]),
        ),
        tool(
            "set_scene",
            "Switch the active scene in Midulive. This changes the live output when streaming.",
            schema(json!({"scene_id":{"type":"string"}}), &["scene_id"]),
        ),
        tool(
            "add_source",
            "Add a camera, image, text or solid color to a scene. Layout uses canvas pixels from the top left. The source starts visible unless specified.",
            schema(
                json!({"scene_id":{"type":"string"},"name":{"type":"string","minLength":1},"content":content,"layout":layout}),
                &["scene_id", "name", "content"],
            ),
        ),
        tool(
            "update_source",
            "Rename, change content of the same kind, move, resize, hide or show a source. Layout changes apply to the specified canvas (main by default). Omitted fields keep their values.",
            schema(
                json!({"scene_id":{"type":"string"},"source_id":{"type":"string"},"name":{"type":"string","minLength":1},"content":content,"layout":layout}),
                &["scene_id", "source_id"],
            ),
        ),
    ]
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn handle(line: &str, call: impl FnOnce(&str, &Value) -> ToolResult) -> Option<Value> {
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
        "tools/list" => json!({"tools":*TOOLS}),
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
            if !TOOLS.iter().any(|tool| tool["name"] == name) {
                return Some(rpc_error(id, -32602, "Unknown tool"));
            }
            match call(name, &arguments) {
                Ok(value) => json!({"content":[{"type":"text","text":value.to_string()}]}),
                Err(error) => json!({"content":[{"type":"text","text":error}],"isError":true}),
            }
        }
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

pub fn run_stdio() -> Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = String::new();
    while read_request(&mut input, &mut line)? {
        if let Some(response) = handle(&line, |name, arguments| {
            let path = socket_dir().join("control.sock");
            call_app(&path, name, arguments).map_err(|error| format!("{error:#}"))?
        }) {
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

fn socket_dir() -> PathBuf {
    crate::config::Config::path().with_file_name("mcp")
}

fn call_app(socket: &Path, name: &str, arguments: &Value) -> Result<ToolResult> {
    let mut stream = UnixStream::connect(socket).context(SETUP_HINT)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    writeln!(stream, "{}", json!({"name":name,"arguments":arguments}))?;
    serde_json::from_reader(BufReader::new(stream)).context("Could not read Midulive's reply")
}

pub fn listen() -> Result<async_channel::Receiver<Request>> {
    let (listener, lock) = bind(&socket_dir())?;
    let (tx, rx) = async_channel::bounded(1);
    std::thread::Builder::new()
        .name("midulive-mcp".into())
        .spawn(move || {
            let _lock = lock;
            for stream in listener.incoming() {
                let result = stream
                    .map_err(anyhow::Error::from)
                    .and_then(|stream| serve_call(stream, &tx));
                if tx.is_closed() {
                    break;
                }
                if let Err(error) = result {
                    log::debug!("MCP: {error:#}");
                }
            }
        })?;
    Ok(rx)
}

fn bind(dir: &Path) -> Result<(UnixListener, File)> {
    if let Err(error) = DirBuilder::new().recursive(true).mode(0o700).create(dir) {
        return Err(error).context("Could not create the MCP socket directory");
    }
    let metadata = fs::symlink_metadata(dir)?;
    anyhow::ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
        "MCP socket directory must be private: {}",
        dir.display()
    );
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("lock"))?;
    lock.try_lock()
        .context("Another Midulive instance already has MCP enabled for this profile")?;

    let socket = dir.join("control.sock");
    match fs::symlink_metadata(&socket) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&socket)?,
        Ok(_) => anyhow::bail!("MCP socket path is occupied: {}", socket.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok((UnixListener::bind(socket)?, lock))
}

fn serve_call(mut stream: UnixStream, tx: &async_channel::Sender<Request>) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut line = String::new();
    if read_request(&mut BufReader::new(&stream), &mut line)? {
        let message: Value = serde_json::from_str(&line)?;
        let name = message["name"]
            .as_str()
            .context("Missing tool name")?
            .to_owned();
        let arguments = message
            .get("arguments")
            .cloned()
            .context("Missing arguments")?;
        let (reply, response) = std::sync::mpsc::channel();
        tx.send_blocking(Request {
            name,
            arguments,
            reply,
        })?;
        serde_json::to_writer(&mut stream, &response.recv()?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_dispatches_a_tool_through_the_private_socket() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("mcp");
        let socket = private.join("control.sock");
        let (listener, lock) = bind(&private).unwrap();
        assert!(bind(&private).is_err());
        let (tx, rx) = async_channel::bounded(1);
        let server = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            serve_call(stream, &tx).unwrap();
            drop(lock);
        });
        let app = std::thread::spawn(move || {
            let request = rx.recv_blocking().unwrap();
            assert_eq!(request.name, "set_scene");
            assert_eq!(request.arguments, json!({"scene_id":"15"}));
            request
                .reply
                .send(Ok(json!({"active_scene_id":"15"})))
                .unwrap();
        });
        let response = handle(
            r#"{"jsonrpc":"2.0","id":"switch","method":"tools/call","params":{"name":"set_scene","arguments":{"scene_id":"15"}}}"#,
            |name, args| call_app(&socket, name, args).unwrap(),
        ).unwrap();
        assert_eq!(response["id"], "switch");
        assert_eq!(
            response["result"]["content"][0]["text"],
            r#"{"active_scene_id":"15"}"#
        );
        server.join().unwrap();
        app.join().unwrap();
        assert!(
            bind(&private).is_ok(),
            "replaces a socket left behind on exit"
        );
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
        assert_eq!(response["result"]["tools"].as_array().unwrap().len(), 5);
        let response = handle(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_state"}}"#,
            |_, _| Err(SETUP_HINT.into()),
        )
        .unwrap();
        assert_eq!(response["result"]["isError"], true);
    }
}
