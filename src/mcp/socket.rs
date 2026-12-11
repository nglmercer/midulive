//! Puente Unix privado entre el proceso stdio y la app abierta.

use super::{Access, ToolResult, read_request, tools::Command};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

const SETUP_HINT: &str = "Open Midulive on the same profile with local capture enabled or --enable-mcp.";
const SOCKET_NAME: &str = "control.sock";
const CAPTURE_ON_START: &str = "capture-on-start";

pub(crate) struct Request {
    pub(crate) command: Command,
    pub(crate) reply: std::sync::mpsc::Sender<ToolResult>,
}

fn socket_dir() -> PathBuf {
    crate::config::Config::path().with_file_name("mcp")
}

pub(crate) fn capture_on_start() -> bool {
    capture_enabled(&socket_dir())
}

fn capture_enabled(dir: &Path) -> bool {
    fs::symlink_metadata(dir)
        .is_ok_and(|m| m.is_dir() && m.permissions().mode() & 0o077 == 0)
        && fs::symlink_metadata(dir.join(CAPTURE_ON_START)).is_ok_and(|m| m.is_file())
}

pub(super) fn call(name: &str, arguments: &Value) -> ToolResult {
    let path = socket_dir().join(SOCKET_NAME);
    call_app(&path, name, arguments).map_err(|error| format!("{error:#}"))?
}

fn call_app(socket: &Path, name: &str, arguments: &Value) -> Result<ToolResult> {
    let mut stream = UnixStream::connect(socket).context(SETUP_HINT)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    writeln!(stream, "{}", json!({"name":name,"arguments":arguments}))?;
    serde_json::from_reader(BufReader::new(stream)).context("Could not read Midulive's reply")
}

pub(crate) fn listen(access: Access) -> Result<async_channel::Receiver<Request>> {
    let (listener, lock) = bind(&socket_dir())?;
    let (tx, rx) = async_channel::bounded(1);
    std::thread::Builder::new()
        .name("midulive-mcp".into())
        .spawn(move || {
            let _lock = lock;
            for stream in listener.incoming() {
                let result = stream
                    .map_err(anyhow::Error::from)
                    .and_then(|stream| serve_call(stream, &tx, access));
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

    let socket = dir.join(SOCKET_NAME);
    match fs::symlink_metadata(&socket) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&socket)?,
        Ok(_) => anyhow::bail!("MCP socket path is occupied: {}", socket.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok((UnixListener::bind(socket)?, lock))
}

fn serve_call(
    mut stream: UnixStream,
    tx: &async_channel::Sender<Request>,
    access: Access,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut line = String::new();
    if read_request(&mut BufReader::new(&stream), &mut line)? {
        let result = match serde_json::from_str(&line) {
            Ok(command)
                if access == Access::Full || matches!(command, Command::CaptureCanvas { .. }) =>
            {
                let (reply, response) = std::sync::mpsc::channel();
                tx.send_blocking(Request { command, reply })?;
                response.recv()?
            }
            Ok(_) => Err("This Midulive profile only allows canvas capture".into()),
            Err(error) => Err(format!("Invalid tool arguments: {error}")),
        };
        serde_json::to_writer(&mut stream, &result)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{ToolOutput, handle, tools::CanvasName};

    #[test]
    fn capture_on_start_requires_a_private_profile_and_marker() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("mcp");
        assert!(!capture_enabled(&private));
        DirBuilder::new().mode(0o700).create(&private).unwrap();
        assert!(!capture_enabled(&private));
        File::create(private.join(CAPTURE_ON_START)).unwrap();
        assert!(capture_enabled(&private));
        fs::set_permissions(&private, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!capture_enabled(&private));
    }

    #[test]
    fn capture_socket_rejects_writes_even_without_the_stdio_filter() {
        let (client, server) = UnixStream::pair().unwrap();
        let (tx, rx) = async_channel::bounded(1);
        let app = std::thread::spawn(move || serve_call(server, &tx, Access::Capture));
        let mut client = client;
        writeln!(client, "{}", json!({"name":"set_scene","arguments":{"scene_id":"15"}})).unwrap();
        let result: ToolResult = serde_json::from_reader(client).unwrap();
        assert!(matches!(result, Err(e) if e.contains("only allows canvas capture")));
        app.join().unwrap().unwrap();
        assert!(rx.is_empty());
    }

    #[test]
    fn stdio_dispatches_a_tool_through_the_private_socket() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("mcp");
        let socket = private.join(SOCKET_NAME);
        let (listener, lock) = bind(&private).unwrap();
        assert!(bind(&private).is_err());
        let (tx, rx) = async_channel::bounded(1);
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                serve_call(stream.unwrap(), &tx, Access::Full).unwrap();
            }
            drop(lock);
        });
        let app = std::thread::spawn(move || {
            let request = rx.recv_blocking().unwrap();
            let Command::SetScene { scene_id } = request.command else {
                panic!("expected set_scene");
            };
            assert_eq!(scene_id, "15");
            request
                .reply
                .send(Ok(ToolOutput::Json(json!({"active_scene_id":"15"}))))
                .unwrap();
            let request = rx.recv_blocking().unwrap();
            assert!(matches!(
                request.command,
                Command::CaptureCanvas {
                    canvas: CanvasName::Vertical
                }
            ));
            request
                .reply
                .send(Ok(ToolOutput::Png {
                    png_base64: "iVBORw0KGgo=".into(),
                    width: 540,
                    height: 960,
                    canvas: "vertical".into(),
                }))
                .unwrap();
        });
        let invalid = handle(
            r#"{"jsonrpc":"2.0","id":"invalid","method":"tools/call","params":{"name":"set_scene","arguments":{"scene_id":15}}}"#,
            |name, args| call_app(&socket, name, args).unwrap(),
        ).unwrap();
        assert_eq!(invalid["result"]["isError"], true);

        let response = handle(
            r#"{"jsonrpc":"2.0","id":"switch","method":"tools/call","params":{"name":"set_scene","arguments":{"scene_id":"15"}}}"#,
            |name, args| call_app(&socket, name, args).unwrap(),
        ).unwrap();
        assert_eq!(response["id"], "switch");
        assert_eq!(
            response["result"]["content"][0]["text"],
            r#"{"active_scene_id":"15"}"#
        );
        let image = handle(
            r#"{"jsonrpc":"2.0","id":"capture","method":"tools/call","params":{"name":"capture_canvas","arguments":{"canvas":"vertical"}}}"#,
            |name, args| call_app(&socket, name, args).unwrap(),
        ).unwrap();
        let content = &image["result"]["content"];
        assert_eq!(
            content[0],
            json!({"type":"image","data":"iVBORw0KGgo=","mimeType":"image/png"})
        );
        assert_eq!(
            serde_json::from_str::<Value>(content[1]["text"].as_str().unwrap()).unwrap(),
            json!({"canvas":"vertical","width":540,"height":960})
        );
        server.join().unwrap();
        app.join().unwrap();
        assert!(
            bind(&private).is_ok(),
            "replaces a socket left behind on exit"
        );
    }
}
