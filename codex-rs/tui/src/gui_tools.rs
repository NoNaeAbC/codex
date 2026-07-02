use codex_app_server_protocol::DynamicToolCallParams;
use codex_app_server_protocol::DynamicToolCallResponse;
use codex_app_server_protocol::DynamicToolSpec;

#[cfg(not(test))]
const ENABLE_ENV: &str = "CODEX_EXPERIMENTAL_GUI";
#[cfg(not(test))]
const GUI_LIST_WINDOWS_TOOL: &str = "gui_list_windows";
#[cfg(not(test))]
const GUI_SCREENSHOT_TOOL: &str = "gui_screenshot";
#[cfg(not(test))]
const GUI_CAPTURE_NEXT_FRAME_TOOL: &str = "gui_capture_next_frame";
#[cfg(not(test))]
const GUI_CLICK_TOOL: &str = "gui_click";

#[cfg(not(test))]
#[derive(Debug, serde::Deserialize)]
struct GuiScreenshotArgs {
    #[serde(default)]
    window_id: Option<String>,
}

#[cfg(not(test))]
#[derive(Debug, serde::Deserialize)]
struct GuiCaptureNextFrameArgs {
    #[serde(default)]
    window_id: Option<String>,
    #[serde(default)]
    after_commit_serial: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[cfg(not(test))]
#[derive(Debug, serde::Deserialize)]
struct GuiClickArgs {
    #[serde(default)]
    window_id: Option<String>,
    x: i64,
    y: i64,
    #[serde(default = "default_click_button")]
    button: u8,
}

#[cfg(not(test))]
pub fn enabled_dynamic_tool_specs() -> Vec<DynamicToolSpec> {
    use codex_app_server_protocol::DynamicToolFunctionSpec;
    use serde_json::json;

    if !experimental_gui_enabled() {
        return Vec::new();
    }

    // GUI-launched child processes must inherit the Codex proxy env from
    // thread start onward, so instantiate the backend before thread/start
    // snapshots dependency env.
    crate::gui_backend::ensure_default_gui_backend_initialized();

    vec![
        DynamicToolSpec::Function(DynamicToolFunctionSpec {
            name: GUI_LIST_WINDOWS_TOOL.to_string(),
            description: "List the current proxied GUI windows with stable window_id metadata. On Wayland, only windows connected through the Codex proxy appear here."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            defer_loading: false,
        }),
        DynamicToolSpec::Function(DynamicToolFunctionSpec {
            name: GUI_SCREENSHOT_TOOL.to_string(),
            description: "Capture a screenshot of one proxied GUI window and return it as an image. On Wayland this does not capture the whole desktop. Call gui_list_windows first; if multiple windows exist, provide window_id."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "window_id": { "type": "string" }
                },
                "additionalProperties": false
            }),
            defer_loading: false,
        }),
        DynamicToolSpec::Function(DynamicToolFunctionSpec {
            name: GUI_CAPTURE_NEXT_FRAME_TOOL.to_string(),
            description: "Wait for the next committed frame from one proxied Wayland window, synchronize with that frame, and return the captured image. Call gui_list_windows first; if multiple windows exist, provide window_id. after_commit_serial can be used to require a frame newer than metadata the model already saw."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "window_id": { "type": "string" },
                    "after_commit_serial": { "type": "integer", "minimum": 0 },
                    "timeout_ms": { "type": "integer", "minimum": 1 }
                },
                "additionalProperties": false
            }),
            defer_loading: false,
        }),
        DynamicToolSpec::Function(DynamicToolFunctionSpec {
            name: GUI_CLICK_TOOL.to_string(),
            description: "Send a mouse click to one proxied GUI window using screenshot pixel coordinates. On Wayland this only targets windows connected through the Codex proxy; call gui_list_windows and gui_screenshot first, then provide window_id when multiple windows exist."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "window_id": { "type": "string" },
                    "x": { "type": "integer", "minimum": 0 },
                    "y": { "type": "integer", "minimum": 0 },
                    "button": { "type": "integer", "minimum": 1, "maximum": 3 }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }),
            defer_loading: false,
        }),
    ]
}

#[cfg(test)]
pub fn enabled_dynamic_tool_specs() -> Vec<DynamicToolSpec> {
    Vec::new()
}

#[cfg(not(test))]
pub async fn maybe_handle_dynamic_tool_call(
    params: &DynamicToolCallParams,
) -> Option<DynamicToolCallResponse> {
    if !experimental_gui_enabled() {
        return None;
    }

    crate::gui_backend::ensure_default_gui_backend_initialized();

    match params.tool.as_str() {
        GUI_LIST_WINDOWS_TOOL => Some(handle_gui_list_windows().await),
        GUI_SCREENSHOT_TOOL => Some(handle_gui_screenshot(&params.arguments).await),
        GUI_CAPTURE_NEXT_FRAME_TOOL => Some(handle_gui_capture_next_frame(&params.arguments).await),
        GUI_CLICK_TOOL => Some(handle_gui_click(&params.arguments).await),
        _ => None,
    }
}

#[cfg(test)]
pub async fn maybe_handle_dynamic_tool_call(
    _params: &DynamicToolCallParams,
) -> Option<DynamicToolCallResponse> {
    None
}

#[cfg(not(test))]
fn experimental_gui_enabled() -> bool {
    std::env::var_os(ENABLE_ENV)
        .and_then(|value| value.into_string().ok())
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

#[cfg(not(test))]
async fn handle_gui_list_windows() -> DynamicToolCallResponse {
    handle_gui_list_windows_with_backend(crate::gui_backend::default_gui_backend()).await
}

#[cfg(not(test))]
async fn handle_gui_list_windows_with_backend(
    backend: crate::gui_backend::GuiBackendHandle,
) -> DynamicToolCallResponse {
    match backend.list_windows().await {
        Ok(windows) => match serde_json::to_string_pretty(&windows) {
            Ok(text) => success_text_response(text),
            Err(err) => failure_response(format!("failed to serialize gui window list: {err}")),
        },
        Err(err) => failure_response(err),
    }
}

#[cfg(not(test))]
async fn handle_gui_screenshot(arguments: &serde_json::Value) -> DynamicToolCallResponse {
    let args: GuiScreenshotArgs = match serde_json::from_value(arguments.clone()) {
        Ok(args) => args,
        Err(err) => return failure_response(format!("invalid gui_screenshot arguments: {err}")),
    };
    handle_gui_screenshot_with_backend(crate::gui_backend::default_gui_backend(), args).await
}

#[cfg(not(test))]
async fn handle_gui_screenshot_with_backend(
    backend: crate::gui_backend::GuiBackendHandle,
    args: GuiScreenshotArgs,
) -> DynamicToolCallResponse {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use codex_app_server_protocol::DynamicToolCallOutputContentItem;

    match backend
        .screenshot(crate::gui_backend::GuiScreenshotRequest {
            window_id: args.window_id,
        })
        .await
    {
        Ok(bytes) => DynamicToolCallResponse {
            content_items: vec![DynamicToolCallOutputContentItem::InputImage {
                image_url: format!("data:image/png;base64,{}", BASE64_STANDARD.encode(bytes)),
            }],
            success: true,
        },
        Err(err) => failure_response(err),
    }
}

#[cfg(not(test))]
async fn handle_gui_capture_next_frame(arguments: &serde_json::Value) -> DynamicToolCallResponse {
    let args: GuiCaptureNextFrameArgs = match serde_json::from_value(arguments.clone()) {
        Ok(args) => args,
        Err(err) => {
            return failure_response(format!("invalid gui_capture_next_frame arguments: {err}"));
        }
    };
    handle_gui_capture_next_frame_with_backend(crate::gui_backend::default_gui_backend(), args)
        .await
}

#[cfg(not(test))]
async fn handle_gui_capture_next_frame_with_backend(
    backend: crate::gui_backend::GuiBackendHandle,
    args: GuiCaptureNextFrameArgs,
) -> DynamicToolCallResponse {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use codex_app_server_protocol::DynamicToolCallOutputContentItem;

    match backend
        .capture_next_frame(crate::gui_backend::GuiCaptureNextFrameRequest {
            window_id: args.window_id,
            after_commit_serial: args.after_commit_serial,
            timeout_ms: args.timeout_ms,
        })
        .await
    {
        Ok(bytes) => DynamicToolCallResponse {
            content_items: vec![DynamicToolCallOutputContentItem::InputImage {
                image_url: format!("data:image/png;base64,{}", BASE64_STANDARD.encode(bytes)),
            }],
            success: true,
        },
        Err(err) => failure_response(err),
    }
}

#[cfg(not(test))]
async fn handle_gui_click(arguments: &serde_json::Value) -> DynamicToolCallResponse {
    let args: GuiClickArgs = match serde_json::from_value(arguments.clone()) {
        Ok(args) => args,
        Err(err) => return failure_response(format!("invalid gui_click arguments: {err}")),
    };
    handle_gui_click_with_backend(crate::gui_backend::default_gui_backend(), args).await
}

#[cfg(not(test))]
async fn handle_gui_click_with_backend(
    backend: crate::gui_backend::GuiBackendHandle,
    args: GuiClickArgs,
) -> DynamicToolCallResponse {
    match backend
        .click(crate::gui_backend::GuiClickRequest {
            window_id: args.window_id,
            x: args.x,
            y: args.y,
            button: args.button,
        })
        .await
    {
        Ok(text) => success_text_response(text),
        Err(err) => failure_response(err),
    }
}

#[cfg(not(test))]
fn default_click_button() -> u8 {
    1
}

#[cfg(not(test))]
fn success_text_response(text: String) -> DynamicToolCallResponse {
    use codex_app_server_protocol::DynamicToolCallOutputContentItem;

    DynamicToolCallResponse {
        content_items: vec![DynamicToolCallOutputContentItem::InputText { text }],
        success: true,
    }
}

#[cfg(not(test))]
fn failure_response(message: String) -> DynamicToolCallResponse {
    use codex_app_server_protocol::DynamicToolCallOutputContentItem;

    DynamicToolCallResponse {
        content_items: vec![DynamicToolCallOutputContentItem::InputText { text: message }],
        success: false,
    }
}
