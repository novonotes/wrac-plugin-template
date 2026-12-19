use wrac_clap_adapter::interface::GuiSize;
use wrac_host_context::{HostContext, HostFamily, PluginFormat};

use super::resize::FrameBound;
use super::scale::{GuiParent, WindowScale, native_scale_for_parent};
use crate::window::StoredParentWindow;

/// VST3 host identity is stable for the controller's lifetime. Keep Cubase's
/// asynchronous bounds sync on macOS independent of the Windows DPI corrections.
#[derive(Clone, Copy)]
pub(super) enum HostPolicy {
    Standard,
    CubaseVst3,
    FlStudioVst3,
    LiveVst3,
}

impl HostPolicy {
    pub(super) fn new(context: &HostContext) -> Self {
        if context.plugin_format != PluginFormat::Vst3 {
            return Self::Standard;
        }
        match context.host().family {
            HostFamily::SteinbergCubase => Self::CubaseVst3,
            HostFamily::FlStudio => Self::FlStudioVst3,
            HostFamily::AbletonLive => Self::LiveVst3,
            _ => Self::Standard,
        }
    }

    pub(super) fn reported_scale(
        self,
        scale: f64,
        parent: Option<StoredParentWindow>,
    ) -> WindowScale {
        if !matches!(self, Self::CubaseVst3 | Self::FlStudioVst3) {
            return WindowScale::Host(scale);
        }
        // Cubase 10 can round fractional scales and FL Studio can keep reporting
        // its startup scale. Reconcile with WebView2's parent DPI on attachment
        // and scale reports only. Silent changes while open wait for reattachment.
        let corrected = parent.and_then(native_scale_for_parent).unwrap_or(scale);
        if (corrected - scale).abs() > f64::EPSILON {
            log::info!("wxp controller: corrected VST3 host scale from {scale} to {corrected}");
            // FL Studio still holds the opening proposal at its startup scale.
            // Even if that frame exceeds the new minimum, renegotiate it at the
            // parent DPI so subsequent drags cannot use the old minimum.
            if matches!(self, Self::FlStudioVst3) {
                return WindowScale::Parent(corrected);
            }
        }
        WindowScale::Host(corrected)
    }

    pub(super) fn frame_bound(self, parent: GuiParent, scale: f64) -> FrameBound {
        if let Self::LiveVst3 = self
            && let Some(window) = parent.dpi_window()
            && let Some(limit) = live_frame_limit(window, scale)
        {
            return FrameBound::Fit(limit);
        }
        FrameBound::Unbounded
    }
}

/// Live can accept an oversized frame while clipping the child. The editor may
/// open on a different monitor from the main window and away from its top left.
#[cfg(windows)]
fn live_frame_limit(parent: StoredParentWindow, scale: f64) -> Option<GuiSize> {
    use windows_sys::Win32::Foundation::{HWND, POINT};
    use windows_sys::Win32::Graphics::Gdi::{
        ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };

    let hwnd = parent.win32_hwnd()? as HWND;
    if hwnd.is_null() {
        return None;
    }
    // Retain normal negotiation if the host window or its monitor is unavailable.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if monitor.is_null() || unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return None;
    }
    let area = info.rcWork;
    let mut origin = POINT { x: 0, y: 0 };
    if unsafe { ClientToScreen(hwnd, &mut origin) } == 0 {
        return None;
    }
    // Live can finish positioning after the initial resize. Allow for its
    // opening inset (32 logical pixels) in addition to the borders and title
    // bar (16 x 40). A larger client offset already includes the leading chrome.
    let available = |start: i32, end: i32, offset: i32, chrome: f64| {
        let extent = end.saturating_sub(start).max(0) as u32;
        let leading = offset.saturating_sub(start).max(0) as u32;
        let margin = ((32.0 + chrome) * scale).ceil() as u32;
        let trailing = (8.0 * scale).ceil() as u32;
        extent.saturating_sub(margin.max(leading.saturating_add(trailing)))
    };
    Some(GuiSize {
        width: available(area.left, area.right, origin.x, 16.0),
        height: available(area.top, area.bottom, origin.y, 40.0),
    })
}

#[cfg(not(windows))]
fn live_frame_limit(_parent: StoredParentWindow, _scale: f64) -> Option<GuiSize> {
    None
}
