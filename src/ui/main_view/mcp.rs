//! Aplica los comandos del MCP sobre el mismo estado que usa la interfaz.

use super::MainView;
use crate::config::{Canvas, Config, Scene, Source, SourceKind};
use crate::engine::{DestState, Engine, Stats};
use crate::mcp::tools::{
    CanvasName, Command, Content, LayoutPatch, MAX_LAYOUT, MAX_RGB, MAX_TEXT_CHARS, MIN_POSITION,
    MIN_SIZE, SourceUpdate,
};
use crate::{engine::devices, mcp};
use anyhow::{Context as _, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gpui_kit::{AppContext as _, Context};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

pub(super) fn start(cx: &mut Context<MainView>, access: mcp::Access) {
    let requests = match mcp::listen(access) {
        Ok(requests) => requests,
        Err(error) => {
            log::warn!("No se pudo habilitar MCP: {error:#}");
            return;
        }
    };
    cx.spawn(async move |main, cx| {
        while let Ok(mcp::Request { command, reply }) = requests.recv().await {
            let result = match command {
                Command::ListCameras {} => Ok(mcp::ToolOutput::Json(
                    cx.background_spawn(async { cameras() }).await,
                )),
                Command::CaptureCanvas { canvas } => match main.update(cx, |m, _| m.engine.clone())
                {
                    Ok(engine) => {
                        cx.background_spawn(async move { capture_canvas(&engine, canvas) })
                            .await
                    }
                    Err(error) => Err(error),
                },
                command => {
                    let command = cx
                        .background_spawn(async move { validate_content(command) })
                        .await;
                    command
                        .and_then(|command| main.update(cx, |m, cx| command.apply(m, cx))?)
                        .map(mcp::ToolOutput::Json)
                }
            };
            let _ = reply.send(result.map_err(|error| format!("{error:#}")));
        }
    })
    .detach();
}

fn capture_canvas(engine: &Engine, canvas: CanvasName) -> Result<mcp::ToolOutput> {
    let (canvas, label) = match canvas {
        CanvasName::Main => (Canvas::Main, "main"),
        CanvasName::Vertical => (Canvas::Vertical, "vertical"),
    };
    let frame = engine.capture_preview(canvas)?;
    let png = platform::ci::png_bytes(&frame)
        .map_err(|error| anyhow::anyhow!("Could not encode the canvas image: {error}"))?;
    Ok(mcp::ToolOutput::Png {
        png_base64: STANDARD.encode(png),
        width: frame.width(),
        height: frame.height(),
        canvas: label.into(),
    })
}

impl Command {
    fn apply(self, main: &mut MainView, cx: &mut Context<MainView>) -> Result<Value> {
        if matches!(
            self,
            Self::SetScene { .. }
                | Self::AddSource { .. }
                | Self::UpdateSource { .. }
                | Self::UpdateSources { .. }
                | Self::ReorderSources { .. }
        ) {
            ensure!(
                main.drag.is_none(),
                "Finish the source drag before editing through MCP"
            );
            main.history
                .record(&main.config.scenes, main.config.active_scene, false);
        }
        let config = &mut main.config;
        match self {
            Self::GetState {} => Ok(state(config)),
            Self::GetInfo {} => Ok(info(main, &main.engine.output_stats())),
            Self::ListCameras {} => unreachable!("camera listing runs in the background"),
            Self::CaptureCanvas { .. } => unreachable!("canvas capture runs in the background"),
            Self::RevertChanges {} => {
                ensure!(
                    can_revert(main),
                    "The latest scene or source edit cannot be reverted through MCP"
                );
                let step = main.history.undo().context("No MCP edit to revert")?;
                main.restore(step, true, cx);
                Ok(
                    json!({"reverted":true,"active_scene_id":main.config.active_scene().id.to_string()}),
                )
            }
            Self::SetScene { scene_id } => {
                let id = scene_id.parse().context("Invalid scene ID")?;
                ensure!(
                    config.scenes.iter().any(|scene| scene.id == id),
                    "Scene not found: {scene_id}"
                );
                if main.set_active_scene(id) {
                    main.mcp_scene_changed(cx);
                }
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
                main.insert_source(id, source)
                    .with_context(|| format!("Scene not found: {scene_id}"))?;
                main.mcp_scene_changed(cx);
                Ok(result)
            }
            Self::UpdateSource {
                scene_id,
                source_id,
                name,
                content,
                layout,
            } => {
                let vertical = config.vertical.enabled;
                let scene = find_scene(config, &scene_id)?;
                let update = SourceUpdate {
                    source_id,
                    name,
                    content,
                    layout,
                };
                let (source, changed) = update.apply(scene, vertical)?;
                let result = source_info(source, vertical);
                if changed {
                    main.mcp_scene_changed(cx);
                }
                Ok(result)
            }
            Self::UpdateSources { scene_id, updates } => {
                let vertical = config.vertical.enabled;
                let scene = find_scene(config, &scene_id)?;
                let mut staged = scene.clone();
                for (index, update) in updates.into_iter().enumerate() {
                    update
                        .apply(&mut staged, vertical)
                        .with_context(|| format!("Source update {} failed", index + 1))?;
                }
                let result = scene_info(&staged, vertical);
                if scene.sources != staged.sources {
                    scene.sources = staged.sources;
                    main.mcp_scene_changed(cx);
                }
                Ok(result)
            }
            Self::ReorderSources {
                scene_id,
                source_ids,
            } => {
                let vertical = config.vertical.enabled;
                let scene = find_scene(config, &scene_id)?;
                let changed = reorder_sources(scene, &source_ids)?;
                let result = scene_info(scene, vertical);
                if changed {
                    main.mcp_scene_changed(cx);
                }
                Ok(result)
            }
        }
    }
}

fn can_revert(main: &MainView) -> bool {
    main.drag.is_none()
        && main
            .history
            .can_revert_mcp(&main.config.scenes, main.config.active_scene)
}

fn info(main: &MainView, stats: &Stats) -> Value {
    let config = &main.config;
    let scene = config.active_scene();
    let destinations: Vec<_> = config
        .destinations
        .iter()
        .filter_map(|dest| {
            let stat = stats.dests.iter().find(|stat| stat.id == dest.id);
            if !dest.enabled && stat.is_none() {
                return None;
            }
            let state = match stat.and_then(|stat| stat.state.as_ref()) {
                Some(DestState::Connecting) => "connecting",
                Some(DestState::Live) => "live",
                Some(DestState::Reconnecting { .. }) => "reconnecting",
                Some(DestState::Failed(_)) => "failed",
                Some(DestState::Stopped) => "stopped",
                None if config.automatic_tiktok(dest) && main.tiktok.preparing() => "preparing",
                None if !config.destination_ready(dest) => "not_configured",
                None => "idle",
            };
            Some(json!({
                "id":dest.id.to_string(),"name":dest.name,"platform":dest.platform,
                "enabled":dest.enabled,"state":state,"test_mode":dest.test_mode(),"kbps":stat.map(|stat| stat.kbps)
            }))
        })
        .collect();
    json!({
        "active_scene":{"id":scene.id.to_string(),"name":scene.name},
        "streaming":stats.streaming,"stream_seconds":stats.stream_secs,
        "recording":stats.recording,"record_seconds":stats.record_secs,
        "destinations":destinations,"can_revert_changes":can_revert(main)
    })
}

fn find_scene<'a>(config: &'a mut Config, scene_id: &str) -> Result<&'a mut Scene> {
    let id = scene_id.parse::<u64>().context("Invalid scene ID")?;
    config
        .scenes
        .iter_mut()
        .find(|scene| scene.id == id)
        .with_context(|| format!("Scene not found: {scene_id}"))
}

impl SourceUpdate {
    fn apply(self, scene: &mut Scene, vertical: bool) -> Result<(&Source, bool)> {
        let id = self.source_id.parse::<u64>().context("Invalid source ID")?;
        let source = scene
            .sources
            .iter_mut()
            .find(|source| source.id == id)
            .with_context(|| format!("Source not found in this scene: {}", self.source_id))?;
        let mut updated = source.clone();
        if let Some(name) = self.name {
            updated.name = source_name(&name)?.to_owned();
        }
        if let Some(content) = self.content {
            content.update(&mut updated.kind)?;
        }
        if let Some(layout) = self.layout {
            layout.apply(&mut updated, vertical)?;
        }
        let changed = *source != updated;
        if changed {
            *source = updated;
        }
        Ok((source, changed))
    }
}

fn reorder_sources(scene: &mut Scene, source_ids: &[String]) -> Result<bool> {
    let mut positions = HashMap::with_capacity(source_ids.len());
    for (index, source_id) in source_ids.iter().enumerate() {
        let id = source_id
            .parse::<u64>()
            .with_context(|| format!("Invalid source ID: {source_id}"))?;
        ensure!(
            positions.insert(id, index).is_none(),
            "Duplicate source ID: {source_id}"
        );
    }
    ensure!(
        positions.len() == scene.sources.len()
            && scene
                .sources
                .iter()
                .all(|source| positions.contains_key(&source.id)),
        "Provide every source ID in scene {} exactly once. Use get_state for the current list.",
        scene.id
    );
    let changed = scene
        .sources
        .iter()
        .enumerate()
        .any(|(index, source)| positions[&source.id] != index);
    if changed {
        scene.sources.sort_by_key(|source| positions[&source.id]);
    }
    Ok(changed)
}

fn source_name(name: &str) -> Result<&str> {
    let name = name.trim();
    ensure!(!name.is_empty(), "Source name cannot be empty");
    Ok(name)
}

fn validate_content(command: Command) -> Result<Command> {
    match &command {
        Command::AddSource { content, .. }
        | Command::UpdateSource {
            content: Some(content),
            ..
        } => content.validate()?,
        Command::UpdateSources { updates, .. } => {
            ensure!(!updates.is_empty(), "Provide at least one source update");
            for (index, update) in updates.iter().enumerate() {
                if let Some(content) = &update.content {
                    content
                        .validate()
                        .with_context(|| format!("Source update {} failed", index + 1))?;
                }
            }
        }
        _ => {}
    }
    Ok(command)
}

impl Content {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Camera { device_id } if !device_id.is_empty() => {
                ensure!(
                    devices::list_cameras()
                        .iter()
                        .any(|camera| camera.id == *device_id),
                    "Camera not found: {device_id}. Use list_cameras for connected devices."
                );
            }
            Self::Image { path } => {
                let path = Path::new(path);
                ensure!(
                    path.is_absolute() && path.is_file(),
                    "Expected an absolute path to a local image file"
                );
            }
            Self::Text { text } => ensure!(
                text.chars().count() <= MAX_TEXT_CHARS,
                "Text exceeds {MAX_TEXT_CHARS} characters"
            ),
            Self::Color { rgb } => ensure!(*rgb <= MAX_RGB, "RGB must be between 0 and {MAX_RGB}"),
            _ => {}
        }
        Ok(())
    }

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
            (self.x, &mut layout.x, "x", MIN_POSITION),
            (self.y, &mut layout.y, "y", MIN_POSITION),
            (self.width, &mut layout.w, "width", MIN_SIZE),
            (self.height, &mut layout.h, "height", MIN_SIZE),
        ] {
            if let Some(value) = value {
                ensure!(
                    (min as f32..=MAX_LAYOUT as f32).contains(&value),
                    "{label} must be between {min} and {MAX_LAYOUT}"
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
        .map(|scene| scene_info(scene, config.vertical.enabled))
        .collect();
    json!({"active_scene_id":config.active_scene().id.to_string(),"canvases":canvases,"scenes":scenes})
}

fn scene_info(scene: &Scene, vertical: bool) -> Value {
    let sources: Vec<_> = scene
        .sources
        .iter()
        .map(|source| source_info(source, vertical))
        .collect();
    json!({"id":scene.id.to_string(),"name":scene.name,"sources":sources})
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
    use gpui_kit::TestAppContext;

    #[test]
    fn captures_a_fresh_native_frame_of_the_hidden_vertical_canvas() {
        use std::time::Duration;

        let mut config = Config::default();
        config.audio.mic_enabled = false;
        config.audio.system_enabled = false;
        config.vertical.enabled = true;
        config.vertical.width = 90;
        config.vertical.height = 160;
        let source = config.new_source("Fill", SourceKind::Color { rgb: 0x00ff00 });
        config.active_scene_mut().sources.push(source);
        let (engine, _) = Engine::new(&config);
        while engine.preview_visible() {
            std::thread::sleep(Duration::from_millis(25));
        }
        let before = capture_canvas(&engine, CanvasName::Vertical);
        config.active_scene_mut().sources[0].kind = SourceKind::Color { rgb: 0xff0000 };
        engine.set_scene(config.active_scene());
        let after = capture_canvas(&engine, CanvasName::Vertical);
        engine.set_vertical(None);
        let disabled = capture_canvas(&engine, CanvasName::Vertical);
        engine.shutdown();

        let png = |result: Result<mcp::ToolOutput>| {
            let mcp::ToolOutput::Png {
                png_base64,
                width,
                height,
                canvas,
            } = result.unwrap()
            else {
                panic!("expected a canvas image");
            };
            assert_eq!((width, height, canvas.as_str()), (90, 160, "vertical"));
            let bytes = STANDARD.decode(png_base64).unwrap();
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
            bytes
        };
        let before = png(before);
        let after = png(after);
        assert_ne!(before, after);
        #[cfg(target_os = "linux")]
        {
            let before = image::load_from_memory(&before).unwrap().to_rgb8();
            let after = image::load_from_memory(&after).unwrap().to_rgb8();
            let [r, g, b] = before.get_pixel(45, 80).0;
            assert!(
                g > 200 && r < 35 && b < 35,
                "unexpected original color: {r}, {g}, {b}"
            );
            let [r, g, b] = after.get_pixel(45, 80).0;
            assert!(
                r > 200 && g < 35 && b < 35,
                "unexpected updated color: {r}, {g}, {b}"
            );
        }
        assert!(
            disabled
                .err()
                .unwrap()
                .to_string()
                .contains("vertical canvas is disabled")
        );
    }

    fn request(
        main: &mut MainView,
        cx: &mut Context<MainView>,
        name: &str,
        arguments: Value,
    ) -> Result<Value> {
        let message = json!({"name":name,"arguments":arguments});
        let command = serde_json::from_str(&message.to_string())?;
        validate_content(command)?.apply(main, cx)
    }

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
            main.insert_source(previous, camera).unwrap();
            main.scene_changed(cx);

            let mut call = |name, arguments| request(main, cx, name, arguments);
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

    #[gpui_kit::test]
    fn batch_source_updates_are_atomic_and_undo_together(cx: &mut TestAppContext) {
        let (_, main) = crate::ui::ui_tests::open(cx);
        main.update(cx, |main, cx| {
            main.config.vertical.enabled = true;
            main.vertical_changed(cx);
            let scene_id = main.config.active_scene().id;
            let first = main.add_source("First".into(), SourceKind::Color { rgb: 0x113355 }, cx);
            let mut second = main
                .config
                .new_source("Second", SourceKind::Color { rgb: 0x557799 });
            for canvas in Canvas::ALL {
                let mut layout = second.layout(canvas);
                layout.visible = false;
                second.set_layout(canvas, layout);
            }
            let second = main.insert_source(scene_id, second).unwrap();
            main.scene_changed(cx);
            let before = main.config.active_scene().clone();
            let first_id = first.to_string();
            let second_id = second.to_string();
            let scene_id = scene_id.to_string();

            let invalid = request(
                main,
                cx,
                "update_sources",
                json!({
                    "scene_id":scene_id,"updates":[
                        {"source_id":first_id,"layout":{"visible":false}},
                        {"source_id":second_id,"layout":{"width":0}}
                    ]
                }),
            )
            .unwrap_err();
            assert!(format!("{invalid:#}").contains("Source update 2 failed"));
            assert_eq!(main.config.active_scene(), &before);

            let batch = json!({"scene_id":scene_id,"updates":[
                {"source_id":first_id,"layout":{"visible":false}},
                {"source_id":first_id,"layout":{"canvas":"vertical","visible":false}},
                {"source_id":second_id,"layout":{"visible":true}},
                {"source_id":second_id,"layout":{"canvas":"vertical","visible":true}}
            ]});
            let changed = request(main, cx, "update_sources", batch.clone()).unwrap();
            for canvas in ["main", "vertical"] {
                assert_eq!(changed["sources"][0]["layouts"][canvas]["visible"], false);
                assert_eq!(changed["sources"][1]["layouts"][canvas]["visible"], true);
            }
            assert_eq!(request(main, cx, "update_sources", batch).unwrap(), changed);
            assert_eq!(
                request(main, cx, "get_info", json!({})).unwrap()["can_revert_changes"],
                true
            );
            assert_eq!(
                request(main, cx, "revert_changes", json!({})).unwrap()["reverted"],
                true
            );
            assert!(request(main, cx, "revert_changes", json!({})).is_err());
            assert_eq!(main.config.active_scene(), &before);
            main.engine.shutdown();
        });
    }

    #[gpui_kit::test]
    fn revert_preserves_the_live_scene_and_rejects_newer_manual_edits(cx: &mut TestAppContext) {
        let (_, main) = crate::ui::ui_tests::open(cx);
        main.update(cx, |main, cx| {
            let on_air = main.config.active_scene().id;
            let inactive = Scene::new("Inactive");
            let inactive_id = inactive.id;
            main.config.scenes.push(inactive);
            main.scene_changed(cx);
            let request_add = json!({
                "scene_id":inactive_id.to_string(),"name":"Overlay","content":{"kind":"color","rgb":42}
            });
            request(main, cx, "add_source", request_add).unwrap();
            request(main, cx, "revert_changes", json!({})).unwrap();
            assert!(main.config.scenes[1].sources.is_empty());
            assert_eq!(main.config.active_scene().id, on_air);

            let switch = json!({"scene_id":inactive_id.to_string()});
            request(main, cx, "set_scene", switch.clone()).unwrap();
            assert_eq!(main.config.active_scene().id, inactive_id);
            request(main, cx, "revert_changes", json!({})).unwrap();
            assert_eq!(main.config.active_scene().id, on_air);
            main.redo(cx);
            assert_eq!(main.config.active_scene().id, inactive_id);
            assert!(request(main, cx, "revert_changes", json!({})).is_err());
            main.undo(cx);
            assert_eq!(main.config.active_scene().id, on_air);

            let id = main.add_source("Camera overlay".into(), SourceKind::Color { rgb: 0x123456 }, cx);
            request(main, cx, "update_source", json!({
                "scene_id":on_air.to_string(),"source_id":id.to_string(),"layout":{"visible":false}
            })).unwrap();
            main.source_mut(id).unwrap().name = "Manual rename".into();
            main.scene_changed(cx);
            let status = request(main, cx, "get_info", json!({})).unwrap();
            assert_eq!(status["can_revert_changes"], false);
            assert!(request(main, cx, "revert_changes", json!({})).is_err());
            assert_eq!(main.source(id).unwrap().name, "Manual rename");
            assert!(!main.source(id).unwrap().visible);
            main.engine.shutdown();
        });
    }

    #[gpui_kit::test]
    fn get_info_reports_safe_destination_status(cx: &mut TestAppContext) {
        use crate::{config::Platform, engine::DestStats};

        let (_, main) = crate::ui::ui_tests::open(cx);
        main.update(cx, |main, cx| {
            let twitch = main
                .config
                .destinations
                .iter_mut()
                .find(|dest| dest.platform == Platform::Twitch)
                .unwrap();
            twitch.enabled = true;
            twitch.bandwidth_test = true;
            twitch.server = "rtmps://stream.invalid/app".into();
            twitch.key = "private-key".into();
            let id = twitch.id;
            let idle = request(main, cx, "get_info", json!({})).unwrap();
            assert_eq!(idle["streaming"], false);
            assert_eq!(idle["recording"], false);
            assert_eq!(idle["destinations"].as_array().unwrap().len(), 1);
            assert_eq!(idle["destinations"][0]["state"], "idle");

            let stats = Stats {
                streaming: true,
                recording: true,
                stream_secs: 120,
                record_secs: 80,
                dests: vec![DestStats {
                    id,
                    kbps: 3200,
                    state: Some(DestState::Reconnecting {
                        attempt: 3,
                        error: "private-key".into(),
                    }),
                    ..DestStats::default()
                }],
                ..Stats::default()
            };
            let active = info(main, &stats);
            assert_eq!(active["stream_seconds"], 120);
            assert_eq!(active["record_seconds"], 80);
            assert_eq!(active["destinations"][0]["state"], "reconnecting");
            assert_eq!(active["destinations"][0]["test_mode"], true);
            assert_eq!(active["destinations"][0]["kbps"], 3200);
            let response = active.to_string();
            assert!(!response.contains("private-key"));
            assert!(!response.contains("stream.invalid"));
            main.engine.shutdown();
        });
    }

    #[gpui_kit::test]
    fn layer_order_requires_a_complete_permutation(cx: &mut TestAppContext) {
        let (_, main) = crate::ui::ui_tests::open(cx);
        main.update(cx, |main, cx| {
            let scene_id = main.config.active_scene().id.to_string();
            let [a, b, c] = ["First", "Second", "Third"].map(|name| {
                main.add_source(name.into(), SourceKind::Color { rgb: 0x113355 }, cx)
                    .to_string()
            });
            let before = main.config.active_scene().clone();
            for invalid in [json!([a, b]), json!([a, b, b]), json!([a, b, "0"])] {
                assert!(
                    request(
                        main,
                        cx,
                        "reorder_sources",
                        json!({"scene_id":scene_id,"source_ids":invalid})
                    )
                    .is_err()
                );
                assert_eq!(main.config.active_scene(), &before);
            }

            let order = json!({"scene_id":scene_id,"source_ids":[c,a,b]});
            let result = request(main, cx, "reorder_sources", order.clone()).unwrap();
            let ids: Vec<_> = result["sources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|source| source["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, [c.as_str(), a.as_str(), b.as_str()]);
            let state = request(main, cx, "get_state", json!({})).unwrap();
            assert_eq!(state["scenes"][0], result);
            assert_eq!(request(main, cx, "reorder_sources", order).unwrap(), result);
            main.undo(cx);
            assert_eq!(main.config.active_scene(), &before);
            main.engine.shutdown();
        });
    }
}
