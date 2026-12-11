//! Contrato de entradas de las herramientas MCP y sus esquemas JSON.

use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub(super) static DEFINITIONS: LazyLock<[Value; 10]> = LazyLock::new(definitions);

pub(crate) const MIN_POSITION: i32 = -32768;
pub(crate) const MIN_SIZE: i32 = 1;
pub(crate) const MAX_LAYOUT: i32 = 32768;
pub(crate) const MAX_TEXT_CHARS: usize = 1000;
pub(crate) const MAX_RGB: u32 = 0xffffff;

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum Command {
    GetState {},
    GetInfo {},
    CaptureCanvas {
        #[serde(default)]
        canvas: CanvasName,
    },
    ListCameras {},
    RevertChanges {},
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
    UpdateSources {
        scene_id: String,
        updates: Vec<SourceUpdate>,
    },
    ReorderSources {
        scene_id: String,
        source_ids: Vec<String>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceUpdate {
    pub(crate) source_id: String,
    pub(crate) name: Option<String>,
    pub(crate) content: Option<Content>,
    pub(crate) layout: Option<LayoutPatch>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Content {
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

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CanvasName {
    #[default]
    Main,
    Vertical,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LayoutPatch {
    #[serde(default)]
    pub(crate) canvas: CanvasName,
    pub(crate) x: Option<f32>,
    pub(crate) y: Option<f32>,
    pub(crate) width: Option<f32>,
    pub(crate) height: Option<f32>,
    pub(crate) visible: Option<bool>,
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object", "properties":properties, "required":required, "additionalProperties":false})
}

fn definitions() -> [Value; 10] {
    let canvas = json!({"type":"string","enum":["main","vertical"],"default":"main"});
    let layout = schema(
        json!({
            "canvas":canvas,
            "x":{"type":"number","minimum":MIN_POSITION,"maximum":MAX_LAYOUT},
            "y":{"type":"number","minimum":MIN_POSITION,"maximum":MAX_LAYOUT},
            "width":{"type":"number","minimum":MIN_SIZE,"maximum":MAX_LAYOUT},
            "height":{"type":"number","minimum":MIN_SIZE,"maximum":MAX_LAYOUT},
            "visible":{"type":"boolean"}
        }),
        &[],
    );
    let content = json!({"type":"object", "oneOf":[
        schema(json!({"kind":{"enum":["camera"]},"device_id":{"type":"string","description":"ID from list_cameras. Empty or omitted selects the system default."}}), &["kind"]),
        schema(json!({"kind":{"enum":["image"]},"path":{"type":"string","description":"Absolute path to a local image."}}), &["kind","path"]),
        schema(json!({"kind":{"enum":["text"]},"text":{"type":"string","maxLength":MAX_TEXT_CHARS}}), &["kind","text"]),
        schema(json!({"kind":{"enum":["color"]},"rgb":{"type":"integer","minimum":0,"maximum":MAX_RGB}}), &["kind","rgb"])
    ]});
    let source_update = json!({
        "source_id":{"type":"string"},
        "name":{"type":"string","minLength":1},
        "content":content,
        "layout":layout
    });
    let mut single_update = source_update.clone();
    single_update["scene_id"] = json!({"type":"string"});
    let batch_item = schema(source_update, &["source_id"]);
    let tool = |name, description, input_schema| json!({"name":name,"description":description,"inputSchema":input_schema});
    [
        tool(
            "get_state",
            "List scenes, the active scene, sources in back-to-front layer order, and their layouts in canvas pixels.",
            schema(json!({}), &[]),
        ),
        tool(
            "get_info",
            "Read the active scene, streaming and recording status, enabled destinations and their connection state, and whether the last MCP edit can be reverted.",
            schema(json!({}), &[]),
        ),
        tool(
            "capture_canvas",
            "Capture the current horizontal or enabled vertical canvas as a PNG image. Includes the visible sources in the composition. The default canvas is main.",
            schema(json!({"canvas":canvas}), &[]),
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
            schema(single_update, &["scene_id", "source_id"]),
        ),
        tool(
            "update_sources",
            "Apply source updates in one scene atomically. Use this to hide one camera and show another in a single change. Updates run in the given order. Repeat a source ID to update more than one canvas.",
            schema(
                json!({"scene_id":{"type":"string"},"updates":{"type":"array","minItems":1,"items":batch_item}}),
                &["scene_id", "updates"],
            ),
        ),
        tool(
            "reorder_sources",
            "Set the layer order for a scene on both canvases. Provide every source ID once, from back to front. The last source is painted on top.",
            schema(
                json!({"scene_id":{"type":"string"},"source_ids":{"type":"array","uniqueItems":true,"items":{"type":"string"}}}),
                &["scene_id", "source_ids"],
            ),
        ),
        tool(
            "revert_changes",
            "Undo the last MCP scene or source edit if it is still the most recent edit. A batch is reverted as one step.",
            schema(json!({}), &[]),
        ),
    ]
}
