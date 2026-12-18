//! Line-delimited JSON-RPC. Only the transport writes to stdout.
use std::collections::VecDeque;

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{
    ExtendedColorType, ImageEncoder, RgbaImage,
    buffer::ConvertBuffer,
    codecs::{jpeg::JpegEncoder, png::PngEncoder},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{self, AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::{
    control::{
        self, Action, ControlError, ControlHandle, ControlStatus, Envelope, ResultMsg,
        SessionState, Update,
    },
    desktop::{CaptureRequest, Observation},
    overlay::OverlayShape,
    ui_copy::ERR_MCP_BLOCKED,
};

#[derive(Debug, Error)]
pub enum McpError {
    #[error("MCP is unavailable")]
    Unavailable,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Control(#[from] ControlError),
}

/// All desktop requests go through the owner. Stdout is reserved for JSON-RPC.
pub async fn serve_stdio(control: ControlHandle) -> Result<(), McpError> {
    serve_rw(control, BufReader::new(io::stdin()), io::stdout()).await
}

enum Packet {
    Request(Value),
    Response(Value),
}

impl Packet {
    fn calls(&self, tool: &str) -> bool {
        matches!(self, Packet::Request(value)
            if value["method"] == "tools/call" && value["params"]["name"] == tool)
    }
}

/// Run the stdio protocol on any pair of asynchronous streams.
pub async fn serve_rw(
    control: ControlHandle,
    mut reader: impl AsyncBufRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    let mut line = Vec::new();
    let mut queued = VecDeque::<Packet>::new();
    let mut eof = false;
    loop {
        let packet = match queued.pop_front() {
            Some(packet) => packet,
            None if eof => break,
            None => {
                if reader.read_until(b'\n', &mut line).await? == 0 {
                    break;
                }
                decode(&mut line)
            }
        };
        // Keep ordinary requests and responses ordered. A stop must still reach
        // the owner while a slow action or capture is waiting on the same pipe.
        let active = frame(&control, packet);
        tokio::pin!(active);
        let response = loop {
            tokio::select! {
                biased;
                response = &mut active => break response,
                read = reader.read_until(b'\n', &mut line), if !eof && queued.len() < 32 => {
                    if read? == 0 { eof = true; continue; }
                    let mut next = decode(&mut line);
                    if next.calls("session_stop")
                        && !matches!(control.status().await?.state, SessionState::Paused | SessionState::Terminated | SessionState::Editing)
                        && !queued.iter().any(|r| r.calls("session_resume")) {
                        let Some(reply) = frame(&control, next).await else { continue; };
                        next = Packet::Response(reply);
                    }
                    queued.push_back(next);
                }
            }
        };
        if let Some(response) = response {
            let mut encoded = serde_json::to_vec(&response)?;
            encoded.push(b'\n');
            writer.write_all(&encoded).await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

fn decode(line: &mut Vec<u8>) -> Packet {
    let request = match serde_json::from_slice(line) {
        Ok(value) => Packet::Request(value),
        Err(_) => {
            Packet::Response(json!({"jsonrpc":"2.0","id":null,"error":error(-32700,"Parse error")}))
        }
    };
    line.clear();
    request
}

fn error(code: i32, message: impl Into<String>) -> Value {
    json!({"code": code, "message": message.into()})
}

async fn frame(control: &ControlHandle, packet: Packet) -> Option<Value> {
    let request = match packet {
        Packet::Request(request) => request,
        Packet::Response(response) => return Some(response),
    };
    let id = request.get("id");
    let method = request.get("method").and_then(Value::as_str);
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id.is_some_and(|id| !id.is_string() && !id.is_i64() && !id.is_u64())
    {
        return Some(json!({"jsonrpc":"2.0","id":null,"error":error(-32600,"Invalid Request")}));
    }
    // Notifications carry no id. In particular, never run a fire-and-forget mutation.
    let id = id?;
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    let response = match dispatch(control, method?, params).await {
        Ok(result) => json!({"jsonrpc":"2.0", "id":id, "result":result}),
        Err(error) => json!({"jsonrpc":"2.0", "id":id, "error":error}),
    };
    Some(response)
}

async fn dispatch(control: &ControlHandle, method: &str, params: Value) -> Result<Value, Value> {
    if !params.is_object() {
        return Err(error(-32602, "Invalid params"));
    }
    match method {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-06-18"))
                .unwrap_or("2025-11-25");
            Ok(json!({
                "protocolVersion":version,
                "capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"deskdive","version":env!("CARGO_PKG_VERSION")}
            }))
        }
        "ping" => Ok(json!({})),
        "tools/call" => call(control, params).await,
        "tools/list" => Ok(json!({"tools":tools()})),
        _ => Err(error(-32601, "Method not found")),
    }
}

fn tools() -> Value {
    let number = json!({"type":"integer","minimum":0});
    let text = json!({"type":"string"});
    let point = json!({
        "type":"object","required":["x","y"],
        "properties":{"x":{"type":"number","minimum":0,"maximum":1},"y":{"type":"number","minimum":0,"maximum":1}}
    });
    let target = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"point":point,"query":text}});
    let rect = json!({"type":"object","required":["x","y","width","height"],
        "properties":{"x":{"type":"integer"},"y":{"type":"integer"},"width":number,"height":number}});
    let envelope = json!({
        "type":"object","required":["session_id","generation_id","seq","command_id","scene_revision"],
        "properties":{"session_id":text,"generation_id":number,"seq":number,"command_id":text,
            "observation_id":{"type":["integer","null"]},"scene_revision":number}
    });
    let circle = json!({"type":"object","required":["center","radius_px"],"properties":{"center":point,"radius_px":{"type":"number","exclusiveMinimum":0}}});
    let box_shape = json!({"type":"object","required":["bounds"],"properties":{"bounds":rect}});
    let arrow =
        json!({"type":"object","required":["from","to"],"properties":{"from":point,"to":point}});
    let label =
        json!({"type":"object","required":["at","text"],"properties":{"at":point,"text":text}});
    let shape = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,"properties":{
        "circle":circle,
        "box":box_shape,
        "arrow":arrow,
        "label":label
    }});
    let action = json!({
        "type":"object",
        "description":"Exactly one action key (for stopping or clearing overlays, use session_stop or overlay_annotate with shapes: []).",
        "minProperties":1,
        "maxProperties":1,
        "additionalProperties":false,
        "properties":{
            "text":{"type":"string","description":"Type literal text via Unicode injection; this is not a physical key press, so pages may see an empty KeyboardEvent.code. For a real key press (games, shortcut handlers), use key with a single-character chord instead."},
            "key":{"type":"object","description":"Press a real key chord, e.g. {\"chord\":[\"Down\"]} or {\"chord\":[\"s\"]} for a single printable character as a virtual-key press.","required":["chord"],"properties":{"chord":{"type":"array","items":text,"minItems":1}}},
            "click":{"type":"object","required":["target","button","count"],"properties":{"target":target,"button":{"type":"string","enum":["left","right","middle"]},"count":{"type":"integer","minimum":1,"maximum":255}}},
            "move":{"type":"object","required":["target"],"properties":{"target":target}},
            "drag":{"type":"object","required":["from","to"],"properties":{"from":target,"to":target}},
            "scroll":{"type":"object","required":["target","delta"],"properties":{"target":target,"delta":{"type":"integer"}}},
            "inspect":{"type":"object","properties":{"target":target}},
            "wait":{"type":"object","required":["secs","nanos"],"properties":{"secs":number,"nanos":number}},
            "circle":circle,
            "box":box_shape,
            "arrow":arrow,
            "label":label
        }
    });
    let update = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"ready":action,"semantic_action":{"type":"object","required":["intent","target","expected_effect"],
            "properties":{"intent":{"type":"string","description":"Use open_url, launch_app, focus_window or clipboard_paste for native operations."},"target":text,"expected_effect":text}}}});
    let empty = json!({"type":"object","properties":{},"additionalProperties":false});
    let unit = json!({"type":"number","minimum":0,"maximum":1});
    let region = json!({"type":"object","required":["x","y","width","height"],"additionalProperties":false,
        "description":"Part of the capture to return, in the same 0 to 1 coordinates as desktop_act.",
        "properties":{"x":unit,"y":unit,"width":{"type":"number","exclusiveMinimum":0,"maximum":1},"height":{"type":"number","exclusiveMinimum":0,"maximum":1}}});
    json!([
        {"name":"desktop_observe","description":"Capture a screenshot and source display geometry without the HUD. By default the image is a JPEG whose long edge is at most 1568 px, which most vision models accept as is; pass format png for lossless pixels or full_resolution for native size. With region, the image shows only that part of the capture, and meta.region gives its place so a point (u, v) in the image maps to x = region.x + u * region.width, y = region.y + v * region.height for desktop_act.","inputSchema":{
            "type":"object","additionalProperties":false,"properties":{
                "monitor_id":{"type":"string","minLength":1},
                "max_size":{"type":"array","items":{"type":"integer","minimum":1},"minItems":2,"maxItems":2,"description":"Largest output (width, height) in pixels, keeping the aspect ratio. Defaults to 1568 x 1568."},
                "full_resolution":{"type":"boolean","description":"Send the native resolution instead of the default size. Cannot be combined with max_size."},
                "format":{"type":"string","enum":["jpeg","png"],"description":"Image encoding. Defaults to jpeg."},
                "quality":{"type":"integer","minimum":1,"maximum":100,"description":"JPEG quality. Defaults to 80."},
                "region":region
            }}},
        {"name":"desktop_act","description":"Submit one action or semantic update (provide either action or update, not both). Pass the observed envelope to fence stale actions. Destructive actions require local confirmation.","inputSchema":{
            "type":"object","properties":{"envelope":envelope,"action":action,"update":update},"additionalProperties":false}},
        {"name":"overlay_annotate","description":"Append shapes on the captured desktop. An empty list clears the canvas.","inputSchema":{
            "type":"object","properties":{"envelope":envelope,"base_revision":number,"shapes":{"type":"array","items":shape}},"required":["shapes"],"additionalProperties":false}},
        {"name":"session_status","description":"Read the current session state and revision counters.","inputSchema":empty},
        {"name":"session_resume","description":"Explicitly resume a paused or stopped session.","inputSchema":empty},
        {"name":"session_stop","description":"Stop automation, release held input and flush audio.","inputSchema":empty}
    ])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Act {
    envelope: Option<Envelope>,
    action: Option<Action>,
    update: Option<Update>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Annotate {
    envelope: Option<Envelope>,
    base_revision: Option<u64>,
    shapes: Vec<OverlayShape>,
}

fn params<T: DeserializeOwned>(value: Value) -> Result<T, Value> {
    serde_json::from_value(value).map_err(|err| error(-32602, err.to_string()))
}

/// Long edge cap for MCP screenshots when the client sends no max_size.
/// Claude's vision docs scale larger images down to about this long edge
/// before reading them, so sending more mostly costs upload time and tokens.
/// Clients that want more detail can ask for it with max_size.
pub const DEFAULT_MAX_EDGE: u32 = 1568;
/// JPEG quality for MCP screenshots when the client sends none.
pub const DEFAULT_JPEG_QUALITY: u8 = 80;

/// Encoding of the image block returned by `desktop_observe`.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotFormat {
    #[default]
    Jpeg,
    Png,
}

impl ScreenshotFormat {
    pub fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }
}

/// Part of a capture in normalized 0 to 1 coordinates.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Region {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Region {
    fn is_valid(&self) -> bool {
        let finite = [self.x, self.y, self.width, self.height]
            .iter()
            .all(|v| v.is_finite());
        // A small tolerance keeps x + width == 1.0 valid despite rounding.
        finite
            && self.x >= 0.
            && self.y >= 0.
            && self.width > 0.
            && self.height > 0.
            && self.x + self.width <= 1. + 1e-9
            && self.y + self.height <= 1. + 1e-9
    }

    /// Pixel rectangle in a frame, at least one pixel in each direction.
    fn pixels(&self, width: u32, height: u32) -> (u32, u32, u32, u32) {
        let span = |start: f64, len: f64, total: u32| {
            let total_f = f64::from(total);
            let x0 = ((start * total_f).floor() as u32).min(total - 1);
            let x1 = (((start + len) * total_f).ceil() as u32).clamp(x0 + 1, total);
            (x0, x1 - x0)
        };
        let (x, w) = span(self.x, self.width, width);
        let (y, h) = span(self.y, self.height, height);
        (x, y, w, h)
    }
}

/// What `desktop_observe` should capture and how to encode it.
#[derive(Clone, Debug, PartialEq)]
pub struct ObserveOptions {
    pub capture: CaptureRequest,
    pub format: ScreenshotFormat,
    pub quality: u8,
    pub region: Option<Region>,
    /// True when the size cap is the default rather than the client's own.
    pub scale_here: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObserveArgs {
    monitor_id: Option<String>,
    max_size: Option<(u32, u32)>,
    #[serde(default)]
    full_resolution: bool,
    #[serde(default)]
    format: ScreenshotFormat,
    quality: Option<u8>,
    region: Option<Region>,
}

fn capture_params(args: Value) -> Result<ObserveOptions, Value> {
    // An unrecognized monitor selector must not silently widen the capture to
    // the whole desktop, so unknown keys are refused rather than ignored.
    if args.as_object().is_none_or(|fields| {
        fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "monitor_id" | "max_size" | "full_resolution" | "format" | "quality" | "region"
            )
        })
    }) {
        return Err(error(
            -32602,
            "Expected monitor_id, max_size, full_resolution, format, quality or region",
        ));
    }
    let args: ObserveArgs = params(args)?;
    if args
        .monitor_id
        .as_ref()
        .is_some_and(|id| id.trim().is_empty())
        || matches!(args.max_size, Some((0, _) | (_, 0)))
    {
        return Err(error(-32602, "Invalid capture region or size"));
    }
    if args.full_resolution && args.max_size.is_some() {
        return Err(error(-32602, "Use either full_resolution or max_size"));
    }
    if args.quality.is_some_and(|q| !(1..=100).contains(&q)) {
        return Err(error(-32602, "quality must be between 1 and 100"));
    }
    if args.quality.is_some() && args.format == ScreenshotFormat::Png {
        return Err(error(-32602, "quality applies only to jpeg"));
    }
    if args.region.is_some_and(|r| !r.is_valid()) {
        return Err(error(-32602, "Invalid capture region or size"));
    }
    let max_size = match (args.full_resolution, args.max_size) {
        (true, _) => None,
        (false, Some(size)) => Some(size),
        (false, None) => Some((DEFAULT_MAX_EDGE, DEFAULT_MAX_EDGE)),
    };
    Ok(ObserveOptions {
        capture: CaptureRequest {
            monitor_id: args.monitor_id,
            max_size,
        },
        format: args.format,
        quality: args.quality.unwrap_or(DEFAULT_JPEG_QUALITY),
        region: args.region,
        scale_here: !args.full_resolution && args.max_size.is_none(),
    })
}

/// Downscale to fit inside `max_size`, keeping the aspect ratio. Frames that
/// already fit are returned unchanged.
pub fn fit_within(frame: RgbaImage, max_size: Option<(u32, u32)>) -> RgbaImage {
    let Some((w, h)) = max_size else {
        return frame;
    };
    if frame.width() <= w && frame.height() <= h {
        return frame;
    }
    let scale =
        (f64::from(w) / f64::from(frame.width())).min(f64::from(h) / f64::from(frame.height()));
    let scaled = |n| (f64::from(n) * scale).round().max(1.0) as u32;
    // Area averaging suits downscaling text and measured 2x to 5x faster than
    // the Triangle filter for 1080p to 4K frames scaled to 1568 px.
    image::imageops::thumbnail(&frame, scaled(frame.width()), scaled(frame.height()))
}

/// Encode a screenshot the way `desktop_observe` sends it, before base64.
pub fn encode_screenshot(
    frame: &RgbaImage,
    format: ScreenshotFormat,
    quality: u8,
) -> Result<Vec<u8>, image::ImageError> {
    let (width, height) = frame.dimensions();
    let mut bytes = Vec::new();
    match format {
        ScreenshotFormat::Png => PngEncoder::new(&mut bytes).write_image(
            frame,
            width,
            height,
            ExtendedColorType::Rgba8,
        )?,
        ScreenshotFormat::Jpeg => {
            // JPEG has no alpha channel; desktop captures are opaque anyway.
            let rgb: image::RgbImage = frame.convert();
            JpegEncoder::new_with_quality(&mut bytes, quality).write_image(
                &rgb,
                width,
                height,
                ExtendedColorType::Rgb8,
            )?
        }
    }
    Ok(bytes)
}

fn blocked(state: SessionState) -> Value {
    let state = json!(state);
    let message = ERR_MCP_BLOCKED.replacen("{}", state.as_str().unwrap(), 1);
    json!({"code":-32001,"message":message,"data":{"state":state}})
}

fn control_error(err: ControlError) -> Value {
    match err {
        ControlError::Blocked(state) => blocked(state),
        ControlError::InvalidRequest(reason) => error(-32602, reason),
        _ => error(-32000, err.to_string()),
    }
}

fn tool_result(data: Value, failed: bool) -> Value {
    json!({
        "content":[{"type":"text","text":data.to_string()}],
        "structuredContent":data,
        "isError":failed,
    })
}

fn envelope(status: &ControlStatus) -> Envelope {
    Envelope {
        session_id: status.session_id.clone(),
        generation_id: status.generation_id,
        scene_revision: status.scene_revision,
        command_id: format!("mcp-{}", status.next_seq),
        seq: status.next_seq,
        observation_id: status.observation_id,
    }
}

async fn call(control: &ControlHandle, request: Value) -> Result<Value, Value> {
    let name = request["name"]
        .as_str()
        .ok_or_else(|| error(-32602, "Expected a tool name"))?;
    let args = request
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return Err(error(-32602, "Expected an arguments object"));
    }
    match name {
        "session_status" | "session_stop" | "session_resume" => {
            if args != json!({}) {
                return Err(error(-32602, "This tool takes no arguments"));
            }
            if name == "session_stop" {
                control.stop().await.map_err(control_error)?;
            }
            if name == "session_resume" {
                control.resume().await.map_err(control_error)?;
            }
            let status = control.status().await.map_err(control_error)?;
            return Ok(tool_result(json!(status), false));
        }
        "desktop_observe" | "desktop_act" | "overlay_annotate" => {}
        _ => return Err(error(-32602, "Unknown tool")),
    }

    let status = control.status().await.map_err(control_error)?;
    if control::blocked(status.state) {
        return Err(blocked(status.state));
    }
    let (header, update) = match name {
        "desktop_observe" => {
            let options = capture_params(args)?;
            let mut capture = options.capture.clone();
            // Default-sized and cropped screenshots are scaled here with the
            // faster area-average filter. A region is cropped from the native
            // frame first so it keeps detail. An explicit max_size without a
            // region keeps the backend's own scaling, as before.
            if options.region.is_some() || options.scale_here {
                capture.max_size = None;
            }
            let observation = control.observe(capture).await.map_err(control_error)?;
            return screenshot(envelope(&status), observation, options).await;
        }
        "desktop_act" => {
            let act: Act = params(args)?;
            let update = match (act.action, act.update) {
                (Some(action), None) => Update::Ready(action),
                (None, Some(update @ (Update::Ready(_) | Update::SemanticAction { .. }))) => update,
                _ => return Err(error(-32602, "Provide one action or semantic update")),
            };
            (act.envelope.unwrap_or_else(|| envelope(&status)), update)
        }
        _ => {
            let annotation: Annotate = params(args)?;
            let header = annotation.envelope.unwrap_or_else(|| envelope(&status));
            let base_revision = annotation.base_revision.unwrap_or(header.scene_revision);
            (
                header,
                Update::SceneDelta {
                    base_revision,
                    changes: annotation.shapes,
                },
            )
        }
    };
    let outcome = control
        .submit(header, update)
        .await
        .map_err(control_error)?;
    let data = match outcome {
        ResultMsg::Executed { receipt, timings } => json!({
            "status":"executed", "observation_id":receipt.observation_id,
            "timings":{"queued":timings.queued,"grounding":timings.grounding,"execution":timings.execution}
        }),
        ResultMsg::Verified(evidence) => json!({
            "status":"verified","observation_id":evidence.observation_id,
            "verdict":evidence.verdict,"elapsed":evidence.elapsed
        }),
        ResultMsg::Failed(reason) => {
            return Ok(tool_result(
                json!({"status":"failed","reason":reason}),
                true,
            ));
        }
        ResultMsg::Nack {
            reason,
            current_generation,
            current_revision,
        } => {
            let status = control.status().await.map_err(control_error)?;
            if let Some(review_id) = status.review_id {
                return Ok(tool_result(
                    json!({"status":"reviewing","review_id":review_id,"reason":reason}),
                    false,
                ));
            }
            if control::blocked(status.state) {
                return Err(blocked(status.state));
            }
            return Ok(tool_result(
                json!({
                    "status":"nack","reason":reason,"current_generation":current_generation,"current_revision":current_revision
                }),
                true,
            ));
        }
    };
    Ok(tool_result(data, false))
}

async fn screenshot(
    mut header: Envelope,
    observation: Observation,
    options: ObserveOptions,
) -> Result<Value, Value> {
    let frame = observation.frame.clone();
    let encoded = tokio::task::spawn_blocking(move || {
        let frame = match options.region {
            Some(region) => {
                let (x, y, w, h) = region.pixels(frame.width(), frame.height());
                let crop = image::imageops::crop_imm(&*frame, x, y, w, h).to_image();
                fit_within(crop, options.capture.max_size)
            }
            None if options.scale_here => fit_within((*frame).clone(), options.capture.max_size),
            None => (*frame).clone(),
        };
        let (width, height) = frame.dimensions();
        let bytes = encode_screenshot(&frame, options.format, options.quality)?;
        Ok::<_, image::ImageError>((STANDARD.encode(bytes), width, height))
    })
    .await
    .map_err(|_| error(-32603, "Image encoder unavailable"))?
    .map_err(|err| error(-32603, err.to_string()))?;
    let (data, width, height) = encoded;
    header.observation_id = Some(observation.observation_id);
    // Omit structuredContent on image-bearing responses: clients such as Codex
    // CLI serialize structuredContent alone and drop the sibling image block.
    let mut meta = json!({
        "observation_id": observation.observation_id,
        "envelope": header,
        "bounds": observation.bounds,
        "monitors": observation.monitors,
        "active_window": observation.active_window,
        "pointer": observation.pointer,
        "width": width,
        "height": height,
    });
    if let Some(region) = options.region {
        meta["region"] = json!(region);
    }
    Ok(json!({
        "content": [
            {"type": "text", "text": meta.to_string()},
            {"type": "image", "mimeType": options.format.mime(), "data": data},
        ],
        "isError": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contains_key(value: &Value, needle: &str) -> bool {
        match value {
            Value::Object(map) => {
                map.contains_key(needle) || map.values().any(|entry| contains_key(entry, needle))
            }
            Value::Array(items) => items.iter().any(|entry| contains_key(entry, needle)),
            _ => false,
        }
    }

    #[test]
    fn tool_schemas_avoid_one_of_and_keep_action_wire_compatibility() {
        let list = tools();
        assert!(!contains_key(&list, "oneOf"));
        let act = list
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "desktop_act")
            .unwrap();
        let action = &act["inputSchema"]["properties"]["action"];
        assert_eq!(action["type"], "object");
        let props = action["properties"].as_object().unwrap();
        for key in [
            "text", "key", "click", "move", "drag", "scroll", "inspect", "wait", "circle", "box",
            "arrow", "label",
        ] {
            assert!(props.contains_key(key), "missing action schema key {key}");
        }
        assert_eq!(props["click"]["properties"]["button"]["type"], "string");
        assert!(
            params::<Act>(json!({
                "action": {
                    "click": {
                        "target": {"point": {"x": 0.5, "y": 0.5}},
                        "button": "left",
                        "count": 1
                    }
                }
            }))
            .is_ok()
        );
        assert!(
            params::<Act>(json!({
                "action": {
                    "circle": {"center": {"x": 0.25, "y": 0.25}, "radius_px": 10.0}
                }
            }))
            .is_ok()
        );
        assert!(params::<Act>(json!({"action": "stop"})).is_ok());
        assert!(params::<Act>(json!({"action": "clear"})).is_ok());
    }

    #[test]
    fn capture_arguments_preserve_monitor_and_resolution() {
        let options = capture_params(json!({"monitor_id":"right", "max_size":[640, 360]})).unwrap();
        assert_eq!(options.capture.monitor_id.as_deref(), Some("right"));
        assert_eq!(options.capture.max_size, Some((640, 360)));
    }

    #[test]
    fn observe_defaults_to_a_bounded_jpeg_and_allows_native_png() {
        let options = capture_params(json!({})).unwrap();
        assert_eq!(
            options.capture.max_size,
            Some((DEFAULT_MAX_EDGE, DEFAULT_MAX_EDGE))
        );
        assert_eq!(options.format, ScreenshotFormat::Jpeg);
        assert_eq!(options.quality, DEFAULT_JPEG_QUALITY);
        assert!(options.scale_here);
        assert!(
            !capture_params(json!({"max_size":[640, 360]}))
                .unwrap()
                .scale_here
        );
        let native = capture_params(json!({"full_resolution":true, "format":"png"})).unwrap();
        assert_eq!(native.capture.max_size, None);
        assert!(!native.scale_here);
        assert_eq!(native.format, ScreenshotFormat::Png);
    }

    #[test]
    fn observe_rejects_conflicting_or_out_of_range_options() {
        for args in [
            json!({"full_resolution":true, "max_size":[640, 360]}),
            json!({"quality":0}),
            json!({"quality":101}),
            json!({"format":"png", "quality":50}),
            json!({"format":"webp"}),
            json!({"region":{"x":0.5, "y":0, "width":0.6, "height":1}}),
            json!({"region":{"x":0, "y":0, "width":0, "height":1}}),
            json!({"region":{"x":-0.1, "y":0, "width":0.5, "height":0.5}}),
            json!({"region":{"x":0, "y":0, "width":0.5}}),
        ] {
            assert!(capture_params(args.clone()).is_err(), "accepted {args}");
        }
    }

    #[test]
    fn region_pixels_cover_at_least_one_pixel_and_stay_inside_the_frame() {
        let full = Region {
            x: 0.,
            y: 0.,
            width: 1.,
            height: 1.,
        };
        assert_eq!(full.pixels(64, 48), (0, 0, 64, 48));
        let right_half = Region {
            x: 0.5,
            y: 0.25,
            width: 0.5,
            height: 0.5,
        };
        assert_eq!(right_half.pixels(64, 48), (32, 12, 32, 24));
        let sliver = Region {
            x: 0.999,
            y: 0.999,
            width: 0.0001,
            height: 0.0001,
        };
        let (x, y, w, h) = sliver.pixels(64, 48);
        assert!(x + w <= 64 && y + h <= 48 && w >= 1 && h >= 1);
    }

    #[test]
    fn jpeg_is_much_smaller_than_png_for_a_noisy_frame() {
        // Pseudo-random pixels stand in for a busy screen of text.
        let frame = RgbaImage::from_fn(320, 200, |x, y| {
            let v = (x.wrapping_mul(73) ^ y.wrapping_mul(151)).wrapping_mul(2654435761) >> 24;
            image::Rgba([v as u8, (v >> 1) as u8, (v >> 2) as u8, 255])
        });
        let png = encode_screenshot(&frame, ScreenshotFormat::Png, DEFAULT_JPEG_QUALITY).unwrap();
        let jpeg = encode_screenshot(&frame, ScreenshotFormat::Jpeg, DEFAULT_JPEG_QUALITY).unwrap();
        assert!(
            jpeg.len() < png.len(),
            "jpeg {} png {}",
            jpeg.len(),
            png.len()
        );
        assert_eq!(
            image::load_from_memory(&jpeg)
                .unwrap()
                .to_rgba8()
                .dimensions(),
            (320, 200)
        );
    }

    #[test]
    fn fit_within_keeps_aspect_ratio_and_never_upscales() {
        let frame = RgbaImage::new(3840, 2160);
        let fitted = fit_within(frame, Some((DEFAULT_MAX_EDGE, DEFAULT_MAX_EDGE)));
        assert_eq!(fitted.dimensions(), (1568, 882));
        let small = fit_within(RgbaImage::new(64, 48), Some((1568, 1568)));
        assert_eq!(small.dimensions(), (64, 48));
    }

    #[test]
    fn semantic_update_accepts_the_frozen_wire_format_and_rejects_a_remote_confirmation() {
        let update = json!({"semantic_action":{
            "intent":"focus_window", "target":"Notes", "expected_effect":"Notes has focus"
        }});
        let args: Act = params(json!({"update":update})).unwrap();
        assert!(
            matches!(args.update, Some(Update::SemanticAction { target, .. }) if target == "Notes")
        );
        assert!(params::<Act>(json!({"update":update, "confirm":true})).is_err());
    }
}
