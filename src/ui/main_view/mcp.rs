//! Aplica los comandos del MCP sobre el mismo estado que usa la interfaz.

use super::MainView;
use crate::config::{Canvas, Config, Source, SourceKind};
use crate::{engine::devices, mcp};
use anyhow::{Context as _, Result, bail, ensure};
use gpui_kit::{AppContext as _, Context};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn start(cx: &mut Context<MainView>) {
    let requests = match mcp::listen() {
        Ok(requests) => requests,
        Err(error) => {
            log::warn!("No se pudo habilitar MCP: {error:#}");
            return;
        }
    };
    cx.spawn(async move |main, cx| {
        while let Ok(mcp::Request {
            name,
            arguments,
            reply,
        }) = requests.recv().await
        {
            let result = match serde_json::from_value(json!({"name":name,"arguments":arguments})) {
                Ok(Command::ListCameras {}) => Ok(cx.background_spawn(async { cameras() }).await),
                Ok(command) => {
                    let command = cx
                        .background_spawn(async move { validate_content(command) })
                        .await;
                    command.and_then(|command| main.update(cx, |m, cx| command.apply(m, cx))?)
                }
                Err(error) => Err(anyhow::anyhow!("Invalid tool arguments: {error}")),
            };
            let _ = reply.send(result.map_err(|error| format!("{error:#}")));
        }
    })
    .detach();
}

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Command {
    GetState {},
    ListCameras {},
    SetScene {
        scene_id: String,
    },
    AddSource {
        scene_id: String,
        name: String,
        content: Content,
        layout: Option<LayoutPatch>,
    },
    UpdateSource {
        scene_id: String,
        source_id: String,
        name: Option<String>,
        content: Option<Content>,
        layout: Option<LayoutPatch>,
    },
}

impl Command {
    fn apply(self, main: &mut MainView, cx: &mut Context<MainView>) -> Result<Value> {
        let config = &mut main.config;
        match self {
            Self::GetState {} => Ok(state(config)),
            Self::ListCameras {} => unreachable!("camera listing runs in the background"),
            Self::SetScene { scene_id } => {
                let id = scene_id.parse().context("Invalid scene ID")?;
                ensure!(
                    config.scenes.iter().any(|scene| scene.id == id),
                    "Scene not found: {scene_id}"
                );
                main.select_scene(id, cx);
                Ok(json!({"active_scene_id":id.to_string()}))
            }
            Self::AddSource {
                scene_id,
                name,
                content,
                layout,
            } => {
                let id = scene_id.parse().context("Invalid scene ID")?;
                let mut source = config.new_source(source_name(&name)?, content.into_kind());
                if let Some(layout) = layout {
                    layout.apply(&mut source, config.vertical.enabled)?;
                }
                let result = source_info(&source, config.vertical.enabled);
                main.insert_source(id, source, cx)
                    .with_context(|| format!("Scene not found: {scene_id}"))?;
                Ok(result)
            }
            Self::UpdateSource {
                scene_id,
                source_id,
                name,
                content,
                layout,
            } => {
                let scene_id = scene_id.parse::<u64>().context("Invalid scene ID")?;
                let id = source_id.parse::<u64>().context("Invalid source ID")?;
                let vertical = config.vertical.enabled;
                let scene = config
                    .scenes
                    .iter_mut()
                    .find(|scene| scene.id == scene_id)
                    .with_context(|| format!("Scene not found: {scene_id}"))?;
                let source = scene
                    .sources
                    .iter_mut()
                    .find(|source| source.id == id)
                    .with_context(|| format!("Source not found in this scene: {source_id}"))?;
                let mut updated = source.clone();
                if let Some(name) = name {
                    updated.name = source_name(&name)?.to_owned();
                }
                if let Some(content) = content {
                    content.update(&mut updated.kind)?;
                }
                if let Some(layout) = layout {
                    layout.apply(&mut updated, vertical)?;
                }
                let result = source_info(&updated, vertical);
                if *source != updated {
                    *source = updated;
                    main.scene_changed(cx);
                }
                Ok(result)
            }
        }
    }
}

fn source_name(name: &str) -> Result<&str> {
    let name = name.trim();
    ensure!(!name.is_empty(), "Source name cannot be empty");
    Ok(name)
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Content {
    Camera {
        #[serde(default)]
        device_id: String,
    },
    Image {
        path: String,
    },
    Text {
        text: String,
    },
    Color {
        rgb: u32,
    },
}

fn validate_content(command: Command) -> Result<Command> {
    let content = match &command {
        Command::AddSource { content, .. } => Some(content),
        Command::UpdateSource { content, .. } => content.as_ref(),
        _ => None,
    };
    match content {
        Some(Content::Camera { device_id }) if !device_id.is_empty() => {
            ensure!(
                devices::list_cameras()
                    .iter()
                    .any(|camera| camera.id == *device_id),
                "Camera not found: {device_id}. Use list_cameras for connected devices."
            );
        }
        Some(Content::Image { path }) => {
            let path = Path::new(path);
            ensure!(
                path.is_absolute() && path.is_file(),
                "Expected an absolute path to a local image file"
            );
        }
        Some(Content::Text { text }) => {
            ensure!(text.chars().count() <= 1000, "Text exceeds 1000 characters")
        }
        Some(Content::Color { rgb }) => {
            ensure!(*rgb <= 0xffffff, "RGB must be between 0 and 16777215")
        }
        _ => {}
    }
    Ok(command)
}

impl Content {
    fn into_kind(self) -> SourceKind {
        match self {
            Self::Camera { device_id } => SourceKind::Camera { device_id },
            Self::Image { path } => SourceKind::Image { path },
            Self::Text { text } => SourceKind::Text {
                text,
                size: 96.,
                rgb: 0xffffff,
            },
            Self::Color { rgb } => SourceKind::Color { rgb },
        }
    }

    fn update(self, kind: &mut SourceKind) -> Result<()> {
        match (self, kind) {
            (Self::Camera { device_id }, SourceKind::Camera { device_id: current }) => {
                *current = device_id
            }
            (Self::Image { path }, SourceKind::Image { path: current }) => *current = path,
            (Self::Text { text }, SourceKind::Text { text: current, .. }) => *current = text,
            (Self::Color { rgb }, SourceKind::Color { rgb: current }) => *current = rgb,
            _ => bail!("Content kind must match the existing source"),
        }
        Ok(())
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CanvasName {
    #[default]
    Main,
    Vertical,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutPatch {
    #[serde(default)]
    canvas: CanvasName,
    x: Option<f32>,
    y: Option<f32>,
    width: Option<f32>,
    height: Option<f32>,
    visible: Option<bool>,
}

impl LayoutPatch {
    fn apply(self, source: &mut Source, vertical: bool) -> Result<()> {
        let canvas = match self.canvas {
            CanvasName::Main => Canvas::Main,
            CanvasName::Vertical if vertical => Canvas::Vertical,
            CanvasName::Vertical => bail!("The vertical canvas is disabled"),
        };
        let mut layout = source.layout(canvas);
        let before = layout;
        for (value, field, label, min) in [
            (self.x, &mut layout.x, "x", -32768.),
            (self.y, &mut layout.y, "y", -32768.),
            (self.width, &mut layout.w, "width", 1.),
            (self.height, &mut layout.h, "height", 1.),
        ] {
            if let Some(value) = value {
                ensure!(
                    (min..=32768.).contains(&value),
                    "{label} must be between {min} and 32768"
                );
                ensure!(!source.locked || *field == value, "Source is locked");
                *field = value;
            }
        }
        layout.visible = self.visible.unwrap_or(layout.visible);
        if layout != before {
            source.set_layout(canvas, layout);
        }
        Ok(())
    }
}

fn state(config: &Config) -> Value {
    let size = |canvas| {
        let (width, height) = config.canvas_size(canvas);
        json!({"width":width,"height":height})
    };
    let mut canvases = json!({"main":size(Canvas::Main)});
    if config.vertical.enabled {
        canvases["vertical"] = size(Canvas::Vertical);
    }
    let scenes: Vec<_> = config
        .scenes
        .iter()
        .map(|scene| {
            let sources: Vec<_> = scene
                .sources
                .iter()
                .map(|source| source_info(source, config.vertical.enabled))
                .collect();
            json!({"id":scene.id.to_string(),"name":scene.name,"sources":sources})
        })
        .collect();
    json!({"active_scene_id":config.active_scene().id.to_string(),"canvases":canvases,"scenes":scenes})
}

fn source_info(source: &Source, vertical: bool) -> Value {
    let layout = |canvas| {
        let layout = source.layout(canvas);
        json!({"x":layout.x,"y":layout.y,"width":layout.w,"height":layout.h,"visible":layout.visible})
    };
    let mut layouts = json!({"main":layout(Canvas::Main)});
    if vertical {
        layouts["vertical"] = layout(Canvas::Vertical);
    }
    let mut info = json!({
        "id":source.id.to_string(),"name":source.name,"type":source.kind.type_label(),"locked":source.locked,"layouts":layouts
    });
    let content = match &source.kind {
        SourceKind::Camera { device_id } => json!({"kind":"camera","device_id":device_id}),
        SourceKind::Image { path } => json!({"kind":"image","path":path}),
        SourceKind::Text { text, .. } => json!({"kind":"text","text":text}),
        SourceKind::Color { rgb } => json!({"kind":"color","rgb":rgb}),
        _ => return info,
    };
    info["content"] = content;
    info
}

fn cameras() -> Value {
    let mut cameras = vec![json!({"id":"","name":"System default"})];
    cameras.extend(
        devices::list_cameras()
            .into_iter()
            .map(|camera| json!({"id":camera.id,"name":camera.name})),
    );
    json!({"cameras":cameras})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Scene;
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn commands_edit_the_requested_scene_and_canvas(cx: &mut TestAppContext) {
        let (_, main) = crate::ui::ui_tests::open(cx);
        main.update(cx, |main, cx| {
            let previous = main.config.active_scene().id;
            let scene = Scene::new("Gameplay");
            let scene_id = scene.id.to_string();
            main.config.scenes.push(scene);
            main.config.vertical.enabled = true;
            main.vertical_changed(cx);
            let kind = SourceKind::Camera { device_id: "disconnected".into() };
            let mut camera = main.config.new_source("Camera", kind);
            for canvas in Canvas::ALL {
                let mut layout = camera.layout(canvas);
                layout.visible = false;
                camera.set_layout(canvas, layout);
            }
            let camera_id = camera.id.to_string();
            main.insert_source(previous, camera, cx).unwrap();

            let mut call = |name, arguments| {
                let command = serde_json::from_value(json!({"name": name, "arguments": arguments}))?;
                validate_content(command)?.apply(main, cx)
            };
            let added = call("add_source", json!({
                "scene_id":scene_id,"name":"Overlay","content":{"kind":"text","text":"En directo"},
                "layout":{"x":20,"y":30,"width":450,"height":70}
            })).unwrap();
            let source_id = added["id"].as_str().unwrap();
            let active = call("get_state", json!({})).unwrap();
            assert_eq!(active["active_scene_id"], previous.to_string());
            assert_eq!(added["layouts"]["main"], json!({"x":20.0,"y":30.0,"width":450.0,"height":70.0,"visible":true}));

            let camera = call("update_source", json!({
                "scene_id":previous.to_string(),"source_id":camera_id,"content":{"kind":"camera","device_id":""}
            })).unwrap();
            assert_eq!(camera["content"]["device_id"], "");
            assert_eq!(camera["layouts"]["main"]["visible"], false);
            call("set_scene", json!({"scene_id":scene_id})).unwrap();
            assert!(call("update_source", json!({
                "scene_id":scene_id,"source_id":source_id,"name":"Discarded","layout":{"width":0}
            })).is_err());
            let updated = call("update_source", json!({
                "scene_id":scene_id,"source_id":source_id,"content":{"kind":"text","text":"Volvemos pronto"},
                "layout":{"canvas":"vertical","x":34,"y":36,"width":190,"height":50,"visible":false}
            })).unwrap();
            assert_eq!(updated["name"], "Overlay");
            assert_eq!(updated["content"]["text"], "Volvemos pronto");
            assert_eq!(updated["layouts"]["main"], added["layouts"]["main"]);
            assert_eq!(updated["layouts"]["vertical"], json!({"x":34.0,"y":36.0,"width":190.0,"height":50.0,"visible":false}));
            let shown = call("update_source", json!({
                "scene_id":scene_id,"source_id":source_id,"layout":{"canvas":"vertical","visible":true}
            })).unwrap();
            assert_eq!(shown["layouts"]["vertical"]["visible"], true);
            assert_eq!(shown["layouts"]["vertical"]["x"].as_f64(), Some(34.0));
            assert_eq!(main.config.active_scene().id.to_string(), scene_id);
            let source = &main.config.active_scene().sources[0];
            assert!(source.layout(Canvas::Vertical).visible);
            assert!(source.layout(Canvas::Main).visible);
            main.engine.shutdown();
        });
    }
}
