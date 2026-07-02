#![allow(dead_code)]

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::env;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::mem::size_of;
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use image::ColorType;
use image::ImageEncoder;
use image::codecs::png::PngEncoder;
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::gui_backend::GuiBackend;
use crate::gui_backend::GuiCaptureNextFrameRequest;
use crate::gui_backend::GuiClickRequest;
use crate::gui_backend::GuiScreenshotRequest;
use crate::gui_backend::GuiWindowInfo;
use crate::gui_wayland_generated::GeneratedArgKind;
use crate::gui_wayland_generated::GeneratedArgSpec;
use crate::gui_wayland_generated::GeneratedDecodedArg;
use crate::gui_wayland_generated::GeneratedEvent;
use crate::gui_wayland_generated::GeneratedHookRequest;
use crate::gui_wayland_generated::GeneratedHookRequestId;
use crate::gui_wayland_generated::GeneratedImplementedRequest;
use crate::gui_wayland_generated::GeneratedRequestId;
use crate::gui_wayland_generated::GeneratedTrackedRequest;
use crate::gui_wayland_generated::decode_generated_event_by_opcode;
use crate::gui_wayland_generated::decode_generated_hook_request;
use crate::gui_wayland_generated::decode_generated_hook_request_by_id;
use crate::gui_wayland_generated::decode_generated_implemented_request_by_id;
use crate::gui_wayland_generated::decode_generated_tracked_request_by_id;
use crate::gui_wayland_generated::encode_generated_event;
use crate::gui_wayland_generated::find_generated_event_by_opcode;
use crate::gui_wayland_generated::find_generated_request;
use crate::gui_wayland_generated::find_generated_request_by_opcode;
use crate::gui_wayland_generated::find_generated_request_id_by_opcode;
use crate::wayland_protocol_registry::WaylandGeneratedProtocolRegistry;
use crate::wayland_protocol_registry::WaylandHookRegistry;

const DEFAULT_PROXY_SOCKET: &str = "wayland-codex-0";
const DEFAULT_BACKEND_SOCKET: &str = "wayland-0";
const SOCKET_ENV: &str = "CODEX_GUI_WAYLAND_SOCKET";
const BACKEND_SOCKET_ENV: &str = "CODEX_GUI_WAYLAND_BACKEND";
const BACKEND_BOOTSTRAP_REGISTRY_ID: u32 = 2;
const BACKEND_BOOTSTRAP_CALLBACK_ID: u32 = 3;
const MAX_BACKEND_EVENTS_PER_DRAIN: usize = 1024;
// TODO(gui-debug): delete this temporary global suppression after Firefox proxy
// debugging is complete; the proxy should either fully support these globals or
// forward the compositor-advertised registry unchanged.
const SUPPRESSED_BACKEND_GLOBALS: &[&str] = &[
    "org_kde_kwin_server_decoration_manager",
    "wp_color_manager_v1",
    "wp_color_representation_manager_v1",
    "xdg_activation_v1",
];

#[derive(Clone)]
pub(crate) struct WaylandGuiBackend {
    state: Arc<WaylandProxyState>,
    transport: Option<Arc<WaylandProxyTransport>>,
    transport_error: Option<String>,
}

impl WaylandGuiBackend {
    pub(crate) fn new() -> Self {
        let mut server = WaylandProxyServer::new(WaylandProxyConfig::from_env());
        register_core_protocols(&mut server.registry);
        register_frame_tracking_intercepts(&mut server.registry);
        let state = Arc::new(WaylandProxyState {
            inner: Mutex::new(server),
        });
        let (transport, transport_error) =
            match WaylandProxyTransport::try_spawn(Arc::clone(&state)) {
                Ok(transport) => (Some(transport), None),
                Err(err) => (None, Some(err)),
            };
        Self {
            state: Arc::clone(&state),
            transport,
            transport_error,
        }
    }

    pub(crate) async fn snapshot(&self) -> WaylandBackendSnapshot {
        self.state.snapshot().await
    }

    pub(crate) fn sandbox_env(&self) -> HashMap<String, String> {
        self.transport
            .as_ref()
            .map(|transport| transport.sandbox_env())
            .unwrap_or_default()
    }

    pub(crate) fn has_proxy_transport(&self) -> bool {
        self.transport.is_some()
    }

    pub(crate) fn transport_startup_error(&self) -> Option<&str> {
        self.transport_error.as_deref()
    }
}

#[async_trait::async_trait]
impl GuiBackend for WaylandGuiBackend {
    async fn list_windows(&self) -> Result<Vec<GuiWindowInfo>, String> {
        self.state.list_windows().await
    }

    async fn screenshot(&self, request: GuiScreenshotRequest) -> Result<Vec<u8>, String> {
        if let Some(frame) = self.state.screenshot_png(request).await? {
            return Ok(frame);
        }
        Err(self.screenshot_unavailable_message())
    }

    async fn capture_next_frame(
        &self,
        request: GuiCaptureNextFrameRequest,
    ) -> Result<Vec<u8>, String> {
        if let Some(frame) = self.state.capture_next_frame_png(request).await? {
            return Ok(frame);
        }
        Err(self.screenshot_unavailable_message())
    }

    async fn click(&self, request: GuiClickRequest) -> Result<String, String> {
        self.state.click(request).await
    }
}

impl WaylandGuiBackend {
    fn screenshot_unavailable_message(&self) -> String {
        if self.transport.is_some() {
            "gui_screenshot has no proxied Wayland window to capture yet; call gui_list_windows first. On Wayland this path only captures windows connected through the Codex proxy and does not fall back to whole-desktop capture".to_string()
        } else if let Some(err) = self.transport_error.as_ref() {
            format!(
                "gui_screenshot is unavailable on Wayland because the in-process Codex proxy failed to start: {err}"
            )
        } else {
            "gui_screenshot is unavailable on Wayland until the generated protocol server is implemented; the old raw-wire proxy transport has been disabled and there is no whole-desktop fallback in this path".to_string()
        }
    }
}

struct WaylandProxyState {
    inner: Mutex<WaylandProxyServer>,
}

impl WaylandProxyState {
    async fn snapshot(&self) -> WaylandBackendSnapshot {
        let inner = self.inner.lock().await;
        inner.snapshot()
    }

    async fn list_windows(&self) -> Result<Vec<GuiWindowInfo>, String> {
        let inner = self.inner.lock().await;
        let mut windows = inner
            .sessions
            .values()
            .flat_map(|session| session.frame_tracker.list_windows())
            .collect::<Vec<_>>();
        windows.sort_by_key(|window| Reverse(window.commit_serial));
        Ok(windows)
    }

    async fn screenshot_png(
        &self,
        request: GuiScreenshotRequest,
    ) -> Result<Option<Vec<u8>>, String> {
        let inner = self.inner.lock().await;
        let windows = inner
            .sessions
            .values()
            .flat_map(|session| session.frame_tracker.list_windows())
            .filter(|window| window.mapped)
            .collect::<Vec<_>>();
        let selected = select_window_for_screenshot(&windows, request.window_id.as_deref())?;
        let mut maybe_frame = None;
        if let Some(selected_window) = selected {
            for session in inner.sessions.values() {
                if let Some(frame) = session
                    .frame_tracker
                    .capture_window_rgba(&selected_window.window_id)
                {
                    maybe_frame = Some(frame?);
                    break;
                }
            }
        }
        drop(inner);

        if let Some(window) = selected
            && !window.capturable
        {
            return Err(window.capture_error.clone().unwrap_or_else(|| {
                format!(
                    "window `{}` exists but is not capturable yet",
                    window.window_id
                )
            }));
        }

        maybe_frame
            .map(|frame| encode_rgba_png(frame.width, frame.height, &frame.rgba))
            .transpose()
    }

    async fn capture_next_frame_png(
        &self,
        request: GuiCaptureNextFrameRequest,
    ) -> Result<Option<Vec<u8>>, String> {
        let timeout = Duration::from_millis(request.timeout_ms.unwrap_or(1_000).clamp(1, 10_000));
        let started_at = tokio::time::Instant::now();
        let deadline = started_at + timeout;
        let mut after_commit_serial = request.after_commit_serial;

        let result = loop {
            let (selected_window, selected_frame) = {
                let mut inner = self.inner.lock().await;
                inner.enable_capture_tracking_until(Instant::now() + timeout);
                let windows = inner
                    .sessions
                    .values()
                    .flat_map(|session| session.frame_tracker.list_windows())
                    .filter(|window| window.mapped)
                    .collect::<Vec<_>>();
                let selected_window =
                    select_window_for_screenshot(&windows, request.window_id.as_deref())?.cloned();
                let mut selected_frame = None;
                if let Some(window) = selected_window.as_ref() {
                    let after = *after_commit_serial.get_or_insert(window.commit_serial);
                    if window.commit_serial > after {
                        for session in inner.sessions.values() {
                            if let Some(frame) =
                                session.frame_tracker.capture_window_rgba(&window.window_id)
                            {
                                selected_frame = Some(frame);
                                break;
                            }
                        }
                    }
                }
                (selected_window, selected_frame)
            };

            if let Some(window) = selected_window
                && window.commit_serial > after_commit_serial.unwrap_or(0)
            {
                if !window.capturable {
                    break Err(window.capture_error.clone().unwrap_or_else(|| {
                        format!(
                            "window `{}` produced a new frame at commit_serial={} but is not capturable",
                            window.window_id, window.commit_serial
                        )
                    }));
                }
                let Some(surface) = selected_frame else {
                    break Err(format!(
                        "window `{}` produced commit_serial={} but its tracked surface is missing",
                        window.window_id, window.commit_serial
                    ));
                };
                let surface = match surface {
                    Ok(surface) => surface,
                    Err(err) => break Err(err),
                };
                break encode_rgba_png(surface.width, surface.height, &surface.rgba).map(Some);
            }

            if tokio::time::Instant::now() >= deadline {
                let window = request
                    .window_id
                    .as_deref()
                    .unwrap_or("the selected window");
                let after = after_commit_serial.unwrap_or(0);
                break Err(format!(
                    "timed out after {} ms waiting for a new frame from {window} after commit_serial={after}",
                    timeout.as_millis()
                ));
            }
            tokio::time::sleep(Duration::from_millis(16)).await;
        };
        {
            let mut inner = self.inner.lock().await;
            inner.disable_capture_tracking();
        }
        result
    }

    async fn click(&self, request: GuiClickRequest) -> Result<String, String> {
        let mut inner = self.inner.lock().await;
        inner.inject_click(request)
    }

    async fn register_live_client_session(&self) -> WaylandClientId {
        let mut inner = self.inner.lock().await;
        let globals = inner.synthetic_backend_globals();
        inner.register_client_session(globals)
    }

    async fn remove_client_session(&self, client_id: WaylandClientId) {
        let mut inner = self.inner.lock().await;
        inner.remove_client_session(client_id);
    }

    async fn ingest_request(
        &self,
        client_id: WaylandClientId,
        message: WaylandWireMessage,
    ) -> Result<IngestedWaylandRequest, String> {
        let mut inner = self.inner.lock().await;
        inner.ingest_request(client_id, message)
    }

    async fn track_object_interface(
        &self,
        client_id: WaylandClientId,
        object_id: u32,
        interface: &str,
    ) -> Result<(), String> {
        let mut inner = self.inner.lock().await;
        inner.track_object_interface(client_id, object_id, interface)
    }

    async fn set_client_event_writer(
        &self,
        client_id: WaylandClientId,
        writer: StdUnixStream,
    ) -> Result<(), String> {
        let mut inner = self.inner.lock().await;
        inner.set_client_event_writer(client_id, writer)
    }

    async fn note_runtime_error(&self, error: impl Into<String>) {
        let mut inner = self.inner.lock().await;
        inner.note_runtime_error(error);
    }

    async fn last_runtime_error(&self) -> Option<String> {
        let inner = self.inner.lock().await;
        inner.last_runtime_error.clone()
    }

    async fn poll_backend_events(
        &self,
        client_id: WaylandClientId,
    ) -> Result<Vec<WaylandBackendEvent>, String> {
        let mut inner = self.inner.lock().await;
        inner.poll_backend_events(client_id)
    }

    async fn backend_reader_stream(
        &self,
        client_id: WaylandClientId,
    ) -> Result<Option<StdUnixStream>, String> {
        let inner = self.inner.lock().await;
        inner.backend_reader_stream(client_id)
    }

    async fn raw_forward_only_flag(
        &self,
        client_id: WaylandClientId,
    ) -> Result<Arc<AtomicBool>, String> {
        let inner = self.inner.lock().await;
        inner.raw_forward_only_flag(client_id)
    }

    async fn prepare_backend_event(
        &self,
        client_id: WaylandClientId,
        message: WaylandWireMessage,
    ) -> Result<WaylandBackendEvent, String> {
        let mut inner = self.inner.lock().await;
        inner.prepare_backend_event(client_id, message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WaylandBackendSnapshot {
    pub(crate) socket_name: String,
    pub(crate) backend_socket: String,
    pub(crate) running: bool,
    pub(crate) session_count: usize,
    pub(crate) registered_globals: Vec<String>,
    pub(crate) registered_intercepts: Vec<String>,
    pub(crate) sessions: Vec<WaylandSessionSnapshot>,
}

struct WaylandProxyTransport {
    _runtime_dir: TempDir,
    socket_path: PathBuf,
    env: HashMap<String, String>,
    shutdown: CancellationToken,
    accept_task: JoinHandle<()>,
}

impl WaylandProxyTransport {
    fn try_spawn(state: Arc<WaylandProxyState>) -> Result<Arc<Self>, String> {
        let runtime_dir = create_proxy_runtime_dir()?;
        let socket_name = env::var(SOCKET_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_PROXY_SOCKET.to_string());
        let socket_path = runtime_dir.path().join(socket_name.clone());
        let listener = UnixListener::bind(&socket_path).map_err(|err| {
            format!(
                "failed to bind Wayland proxy socket {}: {err}",
                socket_path.display()
            )
        })?;
        let runtime_dir_path = runtime_dir.path().display().to_string();
        let env = HashMap::from([
            ("WAYLAND_DISPLAY".to_string(), socket_name),
            ("XDG_RUNTIME_DIR".to_string(), runtime_dir_path),
        ]);
        let shutdown = CancellationToken::new();
        let accept_shutdown = shutdown.clone();
        let accept_task = tokio::spawn(async move {
            run_proxy_accept_loop(listener, state, accept_shutdown).await;
        });
        Ok(Arc::new(Self {
            _runtime_dir: runtime_dir,
            socket_path,
            env,
            shutdown,
            accept_task,
        }))
    }

    fn sandbox_env(&self) -> HashMap<String, String> {
        self.env.clone()
    }

    fn socket_path(&self) -> PathBuf {
        self.socket_path.clone()
    }
}

impl Drop for WaylandProxyTransport {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.accept_task.abort();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WaylandSessionSnapshot {
    pub(crate) client_id: u64,
    pub(crate) backend_globals: Vec<String>,
    pub(crate) mapped_resource_count: usize,
    pub(crate) tracked_surface_count: usize,
    pub(crate) latest_commit_serial: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WaylandProxyConfig {
    socket_name: String,
    backend_socket: String,
}

impl WaylandProxyConfig {
    fn from_env() -> Self {
        Self {
            socket_name: env::var(SOCKET_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_PROXY_SOCKET.to_string()),
            backend_socket: env::var(BACKEND_SOCKET_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_BACKEND_SOCKET.to_string()),
        }
    }
}

struct WaylandProxyServer {
    config: WaylandProxyConfig,
    running: bool,
    next_client_id: u64,
    last_runtime_error: Option<String>,
    capture_tracking_deadline: Option<Instant>,
    sessions: HashMap<WaylandClientId, WaylandClientSession>,
    registry: WaylandProtocolRegistry,
}

impl WaylandProxyServer {
    fn new(config: WaylandProxyConfig) -> Self {
        Self {
            config,
            running: false,
            next_client_id: 0,
            last_runtime_error: None,
            capture_tracking_deadline: None,
            sessions: HashMap::new(),
            registry: WaylandProtocolRegistry::default(),
        }
    }

    fn snapshot(&self) -> WaylandBackendSnapshot {
        let mut sessions = self
            .sessions
            .values()
            .map(|session| WaylandSessionSnapshot {
                client_id: session.client_id.0,
                backend_globals: session
                    .backend_globals
                    .iter()
                    .map(|global| global.interface.clone())
                    .collect(),
                mapped_resource_count: session.resource_map.len(),
                tracked_surface_count: session.frame_tracker.surfaces.len(),
                latest_commit_serial: session.frame_tracker.latest_commit_serial(),
            })
            .collect::<Vec<_>>();
        sessions.sort_by_key(|session| session.client_id);

        WaylandBackendSnapshot {
            socket_name: self.config.socket_name.clone(),
            backend_socket: self.config.backend_socket.clone(),
            running: self.running,
            session_count: self.sessions.len(),
            registered_globals: self.registry.global_names(),
            registered_intercepts: self.registry.intercept_names(),
            sessions,
        }
    }

    fn register_client_session(&mut self, globals: Vec<WaylandGlobalInfo>) -> WaylandClientId {
        self.next_client_id = self.next_client_id.saturating_add(1);
        self.running = true;
        let client_id = WaylandClientId(self.next_client_id);
        let backend = match WaylandBackendSession::connect(&self.config) {
            Ok(backend) => Some(backend),
            Err(err) => {
                self.last_runtime_error = Some(err);
                None
            }
        };
        let backend_globals = backend
            .as_ref()
            .map(|session| filtered_backend_globals(&session.globals))
            .filter(|globals| !globals.is_empty())
            .unwrap_or(globals);
        self.sessions.insert(
            client_id,
            WaylandClientSession::new(client_id, backend_globals, backend),
        );
        client_id
    }

    fn remove_client_session(&mut self, client_id: WaylandClientId) {
        self.sessions.remove(&client_id);
        if self.sessions.is_empty() {
            self.running = false;
        }
    }

    fn note_runtime_error(&mut self, error: impl Into<String>) {
        self.last_runtime_error = Some(error.into());
    }

    fn enable_capture_tracking_until(&mut self, deadline: Instant) {
        self.capture_tracking_deadline = Some(deadline);
        for session in self.sessions.values() {
            session.raw_forward_only.store(false, Ordering::Relaxed);
        }
    }

    fn disable_capture_tracking(&mut self) {
        self.capture_tracking_deadline = None;
        for session in self.sessions.values() {
            if session.frame_tracker.has_visible_dmabuf_window() {
                session.raw_forward_only.store(true, Ordering::Relaxed);
            }
        }
    }

    fn capture_tracking_active(&mut self) -> bool {
        let Some(deadline) = self.capture_tracking_deadline else {
            return false;
        };
        if Instant::now() <= deadline {
            return true;
        }
        self.disable_capture_tracking();
        false
    }

    fn map_resource(
        &mut self,
        client_id: WaylandClientId,
        client_resource_id: u32,
        backend_resource_id: u32,
    ) -> Result<(), String> {
        let session = self
            .sessions
            .get_mut(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
        session
            .resource_map
            .map(client_resource_id, backend_resource_id);
        Ok(())
    }

    fn track_object_interface(
        &mut self,
        client_id: WaylandClientId,
        object_id: u32,
        interface: &str,
    ) -> Result<(), String> {
        let session = self
            .sessions
            .get_mut(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
        session.track_object_interface(object_id, interface);
        Ok(())
    }

    fn set_client_event_writer(
        &mut self,
        client_id: WaylandClientId,
        writer: StdUnixStream,
    ) -> Result<(), String> {
        let session = self
            .sessions
            .get_mut(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
        session.client_event_writer = Some(writer);
        Ok(())
    }

    fn inject_click(&mut self, request: GuiClickRequest) -> Result<String, String> {
        let windows = self
            .sessions
            .values()
            .flat_map(|session| session.frame_tracker.list_windows())
            .filter(|window| window.mapped)
            .collect::<Vec<_>>();
        let selected = select_window_for_screenshot(&windows, request.window_id.as_deref())?
            .ok_or_else(|| "gui_click has no proxied Wayland window to target".to_string())?;
        let selected_window_id = selected.window_id.clone();

        for session in self.sessions.values_mut() {
            let Some(target) = session.frame_tracker.click_target_for_window(
                &selected_window_id,
                request.x,
                request.y,
            )?
            else {
                continue;
            };
            return session.inject_click(target, request.button);
        }

        Err(format!(
            "window `{selected_window_id}` disappeared before gui_click could target it"
        ))
    }

    fn invoke_intercepts(
        &mut self,
        client_id: WaylandClientId,
        hook_request: &GeneratedHookRequest,
        resource_id: u32,
    ) -> Result<(), String> {
        let session = self
            .sessions
            .get_mut(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
        for intercept in self.registry.intercepts_for(hook_request.id()) {
            intercept.apply(session, resource_id, hook_request);
        }
        Ok(())
    }

    fn invoke_intercepts_by_name(
        &mut self,
        client_id: WaylandClientId,
        request_name: &str,
        resource_id: u32,
        args: &[WaylandInterceptArg],
    ) -> Result<(), String> {
        let generated_args = generated_decoded_args_from_intercept_args(request_name, args)?;
        let hook_request = decode_generated_hook_request(request_name, &generated_args)
            .ok_or_else(|| format!("unknown generated hook request {request_name}"))?;
        self.invoke_intercepts(client_id, &hook_request, resource_id)
    }

    fn decode_request(
        &self,
        client_id: WaylandClientId,
        bytes: &[u8],
    ) -> Result<DecodedWaylandRequest, String> {
        let session = self
            .sessions
            .get(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
        decode_wayland_request(session, bytes)
    }

    fn synthetic_backend_globals(&self) -> Vec<WaylandGlobalInfo> {
        self.registry
            .global_specs()
            .into_iter()
            .enumerate()
            .map(|(index, global)| WaylandGlobalInfo {
                name: index as u32 + 1,
                interface: global.interface,
                version: global.version,
            })
            .collect()
    }

    fn ingest_request(
        &mut self,
        client_id: WaylandClientId,
        mut message: WaylandWireMessage,
    ) -> Result<IngestedWaylandRequest, String> {
        let capture_tracking_active = self.capture_tracking_active();
        let raw_forward_only = self
            .sessions
            .get(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?
            .raw_forward_only
            .load(Ordering::Relaxed)
            && !capture_tracking_active;

        let request = match self.decode_request(client_id, &message.bytes) {
            Ok(request) => Some(request),
            Err(err) => {
                trace_undecoded_wayland_message("client", &message, Some(&err));
                None
            }
        };
        let session = self
            .sessions
            .get_mut(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
        if let Some(request) = request.as_ref() {
            reassociate_client_fds(session, request, &mut message.fds);
        } else {
            apply_undecoded_client_tracking(session, &mut message)?;
        }
        let tracking_fds = duplicate_fds(message.fds.as_slice())?;
        let backend_events = if raw_forward_only {
            Vec::new()
        } else if let Some(request) = request.as_ref() {
            local_protocol_response_events(session, request)?
        } else {
            Vec::new()
        };
        let mut backend_globals = session.backend_globals.clone();
        if backend_events.is_empty()
            && let Some(backend) = session.backend.as_mut()
        {
            if let Some(request) = request.as_ref() {
                backend.track_request_objects(&self.registry.generated, request);
            }
            if let Some(request) = request.as_ref()
                && !message.fds.is_empty()
            {
                trace_wayland_proxy(format_args!(
                    "client {} forwarding {}#{}.{} fds={}",
                    client_id.0,
                    request.interface,
                    request.object_id,
                    request.request_name,
                    message.fds.len()
                ));
            }
            backend.forward_raw_request(&message)?;
            if let Some(request) = request.as_ref()
                && !message.fds.is_empty()
            {
                trace_wayland_proxy(format_args!(
                    "client {} forwarded {}#{}.{} fds={}",
                    client_id.0,
                    request.interface,
                    request.object_id,
                    request.request_name,
                    message.fds.len()
                ));
            }
            backend_globals = filtered_backend_globals(&backend.globals);
        }
        if let Some(request) = request.as_ref() {
            trace_wayland_proxy(format_args!(
                "client {} -> {}#{}.{} fds={}",
                client_id.0,
                request.interface,
                request.object_id,
                request.request_name,
                message.fds.len()
            ));
            apply_object_tracking(session, &self.registry, request)?;
            apply_window_tracking(session, request)?;
            apply_dmabuf_tracking(session, request, tracking_fds.as_slice())?;
            apply_syncobj_tracking(session, request, tracking_fds.as_slice())?;
            if let Some(hook_request) = request.hook_request.as_ref() {
                for intercept in self.registry.intercepts_for(hook_request.id()) {
                    intercept.apply(session, request.object_id, hook_request);
                }
            }
        }
        for event in &backend_events {
            if let Some(decoded) = event.decoded.as_ref() {
                apply_client_event_tracking(session, decoded)?;
            }
        }
        session.backend_globals = backend_globals;
        if session.frame_tracker.has_visible_dmabuf_window() && !capture_tracking_active {
            session.raw_forward_only.store(true, Ordering::Relaxed);
        }
        Ok(IngestedWaylandRequest {
            request,
            backend_events,
        })
    }

    fn poll_backend_events(
        &mut self,
        client_id: WaylandClientId,
    ) -> Result<Vec<WaylandBackendEvent>, String> {
        let (backend_events, backend_globals) = {
            let session = self
                .sessions
                .get_mut(&client_id)
                .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
            let Some(backend) = session.backend.as_mut() else {
                return Ok(Vec::new());
            };
            (
                backend.drain_pending_events()?,
                filtered_backend_globals(&backend.globals),
            )
        };

        let session = self
            .sessions
            .get_mut(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
        for event in &backend_events {
            if let Some(decoded) = event.decoded.as_ref() {
                apply_client_event_tracking(session, decoded)?;
            }
        }
        session.backend_globals = backend_globals;
        Ok(backend_events)
    }

    fn backend_reader_stream(
        &self,
        client_id: WaylandClientId,
    ) -> Result<Option<StdUnixStream>, String> {
        let session = self
            .sessions
            .get(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
        session
            .backend
            .as_ref()
            .map(|backend| {
                backend
                    .stream
                    .try_clone()
                    .map_err(|err| format!("failed to clone Wayland backend stream: {err}"))
            })
            .transpose()
    }

    fn raw_forward_only_flag(&self, client_id: WaylandClientId) -> Result<Arc<AtomicBool>, String> {
        let session = self
            .sessions
            .get(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
        Ok(Arc::clone(&session.raw_forward_only))
    }

    fn prepare_backend_event(
        &mut self,
        client_id: WaylandClientId,
        mut message: WaylandWireMessage,
    ) -> Result<WaylandBackendEvent, String> {
        let (decoded, backend_globals) = {
            let session = self
                .sessions
                .get_mut(&client_id)
                .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
            let Some(backend) = session.backend.as_mut() else {
                return Ok(WaylandBackendEvent {
                    encoded: message,
                    decoded: None,
                });
            };
            let decoded = decode_wayland_event(&backend.object_interfaces, &message.bytes);
            if let Ok(event) = decoded.as_ref() {
                reassociate_backend_fds(backend, event, &mut message.fds);
                trace_wayland_proxy(format_args!(
                    "backend -> {}#{}.{} fds={}",
                    event.interface,
                    event.object_id,
                    event.event_name,
                    message.fds.len()
                ));
                backend.apply_event(event);
            } else {
                trace_undecoded_wayland_message("backend", &message, decoded.as_ref().err());
            }
            let decoded = decoded.ok();
            (decoded, filtered_backend_globals(&backend.globals))
        };

        let session = self
            .sessions
            .get_mut(&client_id)
            .ok_or_else(|| format!("missing Wayland client session {}", client_id.0))?;
        if let Some(decoded) = decoded.as_ref() {
            apply_client_event_tracking(session, decoded)?;
        }
        session.backend_globals = backend_globals;
        Ok(WaylandBackendEvent {
            encoded: message,
            decoded,
        })
    }
}

fn local_protocol_response_events(
    session: &mut WaylandClientSession,
    request: &DecodedWaylandRequest,
) -> Result<Vec<WaylandBackendEvent>, String> {
    match request.implemented_request.as_ref() {
        Some(GeneratedImplementedRequest::WlDisplayGetRegistry { .. })
            if session.backend.is_some() =>
        {
            Ok(Vec::new())
        }
        Some(GeneratedImplementedRequest::WlDisplayGetRegistry { registry }) => {
            session.mark_local_registry(*registry);
            session
                .backend_globals
                .iter()
                .map(|global| {
                    encode_local_event(
                        session,
                        *registry,
                        &GeneratedEvent::WlRegistryGlobal {
                            name: global.name,
                            interface: Some(global.interface.clone()),
                            version: global.version,
                        },
                    )
                })
                .collect()
        }
        Some(GeneratedImplementedRequest::WlDisplaySync { callback }) => {
            if session.backend.is_some() {
                Ok(Vec::new())
            } else {
                session.mark_local_callback(*callback);
                Ok(vec![
                    encode_local_event(
                        session,
                        *callback,
                        &GeneratedEvent::WlCallbackDone { callback_data: 0 },
                    )?,
                    encode_local_event(
                        session,
                        1,
                        &GeneratedEvent::WlDisplayDeleteId { id: *callback },
                    )?,
                ])
            }
        }
        Some(GeneratedImplementedRequest::WlFixesDestroyRegistry {
            registry: Some(registry_id),
        }) if session.is_local_registry(*registry_id) => Ok(vec![encode_local_event(
            session,
            1,
            &GeneratedEvent::WlDisplayDeleteId { id: *registry_id },
        )?]),
        _ => Ok(Vec::new()),
    }
}

fn apply_client_event_tracking(
    session: &mut WaylandClientSession,
    event: &DecodedWaylandEvent,
) -> Result<(), String> {
    apply_object_tracking_from_specs(session, event.arg_specs, &event.args);
    if let GeneratedEvent::WlDisplayDeleteId { id } = &event.generated_event {
        session.remove_object(*id);
    }
    apply_backend_event_tracking(session, event)
}

fn reassociate_client_fds(
    session: &mut WaylandClientSession,
    request: &DecodedWaylandRequest,
    fds: &mut Vec<OwnedFd>,
) {
    reassociate_fds(
        "client",
        &mut session.pending_client_fds,
        &request.args,
        fds,
    );
}

fn apply_undecoded_client_tracking(
    session: &mut WaylandClientSession,
    message: &mut WaylandWireMessage,
) -> Result<(), String> {
    let header = decode_wayland_header(&message.bytes)?;
    let Some(interface) = session.interface_for_object(header.object_id) else {
        return Ok(());
    };
    match (interface, header.opcode) {
        ("wl_shm", 0) => {
            let mut offset = 8;
            let pool_id = read_u32_arg(&message.bytes, header.size, &mut offset)?;
            let _size = read_u32_arg(&message.bytes, header.size, &mut offset)?;
            reassociate_undecoded_client_fds(session, &mut message.fds, 1);
            track_undecoded_client_object(session, pool_id, "wl_shm_pool", "wl_shm.create_pool");
        }
        ("wl_shm_pool", 0) => {
            let mut offset = 8;
            let buffer_id = read_u32_arg(&message.bytes, header.size, &mut offset)?;
            track_undecoded_client_object(
                session,
                buffer_id,
                "wl_buffer",
                "wl_shm_pool.create_buffer",
            );
        }
        ("wl_shm_pool", 1) => {
            session.remove_object(header.object_id);
            if let Some(backend) = session.backend.as_mut() {
                backend.object_interfaces.remove(&header.object_id);
            }
        }
        ("wl_shm_pool", 2) => {}
        _ => {}
    }
    Ok(())
}

fn reassociate_undecoded_client_fds(
    session: &mut WaylandClientSession,
    fds: &mut Vec<OwnedFd>,
    expected_fds: usize,
) {
    if expected_fds == 0 {
        if !fds.is_empty() {
            session.pending_client_fds.extend(fds.drain(..));
        }
        return;
    }
    let immediate_fds = fds.len();
    let pending_before = session.pending_client_fds.len();
    let mut associated_fds = Vec::with_capacity(expected_fds);
    while associated_fds.len() < expected_fds {
        let Some(fd) = session.pending_client_fds.pop_front() else {
            break;
        };
        associated_fds.push(fd);
    }
    while associated_fds.len() < expected_fds && !fds.is_empty() {
        associated_fds.push(fds.remove(0));
    }
    if !fds.is_empty() {
        session.pending_client_fds.extend(fds.drain(..));
    }
    trace_wayland_proxy(format_args!(
        "client undecoded fd reassociation expected={expected_fds} immediate={immediate_fds} pending_before={pending_before} associated={} pending_after={}",
        associated_fds.len(),
        session.pending_client_fds.len()
    ));
    *fds = associated_fds;
}

fn track_undecoded_client_object(
    session: &mut WaylandClientSession,
    object_id: u32,
    interface: &'static str,
    request_name: &'static str,
) {
    session.track_object_interface(object_id, interface);
    if let Some(backend) = session.backend.as_mut() {
        backend
            .object_interfaces
            .insert(object_id, interface.to_string());
    }
    trace_wayland_proxy(format_args!(
        "undecoded object track {object_id} -> {interface} via {request_name}"
    ));
}

fn reassociate_backend_fds(
    backend: &mut WaylandBackendSession,
    event: &DecodedWaylandEvent,
    fds: &mut Vec<OwnedFd>,
) {
    reassociate_fds(
        "backend",
        &mut backend.pending_backend_fds,
        &event.args,
        fds,
    );
}

fn reassociate_fds(
    direction: &str,
    pending_fds: &mut VecDeque<OwnedFd>,
    args: &[DecodedWaylandArg],
    fds: &mut Vec<OwnedFd>,
) {
    let expected_fds = args
        .iter()
        .filter(|arg| matches!(arg, DecodedWaylandArg::Fd))
        .count();
    if expected_fds == 0 {
        let queued = fds.len();
        if queued > 0 {
            let pending_before = pending_fds.len();
            pending_fds.extend(fds.drain(..));
            trace_wayland_proxy(format_args!(
                "{direction} fd queue expected=0 queued={queued} pending_before={pending_before} pending_after={}",
                pending_fds.len()
            ));
        }
        return;
    }

    let immediate_fds = fds.len();
    let pending_before = pending_fds.len();
    let mut associated_fds = Vec::with_capacity(expected_fds);
    while associated_fds.len() < expected_fds {
        let Some(fd) = pending_fds.pop_front() else {
            break;
        };
        associated_fds.push(fd);
    }
    while associated_fds.len() < expected_fds && !fds.is_empty() {
        associated_fds.push(fds.remove(0));
    }
    if !fds.is_empty() {
        pending_fds.extend(fds.drain(..));
    }
    trace_wayland_proxy(format_args!(
        "{direction} fd reassociation expected={expected_fds} immediate={immediate_fds} pending_before={pending_before} associated={} pending_after={}",
        associated_fds.len(),
        pending_fds.len()
    ));
    *fds = associated_fds;
}

fn encode_local_event(
    session: &WaylandClientSession,
    sender_object_id: u32,
    event: &GeneratedEvent,
) -> Result<WaylandBackendEvent, String> {
    let bytes = encode_generated_event(sender_object_id, event)?;
    let decoded = decode_wayland_event(&session.object_interfaces, &bytes)?;
    Ok(WaylandBackendEvent {
        encoded: WaylandWireMessage {
            bytes,
            fds: Vec::new(),
        },
        decoded: Some(decoded),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct WaylandClientId(u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecodedWaylandRequest {
    pub(crate) object_id: u32,
    pub(crate) size: u16,
    pub(crate) opcode: u16,
    pub(crate) interface: String,
    pub(crate) request_name: String,
    pub(crate) request_id: GeneratedRequestId,
    pub(crate) implemented_request: Option<GeneratedImplementedRequest>,
    pub(crate) hook_request: Option<GeneratedHookRequest>,
    pub(crate) tracked_request: Option<GeneratedTrackedRequest>,
    pub(crate) args: Vec<DecodedWaylandArg>,
}

#[derive(Debug)]
struct IngestedWaylandRequest {
    request: Option<DecodedWaylandRequest>,
    backend_events: Vec<WaylandBackendEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DecodedWaylandEvent {
    object_id: u32,
    size: u16,
    opcode: u16,
    interface: String,
    event_name: String,
    arg_specs: &'static [GeneratedArgSpec],
    generated_event: GeneratedEvent,
    args: Vec<DecodedWaylandArg>,
}

#[derive(Debug)]
struct WaylandBackendEvent {
    encoded: WaylandWireMessage,
    decoded: Option<DecodedWaylandEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DecodedWaylandArg {
    Int(i32),
    Uint(u32),
    Fixed(i32),
    String(Option<String>),
    Object(Option<u32>),
    NewId(u32),
    Array(Vec<u8>),
    Fd,
}

struct WaylandClientSession {
    client_id: WaylandClientId,
    backend_globals: Vec<WaylandGlobalInfo>,
    backend: Option<WaylandBackendSession>,
    client_event_writer: Option<StdUnixStream>,
    resource_map: WaylandResourceMap,
    object_interfaces: HashMap<u32, String>,
    local_registry_ids: HashSet<u32>,
    local_callback_ids: HashSet<u32>,
    pending_client_fds: VecDeque<OwnedFd>,
    frame_tracker: WaylandFrameTracker,
    raw_forward_only: Arc<AtomicBool>,
    next_synthetic_serial: u32,
}

impl WaylandClientSession {
    fn new(
        client_id: WaylandClientId,
        backend_globals: Vec<WaylandGlobalInfo>,
        backend: Option<WaylandBackendSession>,
    ) -> Self {
        Self {
            client_id,
            backend_globals,
            backend,
            client_event_writer: None,
            resource_map: WaylandResourceMap::default(),
            object_interfaces: HashMap::new(),
            local_registry_ids: HashSet::new(),
            local_callback_ids: HashSet::new(),
            pending_client_fds: VecDeque::new(),
            frame_tracker: WaylandFrameTracker::new(format!("wayland-client-{}", client_id.0)),
            raw_forward_only: Arc::new(AtomicBool::new(false)),
            next_synthetic_serial: 1,
        }
    }

    #[allow(dead_code)]
    fn find_backend_global(&self, interface: &str) -> Option<u32> {
        self.backend_globals
            .iter()
            .find(|global| global.interface == interface)
            .map(|global| global.name)
    }

    fn track_object_interface(&mut self, object_id: u32, interface: &str) {
        self.object_interfaces
            .insert(object_id, interface.to_string());
    }

    fn interface_for_object(&self, object_id: u32) -> Option<&str> {
        self.object_interfaces.get(&object_id).map(String::as_str)
    }

    fn mark_local_registry(&mut self, object_id: u32) {
        self.local_registry_ids.insert(object_id);
    }

    fn is_local_registry(&self, object_id: u32) -> bool {
        self.local_registry_ids.contains(&object_id)
    }

    fn mark_local_callback(&mut self, object_id: u32) {
        self.local_callback_ids.insert(object_id);
    }

    fn remove_object(&mut self, object_id: u32) {
        self.object_interfaces.remove(&object_id);
        self.local_registry_ids.remove(&object_id);
        self.local_callback_ids.remove(&object_id);
        self.resource_map.unmap_client(object_id);
    }

    fn inject_click(&mut self, target: PointerClickTarget, button: u8) -> Result<String, String> {
        let pointer_id = self
            .object_interfaces
            .iter()
            .filter_map(|(object_id, interface)| (interface == "wl_pointer").then_some(*object_id))
            .max()
            .ok_or_else(|| {
                "gui_click cannot inject a Wayland click because the client has no wl_pointer"
                    .to_string()
            })?;
        let button_code = match button {
            1 => 0x110,
            2 => 0x112,
            3 => 0x111,
            _ => {
                return Err(format!(
                    "unsupported gui_click button {button}; expected 1, 2, or 3"
                ));
            }
        };
        let enter_serial = self.next_synthetic_serial();
        let press_serial = self.next_synthetic_serial();
        let release_serial = self.next_synthetic_serial();
        let time = wayland_timestamp_ms_u32();
        let writer = self.client_event_writer.as_ref().ok_or_else(|| {
            "gui_click cannot inject a Wayland click because the client stream is unavailable"
                .to_string()
        })?;
        let events = [
            GeneratedEvent::WlPointerEnter {
                serial: enter_serial,
                surface: Some(target.surface_id),
                surface_x: fixed_from_i64(target.surface_x),
                surface_y: fixed_from_i64(target.surface_y),
            },
            GeneratedEvent::WlPointerMotion {
                time,
                surface_x: fixed_from_i64(target.surface_x),
                surface_y: fixed_from_i64(target.surface_y),
            },
            GeneratedEvent::WlPointerFrame,
            GeneratedEvent::WlPointerButton {
                serial: press_serial,
                time,
                button: button_code,
                state: 1,
            },
            GeneratedEvent::WlPointerFrame,
            GeneratedEvent::WlPointerButton {
                serial: release_serial,
                time: time.wrapping_add(1),
                button: button_code,
                state: 0,
            },
            GeneratedEvent::WlPointerFrame,
        ];
        for event in events {
            let bytes = encode_generated_event(pointer_id, &event)?;
            send_wayland_wire_message(writer, &bytes, &[])?;
        }
        Ok(format!(
            "clicked window `{}` at screenshot pixel ({}, {}) as surface coordinate ({}, {})",
            target.window_id,
            target.screenshot_x,
            target.screenshot_y,
            target.surface_x,
            target.surface_y
        ))
    }

    fn next_synthetic_serial(&mut self) -> u32 {
        let serial = self.next_synthetic_serial;
        self.next_synthetic_serial = self.next_synthetic_serial.wrapping_add(1).max(1);
        serial
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WaylandGlobalInfo {
    pub(crate) name: u32,
    pub(crate) interface: String,
    pub(crate) version: u32,
}

fn filtered_backend_globals(globals: &[WaylandGlobalInfo]) -> Vec<WaylandGlobalInfo> {
    globals
        .iter()
        .filter(|global| !is_suppressed_backend_global(&global.interface))
        .cloned()
        .collect()
}

fn is_suppressed_backend_global(interface: &str) -> bool {
    SUPPRESSED_BACKEND_GLOBALS.contains(&interface)
}

fn is_suppressed_registry_global_event(event: &DecodedWaylandEvent) -> bool {
    matches!(
        &event.generated_event,
        GeneratedEvent::WlRegistryGlobal {
            interface: Some(interface),
            ..
        } if is_suppressed_backend_global(interface)
    )
}

#[derive(Default)]
struct WaylandResourceMap {
    client_to_backend: HashMap<u32, u32>,
    backend_to_client: HashMap<u32, u32>,
}

impl WaylandResourceMap {
    fn map(&mut self, client_resource_id: u32, backend_resource_id: u32) {
        if let Some(previous_backend) = self
            .client_to_backend
            .insert(client_resource_id, backend_resource_id)
        {
            self.backend_to_client.remove(&previous_backend);
        }
        if let Some(previous_client) = self
            .backend_to_client
            .insert(backend_resource_id, client_resource_id)
        {
            self.client_to_backend.remove(&previous_client);
        }
    }

    #[allow(dead_code)]
    fn unmap_client(&mut self, client_resource_id: u32) -> Option<u32> {
        let backend_resource_id = self.client_to_backend.remove(&client_resource_id)?;
        self.backend_to_client.remove(&backend_resource_id);
        Some(backend_resource_id)
    }

    #[allow(dead_code)]
    fn backend_for(&self, client_resource_id: u32) -> Option<u32> {
        self.client_to_backend.get(&client_resource_id).copied()
    }

    #[allow(dead_code)]
    fn client_for(&self, backend_resource_id: u32) -> Option<u32> {
        self.backend_to_client.get(&backend_resource_id).copied()
    }

    fn len(&self) -> usize {
        self.client_to_backend.len()
    }
}

struct WaylandProtocolRegistry {
    generated: WaylandGeneratedProtocolRegistry,
    intercepts: WaylandHookRegistry<WaylandInterceptHook>,
}

impl WaylandProtocolRegistry {
    fn global_specs(&self) -> Vec<WaylandGlobalBinding> {
        self.generated
            .globals()
            .iter()
            .map(|global| WaylandGlobalBinding {
                interface: global.interface_name.to_string(),
                version: global.version,
            })
            .collect()
    }

    fn global_names(&self) -> Vec<String> {
        self.generated
            .globals()
            .iter()
            .map(|global| global.interface_name.to_string())
            .collect()
    }

    fn register_intercept(
        &mut self,
        request_id: GeneratedHookRequestId,
        hook: WaylandInterceptHook,
    ) {
        self.intercepts.register(request_id, hook);
    }

    fn intercept_names(&self) -> Vec<String> {
        self.generated
            .hook_requests()
            .filter(|hook| self.intercepts.has_hooks(hook.id))
            .map(|hook| hook.request_name.to_string())
            .collect()
    }

    fn intercepts_for(&self, request_id: GeneratedHookRequestId) -> &[WaylandInterceptHook] {
        self.intercepts.hooks_for(request_id)
    }

    fn request_by_id(
        &self,
        request_id: GeneratedRequestId,
    ) -> Option<(
        &'static crate::gui_wayland_generated::GeneratedInterfaceSpec,
        &'static crate::gui_wayland_generated::GeneratedMessageSpec,
    )> {
        self.generated.request_by_id(request_id)
    }

    fn hook_request_id(&self, request_name: &str) -> Option<GeneratedHookRequestId> {
        self.generated
            .hook_request_by_name(request_name)
            .map(|hook| hook.id)
    }
}

impl Default for WaylandProtocolRegistry {
    fn default() -> Self {
        Self {
            generated: WaylandGeneratedProtocolRegistry::new(),
            intercepts: WaylandHookRegistry::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WaylandGlobalBinding {
    interface: String,
    version: u32,
}

struct WaylandBackendSession {
    stream: StdUnixStream,
    globals: Vec<WaylandGlobalInfo>,
    object_interfaces: HashMap<u32, String>,
    pending_backend_fds: VecDeque<OwnedFd>,
}

impl WaylandBackendSession {
    fn connect(config: &WaylandProxyConfig) -> Result<Self, String> {
        let socket_path = backend_socket_path(config)?;
        let stream = StdUnixStream::connect(&socket_path).map_err(|err| {
            format!(
                "failed to connect to Wayland backend {}: {err}",
                socket_path.display()
            )
        })?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|err| format!("failed to set Wayland backend read timeout: {err}"))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|err| format!("failed to set Wayland backend write timeout: {err}"))?;

        let globals = discover_backend_globals(&socket_path)?;
        let session = Self {
            stream,
            globals,
            object_interfaces: HashMap::from([(1, "wl_display".to_string())]),
            pending_backend_fds: VecDeque::new(),
        };
        session.set_runtime_timeouts()?;
        Ok(session)
    }

    fn set_runtime_timeouts(&self) -> Result<(), String> {
        self.stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .map_err(|err| format!("failed to set Wayland backend read timeout: {err}"))?;
        self.stream
            .set_write_timeout(Some(Duration::from_millis(100)))
            .map_err(|err| format!("failed to set Wayland backend write timeout: {err}"))?;
        Ok(())
    }

    fn track_request_objects(
        &mut self,
        generated: &WaylandGeneratedProtocolRegistry,
        request: &DecodedWaylandRequest,
    ) {
        apply_backend_object_tracking(&mut self.object_interfaces, generated, request);
    }

    fn forward_raw_request(&mut self, message: &WaylandWireMessage) -> Result<(), String> {
        send_wayland_wire_message(&self.stream, &message.bytes, &message.fds)
    }

    fn drain_pending_events(&mut self) -> Result<Vec<WaylandBackendEvent>, String> {
        let mut encoded_events = Vec::new();
        while encoded_events.len() < MAX_BACKEND_EVENTS_PER_DRAIN {
            let mut message = match read_wayland_wire_message_blocking(&self.stream, 16) {
                Ok(message) => message,
                Err(err) if is_timeout_error(&err) => break,
                Err(err) => return Err(err),
            };
            let decoded = decode_wayland_event(&self.object_interfaces, &message.bytes);
            if let Ok(event) = decoded.as_ref() {
                reassociate_backend_fds(self, event, &mut message.fds);
                trace_wayland_proxy(format_args!(
                    "backend -> {}#{}.{} fds={}",
                    event.interface,
                    event.object_id,
                    event.event_name,
                    message.fds.len()
                ));
                self.apply_event(event);
            } else {
                trace_undecoded_wayland_message("backend", &message, decoded.as_ref().err());
            }
            let decoded = decoded.ok();
            encoded_events.push(WaylandBackendEvent {
                encoded: message,
                decoded,
            });
        }
        Ok(encoded_events)
    }

    fn apply_event(&mut self, event: &DecodedWaylandEvent) {
        apply_object_interfaces_from_event(&mut self.object_interfaces, event);
        if let GeneratedEvent::WlRegistryGlobal {
            name,
            interface: Some(interface),
            version,
        } = &event.generated_event
        {
            self.globals.push(WaylandGlobalInfo {
                name: *name,
                interface: interface.clone(),
                version: *version,
            });
        }
    }
}

fn discover_backend_globals(socket_path: &PathBuf) -> Result<Vec<WaylandGlobalInfo>, String> {
    let mut stream = StdUnixStream::connect(socket_path).map_err(|err| {
        format!(
            "failed to connect to Wayland backend {} for global discovery: {err}",
            socket_path.display()
        )
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| format!("failed to set Wayland backend discovery read timeout: {err}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| format!("failed to set Wayland backend discovery write timeout: {err}"))?;
    stream
        .write_all(&encode_u32_message(1, 1, &[BACKEND_BOOTSTRAP_REGISTRY_ID]))
        .map_err(|err| format!("failed to request Wayland backend registry: {err}"))?;
    stream
        .write_all(&encode_u32_message(1, 0, &[BACKEND_BOOTSTRAP_CALLBACK_ID]))
        .map_err(|err| format!("failed to request Wayland backend sync: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("failed to flush Wayland backend bootstrap: {err}"))?;

    let mut object_interfaces = HashMap::from([
        (1, "wl_display".to_string()),
        (BACKEND_BOOTSTRAP_REGISTRY_ID, "wl_registry".to_string()),
        (BACKEND_BOOTSTRAP_CALLBACK_ID, "wl_callback".to_string()),
    ]);
    let mut globals = Vec::new();
    loop {
        let bytes = match read_wayland_message(&mut stream) {
            Ok(bytes) => bytes,
            Err(err) if is_timeout_error(&err) => break,
            Err(err) => return Err(err),
        };
        let event = decode_wayland_event(&object_interfaces, &bytes)?;
        apply_object_interfaces_from_event(&mut object_interfaces, &event);
        if let GeneratedEvent::WlRegistryGlobal {
            name,
            interface: Some(interface),
            version,
        } = &event.generated_event
        {
            globals.push(WaylandGlobalInfo {
                name: *name,
                interface: interface.clone(),
                version: *version,
            });
        }
        if event.object_id == BACKEND_BOOTSTRAP_CALLBACK_ID
            && event.event_name == "wl_callback.done"
        {
            break;
        }
    }
    Ok(globals)
}

#[derive(Clone)]
struct WaylandInterceptHook {
    kind: WaylandInterceptKind,
}

impl WaylandInterceptHook {
    fn apply(
        &self,
        session: &mut WaylandClientSession,
        resource_id: u32,
        request: &GeneratedHookRequest,
    ) {
        match (self.kind, request) {
            (
                WaylandInterceptKind::SurfaceAttach,
                GeneratedHookRequest::WlSurfaceAttach { buffer, .. },
            ) => {
                session
                    .frame_tracker
                    .set_surface_buffer(resource_id, *buffer);
            }
            (
                WaylandInterceptKind::SurfaceDamage,
                GeneratedHookRequest::WlSurfaceDamage {
                    x,
                    y,
                    width,
                    height,
                },
            )
            | (
                WaylandInterceptKind::SurfaceDamage,
                GeneratedHookRequest::WlSurfaceDamageBuffer {
                    x,
                    y,
                    width,
                    height,
                },
            ) => {
                session.frame_tracker.add_damage(
                    resource_id,
                    DamageRect {
                        x: *x,
                        y: *y,
                        width: *width,
                        height: *height,
                    },
                );
            }
            (WaylandInterceptKind::SurfaceCommit, GeneratedHookRequest::WlSurfaceCommit) => {
                session.frame_tracker.commit_surface(resource_id);
            }
            (WaylandInterceptKind::TimelineImport, _)
            | (WaylandInterceptKind::AcquirePoint, _)
            | (WaylandInterceptKind::ReleasePoint, _) => {}
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum WaylandInterceptKind {
    SurfaceAttach,
    SurfaceDamage,
    SurfaceCommit,
    TimelineImport,
    AcquirePoint,
    ReleasePoint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WaylandInterceptArg {
    I32(i32),
    U32(u32),
    Resource(u32),
}

impl WaylandInterceptArg {
    fn from_decoded(arg: &DecodedWaylandArg) -> Option<Self> {
        match arg {
            DecodedWaylandArg::Int(value) | DecodedWaylandArg::Fixed(value) => {
                Some(Self::I32(*value))
            }
            DecodedWaylandArg::Uint(value) | DecodedWaylandArg::NewId(value) => {
                Some(Self::U32(*value))
            }
            DecodedWaylandArg::Object(Some(value)) => Some(Self::Resource(*value)),
            DecodedWaylandArg::String(_)
            | DecodedWaylandArg::Object(None)
            | DecodedWaylandArg::Array(_)
            | DecodedWaylandArg::Fd => None,
        }
    }
}

impl GeneratedDecodedArg {
    fn from_decoded(arg: &DecodedWaylandArg) -> Self {
        match arg {
            DecodedWaylandArg::Int(value) => Self::Int(*value),
            DecodedWaylandArg::Uint(value) => Self::Uint(*value),
            DecodedWaylandArg::Fixed(value) => Self::Fixed(*value),
            DecodedWaylandArg::String(value) => Self::String(value.clone()),
            DecodedWaylandArg::Object(value) => Self::Object(*value),
            DecodedWaylandArg::NewId(value) => Self::NewId(*value),
            DecodedWaylandArg::Array(value) => Self::Array(value.clone()),
            DecodedWaylandArg::Fd => Self::Fd,
        }
    }
}

fn generated_decoded_args_from_intercept_args(
    request_name: &str,
    args: &[WaylandInterceptArg],
) -> Result<Vec<GeneratedDecodedArg>, String> {
    let (_, request) = find_generated_request(request_name)
        .ok_or_else(|| format!("missing generated request metadata for {request_name}"))?;
    if request.args.len() != args.len() {
        return Err(format!(
            "generated hook request {request_name} expected {} args, got {}",
            request.args.len(),
            args.len()
        ));
    }

    request
        .args
        .iter()
        .zip(args)
        .map(|(arg_spec, arg)| match (arg_spec.kind, arg) {
            (GeneratedArgKind::Int, WaylandInterceptArg::I32(value))
            | (GeneratedArgKind::Fixed, WaylandInterceptArg::I32(value)) => {
                Ok(GeneratedDecodedArg::Int(*value))
            }
            (GeneratedArgKind::Uint, WaylandInterceptArg::U32(value)) => {
                Ok(GeneratedDecodedArg::Uint(*value))
            }
            (GeneratedArgKind::NewId, WaylandInterceptArg::U32(value)) => {
                Ok(GeneratedDecodedArg::NewId(*value))
            }
            (GeneratedArgKind::Object, WaylandInterceptArg::Resource(value)) => {
                Ok(GeneratedDecodedArg::Object(Some(*value)))
            }
            (expected, actual) => Err(format!(
                "generated hook request {request_name} arg {} expected {:?}, got {:?}",
                arg_spec.name, expected, actual
            )),
        })
        .collect()
}

struct WaylandFrameTracker {
    window_id_prefix: String,
    next_commit_serial: u64,
    next_window_id: u64,
    dmabuf_params: HashMap<u32, PendingDmabufParams>,
    buffers: HashMap<u32, TrackedBuffer>,
    surfaces: HashMap<u32, TrackedSurface>,
    windows: HashMap<String, TrackedWindow>,
    surface_to_window: HashMap<u32, String>,
    xdg_surface_to_surface: HashMap<u32, u32>,
    xdg_toplevel_to_window: HashMap<u32, String>,
    viewport_to_surface: HashMap<u32, u32>,
    syncobj_surface_to_surface: HashMap<u32, u32>,
    syncobj_timelines: HashMap<u32, TrackedSyncobjTimeline>,
}

impl WaylandFrameTracker {
    fn new(window_id_prefix: String) -> Self {
        Self {
            window_id_prefix,
            next_commit_serial: 0,
            next_window_id: 0,
            dmabuf_params: HashMap::new(),
            buffers: HashMap::new(),
            surfaces: HashMap::new(),
            windows: HashMap::new(),
            surface_to_window: HashMap::new(),
            xdg_surface_to_surface: HashMap::new(),
            xdg_toplevel_to_window: HashMap::new(),
            viewport_to_surface: HashMap::new(),
            syncobj_surface_to_surface: HashMap::new(),
            syncobj_timelines: HashMap::new(),
        }
    }

    fn note_dmabuf_params_created(&mut self, params_id: u32) {
        self.dmabuf_params.insert(
            params_id,
            PendingDmabufParams {
                planes: Vec::new(),
                pending_create: None,
            },
        );
    }

    fn destroy_dmabuf_params(&mut self, params_id: u32) {
        self.dmabuf_params.remove(&params_id);
    }

    fn note_dmabuf_plane(
        &mut self,
        params_id: u32,
        plane: TrackedDmabufPlane,
    ) -> Result<(), String> {
        let params = self
            .dmabuf_params
            .get_mut(&params_id)
            .ok_or_else(|| format!("missing dmabuf params object {params_id}"))?;
        params.planes.push(plane);
        params.planes.sort_by_key(|plane| plane.plane_idx);
        Ok(())
    }

    fn note_dmabuf_create_immed(
        &mut self,
        params_id: u32,
        buffer_id: u32,
        width: u32,
        height: u32,
        format: u32,
        flags: u32,
    ) -> Result<(), String> {
        let params = self
            .dmabuf_params
            .get(&params_id)
            .ok_or_else(|| format!("missing dmabuf params object {params_id}"))?;
        let planes = params
            .planes
            .iter()
            .map(|plane| {
                Ok(TrackedDmabufPlane {
                    fd: duplicate_fd(&plane.fd)?,
                    plane_idx: plane.plane_idx,
                    offset: plane.offset,
                    stride: plane.stride,
                    modifier: plane.modifier,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        self.buffers.insert(
            buffer_id,
            TrackedBuffer {
                width,
                height,
                rgba: None,
                source: TrackedBufferSource::Dmabuf(TrackedDmabufBuffer {
                    width,
                    height,
                    format,
                    flags,
                    planes,
                }),
            },
        );
        Ok(())
    }

    fn note_dmabuf_create(
        &mut self,
        params_id: u32,
        width: u32,
        height: u32,
        format: u32,
        flags: u32,
    ) -> Result<(), String> {
        let params = self
            .dmabuf_params
            .get_mut(&params_id)
            .ok_or_else(|| format!("missing dmabuf params object {params_id}"))?;
        params.pending_create = Some(PendingDmabufCreate {
            width,
            height,
            format,
            flags,
        });
        Ok(())
    }

    fn note_dmabuf_created_from_event(
        &mut self,
        params_id: u32,
        buffer_id: u32,
    ) -> Result<(), String> {
        let params = self
            .dmabuf_params
            .get(&params_id)
            .ok_or_else(|| format!("missing dmabuf params object {params_id}"))?;
        let pending_create = params.pending_create.ok_or_else(|| {
            format!("dmabuf params object {params_id} has no pending create state")
        })?;
        let planes = params
            .planes
            .iter()
            .map(|plane| {
                Ok(TrackedDmabufPlane {
                    fd: duplicate_fd(&plane.fd)?,
                    plane_idx: plane.plane_idx,
                    offset: plane.offset,
                    stride: plane.stride,
                    modifier: plane.modifier,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        self.buffers.insert(
            buffer_id,
            TrackedBuffer {
                width: pending_create.width,
                height: pending_create.height,
                rgba: None,
                source: TrackedBufferSource::Dmabuf(TrackedDmabufBuffer {
                    width: pending_create.width,
                    height: pending_create.height,
                    format: pending_create.format,
                    flags: pending_create.flags,
                    planes,
                }),
            },
        );
        Ok(())
    }

    fn set_surface_buffer(&mut self, surface_id: u32, buffer_id: Option<u32>) {
        self.ensure_window_for_surface(surface_id);
        let buffer_state = buffer_id.and_then(|id| {
            self.buffers.get(&id).map(|buffer| {
                (
                    buffer.width,
                    buffer.height,
                    buffer.rgba.clone().unwrap_or_default(),
                    buffer.kind_name(),
                    buffer.capture_error(),
                )
            })
        });
        let surface = self.surface_mut(surface_id);
        surface.buffer_id = buffer_id;
        if let Some((width, height, rgba, kind_name, capture_error)) = buffer_state {
            surface.width = width.max(1);
            surface.height = height.max(1);
            surface.rgba = rgba;
            surface.buffer_kind = Some(kind_name);
            surface.capture_error = capture_error;
        } else if buffer_id.is_none() {
            surface.width = 1;
            surface.height = 1;
            surface.rgba = vec![0, 0, 0, 0];
            surface.buffer_kind = None;
            surface.capture_error = None;
        }
        self.sync_window_from_surface(surface_id);
    }

    fn destroy_buffer(&mut self, buffer_id: u32) {
        self.buffers.remove(&buffer_id);
        for surface in self.surfaces.values_mut() {
            if surface.buffer_id == Some(buffer_id) {
                surface.buffer_id = None;
            }
        }
    }

    fn add_damage(&mut self, surface_id: u32, rect: DamageRect) {
        self.surface_mut(surface_id).damage.push(rect);
    }

    fn commit_surface(&mut self, surface_id: u32) {
        self.ensure_window_for_surface(surface_id);
        self.next_commit_serial = self.next_commit_serial.saturating_add(1);
        let commit_serial = self.next_commit_serial;
        let surface = self.surface_mut(surface_id);
        surface.commit_serial = commit_serial;
        if surface.buffer_id.is_some() {
            surface.has_committed_buffer = true;
        }
        surface.last_acquire = surface.pending_acquire.take();
        surface.last_release = surface.pending_release.take();
        surface.damage.clear();
        self.sync_window_from_surface(surface_id);
    }

    fn latest_surface(&self) -> Option<&TrackedSurface> {
        self.surfaces
            .values()
            .max_by_key(|surface| surface.commit_serial)
    }

    fn list_windows(&self) -> Vec<GuiWindowInfo> {
        let mut windows = self
            .windows
            .values()
            .map(|window| GuiWindowInfo {
                window_id: window.window_id.clone(),
                title: window.title.clone(),
                app_id: window.app_id.clone(),
                width: window.width.max(1),
                height: window.height.max(1),
                mapped: window.mapped,
                focused: window.focused,
                commit_serial: window.commit_serial,
                on_output: window.output_count > 0,
                output_count: window.output_count,
                buffer_kind: self
                    .surfaces
                    .get(&window.wl_surface_id)
                    .and_then(|surface| surface.buffer_kind.map(str::to_string)),
                sync_state: self
                    .surfaces
                    .get(&window.wl_surface_id)
                    .and_then(TrackedSurface::sync_state),
                capturable: self
                    .surfaces
                    .get(&window.wl_surface_id)
                    .map(|surface| {
                        !surface.rgba.is_empty()
                            || surface
                                .buffer_id
                                .and_then(|buffer_id| self.buffers.get(&buffer_id))
                                .map(TrackedBuffer::has_readback)
                                .unwrap_or(false)
                    })
                    .unwrap_or(false),
                capture_error: self
                    .surfaces
                    .get(&window.wl_surface_id)
                    .and_then(|surface| surface.capture_error.clone()),
            })
            .collect::<Vec<_>>();
        windows.sort_by(|left, right| {
            right
                .commit_serial
                .cmp(&left.commit_serial)
                .then_with(|| left.window_id.cmp(&right.window_id))
        });
        windows
    }

    fn list_capturable_windows(&self) -> Vec<GuiWindowInfo> {
        self.list_windows()
            .into_iter()
            .filter(|window| {
                window.mapped
                    && window.commit_serial > 0
                    && self
                        .surface_for_window(&window.window_id)
                        .map(|surface| !surface.rgba.is_empty())
                        .unwrap_or(false)
            })
            .collect()
    }

    fn has_visible_dmabuf_window(&self) -> bool {
        self.windows.values().any(|window| {
            window.mapped
                && window.output_count > 0
                && self
                    .surfaces
                    .get(&window.wl_surface_id)
                    .map(|surface| matches!(surface.buffer_kind, Some("dmabuf")))
                    .unwrap_or(false)
        })
    }

    fn latest_commit_serial(&self) -> u64 {
        self.latest_surface()
            .map(|surface| surface.commit_serial)
            .unwrap_or(0)
    }

    fn surface_mut(&mut self, surface_id: u32) -> &mut TrackedSurface {
        self.surfaces
            .entry(surface_id)
            .or_insert_with(|| TrackedSurface {
                id: surface_id,
                buffer_id: None,
                width: 1,
                height: 1,
                rgba: Vec::new(),
                output_ids: BTreeSet::new(),
                buffer_kind: None,
                capture_error: None,
                pending_acquire: None,
                pending_release: None,
                last_acquire: None,
                last_release: None,
                damage: Vec::new(),
                commit_serial: 0,
                has_committed_buffer: false,
                xdg_configure_seen: false,
                xdg_configure_acked: false,
                viewport_destination: None,
            })
    }

    fn note_xdg_surface_created(&mut self, xdg_surface_id: u32, wl_surface_id: u32) {
        self.xdg_surface_to_surface
            .insert(xdg_surface_id, wl_surface_id);
    }

    fn note_viewport_created(&mut self, viewport_id: u32, wl_surface_id: u32) {
        self.viewport_to_surface.insert(viewport_id, wl_surface_id);
        self.ensure_window_for_surface(wl_surface_id);
    }

    fn note_viewport_destroyed(&mut self, viewport_id: u32) {
        if let Some(wl_surface_id) = self.viewport_to_surface.remove(&viewport_id) {
            self.surface_mut(wl_surface_id).viewport_destination = None;
            self.sync_window_from_surface(wl_surface_id);
        }
    }

    fn note_viewport_destination(
        &mut self,
        viewport_id: u32,
        width: i32,
        height: i32,
    ) -> Result<(), String> {
        let Some(wl_surface_id) = self.viewport_to_surface.get(&viewport_id).copied() else {
            return Err(format!("missing wl_surface for wp_viewport {viewport_id}"));
        };
        let destination = if width == -1 && height == -1 {
            None
        } else {
            Some((clamp_dimension(width), clamp_dimension(height)))
        };
        self.surface_mut(wl_surface_id).viewport_destination = destination;
        self.sync_window_from_surface(wl_surface_id);
        Ok(())
    }

    fn note_xdg_toplevel_created(
        &mut self,
        xdg_surface_id: u32,
        xdg_toplevel_id: u32,
    ) -> Result<String, String> {
        let Some(&wl_surface_id) = self.xdg_surface_to_surface.get(&xdg_surface_id) else {
            return Err(format!(
                "missing wl_surface for xdg_surface {xdg_surface_id}"
            ));
        };
        let window_id = self.ensure_window_for_surface(wl_surface_id);
        self.xdg_toplevel_to_window
            .insert(xdg_toplevel_id, window_id.clone());
        let surface = self.surface_mut(wl_surface_id).clone();
        let window = self
            .windows
            .entry(window_id.clone())
            .or_insert_with(|| TrackedWindow {
                window_id: window_id.clone(),
                wl_surface_id,
                xdg_surface_id: Some(xdg_surface_id),
                xdg_toplevel_id: Some(xdg_toplevel_id),
                title: None,
                app_id: None,
                width: surface.width,
                height: surface.height,
                mapped: false,
                focused: false,
                commit_serial: surface.commit_serial,
                output_count: surface.output_ids.len(),
            });
        window.wl_surface_id = wl_surface_id;
        window.xdg_surface_id = Some(xdg_surface_id);
        window.xdg_toplevel_id = Some(xdg_toplevel_id);
        window.width = surface.width.max(1);
        window.height = surface.height.max(1);
        window.commit_serial = surface.commit_serial;
        Ok(window_id)
    }

    fn note_xdg_toplevel_title(&mut self, xdg_toplevel_id: u32, title: Option<String>) {
        if let Some(window) = self.window_mut_for_toplevel(xdg_toplevel_id) {
            window.title = title;
        }
    }

    fn note_xdg_toplevel_app_id(&mut self, xdg_toplevel_id: u32, app_id: Option<String>) {
        if let Some(window) = self.window_mut_for_toplevel(xdg_toplevel_id) {
            window.app_id = app_id;
        }
    }

    fn note_window_geometry(
        &mut self,
        xdg_surface_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let Some(&wl_surface_id) = self.xdg_surface_to_surface.get(&xdg_surface_id) else {
            return Err(format!(
                "missing wl_surface for xdg_surface {xdg_surface_id}"
            ));
        };
        if let Some(window_id) = self.surface_to_window.get(&wl_surface_id).cloned()
            && let Some(window) = self.windows.get_mut(&window_id)
        {
            window.width = width.max(1);
            window.height = height.max(1);
        }
        Ok(())
    }

    fn note_xdg_surface_configure(&mut self, xdg_surface_id: u32) {
        if let Some(wl_surface_id) = self.xdg_surface_to_surface.get(&xdg_surface_id).copied() {
            self.surface_mut(wl_surface_id).xdg_configure_seen = true;
            self.sync_window_from_surface(wl_surface_id);
        }
    }

    fn note_xdg_surface_ack_configure(&mut self, xdg_surface_id: u32) {
        if let Some(wl_surface_id) = self.xdg_surface_to_surface.get(&xdg_surface_id).copied() {
            self.surface_mut(wl_surface_id).xdg_configure_acked = true;
            self.sync_window_from_surface(wl_surface_id);
        }
    }

    fn surface_for_window(&self, window_id: &str) -> Option<&TrackedSurface> {
        let window = self.windows.get(window_id)?;
        self.surfaces.get(&window.wl_surface_id)
    }

    fn click_target_for_window(
        &self,
        window_id: &str,
        x: i64,
        y: i64,
    ) -> Result<Option<PointerClickTarget>, String> {
        let Some(window) = self.windows.get(window_id) else {
            return Ok(None);
        };
        let surface = self.surfaces.get(&window.wl_surface_id).ok_or_else(|| {
            format!(
                "missing wl_surface {} for window `{window_id}`",
                window.wl_surface_id
            )
        })?;
        let screenshot_x = x.clamp(0, i64::from(surface.width.saturating_sub(1)));
        let screenshot_y = y.clamp(0, i64::from(surface.height.saturating_sub(1)));
        let (logical_width, logical_height) = surface
            .viewport_destination
            .unwrap_or((surface.width.max(1), surface.height.max(1)));
        let surface_x = screenshot_x.saturating_mul(i64::from(logical_width.max(1)))
            / i64::from(surface.width.max(1));
        let surface_y = screenshot_y.saturating_mul(i64::from(logical_height.max(1)))
            / i64::from(surface.height.max(1));
        Ok(Some(PointerClickTarget {
            window_id: window_id.to_string(),
            surface_id: window.wl_surface_id,
            screenshot_x,
            screenshot_y,
            surface_x,
            surface_y,
        }))
    }

    fn capture_window_rgba(&self, window_id: &str) -> Option<Result<CapturedRgbaFrame, String>> {
        let surface = self.surface_for_window(window_id)?;
        if !surface.rgba.is_empty() {
            return Some(Ok(CapturedRgbaFrame {
                width: surface.width,
                height: surface.height,
                rgba: surface.rgba.clone(),
            }));
        }
        let buffer_id = surface.buffer_id?;
        let buffer = self.buffers.get(&buffer_id)?;
        if let Some(acquire) = surface.last_acquire
            && let Err(err) = self.wait_sync_point(acquire)
        {
            return Some(Err(err));
        }
        Some(buffer.read_rgba(surface))
    }

    fn wait_sync_point(&self, point: TrackedSyncPoint) -> Result<(), String> {
        let Some(timeline_id) = point.timeline_id else {
            return Ok(());
        };
        let timeline = self
            .syncobj_timelines
            .get(&timeline_id)
            .ok_or_else(|| format!("missing syncobj timeline {timeline_id}"))?;
        wait_drm_syncobj_timeline(&timeline.fd, point.point)
    }

    fn ensure_window_for_surface(&mut self, surface_id: u32) -> String {
        if let Some(window_id) = self.surface_to_window.get(&surface_id).cloned() {
            return window_id;
        }
        self.next_window_id = self.next_window_id.saturating_add(1);
        let window_id = format!("{}-window-{}", self.window_id_prefix, self.next_window_id);
        let surface = self.surface_mut(surface_id).clone();
        self.surface_to_window.insert(surface_id, window_id.clone());
        self.windows.insert(
            window_id.clone(),
            TrackedWindow {
                window_id: window_id.clone(),
                wl_surface_id: surface_id,
                xdg_surface_id: None,
                xdg_toplevel_id: None,
                title: None,
                app_id: None,
                width: surface.width.max(1),
                height: surface.height.max(1),
                mapped: surface.has_committed_buffer,
                focused: false,
                commit_serial: surface.commit_serial,
                output_count: surface.output_ids.len(),
            },
        );
        window_id
    }

    fn sync_window_from_surface(&mut self, surface_id: u32) {
        let window_id = self.ensure_window_for_surface(surface_id);
        let Some(surface) = self.surfaces.get(&surface_id).cloned() else {
            return;
        };
        if let Some(window) = self.windows.get_mut(&window_id) {
            window.width = surface.width.max(1);
            window.height = surface.height.max(1);
            window.commit_serial = surface.commit_serial;
            window.mapped = surface.has_committed_buffer;
            window.output_count = surface.output_ids.len();
        }
    }

    fn window_mut_for_toplevel(&mut self, xdg_toplevel_id: u32) -> Option<&mut TrackedWindow> {
        let window_id = self.xdg_toplevel_to_window.get(&xdg_toplevel_id)?.clone();
        self.windows.get_mut(&window_id)
    }

    fn note_surface_enter(&mut self, surface_id: u32, output_id: u32) {
        self.surface_mut(surface_id).output_ids.insert(output_id);
        self.sync_window_from_surface(surface_id);
    }

    fn note_surface_leave(&mut self, surface_id: u32, output_id: u32) {
        self.surface_mut(surface_id).output_ids.remove(&output_id);
        self.sync_window_from_surface(surface_id);
    }

    fn note_syncobj_surface_created(
        &mut self,
        syncobj_surface_id: u32,
        wl_surface_id: Option<u32>,
    ) {
        if let Some(wl_surface_id) = wl_surface_id {
            self.syncobj_surface_to_surface
                .insert(syncobj_surface_id, wl_surface_id);
            self.ensure_window_for_surface(wl_surface_id);
        }
    }

    fn note_syncobj_surface_destroyed(&mut self, syncobj_surface_id: u32) {
        self.syncobj_surface_to_surface.remove(&syncobj_surface_id);
    }

    fn note_syncobj_timeline_imported(&mut self, timeline_id: u32, fd: OwnedFd) {
        self.syncobj_timelines
            .insert(timeline_id, TrackedSyncobjTimeline { fd });
    }

    fn note_syncobj_timeline_destroyed(&mut self, timeline_id: u32) {
        self.syncobj_timelines.remove(&timeline_id);
    }

    fn note_syncobj_acquire_point(
        &mut self,
        syncobj_surface_id: u32,
        timeline_id: Option<u32>,
        point: u64,
    ) -> Result<(), String> {
        let surface_id = self.surface_id_for_syncobj_surface(syncobj_surface_id)?;
        if let Some(timeline_id) = timeline_id {
            self.ensure_syncobj_timeline(timeline_id)?;
        }
        self.surface_mut(surface_id).pending_acquire =
            Some(TrackedSyncPoint { timeline_id, point });
        self.sync_window_from_surface(surface_id);
        Ok(())
    }

    fn note_syncobj_release_point(
        &mut self,
        syncobj_surface_id: u32,
        timeline_id: Option<u32>,
        point: u64,
    ) -> Result<(), String> {
        let surface_id = self.surface_id_for_syncobj_surface(syncobj_surface_id)?;
        if let Some(timeline_id) = timeline_id {
            self.ensure_syncobj_timeline(timeline_id)?;
        }
        self.surface_mut(surface_id).pending_release =
            Some(TrackedSyncPoint { timeline_id, point });
        self.sync_window_from_surface(surface_id);
        Ok(())
    }

    fn surface_id_for_syncobj_surface(&self, syncobj_surface_id: u32) -> Result<u32, String> {
        self.syncobj_surface_to_surface
            .get(&syncobj_surface_id)
            .copied()
            .ok_or_else(|| format!("missing wl_surface for syncobj surface {syncobj_surface_id}"))
    }

    fn ensure_syncobj_timeline(&self, timeline_id: u32) -> Result<(), String> {
        self.syncobj_timelines
            .get(&timeline_id)
            .map(|timeline| {
                let _ = timeline.fd.as_raw_fd();
            })
            .ok_or_else(|| format!("missing syncobj timeline {timeline_id}"))
    }
}

impl TrackedBuffer {
    fn kind_name(&self) -> &'static str {
        match self.source {
            TrackedBufferSource::Unknown => "unknown",
            TrackedBufferSource::Dmabuf(_) => "dmabuf",
        }
    }

    fn capture_error(&self) -> Option<String> {
        match &self.source {
            TrackedBufferSource::Dmabuf(buffer) => buffer.capture_error(),
            TrackedBufferSource::Unknown if self.rgba.is_none() => {
                Some("window buffer has no readable pixel backing yet".to_string())
            }
            _ => None,
        }
    }

    fn has_readback(&self) -> bool {
        match &self.source {
            TrackedBufferSource::Dmabuf(buffer) => buffer.capture_error().is_none(),
            TrackedBufferSource::Unknown => self.rgba.is_some(),
        }
    }

    fn read_rgba(&self, surface: &TrackedSurface) -> Result<CapturedRgbaFrame, String> {
        match &self.source {
            TrackedBufferSource::Dmabuf(buffer) => {
                let rgba = read_vulkan_dmabuf_rgba(buffer)?;
                Ok(CapturedRgbaFrame {
                    width: surface.width,
                    height: surface.height,
                    rgba,
                })
            }
            TrackedBufferSource::Unknown => {
                Err("window buffer has no readable pixel backing yet".to_string())
            }
        }
    }
}

#[derive(Debug)]
struct TrackedBuffer {
    width: u32,
    height: u32,
    rgba: Option<Vec<u8>>,
    source: TrackedBufferSource,
}

#[derive(Debug)]
enum TrackedBufferSource {
    Unknown,
    Dmabuf(TrackedDmabufBuffer),
}

#[derive(Debug)]
struct TrackedDmabufBuffer {
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
    planes: Vec<TrackedDmabufPlane>,
}

impl TrackedDmabufBuffer {
    fn capture_error(&self) -> Option<String> {
        None
    }
}

#[derive(Debug)]
struct TrackedDmabufPlane {
    fd: OwnedFd,
    plane_idx: u32,
    offset: u32,
    stride: u32,
    modifier: u64,
}

#[derive(Debug)]
struct CapturedRgbaFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

#[derive(Debug)]
struct TrackedSyncobjTimeline {
    fd: OwnedFd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrackedSyncPoint {
    timeline_id: Option<u32>,
    point: u64,
}

#[derive(Debug)]
struct PendingDmabufParams {
    planes: Vec<TrackedDmabufPlane>,
    pending_create: Option<PendingDmabufCreate>,
}

#[derive(Debug, Clone, Copy)]
struct PendingDmabufCreate {
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedSurface {
    id: u32,
    buffer_id: Option<u32>,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    output_ids: BTreeSet<u32>,
    buffer_kind: Option<&'static str>,
    capture_error: Option<String>,
    pending_acquire: Option<TrackedSyncPoint>,
    pending_release: Option<TrackedSyncPoint>,
    last_acquire: Option<TrackedSyncPoint>,
    last_release: Option<TrackedSyncPoint>,
    damage: Vec<DamageRect>,
    commit_serial: u64,
    has_committed_buffer: bool,
    xdg_configure_seen: bool,
    xdg_configure_acked: bool,
    viewport_destination: Option<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PointerClickTarget {
    window_id: String,
    surface_id: u32,
    screenshot_x: i64,
    screenshot_y: i64,
    surface_x: i64,
    surface_y: i64,
}

impl TrackedSurface {
    fn sync_state(&self) -> Option<String> {
        let acquire = self
            .last_acquire
            .or(self.pending_acquire)
            .map(|point| format_sync_point("acquire", point));
        let release = self
            .last_release
            .or(self.pending_release)
            .map(|point| format_sync_point("release", point));
        match (acquire, release) {
            (Some(acquire), Some(release)) => Some(format!("{acquire}, {release}")),
            (Some(acquire), None) => Some(acquire),
            (None, Some(release)) => Some(release),
            (None, None) => None,
        }
    }
}

fn format_sync_point(label: &str, point: TrackedSyncPoint) -> String {
    match point.timeline_id {
        Some(timeline_id) => format!("{label}:timeline={timeline_id}:point={}", point.point),
        None => format!("{label}:none:point={}", point.point),
    }
}

fn fixed_from_i64(value: i64) -> i32 {
    value
        .saturating_mul(256)
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn wayland_timestamp_ms_u32() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u32)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedWindow {
    window_id: String,
    wl_surface_id: u32,
    xdg_surface_id: Option<u32>,
    xdg_toplevel_id: Option<u32>,
    title: Option<String>,
    app_id: Option<String>,
    width: u32,
    height: u32,
    mapped: bool,
    focused: bool,
    commit_serial: u64,
    output_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DamageRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

fn create_proxy_runtime_dir() -> Result<TempDir, String> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("codex-wayland-");
    let runtime_dir = builder
        .tempdir_in(env::temp_dir())
        .map_err(|err| format!("failed to create Wayland proxy runtime dir: {err}"))?;
    std::fs::set_permissions(runtime_dir.path(), std::fs::Permissions::from_mode(0o700)).map_err(
        |err| {
            format!(
                "failed to set Wayland proxy runtime dir permissions on {}: {err}",
                runtime_dir.path().display()
            )
        },
    )?;
    Ok(runtime_dir)
}

async fn run_proxy_accept_loop(
    listener: UnixListener,
    state: Arc<WaylandProxyState>,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            result = listener.accept() => {
                let Ok((stream, _addr)) = result else {
                    break;
                };
                let state = Arc::clone(&state);
                tokio::task::spawn_blocking(move || {
                    let runtime = tokio::runtime::Handle::current();
                    let std_stream = match stream.into_std() {
                        Ok(stream) => stream,
                        Err(err) => {
                            runtime.block_on(state.note_runtime_error(format!(
                                "failed to convert proxy client stream into std stream: {err}"
                            )));
                            return;
                        }
                    };
                    if let Err(err) = handle_proxy_client_blocking(std_stream, Arc::clone(&state))
                    {
                        runtime.block_on(
                            state.note_runtime_error(format!("Wayland proxy client exited: {err}")),
                        );
                    }
                });
            }
        }
    }
}

fn handle_proxy_client_blocking(
    stream: StdUnixStream,
    state: Arc<WaylandProxyState>,
) -> Result<(), String> {
    let runtime = tokio::runtime::Handle::current();
    stream
        .set_nonblocking(false)
        .map_err(|err| format!("failed to make proxy client stream blocking: {err}"))?;
    stream
        .set_read_timeout(Some(Duration::from_millis(50)))
        .map_err(|err| format!("failed to set proxy client read timeout: {err}"))?;
    stream
        .set_write_timeout(Some(Duration::from_millis(200)))
        .map_err(|err| format!("failed to set proxy client write timeout: {err}"))?;

    let client_id = runtime.block_on(state.register_live_client_session());
    runtime.block_on(state.track_object_interface(client_id, 1, "wl_display"))?;
    let backend_reader = runtime.block_on(state.backend_reader_stream(client_id))?;
    let raw_forward_only = runtime.block_on(state.raw_forward_only_flag(client_id))?;
    let relay_should_stop = Arc::new(AtomicBool::new(false));
    let mut backend_shutdown = None;
    let mut backend_relay = if let Some(backend_reader) = backend_reader {
        backend_shutdown =
            Some(backend_reader.try_clone().map_err(|err| {
                format!("failed to clone Wayland backend shutdown stream: {err}")
            })?);
        let client_writer = stream
            .try_clone()
            .map_err(|err| format!("failed to clone Wayland client stream: {err}"))?;
        let client_event_writer = client_writer
            .try_clone()
            .map_err(|err| format!("failed to clone Wayland client event stream: {err}"))?;
        runtime.block_on(state.set_client_event_writer(client_id, client_event_writer))?;
        backend_reader
            .set_read_timeout(Some(Duration::from_millis(50)))
            .map_err(|err| format!("failed to set backend reader timeout: {err}"))?;
        let relay_runtime = runtime.clone();
        let state = Arc::clone(&state);
        let relay_should_stop = Arc::clone(&relay_should_stop);
        let relay_raw_forward_only = Arc::clone(&raw_forward_only);
        Some(std::thread::spawn(move || {
            relay_backend_events_blocking(
                client_id,
                backend_reader,
                client_writer,
                state,
                relay_runtime,
                relay_should_stop,
                relay_raw_forward_only,
            )
        }))
    } else {
        None
    };

    let result = 'client_loop: loop {
        match read_wayland_wire_message_blocking(&stream, 16) {
            Ok(message) => {
                let ingested = match runtime.block_on(state.ingest_request(client_id, message)) {
                    Ok(ingested) => ingested,
                    Err(err) => {
                        runtime.block_on(state.note_runtime_error(format!(
                            "client {} request ingest failed: {err}",
                            client_id.0
                        )));
                        break 'client_loop Err(err);
                    }
                };
                for event in ingested.backend_events {
                    if let Err(err) =
                        send_wayland_wire_message(&stream, &event.encoded.bytes, &event.encoded.fds)
                    {
                        break 'client_loop Err(err);
                    }
                }
            }
            Err(err) if is_timeout_error(&err) => {
                continue;
            }
            Err(err) if err.contains("backend Wayland stream reached EOF") => {
                break Ok(());
            }
            Err(err) => {
                runtime.block_on(
                    state.note_runtime_error(format!("client {} read failed: {err}", client_id.0)),
                );
                break 'client_loop Err(err);
            }
        }
    };

    relay_should_stop.store(true, Ordering::Relaxed);
    let _ = stream.shutdown(Shutdown::Both);
    if let Some(backend_shutdown) = backend_shutdown {
        let _ = backend_shutdown.shutdown(Shutdown::Both);
    }
    if let Some(backend_relay) = backend_relay.take()
        && backend_relay.join().is_err()
    {
        runtime.block_on(state.note_runtime_error(format!(
            "client {} backend relay thread panicked during shutdown",
            client_id.0
        )));
    }
    runtime.block_on(state.note_runtime_error(format!("client {} disconnected", client_id.0)));
    runtime.block_on(state.remove_client_session(client_id));
    result
}

fn relay_backend_events_blocking(
    client_id: WaylandClientId,
    backend_reader: StdUnixStream,
    client_writer: StdUnixStream,
    state: Arc<WaylandProxyState>,
    runtime: tokio::runtime::Handle,
    should_stop: Arc<AtomicBool>,
    raw_forward_only: Arc<AtomicBool>,
) {
    loop {
        if should_stop.load(Ordering::Relaxed) {
            break;
        }
        let message = match read_wayland_wire_message(&backend_reader, 16) {
            Ok(message) => message,
            Err(err) if is_timeout_error(&err) && should_stop.load(Ordering::Relaxed) => break,
            Err(err) if is_timeout_error(&err) => {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(err) if err.contains("backend Wayland stream reached EOF") => break,
            Err(err) => {
                runtime.block_on(state.note_runtime_error(format!(
                    "client {} backend read failed: {err}",
                    client_id.0
                )));
                break;
            }
        };
        let event = match runtime.block_on(state.prepare_backend_event(client_id, message)) {
            Ok(event) => event,
            Err(err) => {
                runtime.block_on(state.note_runtime_error(format!(
                    "client {} backend event tracking failed: {err}",
                    client_id.0
                )));
                break;
            }
        };
        if event
            .decoded
            .as_ref()
            .is_some_and(is_suppressed_registry_global_event)
        {
            continue;
        }
        if let Err(err) =
            send_wayland_wire_message(&client_writer, &event.encoded.bytes, &event.encoded.fds)
        {
            runtime.block_on(state.note_runtime_error(format!(
                "client {} backend event forward failed: {err}",
                client_id.0
            )));
            break;
        }
        if raw_forward_only.load(Ordering::Relaxed) {
            continue;
        }
    }
}

fn apply_object_tracking(
    session: &mut WaylandClientSession,
    registry: &WaylandProtocolRegistry,
    request: &DecodedWaylandRequest,
) -> Result<(), String> {
    if let Some(GeneratedTrackedRequest::WlRegistryBind {
        id_interface: Some(interface),
        id,
        ..
    }) = request.tracked_request.as_ref()
    {
        session.track_object_interface(*id, interface);
        return Ok(());
    }

    if let Some((object_id, interface)) = request
        .implemented_request
        .as_ref()
        .and_then(implemented_request_created_interface)
    {
        session.track_object_interface(object_id, interface);
        return Ok(());
    }

    let Some((_, generated_request)) = registry.request_by_id(request.request_id) else {
        return Ok(());
    };

    apply_object_tracking_from_specs(session, generated_request.args, &request.args);

    Ok(())
}

fn apply_object_tracking_from_specs(
    session: &mut WaylandClientSession,
    arg_specs: &[GeneratedArgSpec],
    args: &[DecodedWaylandArg],
) {
    for (arg_spec, arg) in arg_specs.iter().zip(args) {
        if arg_spec.kind != GeneratedArgKind::NewId {
            continue;
        }
        let Some(interface) = arg_spec.interface else {
            continue;
        };
        let DecodedWaylandArg::NewId(object_id) = arg else {
            continue;
        };
        session.track_object_interface(*object_id, interface);
    }
}

fn register_core_protocols(registry: &mut WaylandProtocolRegistry) {
    let _ = registry;
}

fn register_frame_tracking_intercepts(registry: &mut WaylandProtocolRegistry) {
    const FRAME_TRACKING_INTERCEPTS: &[(&str, WaylandInterceptKind)] = &[
        ("wl_surface.attach", WaylandInterceptKind::SurfaceAttach),
        ("wl_surface.damage", WaylandInterceptKind::SurfaceDamage),
        (
            "wl_surface.damage_buffer",
            WaylandInterceptKind::SurfaceDamage,
        ),
        ("wl_surface.commit", WaylandInterceptKind::SurfaceCommit),
        (
            "wp_linux_drm_syncobj_manager_v1.import_timeline",
            WaylandInterceptKind::TimelineImport,
        ),
        (
            "wp_linux_drm_syncobj_surface_v1.set_acquire_point",
            WaylandInterceptKind::AcquirePoint,
        ),
        (
            "wp_linux_drm_syncobj_surface_v1.set_release_point",
            WaylandInterceptKind::ReleasePoint,
        ),
    ];

    for (request_name, kind) in FRAME_TRACKING_INTERCEPTS {
        let request_id = registry
            .hook_request_id(request_name)
            .unwrap_or_else(|| panic!("missing generated hook request {request_name}"));
        registry.register_intercept(request_id, WaylandInterceptHook { kind: *kind });
    }
}

fn decode_wayland_request(
    session: &WaylandClientSession,
    bytes: &[u8],
) -> Result<DecodedWaylandRequest, String> {
    let header = decode_wayland_header(bytes)?;
    let interface = session
        .interface_for_object(header.object_id)
        .ok_or_else(|| format!("unknown interface for object {}", header.object_id))?;
    let (_, request) =
        find_generated_request_by_opcode(interface, header.opcode).ok_or_else(|| {
            format!(
                "unknown request opcode {} for interface {}",
                header.opcode, interface
            )
        })?;
    let args = decode_wayland_args(bytes, header.size, request.args)?;
    let request_name = format!("{}.{}", interface, request.name);
    let request_id = find_generated_request_id_by_opcode(interface, header.opcode)
        .ok_or_else(|| format!("missing generated request id for {request_name}"))?;

    Ok(DecodedWaylandRequest {
        object_id: header.object_id,
        size: header.size,
        opcode: header.opcode,
        interface: interface.to_string(),
        request_name,
        request_id,
        implemented_request: {
            let generated_args = args
                .iter()
                .map(GeneratedDecodedArg::from_decoded)
                .collect::<Vec<_>>();
            decode_generated_implemented_request_by_id(request_id, &generated_args)
        },
        hook_request: {
            let generated_args = args
                .iter()
                .map(GeneratedDecodedArg::from_decoded)
                .collect::<Vec<_>>();
            decode_generated_hook_request_by_id(request_id, &generated_args)
        },
        tracked_request: {
            let generated_args = args
                .iter()
                .map(GeneratedDecodedArg::from_decoded)
                .collect::<Vec<_>>();
            decode_generated_tracked_request_by_id(request_id, &generated_args)
        },
        args,
    })
}

fn decode_wayland_event(
    object_interfaces: &HashMap<u32, String>,
    bytes: &[u8],
) -> Result<DecodedWaylandEvent, String> {
    let header = decode_wayland_header(bytes)?;
    let interface = object_interfaces
        .get(&header.object_id)
        .map(String::as_str)
        .ok_or_else(|| format!("unknown backend interface for object {}", header.object_id))?;
    let (_, event) = find_generated_event_by_opcode(interface, header.opcode).ok_or_else(|| {
        format!(
            "unknown event opcode {} for interface {}",
            header.opcode, interface
        )
    })?;
    let args = decode_wayland_args(bytes, header.size, event.args)?;
    let generated_args = args
        .iter()
        .map(GeneratedDecodedArg::from_decoded)
        .collect::<Vec<_>>();
    let generated_event =
        decode_generated_event_by_opcode(interface, header.opcode, &generated_args).ok_or_else(
            || {
                format!(
                    "generated event decoder could not decode {}.{}",
                    interface, event.name
                )
            },
        )?;
    Ok(DecodedWaylandEvent {
        object_id: header.object_id,
        size: header.size,
        opcode: header.opcode,
        interface: interface.to_string(),
        event_name: format!("{}.{}", interface, event.name),
        arg_specs: event.args,
        generated_event,
        args,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WaylandMessageHeader {
    object_id: u32,
    size: u16,
    opcode: u16,
}

fn decode_wayland_header(bytes: &[u8]) -> Result<WaylandMessageHeader, String> {
    if bytes.len() < 8 {
        return Err("Wayland message shorter than header".to_string());
    }
    let object_id = u32::from_ne_bytes(
        bytes[0..4]
            .try_into()
            .map_err(|_| "invalid Wayland header object id".to_string())?,
    );
    let word_1 = u32::from_ne_bytes(
        bytes[4..8]
            .try_into()
            .map_err(|_| "invalid Wayland header word 1".to_string())?,
    );
    let size = (word_1 >> 16) as u16;
    let opcode = (word_1 & 0xffff) as u16;
    if size < 8 {
        return Err(format!("invalid Wayland message size {size}"));
    }
    if size as usize > bytes.len() {
        return Err(format!(
            "Wayland message size {} exceeds provided bytes {}",
            size,
            bytes.len()
        ));
    }
    Ok(WaylandMessageHeader {
        object_id,
        size,
        opcode,
    })
}

fn decode_wayland_args(
    bytes: &[u8],
    size: u16,
    args_spec: &[crate::gui_wayland_generated::GeneratedArgSpec],
) -> Result<Vec<DecodedWaylandArg>, String> {
    let mut offset = 8usize;
    let mut args = Vec::with_capacity(args_spec.len());
    for arg in args_spec {
        args.push(match arg.kind {
            GeneratedArgKind::Int => {
                DecodedWaylandArg::Int(read_u32_arg(bytes, size, &mut offset)? as i32)
            }
            GeneratedArgKind::Uint => {
                DecodedWaylandArg::Uint(read_u32_arg(bytes, size, &mut offset)?)
            }
            GeneratedArgKind::Fixed => {
                DecodedWaylandArg::Fixed(read_u32_arg(bytes, size, &mut offset)? as i32)
            }
            GeneratedArgKind::Object => {
                let value = read_u32_arg(bytes, size, &mut offset)?;
                DecodedWaylandArg::Object((value != 0).then_some(value))
            }
            GeneratedArgKind::NewId => {
                DecodedWaylandArg::NewId(read_u32_arg(bytes, size, &mut offset)?)
            }
            GeneratedArgKind::String => {
                DecodedWaylandArg::String(read_string_arg(bytes, size, &mut offset)?)
            }
            GeneratedArgKind::Array => {
                DecodedWaylandArg::Array(read_array_arg(bytes, size, &mut offset)?)
            }
            GeneratedArgKind::Fd => DecodedWaylandArg::Fd,
        });
    }
    Ok(args)
}

fn read_wayland_message<R: Read>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut header = [0u8; 8];
    reader
        .read_exact(&mut header)
        .map_err(|err| format!("failed to read Wayland header: {err}"))?;

    let word_1 = u32::from_ne_bytes(
        header[4..8]
            .try_into()
            .map_err(|_| "invalid Wayland header word 1".to_string())?,
    );
    let size = (word_1 >> 16) as usize;
    if size < 8 {
        return Err(format!("invalid Wayland message size {size}"));
    }

    let mut bytes = Vec::with_capacity(size);
    bytes.extend_from_slice(&header);
    if size > 8 {
        let mut payload = vec![0u8; size - 8];
        reader
            .read_exact(&mut payload)
            .map_err(|err| format!("failed to read Wayland payload: {err}"))?;
        bytes.extend_from_slice(&payload);
    }
    Ok(bytes)
}

#[derive(Debug)]
struct WaylandWireMessage {
    bytes: Vec<u8>,
    fds: Vec<OwnedFd>,
}

fn send_wayland_wire_message(
    stream: &StdUnixStream,
    bytes: &[u8],
    fds: &[OwnedFd],
) -> Result<(), String> {
    send_wayland_wire_message_to_fd(stream.as_raw_fd(), bytes, fds)
}

fn send_wayland_wire_message_to_fd(
    fd: libc::c_int,
    bytes: &[u8],
    fds: &[OwnedFd],
) -> Result<(), String> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = std::ptr::addr_of_mut!(iov);
    hdr.msg_iovlen = 1;

    let raw_fds = fds.iter().map(AsRawFd::as_raw_fd).collect::<Vec<_>>();
    let mut control = if raw_fds.is_empty() {
        Vec::new()
    } else {
        vec![0u8; cmsg_space_for_fds(raw_fds.len())]
    };
    if !raw_fds.is_empty() {
        hdr.msg_control = control.as_mut_ptr().cast();
        hdr.msg_controllen = control.len();
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&hdr);
            if cmsg.is_null() {
                return Err("failed to prepare SCM_RIGHTS control message".to_string());
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = cmsg_len_for_fds(raw_fds.len());
            std::ptr::copy_nonoverlapping(
                raw_fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                raw_fds.len() * size_of::<libc::c_int>(),
            );
        }
    }

    let sent = unsafe { libc::sendmsg(fd, &hdr, libc::MSG_NOSIGNAL) };
    if sent < 0 {
        return Err(format!(
            "failed to send Wayland wire message with fds: {}",
            std::io::Error::last_os_error()
        ));
    }
    if sent as usize != bytes.len() {
        return Err(format!(
            "short send when writing Wayland wire message: sent {} of {} bytes",
            sent,
            bytes.len()
        ));
    }
    Ok(())
}

fn recv_wayland_wire_message(
    stream: &StdUnixStream,
    expected_size: usize,
    max_fds: usize,
) -> Result<WaylandWireMessage, String> {
    recv_wayland_wire_message_from_fd(stream.as_raw_fd(), expected_size, max_fds)
}

fn read_wayland_wire_message(
    stream: &StdUnixStream,
    max_fds: usize,
) -> Result<WaylandWireMessage, String> {
    read_wayland_wire_message_from_fd(stream.as_raw_fd(), max_fds, libc::MSG_DONTWAIT)
}

fn recv_wayland_wire_message_from_fd(
    fd: libc::c_int,
    expected_size: usize,
    max_fds: usize,
) -> Result<WaylandWireMessage, String> {
    recv_wayland_wire_message_from_fd_with_flags(fd, expected_size, max_fds, libc::MSG_DONTWAIT)
}

fn recv_wayland_wire_message_from_fd_with_flags(
    fd: libc::c_int,
    expected_size: usize,
    max_fds: usize,
    flags: libc::c_int,
) -> Result<WaylandWireMessage, String> {
    let mut bytes = vec![0u8; expected_size];
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let mut control = if max_fds == 0 {
        Vec::new()
    } else {
        vec![0u8; cmsg_space_for_fds(max_fds)]
    };
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = std::ptr::addr_of_mut!(iov);
    hdr.msg_iovlen = 1;
    if !control.is_empty() {
        hdr.msg_control = control.as_mut_ptr().cast();
        hdr.msg_controllen = control.len();
    }

    let received = unsafe { libc::recvmsg(fd, &mut hdr, flags) };
    if received < 0 {
        return Err(format!(
            "failed to receive Wayland wire message with fds: {}",
            std::io::Error::last_os_error()
        ));
    }
    bytes.truncate(received as usize);

    let mut fds = Vec::new();
    unsafe {
        let mut current = libc::CMSG_FIRSTHDR(&hdr);
        while !current.is_null() {
            if (*current).cmsg_level == libc::SOL_SOCKET && (*current).cmsg_type == libc::SCM_RIGHTS
            {
                let data_len = (*current).cmsg_len.saturating_sub(cmsg_len_for_fds(0));
                let fd_count = data_len / size_of::<libc::c_int>();
                let data = libc::CMSG_DATA(current).cast::<libc::c_int>();
                for index in 0..fd_count {
                    let raw_fd = *data.add(index);
                    fds.push(OwnedFd::from_raw_fd(raw_fd));
                }
            }
            current = libc::CMSG_NXTHDR(&hdr, current);
        }
    }

    Ok(WaylandWireMessage { bytes, fds })
}

fn recv_wayland_wire_message_from_fd_blocking(
    fd: libc::c_int,
    expected_size: usize,
    max_fds: usize,
) -> Result<WaylandWireMessage, String> {
    recv_wayland_wire_message_from_fd_with_flags(fd, expected_size, max_fds, 0)
}

fn read_wayland_wire_message_blocking(
    stream: &StdUnixStream,
    max_fds: usize,
) -> Result<WaylandWireMessage, String> {
    read_wayland_wire_message_from_fd(stream.as_raw_fd(), max_fds, 0)
}

fn read_wayland_wire_message_from_fd(
    fd: libc::c_int,
    max_fds: usize,
    flags: libc::c_int,
) -> Result<WaylandWireMessage, String> {
    let mut header = recv_wayland_wire_message_from_fd_with_flags(fd, 8, max_fds, flags)?;
    if header.bytes.is_empty() {
        return Err("backend Wayland stream reached EOF".to_string());
    }
    if header.bytes.len() != 8 {
        return Err(format!(
            "failed to read complete Wayland header: received {} bytes",
            header.bytes.len()
        ));
    }
    let word_1 = u32::from_ne_bytes(
        header.bytes[4..8]
            .try_into()
            .map_err(|_| "invalid Wayland header word 1".to_string())?,
    );
    let size = (word_1 >> 16) as usize;
    if size < header.bytes.len() {
        return Err(format!("invalid Wayland message size {size}"));
    }
    if size > header.bytes.len() {
        let mut payload = recv_wayland_wire_message_from_fd_with_flags(
            fd,
            size - header.bytes.len(),
            max_fds,
            flags,
        )?;
        if payload.bytes.len() + header.bytes.len() != size {
            return Err(format!(
                "failed to read complete Wayland payload: received {} of {} bytes",
                payload.bytes.len(),
                size - header.bytes.len()
            ));
        }
        header.bytes.append(&mut payload.bytes);
        header.fds.append(&mut payload.fds);
    }
    Ok(header)
}

async fn write_wayland_bytes_async(stream: &UnixStream, bytes: &[u8]) -> Result<(), String> {
    stream
        .writable()
        .await
        .map_err(|err| format!("Wayland proxy stream not writable: {err}"))?;
    loop {
        match stream.try_write(bytes) {
            Ok(written) if written == bytes.len() => return Ok(()),
            Ok(written) => {
                return Err(format!(
                    "short write while relaying Wayland backend event: wrote {} of {} bytes",
                    written,
                    bytes.len()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                stream
                    .writable()
                    .await
                    .map_err(|io_err| format!("Wayland proxy stream not writable: {io_err}"))?;
            }
            Err(err) => {
                return Err(format!(
                    "failed to relay Wayland backend event to client: {err}"
                ));
            }
        }
    }
}

async fn write_wayland_message_async(
    stream: &UnixStream,
    message: &WaylandWireMessage,
) -> Result<(), String> {
    if message.fds.is_empty() {
        return write_wayland_bytes_async(stream, &message.bytes).await;
    }

    stream
        .writable()
        .await
        .map_err(|err| format!("Wayland proxy stream not writable: {err}"))?;
    loop {
        match stream.try_io(tokio::io::Interest::WRITABLE, || {
            send_wayland_wire_message_to_fd(stream.as_raw_fd(), &message.bytes, &message.fds)
                .map_err(string_error_to_io)
        }) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                stream
                    .writable()
                    .await
                    .map_err(|io_err| format!("Wayland proxy stream not writable: {io_err}"))?;
            }
            Err(err) => {
                return Err(format!(
                    "failed to relay Wayland backend event to client: {err}"
                ));
            }
        }
    }
}

async fn read_wayland_wire_message_async(
    stream: &UnixStream,
    max_fds: usize,
) -> Result<Option<WaylandWireMessage>, String> {
    let mut message = loop {
        stream
            .readable()
            .await
            .map_err(|err| format!("Wayland proxy stream not readable: {err}"))?;
        match stream.try_io(tokio::io::Interest::READABLE, || {
            recv_wayland_wire_message_from_fd(stream.as_raw_fd(), 8, max_fds)
                .map_err(string_error_to_io)
        }) {
            Ok(message) => {
                if message.bytes.is_empty() {
                    return Ok(None);
                }
                if message.bytes.len() != 8 {
                    return Err(format!(
                        "failed to read complete Wayland header: received {} bytes",
                        message.bytes.len()
                    ));
                }
                break message;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                continue;
            }
            Err(err) => return Err(format!("failed to read Wayland header: {err}")),
        }
    };

    let word_1 = u32::from_ne_bytes(
        message.bytes[4..8]
            .try_into()
            .map_err(|_| "invalid Wayland header word 1".to_string())?,
    );
    let size = (word_1 >> 16) as usize;
    if size < message.bytes.len() {
        return Err(format!("invalid Wayland message size {size}"));
    }
    while message.bytes.len() < size {
        stream
            .readable()
            .await
            .map_err(|err| format!("Wayland proxy stream not readable: {err}"))?;
        let remaining = size - message.bytes.len();
        let mut payload = vec![0u8; remaining];
        match stream.try_read(&mut payload) {
            Ok(0) => return Err("backend Wayland stream reached EOF".to_string()),
            Ok(read) => {
                payload.truncate(read);
                message.bytes.extend_from_slice(&payload);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(format!("failed to read Wayland payload: {err}")),
        }
    }
    Ok(Some(message))
}

fn is_timeout_error(err: &str) -> bool {
    err.contains("timed out")
        || err.contains("WouldBlock")
        || err.contains("Resource temporarily unavailable")
}

fn string_error_to_io(err: String) -> std::io::Error {
    if is_timeout_error(&err) {
        std::io::Error::from(std::io::ErrorKind::WouldBlock)
    } else {
        std::io::Error::other(err)
    }
}

fn trace_wayland_proxy(args: std::fmt::Arguments<'_>) {
    if env::var_os("CODEX_GUI_WAYLAND_TRACE").is_some() {
        tracing::trace!(target: "codex_wayland_proxy", "{args}");
    }
}

fn trace_undecoded_wayland_message(
    direction: &str,
    message: &WaylandWireMessage,
    decode_error: Option<&String>,
) {
    match decode_wayland_header(&message.bytes) {
        Ok(header) => trace_wayland_proxy(format_args!(
            "{direction} -> undecoded object={} opcode={} size={} bytes={} fds={} error={}",
            header.object_id,
            header.opcode,
            header.size,
            message.bytes.len(),
            message.fds.len(),
            decode_error.map(String::as_str).unwrap_or("unknown")
        )),
        Err(_) => trace_wayland_proxy(format_args!(
            "{direction} -> undecoded {} bytes fds={} error={}",
            message.bytes.len(),
            message.fds.len(),
            decode_error.map(String::as_str).unwrap_or("invalid header")
        )),
    }
}

fn read_u32_arg(bytes: &[u8], size: u16, offset: &mut usize) -> Result<u32, String> {
    if *offset + 4 > size as usize || *offset + 4 > bytes.len() {
        return Err("Wayland message ended while decoding u32 argument".to_string());
    }
    let value = u32::from_ne_bytes(
        bytes[*offset..*offset + 4]
            .try_into()
            .map_err(|_| "invalid Wayland u32 argument".to_string())?,
    );
    *offset += 4;
    Ok(value)
}

fn read_string_arg(bytes: &[u8], size: u16, offset: &mut usize) -> Result<Option<String>, String> {
    let len = read_u32_arg(bytes, size, offset)? as usize;
    if len == 0 {
        return Ok(None);
    }
    if *offset + len > size as usize || *offset + len > bytes.len() {
        return Err("Wayland message ended while decoding string argument".to_string());
    }
    let raw = &bytes[*offset..*offset + len];
    let content = if raw.last() == Some(&0) {
        &raw[..raw.len() - 1]
    } else {
        raw
    };
    let value = std::str::from_utf8(content)
        .map_err(|err| format!("invalid utf-8 string argument: {err}"))?
        .to_string();
    *offset += pad_to_4(len);
    Ok(Some(value))
}

fn read_array_arg(bytes: &[u8], size: u16, offset: &mut usize) -> Result<Vec<u8>, String> {
    let len = read_u32_arg(bytes, size, offset)? as usize;
    if *offset + len > size as usize || *offset + len > bytes.len() {
        return Err("Wayland message ended while decoding array argument".to_string());
    }
    let value = bytes[*offset..*offset + len].to_vec();
    *offset += pad_to_4(len);
    Ok(value)
}

fn pad_to_4(len: usize) -> usize {
    (len + 3) & !3
}

fn cmsg_space_for_fds(fd_count: usize) -> usize {
    unsafe { libc::CMSG_SPACE((fd_count * size_of::<libc::c_int>()) as u32) as usize }
}

fn cmsg_len_for_fds(fd_count: usize) -> usize {
    unsafe { libc::CMSG_LEN((fd_count * size_of::<libc::c_int>()) as u32) as usize }
}

fn encode_u32_message(object_id: u32, opcode: u16, args: &[u32]) -> Vec<u8> {
    let size = 8 + args.len() * 4;
    let mut bytes = Vec::with_capacity(size);
    bytes.extend_from_slice(&object_id.to_ne_bytes());
    bytes.extend_from_slice(&(((size as u32) << 16) | opcode as u32).to_ne_bytes());
    for arg in args {
        bytes.extend_from_slice(&arg.to_ne_bytes());
    }
    bytes
}

fn backend_socket_path(config: &WaylandProxyConfig) -> Result<PathBuf, String> {
    let backend = PathBuf::from(&config.backend_socket);
    if backend.is_absolute() {
        return Ok(backend);
    }
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| "XDG_RUNTIME_DIR is not set for Wayland backend connection".to_string())?;
    Ok(runtime_dir.join(backend))
}

fn apply_backend_object_tracking(
    object_interfaces: &mut HashMap<u32, String>,
    generated: &WaylandGeneratedProtocolRegistry,
    request: &DecodedWaylandRequest,
) {
    if request.request_id == GeneratedRequestId::WlRegistryBind {
        let [
            DecodedWaylandArg::Uint(_name),
            DecodedWaylandArg::String(Some(interface)),
            DecodedWaylandArg::Uint(_version),
            DecodedWaylandArg::NewId(id),
        ] = request.args.as_slice()
        else {
            return;
        };
        object_interfaces.insert(*id, interface.clone());
        trace_wayland_proxy(format_args!(
            "backend object track {} -> {} via {} args={:?}",
            id, interface, request.request_name, request.args
        ));
        return;
    }

    if let Some((object_id, interface)) = request
        .implemented_request
        .as_ref()
        .and_then(implemented_request_created_interface)
    {
        object_interfaces.insert(object_id, interface.to_string());
        trace_wayland_proxy(format_args!(
            "backend object track {object_id} -> {interface} via {} args={:?}",
            request.request_name, request.args
        ));
        return;
    }

    let Some((_, generated_request)) = generated.request_by_id(request.request_id) else {
        return;
    };
    for (arg_spec, arg) in generated_request.args.iter().zip(&request.args) {
        if arg_spec.kind != GeneratedArgKind::NewId {
            continue;
        }
        let Some(interface) = arg_spec.interface else {
            continue;
        };
        let DecodedWaylandArg::NewId(object_id) = arg else {
            continue;
        };
        object_interfaces.insert(*object_id, interface.to_string());
        trace_wayland_proxy(format_args!(
            "backend object track {} -> {} via {} args={:?}",
            object_id, interface, request.request_name, request.args
        ));
    }
}

fn implemented_request_created_interface(
    request: &GeneratedImplementedRequest,
) -> Option<(u32, &'static str)> {
    match request {
        GeneratedImplementedRequest::WlDisplaySync { callback } => Some((*callback, "wl_callback")),
        GeneratedImplementedRequest::WlDisplayGetRegistry { registry } => {
            Some((*registry, "wl_registry"))
        }
        GeneratedImplementedRequest::WlCompositorCreateSurface { id } => Some((*id, "wl_surface")),
        GeneratedImplementedRequest::WlCompositorCreateRegion { id } => Some((*id, "wl_region")),
        GeneratedImplementedRequest::WlDataDeviceManagerCreateDataSource { id } => {
            Some((*id, "wl_data_source"))
        }
        GeneratedImplementedRequest::WlDataDeviceManagerGetDataDevice { id, .. } => {
            Some((*id, "wl_data_device"))
        }
        GeneratedImplementedRequest::WlShellGetShellSurface { id, .. } => {
            Some((*id, "wl_shell_surface"))
        }
        GeneratedImplementedRequest::WlSurfaceFrame { callback } => {
            Some((*callback, "wl_callback"))
        }
        GeneratedImplementedRequest::WlSurfaceGetRelease { callback } => {
            Some((*callback, "wp_linux_buffer_release_v1"))
        }
        GeneratedImplementedRequest::WlSeatGetPointer { id } => Some((*id, "wl_pointer")),
        GeneratedImplementedRequest::WlSeatGetKeyboard { id } => Some((*id, "wl_keyboard")),
        GeneratedImplementedRequest::WlSeatGetTouch { id } => Some((*id, "wl_touch")),
        GeneratedImplementedRequest::WlSubcompositorGetSubsurface { id, .. } => {
            Some((*id, "wl_subsurface"))
        }
        GeneratedImplementedRequest::XdgWmBaseCreatePositioner { id } => {
            Some((*id, "xdg_positioner"))
        }
        GeneratedImplementedRequest::XdgWmBaseGetXdgSurface { id, .. } => {
            Some((*id, "xdg_surface"))
        }
        GeneratedImplementedRequest::XdgSurfaceGetToplevel { id } => Some((*id, "xdg_toplevel")),
        GeneratedImplementedRequest::XdgSurfaceGetPopup { id, .. } => Some((*id, "xdg_popup")),
        GeneratedImplementedRequest::ZwpLinuxDmabufV1CreateParams { params_id } => {
            Some((*params_id, "zwp_linux_buffer_params_v1"))
        }
        GeneratedImplementedRequest::ZwpLinuxDmabufV1GetDefaultFeedback { id } => {
            Some((*id, "zwp_linux_dmabuf_feedback_v1"))
        }
        GeneratedImplementedRequest::ZwpLinuxDmabufV1GetSurfaceFeedback { id, .. } => {
            Some((*id, "zwp_linux_dmabuf_feedback_v1"))
        }
        GeneratedImplementedRequest::ZwpLinuxBufferParamsV1CreateImmed { buffer_id, .. } => {
            Some((*buffer_id, "wl_buffer"))
        }
        GeneratedImplementedRequest::WpLinuxDrmSyncobjManagerV1GetSurface { id, .. } => {
            Some((*id, "wp_linux_drm_syncobj_surface_v1"))
        }
        GeneratedImplementedRequest::WpLinuxDrmSyncobjManagerV1ImportTimeline { id, .. } => {
            Some((*id, "wp_linux_drm_syncobj_timeline_v1"))
        }
        GeneratedImplementedRequest::WpTearingControlManagerV1GetTearingControl { id, .. } => {
            Some((*id, "wp_tearing_control_v1"))
        }
        GeneratedImplementedRequest::WpPresentationFeedback { callback, .. } => {
            Some((*callback, "wp_presentation_feedback"))
        }
        GeneratedImplementedRequest::WpColorManagerV1GetOutput { id, .. } => {
            Some((*id, "wp_color_management_output_v1"))
        }
        GeneratedImplementedRequest::WpColorManagerV1GetSurface { id, .. } => {
            Some((*id, "wp_color_management_surface_v1"))
        }
        GeneratedImplementedRequest::WpColorManagerV1GetSurfaceFeedback { id, .. } => {
            Some((*id, "wp_color_management_surface_feedback_v1"))
        }
        GeneratedImplementedRequest::WpColorManagerV1CreateIccCreator { obj } => {
            Some((*obj, "wp_image_description_creator_icc_v1"))
        }
        GeneratedImplementedRequest::WpColorManagerV1CreateParametricCreator { obj } => {
            Some((*obj, "wp_image_description_creator_params_v1"))
        }
        GeneratedImplementedRequest::WpColorManagerV1CreateWindowsScrgb { image_description }
        | GeneratedImplementedRequest::WpColorManagerV1CreateWindowsBt2100 { image_description }
        | GeneratedImplementedRequest::WpColorManagerV1GetImageDescription {
            image_description,
            ..
        }
        | GeneratedImplementedRequest::WpColorManagementOutputV1GetImageDescription {
            image_description,
        }
        | GeneratedImplementedRequest::WpColorManagementSurfaceFeedbackV1GetPreferred {
            image_description,
        }
        | GeneratedImplementedRequest::WpColorManagementSurfaceFeedbackV1GetPreferredParametric {
            image_description,
        }
        | GeneratedImplementedRequest::WpImageDescriptionCreatorIccV1Create { image_description }
        | GeneratedImplementedRequest::WpImageDescriptionCreatorParamsV1Create {
            image_description,
        } => Some((*image_description, "wp_image_description_v1")),
        GeneratedImplementedRequest::WpImageDescriptionV1GetInformation { information } => {
            Some((*information, "wp_image_description_info_v1"))
        }
        GeneratedImplementedRequest::WpFifoManagerV1GetFifo { id, .. } => Some((*id, "wp_fifo_v1")),
        GeneratedImplementedRequest::WpFractionalScaleManagerV1GetFractionalScale {
            id, ..
        } => Some((*id, "wp_fractional_scale_v1")),
        GeneratedImplementedRequest::WpViewporterGetViewport { id, .. } => {
            Some((*id, "wp_viewport"))
        }
        _ => None,
    }
}

fn apply_object_interfaces_from_event(
    object_interfaces: &mut HashMap<u32, String>,
    event: &DecodedWaylandEvent,
) {
    for (arg_spec, arg) in event.arg_specs.iter().zip(&event.args) {
        if arg_spec.kind != GeneratedArgKind::NewId {
            continue;
        }
        let Some(interface) = arg_spec.interface else {
            continue;
        };
        let DecodedWaylandArg::NewId(object_id) = arg else {
            continue;
        };
        object_interfaces.insert(*object_id, interface.to_string());
    }
}

fn apply_dmabuf_tracking(
    session: &mut WaylandClientSession,
    request: &DecodedWaylandRequest,
    fds: &[OwnedFd],
) -> Result<(), String> {
    match request.tracked_request.as_ref() {
        Some(GeneratedTrackedRequest::ZwpLinuxDmabufV1CreateParams { params_id }) => {
            session.frame_tracker.note_dmabuf_params_created(*params_id);
        }
        Some(GeneratedTrackedRequest::ZwpLinuxBufferParamsV1Destroy) => {
            session
                .frame_tracker
                .destroy_dmabuf_params(request.object_id);
        }
        Some(GeneratedTrackedRequest::ZwpLinuxBufferParamsV1Add {
            fd: _,
            plane_idx,
            offset,
            stride,
            modifier_hi,
            modifier_lo,
        }) => {
            let Some(fd) = fds.first() else {
                return Err("zwp_linux_buffer_params_v1.add was missing its fd".to_string());
            };
            session.frame_tracker.note_dmabuf_plane(
                request.object_id,
                TrackedDmabufPlane {
                    fd: duplicate_fd(fd)?,
                    plane_idx: *plane_idx,
                    offset: *offset,
                    stride: *stride,
                    modifier: (u64::from(*modifier_hi) << 32) | u64::from(*modifier_lo),
                },
            )?;
        }
        Some(GeneratedTrackedRequest::ZwpLinuxBufferParamsV1Create {
            width,
            height,
            format,
            flags,
        }) => {
            session.frame_tracker.note_dmabuf_create(
                request.object_id,
                clamp_dimension(*width),
                clamp_dimension(*height),
                *format,
                *flags,
            )?;
        }
        Some(GeneratedTrackedRequest::ZwpLinuxBufferParamsV1CreateImmed {
            buffer_id,
            width,
            height,
            format,
            flags,
        }) => {
            session.frame_tracker.note_dmabuf_create_immed(
                request.object_id,
                *buffer_id,
                clamp_dimension(*width),
                clamp_dimension(*height),
                *format,
                *flags,
            )?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_syncobj_tracking(
    session: &mut WaylandClientSession,
    request: &DecodedWaylandRequest,
    fds: &[OwnedFd],
) -> Result<(), String> {
    match request.implemented_request.as_ref() {
        Some(GeneratedImplementedRequest::WpLinuxDrmSyncobjManagerV1GetSurface { id, surface }) => {
            session
                .frame_tracker
                .note_syncobj_surface_created(*id, *surface);
        }
        Some(GeneratedImplementedRequest::WpLinuxDrmSyncobjManagerV1ImportTimeline {
            id,
            fd: _,
        }) => {
            let Some(fd) = fds.first() else {
                return Err(
                    "wp_linux_drm_syncobj_manager_v1.import_timeline was missing its fd"
                        .to_string(),
                );
            };
            session
                .frame_tracker
                .note_syncobj_timeline_imported(*id, duplicate_fd(fd)?);
        }
        Some(GeneratedImplementedRequest::WpLinuxDrmSyncobjTimelineV1Destroy) => {
            session
                .frame_tracker
                .note_syncobj_timeline_destroyed(request.object_id);
        }
        Some(GeneratedImplementedRequest::WpLinuxDrmSyncobjSurfaceV1Destroy) => {
            session
                .frame_tracker
                .note_syncobj_surface_destroyed(request.object_id);
        }
        Some(GeneratedImplementedRequest::WpLinuxDrmSyncobjSurfaceV1SetAcquirePoint {
            timeline,
            point_hi,
            point_lo,
        }) => {
            session.frame_tracker.note_syncobj_acquire_point(
                request.object_id,
                *timeline,
                sync_point_from_words(*point_hi, *point_lo),
            )?;
        }
        Some(GeneratedImplementedRequest::WpLinuxDrmSyncobjSurfaceV1SetReleasePoint {
            timeline,
            point_hi,
            point_lo,
        }) => {
            session.frame_tracker.note_syncobj_release_point(
                request.object_id,
                *timeline,
                sync_point_from_words(*point_hi, *point_lo),
            )?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_window_tracking(
    session: &mut WaylandClientSession,
    request: &DecodedWaylandRequest,
) -> Result<(), String> {
    match request.tracked_request.as_ref() {
        Some(GeneratedTrackedRequest::XdgWmBaseGetXdgSurface {
            id,
            surface: Some(surface_id),
        }) => {
            session
                .frame_tracker
                .note_xdg_surface_created(*id, *surface_id);
        }
        Some(GeneratedTrackedRequest::XdgSurfaceGetToplevel { id }) => {
            session
                .frame_tracker
                .note_xdg_toplevel_created(request.object_id, *id)?;
        }
        Some(GeneratedTrackedRequest::XdgSurfaceSetWindowGeometry { width, height, .. }) => {
            session.frame_tracker.note_window_geometry(
                request.object_id,
                clamp_dimension(*width),
                clamp_dimension(*height),
            )?;
        }
        Some(GeneratedTrackedRequest::XdgToplevelSetTitle { title }) => {
            session
                .frame_tracker
                .note_xdg_toplevel_title(request.object_id, title.clone());
        }
        Some(GeneratedTrackedRequest::XdgToplevelSetAppId { app_id }) => {
            session
                .frame_tracker
                .note_xdg_toplevel_app_id(request.object_id, app_id.clone());
        }
        Some(GeneratedTrackedRequest::WpViewporterGetViewport {
            id,
            surface: Some(surface_id),
        }) => {
            session
                .frame_tracker
                .note_viewport_created(*id, *surface_id);
        }
        Some(GeneratedTrackedRequest::WpViewportDestroy) => {
            session
                .frame_tracker
                .note_viewport_destroyed(request.object_id);
        }
        Some(GeneratedTrackedRequest::WpViewportSetDestination { width, height }) => {
            session
                .frame_tracker
                .note_viewport_destination(request.object_id, *width, *height)?;
        }
        _ => {}
    }
    if matches!(
        request.implemented_request.as_ref(),
        Some(GeneratedImplementedRequest::XdgSurfaceAckConfigure { .. })
    ) {
        session
            .frame_tracker
            .note_xdg_surface_ack_configure(request.object_id);
    }
    Ok(())
}

fn apply_backend_event_tracking(
    session: &mut WaylandClientSession,
    event: &DecodedWaylandEvent,
) -> Result<(), String> {
    match &event.generated_event {
        GeneratedEvent::WlSurfaceEnter {
            output: Some(output_id),
        } => {
            session
                .frame_tracker
                .note_surface_enter(event.object_id, *output_id);
        }
        GeneratedEvent::WlSurfaceLeave {
            output: Some(output_id),
        } => {
            session
                .frame_tracker
                .note_surface_leave(event.object_id, *output_id);
        }
        GeneratedEvent::XdgSurfaceConfigure { .. } => {
            session
                .frame_tracker
                .note_xdg_surface_configure(event.object_id);
        }
        GeneratedEvent::ZwpLinuxBufferParamsV1Created { buffer } => {
            session
                .frame_tracker
                .note_dmabuf_created_from_event(event.object_id, *buffer)?;
        }
        GeneratedEvent::ZwpLinuxBufferParamsV1Failed => {
            session.frame_tracker.destroy_dmabuf_params(event.object_id);
        }
        _ => {}
    }
    Ok(())
}

fn select_window_for_screenshot<'a>(
    windows: &'a [GuiWindowInfo],
    requested_window_id: Option<&str>,
) -> Result<Option<&'a GuiWindowInfo>, String> {
    if windows.is_empty() {
        return Ok(None);
    }
    if let Some(window_id) = requested_window_id {
        return windows
            .iter()
            .find(|window| window.window_id == window_id)
            .ok_or_else(|| {
                format!(
                    "unknown window_id `{window_id}`; call gui_list_windows to inspect available windows"
                )
            })
            .map(Some);
    }
    if windows.len() == 1 {
        return Ok(windows.first());
    }
    let available = windows
        .iter()
        .map(|window| {
            let name = window
                .title
                .as_deref()
                .or(window.app_id.as_deref())
                .unwrap_or("unnamed");
            format!(
                "{} ({name}, {}x{})",
                window.window_id, window.width, window.height
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "multiple Wayland windows are available; call gui_list_windows and provide window_id to gui_screenshot. Available windows: {available}"
    ))
}

fn clamp_dimension(value: i32) -> u32 {
    u32::try_from(value.max(1)).unwrap_or(1)
}

fn sync_point_from_words(point_hi: u32, point_lo: u32) -> u64 {
    (u64::from(point_hi) << 32) | u64::from(point_lo)
}

fn duplicate_fd(fd: &OwnedFd) -> Result<OwnedFd, String> {
    let duplicated = unsafe { libc::dup(fd.as_raw_fd()) };
    if duplicated < 0 {
        return Err(format!(
            "failed to duplicate fd: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(duplicated) })
}

fn duplicate_fds(fds: &[OwnedFd]) -> Result<Vec<OwnedFd>, String> {
    fds.iter().map(duplicate_fd).collect()
}

#[repr(C)]
struct DrmSyncobjHandle {
    handle: u32,
    flags: u32,
    fd: i32,
    pad: u32,
    point: u64,
}

#[repr(C)]
struct DrmSyncobjTimelineWait {
    handles: u64,
    points: u64,
    timeout_nsec: i64,
    count_handles: u32,
    flags: u32,
    first_signaled: u32,
    pad: u32,
    deadline_nsec: u64,
}

#[repr(C)]
struct DrmSyncobjDestroy {
    handle: u32,
    pad: u32,
}

const DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE: u32 = 1 << 1;
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1 << 0;
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 1 << 1;
const DRM_IOCTL_SYNCOBJ_DESTROY: libc::c_ulong = drm_iowr::<DrmSyncobjDestroy>(0xC0);
const DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE: libc::c_ulong = drm_iowr::<DrmSyncobjHandle>(0xC2);
const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: libc::c_ulong = drm_iowr::<DrmSyncobjTimelineWait>(0xCA);

const fn drm_iowr<T>(nr: u8) -> libc::c_ulong {
    const IOC_WRITE: libc::c_ulong = 1;
    const IOC_READ: libc::c_ulong = 2;
    const IOC_NRBITS: libc::c_ulong = 8;
    const IOC_TYPEBITS: libc::c_ulong = 8;
    const IOC_SIZEBITS: libc::c_ulong = 14;
    const IOC_NRSHIFT: libc::c_ulong = 0;
    const IOC_TYPESHIFT: libc::c_ulong = IOC_NRSHIFT + IOC_NRBITS;
    const IOC_SIZESHIFT: libc::c_ulong = IOC_TYPESHIFT + IOC_TYPEBITS;
    const IOC_DIRSHIFT: libc::c_ulong = IOC_SIZESHIFT + IOC_SIZEBITS;
    const DRM_IOCTL_BASE: libc::c_ulong = b'd' as libc::c_ulong;

    ((IOC_READ | IOC_WRITE) << IOC_DIRSHIFT)
        | (DRM_IOCTL_BASE << IOC_TYPESHIFT)
        | ((nr as libc::c_ulong) << IOC_NRSHIFT)
        | ((size_of::<T>() as libc::c_ulong) << IOC_SIZESHIFT)
}

fn wait_drm_syncobj_timeline(timeline_fd: &OwnedFd, point: u64) -> Result<(), String> {
    let timeout_nsec = monotonic_timeout_nsec(Duration::from_secs(5))?;
    let mut last_error = "no DRM render node accepted syncobj timeline fd".to_string();
    for index in 128..=143 {
        let path = format!("/dev/dri/renderD{index}");
        let Ok(render_node) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        match wait_drm_syncobj_timeline_on_node(&render_node, timeline_fd, point, timeout_nsec) {
            Ok(()) => return Ok(()),
            Err(err) => last_error = format!("{path}: {err}"),
        }
    }
    Err(format!(
        "failed to wait for explicit Wayland acquire sync point {point}: {last_error}"
    ))
}

fn wait_drm_syncobj_timeline_on_node(
    render_node: &std::fs::File,
    timeline_fd: &OwnedFd,
    point: u64,
    timeout_nsec: i64,
) -> Result<(), String> {
    let imported_fd = duplicate_fd(timeline_fd)?;
    let mut handle = DrmSyncobjHandle {
        handle: 0,
        flags: DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE,
        fd: imported_fd.as_raw_fd(),
        pad: 0,
        point: 0,
    };
    let import_result = unsafe {
        libc::ioctl(
            render_node.as_raw_fd(),
            DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE,
            &mut handle,
        )
    };
    drop(imported_fd);
    if import_result < 0 {
        return Err(format!(
            "DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let wait_result = wait_drm_syncobj_handle(render_node, handle.handle, point, timeout_nsec);
    let mut destroy = DrmSyncobjDestroy {
        handle: handle.handle,
        pad: 0,
    };
    let destroy_result = unsafe {
        libc::ioctl(
            render_node.as_raw_fd(),
            DRM_IOCTL_SYNCOBJ_DESTROY,
            &mut destroy,
        )
    };
    if destroy_result < 0 && wait_result.is_ok() {
        return Err(format!(
            "DRM_IOCTL_SYNCOBJ_DESTROY failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    wait_result
}

fn wait_drm_syncobj_handle(
    render_node: &std::fs::File,
    handle: u32,
    point: u64,
    timeout_nsec: i64,
) -> Result<(), String> {
    let mut handle_value = handle;
    let mut point_value = point;
    let mut wait = DrmSyncobjTimelineWait {
        handles: (&mut handle_value as *mut u32) as u64,
        points: (&mut point_value as *mut u64) as u64,
        timeout_nsec,
        count_handles: 1,
        flags: DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
        first_signaled: 0,
        pad: 0,
        deadline_nsec: 0,
    };
    let result = unsafe {
        libc::ioctl(
            render_node.as_raw_fd(),
            DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT,
            &mut wait,
        )
    };
    if result < 0 {
        return Err(format!(
            "DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn monotonic_timeout_nsec(timeout: Duration) -> Result<i64, String> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let result = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    if result < 0 {
        return Err(format!(
            "clock_gettime(CLOCK_MONOTONIC) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let now_nsec = i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec);
    let timeout_nsec = i128::try_from(timeout.as_nanos())
        .map_err(|_| "syncobj timeout is too large".to_string())?;
    i64::try_from(now_nsec + timeout_nsec).map_err(|_| "syncobj timeout overflowed i64".to_string())
}

fn read_vulkan_dmabuf_rgba(buffer: &TrackedDmabufBuffer) -> Result<Vec<u8>, String> {
    let planes = buffer
        .planes
        .iter()
        .map(|plane| crate::gui_vulkan_dmabuf::DmabufPlane {
            fd: plane.fd.as_raw_fd(),
            offset: plane.offset,
            stride: plane.stride,
            modifier: plane.modifier,
        })
        .collect::<Vec<_>>();
    crate::gui_vulkan_dmabuf::read_dmabuf_rgba(crate::gui_vulkan_dmabuf::DmabufImage {
        width: buffer.width,
        height: buffer.height,
        format: buffer.format,
        planes: &planes,
    })
}

fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(rgba, width, height, ColorType::Rgba8.into())
        .map_err(|err| format!("failed to encode tracked Wayland frame as PNG: {err}"))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::fs::File;
    use std::os::fd::AsRawFd;

    fn duplicate_file_fd(file: &File) -> Result<OwnedFd, String> {
        let duplicated = unsafe { libc::dup(file.as_raw_fd()) };
        if duplicated < 0 {
            return Err(format!(
                "failed to duplicate fixture fd: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(duplicated) })
    }

    #[test]
    fn dmabuf_window_tracks_syncobj_and_reports_vulkan_capture_path() -> Result<(), String> {
        let dmabuf_file =
            tempfile::tempfile().map_err(|err| format!("failed to create dmabuf fd: {err}"))?;
        let timeline_file =
            tempfile::tempfile().map_err(|err| format!("failed to create timeline fd: {err}"))?;
        let mut tracker = WaylandFrameTracker::new("test-client".to_string());

        tracker.note_dmabuf_params_created(20);
        tracker.note_dmabuf_plane(
            20,
            TrackedDmabufPlane {
                fd: duplicate_file_fd(&dmabuf_file)?,
                plane_idx: 0,
                offset: 0,
                stride: 32,
                modifier: 0,
            },
        )?;
        tracker.note_dmabuf_create_immed(20, 21, 8, 4, 875_713_112, 0)?;
        tracker.note_xdg_surface_created(30, 10);
        tracker.note_xdg_toplevel_created(30, 31)?;
        tracker.note_xdg_toplevel_title(31, Some("DMABUF fixture".to_string()));
        tracker.set_surface_buffer(10, Some(21));
        tracker.note_syncobj_surface_created(40, Some(10));
        tracker.note_syncobj_timeline_imported(41, duplicate_file_fd(&timeline_file)?);
        tracker.note_syncobj_acquire_point(40, Some(41), 7)?;
        tracker.note_syncobj_release_point(40, Some(41), 9)?;
        tracker.commit_surface(10);

        assert_eq!(
            tracker.list_windows(),
            vec![GuiWindowInfo {
                window_id: "test-client-window-1".to_string(),
                title: Some("DMABUF fixture".to_string()),
                app_id: None,
                width: 8,
                height: 4,
                mapped: true,
                focused: false,
                commit_serial: 1,
                on_output: false,
                output_count: 0,
                buffer_kind: Some("dmabuf".to_string()),
                sync_state: Some(
                    "acquire:timeline=41:point=7, release:timeline=41:point=9".to_string(),
                ),
                capturable: true,
                capture_error: None,
            }]
        );
        Ok(())
    }

    #[test]
    fn click_target_maps_screenshot_pixels_to_viewport_destination() -> Result<(), String> {
        let dmabuf_file =
            tempfile::tempfile().map_err(|err| format!("failed to create dmabuf fd: {err}"))?;
        let mut tracker = WaylandFrameTracker::new("test-client".to_string());

        tracker.note_dmabuf_params_created(20);
        tracker.note_dmabuf_plane(
            20,
            TrackedDmabufPlane {
                fd: duplicate_file_fd(&dmabuf_file)?,
                plane_idx: 0,
                offset: 0,
                stride: 6400,
                modifier: 0,
            },
        )?;
        tracker.note_dmabuf_create_immed(20, 21, 1600, 1200, 875_713_112, 0)?;
        tracker.note_xdg_surface_created(30, 10);
        let window_id = tracker.note_xdg_toplevel_created(30, 31)?;
        tracker.note_viewport_created(40, 10);
        tracker.note_viewport_destination(40, 1280, 960)?;
        tracker.set_surface_buffer(10, Some(21));
        tracker.commit_surface(10);

        assert_eq!(
            tracker.click_target_for_window(&window_id, 520, 80)?,
            Some(PointerClickTarget {
                window_id,
                surface_id: 10,
                screenshot_x: 520,
                screenshot_y: 80,
                surface_x: 416,
                surface_y: 64,
            })
        );
        Ok(())
    }

    #[test]
    fn capture_tracking_temporarily_disables_raw_forwarding() {
        let mut server = WaylandProxyServer::new(WaylandProxyConfig {
            socket_name: "test-wayland".to_string(),
            backend_socket: "test-backend".to_string(),
        });
        let client_id = WaylandClientId(1);
        let session = WaylandClientSession::new(client_id, Vec::new(), None);
        session.raw_forward_only.store(true, Ordering::Relaxed);
        server.sessions.insert(client_id, session);

        server.enable_capture_tracking_until(Instant::now() + Duration::from_secs(1));

        assert!(server.capture_tracking_active());
        assert!(
            !server
                .sessions
                .get(&client_id)
                .expect("session")
                .raw_forward_only
                .load(Ordering::Relaxed)
        );
    }

    #[test]
    fn expired_capture_tracking_is_cleared() {
        let mut server = WaylandProxyServer::new(WaylandProxyConfig {
            socket_name: "test-wayland".to_string(),
            backend_socket: "test-backend".to_string(),
        });
        server.capture_tracking_deadline = Some(Instant::now() - Duration::from_secs(1));

        assert!(!server.capture_tracking_active());
        assert_eq!(server.capture_tracking_deadline, None);
    }
}
