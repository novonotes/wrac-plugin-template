use std::sync::{Arc, Weak};
use std::time::Duration;

use novonotes_run_loop::{RunLoop, RunLoopLocal};
use parking_lot::Mutex;
use wrac_clap_adapter::interface::{GuiSize, HostWindow, PluginError};
use wrac_host_context::{HostContext, HostFamily, PluginFormat};

use super::{GuiRuntimeState, GuiSession, HostGuiLayout};
use crate::window::StoredParentWindow;

/// A VST3 wrapper may leave DPI reporting to the plugin on Windows. Keep that
/// fallback scoped to VST3 so a CLAP or AAX host can use its own scaling policy.
#[derive(Clone, Copy)]
pub(super) enum GuiParent {
    HostManaged(StoredParentWindow),
    WindowsVst3(StoredParentWindow),
    LiveWindowsVst3(StoredParentWindow),
}

impl GuiParent {
    pub(super) fn new(window: HostWindow, context: &HostContext) -> Self {
        let window = StoredParentWindow::from_host_window(window);
        if !cfg!(windows) || context.plugin_format != PluginFormat::Vst3 {
            Self::HostManaged(window)
        } else if context.host().family == HostFamily::AbletonLive {
            Self::LiveWindowsVst3(window)
        } else {
            Self::WindowsVst3(window)
        }
    }

    pub(super) fn window(self) -> StoredParentWindow {
        match self {
            Self::HostManaged(window)
            | Self::WindowsVst3(window)
            | Self::LiveWindowsVst3(window) => window,
        }
    }

    pub(super) fn dpi_window(self) -> Option<StoredParentWindow> {
        match self {
            Self::WindowsVst3(window) | Self::LiveWindowsVst3(window) => Some(window),
            Self::HostManaged(_) => None,
        }
    }

    /// Live can accept a frame larger than the desktop while clipping its child.
    /// Query the monitor of the editor, which may differ from the main DAW window.
    #[cfg(windows)]
    fn live_work_area(self) -> Option<GuiSize> {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        };

        let Self::LiveWindowsVst3(parent) = self else {
            return None;
        };
        let hwnd = parent.win32_hwnd()? as HWND;
        if hwnd.is_null() {
            return None;
        }
        // If either query fails, retain the normal host negotiation.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if monitor.is_null() || unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return None;
        }
        let area = info.rcWork;
        Some(GuiSize {
            width: area.right.abs_diff(area.left),
            height: area.bottom.abs_diff(area.top),
        })
    }

    /// An explicit 100% report is authoritative too. Only query the HWND when
    /// the host has left scale detection to the plugin.
    pub(super) fn fallback_window(self, reported_scale: Option<f64>) -> Option<StoredParentWindow> {
        if reported_scale.is_some() {
            return None;
        }
        self.dpi_window()
    }

    pub(super) fn inferred_scale(self, reported_scale: Option<f64>) -> Option<f64> {
        self.fallback_window(reported_scale)
            .and_then(native_scale_for_parent)
    }
}

/// How the effective scale was determined for the frame negotiation.
pub(super) enum WindowScale {
    /// Host-managed scaling uses an explicit report or the current scale until one is known.
    Host(f64),
    /// With no report, use the parent window's effective DPI.
    Parent(f64),
}

impl WindowScale {
    pub(super) fn value(&self) -> f64 {
        match *self {
            Self::Host(scale) | Self::Parent(scale) => scale,
        }
    }
}

/// Identifies an attachment without capturing the scale or the triggering callback.
#[derive(Clone, Copy)]
struct Attachment {
    generation: u64,
    parent_revision: u64,
}

impl From<&GuiSession> for Attachment {
    fn from(session: &GuiSession) -> Self {
        Self {
            generation: session.generation,
            parent_revision: session.parent_revision,
        }
    }
}

impl Attachment {
    fn session(self, state: &mut GuiRuntimeState) -> Option<&mut GuiSession> {
        state.session.as_mut().filter(|session| {
            session.generation == self.generation && session.parent_revision == self.parent_revision
        })
    }
}

// VST3 wrappers that omit scale reports have no DPI-change callback. Hidden editors
// can defer the check until show, so only visible editors need a continuing poll.
const PARENT_DPI_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Refresh the scale before handling a host size or showing an already attached
/// editor. A native query can outlive the layout snapshot, so check the
/// attachment and host report again before applying its result.
pub(super) fn refresh_parent_scale(
    runtime: &Mutex<GuiRuntimeState>,
    layout: &HostGuiLayout,
) -> Option<f64> {
    let (attachment, parent) = {
        let state = runtime.lock();
        let session = state.session.as_ref()?;
        let parent = session.parent?;
        parent.fallback_window(state.reported_scale)?;
        (Attachment::from(session), parent)
    };
    // Query the host-owned HWND outside the controller lock. The host may have
    // reported a scale or changed parents before we can apply the observation.
    let scale = parent.inferred_scale(None)?;
    let mut state = runtime.lock();
    if state.reported_scale.is_some() {
        return None;
    }
    attachment.session(&mut state)?;
    layout
        .update_attached_scale(WindowScale::Parent(scale), parent)
        .then_some(scale)
}

/// Refresh on show even if a previous tick is still queued. At most one timer
/// follows this attachment, and it stops on hide, a host report or detachment.
pub(super) fn observe_parent_scale(
    runtime: &Arc<Mutex<GuiRuntimeState>>,
    layout: &Arc<HostGuiLayout>,
) {
    let (attachment, start_poll) = {
        let mut state = runtime.lock();
        if state.reported_scale.is_some() {
            return;
        }
        let Some(session) = state.session.as_mut().filter(|session| {
            session.visible
                && session.handle.is_some()
                && session.parent.and_then(GuiParent::dpi_window).is_some()
        }) else {
            return;
        };
        let start_poll = !session.parent_scale_poll_queued;
        session.parent_scale_poll_queued = true;
        (Attachment::from(&*session), start_poll)
    };
    let weak_runtime = Arc::downgrade(runtime);
    let weak_layout = Arc::downgrade(layout);
    if RunLoop::post(move |run_loop| {
        let observing = apply_parent_scale(&weak_runtime, &weak_layout, attachment);
        if start_poll {
            if observing {
                schedule_parent_scale_poll(run_loop, weak_runtime, weak_layout, attachment);
            } else {
                finish_parent_scale_poll(&weak_runtime, attachment);
            }
        }
    })
    .is_err()
    {
        if start_poll && let Some(session) = attachment.session(&mut runtime.lock()) {
            session.parent_scale_poll_queued = false;
        }
        log::warn!("wxp controller: parent DPI observation could not be posted");
    }
}

fn schedule_parent_scale_poll(
    run_loop: &RunLoopLocal,
    runtime: Weak<Mutex<GuiRuntimeState>>,
    layout: Weak<HostGuiLayout>,
    attachment: Attachment,
) {
    // The controller is shared across threads and cannot own a local timer.
    // The run loop owns the next tick, which holds only weak references.
    run_loop
        .schedule(PARENT_DPI_POLL_INTERVAL, move |run_loop| {
            if apply_parent_scale(&runtime, &layout, attachment) {
                schedule_parent_scale_poll(run_loop, runtime, layout, attachment);
            } else {
                finish_parent_scale_poll(&runtime, attachment);
            }
        })
        .detach();
}

fn finish_parent_scale_poll(runtime: &Weak<Mutex<GuiRuntimeState>>, attachment: Attachment) {
    if let Some(runtime) = runtime.upgrade()
        && let Some(session) = attachment.session(&mut runtime.lock())
    {
        session.parent_scale_poll_queued = false;
    }
}

fn apply_parent_scale(
    weak_runtime: &Weak<Mutex<GuiRuntimeState>>,
    weak_layout: &Weak<HostGuiLayout>,
    attachment: Attachment,
) -> bool {
    let (Some(runtime), Some(layout)) = (weak_runtime.upgrade(), weak_layout.upgrade()) else {
        return false;
    };
    let handle = {
        let mut state = runtime.lock();
        let host_reported_scale = state.reported_scale.is_some();
        let Some(session) = attachment.session(&mut state) else {
            return false;
        };
        if host_reported_scale || !session.visible {
            return false;
        }
        let Some(handle) = session.handle.clone() else {
            return false;
        };
        handle
    };
    if let Some(scale) = refresh_parent_scale(&runtime, &layout) {
        if let Err(error) = handle.set_scale(scale) {
            log::debug!("wxp controller: inferred parent scale was not applied: {error:?}");
        }
        post_frame_sync(&runtime, &layout);
    }
    true
}

/// Coalesce checks and defer them past the CLAP callback. A host can call onSize
/// synchronously from resizeView, and VST3 can still be applying the opening frame.
pub(super) fn post_frame_sync(runtime: &Arc<Mutex<GuiRuntimeState>>, layout: &Arc<HostGuiLayout>) {
    let attachment = {
        let mut state = runtime.lock();
        let Some(session) = state.session.as_mut() else {
            return;
        };
        if session.parent.is_none() || session.frame_sync_queued || !layout.frame_sync_pending() {
            return;
        }
        session.frame_sync_queued = true;
        Attachment::from(&*session)
    };
    let weak_runtime = Arc::downgrade(runtime);
    let weak_layout = Arc::downgrade(layout);
    if RunLoop::post(move |_| {
        sync_attached_frame(weak_runtime, weak_layout, attachment);
    })
    .is_err()
    {
        if let Some(session) = attachment.session(&mut runtime.lock()) {
            session.frame_sync_queued = false;
        }
        log::warn!("wxp controller: attached frame sync could not be posted");
    }
}

fn sync_attached_frame(
    weak_runtime: Weak<Mutex<GuiRuntimeState>>,
    weak_layout: Weak<HostGuiLayout>,
    attachment: Attachment,
) {
    let (Some(runtime), Some(layout)) = (weak_runtime.upgrade(), weak_layout.upgrade()) else {
        return;
    };
    // Do not hold the controller lock across native window queries. Revalidate
    // the attachment below before consuming its pending resize.
    #[cfg(windows)]
    let work_area = {
        let parent = attachment
            .session(&mut runtime.lock())
            .and_then(|s| s.parent);
        parent.and_then(GuiParent::live_work_area)
    };
    #[cfg(not(windows))]
    let work_area = None;
    let size = {
        let mut state = runtime.lock();
        let Some(session) = attachment.session(&mut state) else {
            return;
        };
        session.frame_sync_queued = false;
        layout.take_frame_resize(work_area)
    };
    let Some(size) = size else {
        return;
    };
    // The host can destroy or reparent the editor during resizeView.
    if let Err(error) = layout.request_host_resize(size, |size| {
        let handle = {
            let mut state = runtime.lock();
            attachment
                .session(&mut state)
                .ok_or(PluginError::InvalidState)?
                .handle
                .clone()
        };
        match handle {
            Some(handle) => handle.set_size(size),
            // Pending runtime creation will use the host's accepted size.
            None => Ok(()),
        }
    }) {
        log::debug!("wxp controller: attached frame resize was not applied: {error:?}");
    }
}

/// Queries the native parent window's effective DPI scale on Windows.
#[cfg(windows)]
pub(super) fn native_scale_for_parent(parent: StoredParentWindow) -> Option<f64> {
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Gdi::{
        HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow,
    };
    use windows_sys::Win32::UI::HiDpi::{MDT_EFFECTIVE_DPI, MONITOR_DPI_TYPE};

    type GetDpiForWindowFn = unsafe extern "system" fn(HWND) -> u32;
    type GetDpiForMonitorFn =
        unsafe extern "system" fn(HMONITOR, MONITOR_DPI_TYPE, *mut u32, *mut u32) -> i32;

    let hwnd = parent.win32_hwnd()? as HWND;
    if hwnd.is_null() {
        return None;
    }

    static GET_DPI_FOR_WINDOW: OnceLock<Option<GetDpiForWindowFn>> = OnceLock::new();
    if let Some(get_dpi_for_window) = *GET_DPI_FOR_WINDOW
        .get_or_init(|| unsafe { load_windows_proc(b"user32.dll\0", b"GetDpiForWindow\0") })
    {
        let window_dpi = unsafe { get_dpi_for_window(hwnd) };
        if window_dpi > 0 {
            return Some(window_dpi as f64 / 96.0);
        }
    }

    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_null() {
        return None;
    }

    static GET_DPI_FOR_MONITOR: OnceLock<Option<GetDpiForMonitorFn>> = OnceLock::new();
    let get_dpi_for_monitor = (*GET_DPI_FOR_MONITOR
        .get_or_init(|| unsafe { load_windows_proc(b"shcore.dll\0", b"GetDpiForMonitor\0") }))?;

    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    let result = unsafe {
        get_dpi_for_monitor(
            monitor,
            MDT_EFFECTIVE_DPI,
            &mut dpi_x as *mut u32,
            &mut dpi_y as *mut u32,
        )
    };
    if result == 0 && dpi_x > 0 {
        Some(dpi_x as f64 / 96.0)
    } else {
        None
    }
}

#[cfg(windows)]
unsafe fn load_windows_proc<T>(module_name: &[u8], proc_name: &[u8]) -> Option<T>
where
    T: Copy,
{
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

    let module = unsafe { LoadLibraryA(module_name.as_ptr()) };
    if module.is_null() {
        return None;
    }
    let proc = unsafe { GetProcAddress(module, proc_name.as_ptr()) }?;
    Some(unsafe { std::mem::transmute_copy(&proc) })
}

#[cfg(not(windows))]
pub(super) fn native_scale_for_parent(_parent: StoredParentWindow) -> Option<f64> {
    None
}
