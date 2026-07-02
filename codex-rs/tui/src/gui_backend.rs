#![cfg_attr(test, allow(dead_code))]

use async_trait::async_trait;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;

#[cfg(unix)]
use crate::gui_backend_wayland::WaylandGuiBackend;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum DesktopSession {
    Wayland,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuiClickRequest {
    pub(crate) window_id: Option<String>,
    pub(crate) x: i64,
    pub(crate) y: i64,
    pub(crate) button: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct GuiScreenshotRequest {
    pub(crate) window_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct GuiCaptureNextFrameRequest {
    pub(crate) window_id: Option<String>,
    pub(crate) after_commit_serial: Option<u64>,
    pub(crate) timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct GuiWindowInfo {
    pub(crate) window_id: String,
    pub(crate) title: Option<String>,
    pub(crate) app_id: Option<String>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) mapped: bool,
    pub(crate) focused: bool,
    pub(crate) commit_serial: u64,
    pub(crate) on_output: bool,
    pub(crate) output_count: usize,
    pub(crate) buffer_kind: Option<String>,
    pub(crate) sync_state: Option<String>,
    pub(crate) capturable: bool,
    pub(crate) capture_error: Option<String>,
}

#[async_trait]
pub(crate) trait GuiBackend: Send + Sync {
    async fn list_windows(&self) -> Result<Vec<GuiWindowInfo>, String>;

    async fn screenshot(&self, request: GuiScreenshotRequest) -> Result<Vec<u8>, String>;

    async fn capture_next_frame(
        &self,
        request: GuiCaptureNextFrameRequest,
    ) -> Result<Vec<u8>, String>;

    async fn click(&self, request: GuiClickRequest) -> Result<String, String>;
}

#[derive(Clone)]
pub(crate) enum GuiBackendHandle {
    Command(Arc<CommandGuiBackend>),
    #[cfg(unix)]
    Wayland(Arc<WaylandGuiBackend>),
}

impl GuiBackendHandle {
    pub(crate) async fn list_windows(&self) -> Result<Vec<GuiWindowInfo>, String> {
        match self {
            Self::Command(backend) => backend.list_windows().await,
            #[cfg(unix)]
            Self::Wayland(backend) => backend.list_windows().await,
        }
    }

    pub(crate) async fn screenshot(
        &self,
        request: GuiScreenshotRequest,
    ) -> Result<Vec<u8>, String> {
        match self {
            Self::Command(backend) => backend.screenshot(request).await,
            #[cfg(unix)]
            Self::Wayland(backend) => backend.screenshot(request).await,
        }
    }

    pub(crate) async fn capture_next_frame(
        &self,
        request: GuiCaptureNextFrameRequest,
    ) -> Result<Vec<u8>, String> {
        match self {
            Self::Command(backend) => backend.capture_next_frame(request).await,
            #[cfg(unix)]
            Self::Wayland(backend) => backend.capture_next_frame(request).await,
        }
    }

    pub(crate) async fn click(&self, request: GuiClickRequest) -> Result<String, String> {
        match self {
            Self::Command(backend) => backend.click(request).await,
            #[cfg(unix)]
            Self::Wayland(backend) => backend.click(request).await,
        }
    }
}

pub(crate) fn desktop_session() -> Option<DesktopSession> {
    if cfg!(unix) && std::env::var_os("WAYLAND_DISPLAY").is_some() {
        Some(DesktopSession::Wayland)
    } else {
        None
    }
}

pub(crate) fn default_gui_backend() -> GuiBackendHandle {
    match desktop_session() {
        #[cfg(unix)]
        Some(DesktopSession::Wayland) => GuiBackendHandle::Wayland(default_wayland_backend()),
        #[cfg(not(unix))]
        Some(DesktopSession::Wayland) => GuiBackendHandle::Command(default_command_backend()),
        None => GuiBackendHandle::Command(default_command_backend()),
    }
}

pub(crate) fn ensure_default_gui_backend_initialized() {
    #[cfg(unix)]
    {
        const BACKEND_SOCKET_ENV: &str = "CODEX_GUI_WAYLAND_BACKEND";

        if std::env::var_os(BACKEND_SOCKET_ENV).is_none()
            && let (Some(runtime_dir), Some(display)) = (
                std::env::var_os("XDG_RUNTIME_DIR"),
                std::env::var_os("WAYLAND_DISPLAY"),
            )
        {
            let backend_socket = PathBuf::from(runtime_dir).join(display);
            unsafe {
                std::env::set_var(BACKEND_SOCKET_ENV, backend_socket);
            }
        }

        let backend = default_gui_backend();
        if wayland_backend_socket_exists(BACKEND_SOCKET_ENV)
            && let GuiBackendHandle::Wayland(backend) = &backend
        {
            unsafe {
                std::env::remove_var("DISPLAY");
                std::env::remove_var("XAUTHORITY");
            }
            for (key, value) in backend.sandbox_env() {
                unsafe {
                    std::env::set_var(key, value);
                }
            }
        }
    }
}

#[cfg(unix)]
fn wayland_backend_socket_exists(backend_socket_env: &str) -> bool {
    let Some(backend_socket) = std::env::var_os(backend_socket_env) else {
        return false;
    };
    let path = PathBuf::from(backend_socket);
    if path.is_absolute() {
        return path.exists();
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .map(|runtime_dir| runtime_dir.join(path).exists())
        .unwrap_or(false)
}

fn default_command_backend() -> Arc<CommandGuiBackend> {
    static COMMAND_BACKEND: OnceLock<Arc<CommandGuiBackend>> = OnceLock::new();
    COMMAND_BACKEND
        .get_or_init(|| Arc::new(CommandGuiBackend))
        .clone()
}

#[cfg(unix)]
fn default_wayland_backend() -> Arc<WaylandGuiBackend> {
    static WAYLAND_BACKEND: OnceLock<Arc<WaylandGuiBackend>> = OnceLock::new();
    WAYLAND_BACKEND
        .get_or_init(|| Arc::new(WaylandGuiBackend::new()))
        .clone()
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CommandGuiBackend;

#[async_trait]
impl GuiBackend for CommandGuiBackend {
    async fn list_windows(&self) -> Result<Vec<GuiWindowInfo>, String> {
        Ok(Vec::new())
    }

    async fn screenshot(&self, request: GuiScreenshotRequest) -> Result<Vec<u8>, String> {
        if let Some(window_id) = request.window_id.as_deref()
            && window_id != "desktop"
        {
            return Err(format!(
                "window_id `{window_id}` is not available because GUI capture only supports windows connected through the Codex Wayland proxy"
            ));
        }
        Err("gui_screenshot is only available for windows connected through the Codex Wayland proxy".to_string())
    }

    async fn capture_next_frame(
        &self,
        request: GuiCaptureNextFrameRequest,
    ) -> Result<Vec<u8>, String> {
        let screenshot_request = GuiScreenshotRequest {
            window_id: request.window_id,
        };
        self.screenshot(screenshot_request).await
    }

    async fn click(&self, request: GuiClickRequest) -> Result<String, String> {
        Err(format!(
            "gui_click is not available on the command backend at ({}, {}) button {}",
            request.x, request.y, request.button
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::env;
    use std::ffi::OsString;
    use std::fs::File;

    struct EnvRestore {
        key: &'static str,
        value: Option<OsString>,
    }

    impl EnvRestore {
        fn save(key: &'static str) -> Self {
            Self {
                key,
                value: env::var_os(key),
            }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            unsafe {
                match &self.value {
                    Some(value) => env::set_var(self.key, value),
                    None => env::remove_var(self.key),
                }
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn wayland_proxy_initialization_removes_x11_display_env() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let _restore_backend = EnvRestore::save("CODEX_GUI_WAYLAND_BACKEND");
        let _restore_runtime = EnvRestore::save("XDG_RUNTIME_DIR");
        let _restore_wayland = EnvRestore::save("WAYLAND_DISPLAY");
        let _restore_display = EnvRestore::save("DISPLAY");
        let _restore_xauthority = EnvRestore::save("XAUTHORITY");

        let host_display = "wayland-host-0";
        let host_socket = temp_dir.path().join(host_display);
        File::create(&host_socket).expect("host socket placeholder");

        unsafe {
            env::remove_var("CODEX_GUI_WAYLAND_BACKEND");
            env::set_var("XDG_RUNTIME_DIR", temp_dir.path());
            env::set_var("WAYLAND_DISPLAY", host_display);
            env::set_var("DISPLAY", ":1");
            env::set_var("XAUTHORITY", "/tmp/xauthority");
        }

        ensure_default_gui_backend_initialized();

        assert_eq!(env::var_os("DISPLAY"), None);
        assert_eq!(env::var_os("XAUTHORITY"), None);
        let proxy_runtime_dir = env::var_os("XDG_RUNTIME_DIR").expect("proxy runtime dir");
        assert!(
            !PathBuf::from(proxy_runtime_dir).starts_with(temp_dir.path()),
            "proxy runtime dir must not live under the host compositor runtime dir"
        );
    }
}
