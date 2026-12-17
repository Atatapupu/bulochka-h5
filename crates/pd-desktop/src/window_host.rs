//! Desktop commands and host trait shared by the thin shell and Tao integration test.
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tao::event_loop::EventLoopProxy;

/// Specification for opening a detached floating native Hand Details window (JSON-compatible with `pd-server`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenHandWindowRequest {
    pub url_query: String,
    pub title: String,
    pub mode: String,
    pub width: u32,
    pub height: u32,
    pub min_width: u32,
    pub min_height: u32,
}

/// Native desktop window host callbacks wired into `pokerdesk.dll`.
pub trait DesktopWindowHost: Send + Sync {
    fn open_hand_window(&self, req: OpenHandWindowRequest) -> Result<u64, String>;
    fn set_window_always_on_top(&self, window_id: u64, on_top: bool) -> Result<(), String>;
    fn resize_window(
        &self,
        window_id: u64,
        width: u32,
        height: u32,
        mode: Option<String>,
        auto_fit: bool,
    ) -> Result<(), String>;
    fn get_main_zoom(&self) -> f64 {
        1.0
    }
    fn set_main_zoom(&self, zoom: f64) -> Result<f64, String> {
        Ok(zoom)
    }
    fn request_graceful_exit(&self) -> Result<(), String> {
        Ok(())
    }
}

pub fn normalize_zoom_factor(raw: f64) -> Option<f64> {
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let clamped = raw.clamp(0.50, 2.00);
    Some((clamped * 100.0).round() / 100.0)
}

#[derive(Debug)]
pub(crate) enum DesktopCommand {
    OpenHandWindow {
        window_id: u64,
        req: OpenHandWindowRequest,
    },
    SetAlwaysOnTop {
        window_id: u64,
        on_top: bool,
    },
    Resize {
        window_id: u64,
        width: u32,
        height: u32,
        mode: Option<String>,
        auto_fit: bool,
    },
    SetMainZoom {
        zoom: f64,
    },
    ZoomChanged {
        window_id: Option<u64>,
        zoom: f64,
    },
    ReapplyInitialZoom {
        window_id: Option<u64>,
    },
    ServerStopped {
        reason: String,
    },
    RequestGracefulExit,
}

pub(crate) struct TaoWindowHost {
    proxy: EventLoopProxy<DesktopCommand>,
    next_id: AtomicU64,
    live_main_zoom_bits: Arc<AtomicU64>,
}

impl TaoWindowHost {
    pub(crate) fn new(
        proxy: EventLoopProxy<DesktopCommand>,
        live_main_zoom_bits: Arc<AtomicU64>,
    ) -> Self {
        Self {
            proxy,
            next_id: AtomicU64::new(1),
            live_main_zoom_bits,
        }
    }
}

impl DesktopWindowHost for TaoWindowHost {
    fn open_hand_window(&self, req: OpenHandWindowRequest) -> Result<u64, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.proxy
            .send_event(DesktopCommand::OpenHandWindow { window_id: id, req })
            .map_err(|_| "desktop event loop closed".to_string())?;
        Ok(id)
    }

    fn set_window_always_on_top(&self, window_id: u64, on_top: bool) -> Result<(), String> {
        self.proxy
            .send_event(DesktopCommand::SetAlwaysOnTop { window_id, on_top })
            .map_err(|_| "desktop event loop closed".to_string())
    }

    fn resize_window(
        &self,
        window_id: u64,
        width: u32,
        height: u32,
        mode: Option<String>,
        auto_fit: bool,
    ) -> Result<(), String> {
        self.proxy
            .send_event(DesktopCommand::Resize {
                window_id,
                width,
                height,
                mode,
                auto_fit,
            })
            .map_err(|_| "desktop event loop closed".to_string())
    }

    fn get_main_zoom(&self) -> f64 {
        f64::from_bits(self.live_main_zoom_bits.load(Ordering::Relaxed))
    }

    fn set_main_zoom(&self, zoom: f64) -> Result<f64, String> {
        let norm = normalize_zoom_factor(zoom).unwrap_or(1.0);
        self.live_main_zoom_bits
            .store(norm.to_bits(), Ordering::Relaxed);
        self.proxy
            .send_event(DesktopCommand::SetMainZoom { zoom: norm })
            .map_err(|_| "desktop event loop closed".to_string())?;
        Ok(norm)
    }

    fn request_graceful_exit(&self) -> Result<(), String> {
        self.proxy
            .send_event(DesktopCommand::RequestGracefulExit)
            .map_err(|_| "desktop event loop closed".to_string())
    }
}
