use std::sync::{Arc, Weak};
use std::time::Duration;

use novonotes_run_loop::{RunLoop, RunLoopLocal};
use parking_lot::Mutex;
use wrac_clap_adapter::interface::{GuiSize, HostWindow, PluginError, PluginResult};
use wrac_host_context::PluginFormat;

use super::{GuiRuntimeState, HostGuiLayout};
use crate::runtime::GuiRuntimeHandle;
use crate::window::StoredParentWindow;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GuiParent {
    Host(StoredParentWindow),
    WindowsVst3(StoredParentWindow),
}

impl GuiParent {
    pub(super) fn new(window: HostWindow, plugin_format: PluginFormat) -> Self {
        let window = StoredParentWindow::from_host_window(window);
        if cfg!(windows) && plugin_format == PluginFormat::Vst3 {
            Self::WindowsVst3(window)
        } else {
            Self::Host(window)
        }
    }

    pub(super) fn window(self) -> StoredParentWindow {
        match self {
            Self::Host(window) | Self::WindowsVst3(window) => window,
        }
    }

    pub(super) fn dpi_window(self) -> Option<StoredParentWindow> {
        match self {
            Self::WindowsVst3(window) => Some(window),
            Self::Host(_) => None,
        }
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

#[derive(Clone, Copy)]
pub(super) struct ScaleSync {
    generation: u64,
    parent: GuiParent,
    event: ScaleEvent,
}

#[derive(Clone, Copy)]
enum ScaleEvent {
    Attached,
    HostChanged { previous: f64, scale: f64 },
    ParentDpi { scale: f64 },
}

impl ScaleSync {
    pub(super) fn attached(generation: u64, parent: GuiParent) -> Self {
        Self {
            generation,
            parent,
            event: ScaleEvent::Attached,
        }
    }

    pub(super) fn host_changed(
        generation: u64,
        parent: GuiParent,
        previous: f64,
        scale: f64,
    ) -> Self {
        Self {
            generation,
            parent,
            event: ScaleEvent::HostChanged { previous, scale },
        }
    }

    pub(super) fn parent_dpi(generation: u64, parent: GuiParent, scale: f64) -> Self {
        Self {
            generation,
            parent,
            event: ScaleEvent::ParentDpi { scale },
        }
    }
}

const FRAME_RECHECKS: &[Duration] = &[
    Duration::from_millis(32),
    Duration::from_millis(64),
    Duration::from_millis(128),
];

/// Poll the attached window while the host leaves scale tracking to the plugin.
/// Each tick schedules just one successor so a scale report or a replaced runtime
/// ends the poll without a separate timer registry.
pub(super) fn schedule_parent_scale_poll(
    run_loop: &RunLoopLocal,
    runtime: Weak<Mutex<GuiRuntimeState>>,
    layout: Arc<HostGuiLayout>,
    parent: GuiParent,
    handle: GuiRuntimeHandle,
) {
    run_loop
        .schedule(Duration::from_millis(500), move |run_loop| {
            let Some(state) = runtime.upgrade() else {
                return;
            };
            let (generation, changed_scale) = {
                let state = state.lock();
                let Some(session) = state.session.as_ref().filter(|session| {
                    parent.fallback_window(state.reported_scale).is_some()
                        && session.parent == Some(parent)
                        && session.handle.as_ref() == Some(&handle)
                }) else {
                    return;
                };
                let current = layout.scale();
                let changed_scale = session
                    .visible
                    .then(|| parent.inferred_scale(state.reported_scale))
                    .flatten()
                    .filter(|scale| *scale != current);
                if let Some(scale) = changed_scale {
                    layout.set_scale_while_attached(scale);
                }
                (session.generation, changed_scale)
            };
            if let Some(scale) = changed_scale {
                if let Err(error) = handle.set_scale(scale) {
                    log::debug!("wxp controller: inferred parent scale was not applied: {error:?}");
                }
                sync_attached_scale(
                    run_loop,
                    &state,
                    &layout,
                    ScaleSync::parent_dpi(generation, parent, scale),
                    FRAME_RECHECKS,
                );
            }
            schedule_parent_scale_poll(run_loop, runtime, layout, parent, handle);
        })
        .detach();
}

/// Defer host resize requests past the GUI callback. The CLAP adapter's mutation
/// guard would reject a synchronous `set_size` response inside the callback. VST3
/// also reapplies the initial rectangle as part of `attached()`.
pub(super) fn post_attached_scale_sync(
    runtime: &Arc<Mutex<GuiRuntimeState>>,
    layout: &Arc<HostGuiLayout>,
    sync: ScaleSync,
) {
    if sync.parent.dpi_window().is_none()
        && layout
            .host_size_to_unclip_at_active_scale(layout.accepted_size())
            .is_none()
    {
        return;
    }
    let runtime = runtime.clone();
    let layout = layout.clone();
    if RunLoop::post(move |run_loop| {
        sync_attached_scale(run_loop, &runtime, &layout, sync, FRAME_RECHECKS);
    })
    .is_err()
    {
        log::warn!("wxp controller: attached scale sync could not be posted");
    }
}

fn sync_attached_scale(
    run_loop: &RunLoopLocal,
    runtime: &Arc<Mutex<GuiRuntimeState>>,
    layout: &Arc<HostGuiLayout>,
    sync: ScaleSync,
    rechecks: &'static [Duration],
) {
    if attached_runtime(runtime, sync).is_err() {
        return;
    }
    let scale = layout.scale();
    match sync.event {
        ScaleEvent::HostChanged {
            scale: expected, ..
        } if expected != scale => return,
        ScaleEvent::ParentDpi { scale: expected }
            if expected != scale || runtime.lock().reported_scale.is_some() =>
        {
            return;
        }
        _ => {}
    }
    // The accepted size tracks the child. The native frame can change independently
    // of VST3 onSize when Windows scales the host's window.
    let accepted = layout.accepted_size();
    let dpi_window = sync.parent.dpi_window();
    let native = dpi_window.and_then(StoredParentWindow::win32_client_size);
    let frame = native.map_or(accepted, |native| GuiSize {
        width: native.width.min(accepted.width),
        height: native.height.min(accepted.height),
    });
    let (size, waiting_for_parent) = match sync.event {
        ScaleEvent::ParentDpi { .. } => {
            let size = layout.host_size_for_parent_dpi(native, scale);
            // onSize can arrive before the native bounds settle. Give the host a chance
            // to finish when the child already has the right size.
            let waiting = size.is_some() && layout.host_size_for_parent_dpi(None, scale).is_none();
            (size, waiting)
        }
        ScaleEvent::HostChanged { previous, .. } if previous > scale && dpi_window.is_some() => {
            let size = layout
                .host_size_for_shrunk_parent(frame, scale)
                .or_else(|| layout.host_size_to_unclip_at_active_scale(frame));
            // Some hosts report the lower scale before shrinking their HWND. Retry only
            // while a resize is still plausible, and never retry a request already made.
            let waiting = size.is_none() && layout.host_size_for_parent_dpi(None, scale).is_some();
            (size, waiting)
        }
        _ => (layout.host_size_to_unclip_at_active_scale(frame), false),
    };
    if waiting_for_parent && let Some((&delay, remaining)) = rechecks.split_first() {
        let runtime = Arc::downgrade(runtime);
        let layout = layout.clone();
        run_loop
            .schedule(delay, move |run_loop| {
                if let Some(runtime) = runtime.upgrade() {
                    sync_attached_scale(run_loop, &runtime, &layout, sync, remaining);
                }
            })
            .detach();
        return;
    }
    let Some(size) = size else {
        return;
    };
    log::debug!(
        "wxp controller: requesting host resize for attached scale: frame={}x{}, requested={}x{}",
        frame.width,
        frame.height,
        size.width,
        size.height
    );
    // A host can destroy the editor from its resize callback. Look the runtime up
    // again before applying the size. Pending creation reads the accepted size itself.
    let apply_size = |size| match attached_runtime(runtime, sync)? {
        Some(handle) => handle.set_size(size),
        None => Ok(()),
    };
    if let Err(error) = layout.request_host_resize(size, apply_size) {
        log::debug!("wxp controller: attached scale resize was not applied: {error:?}");
    }
}

fn attached_runtime(
    runtime: &Mutex<GuiRuntimeState>,
    sync: ScaleSync,
) -> PluginResult<Option<GuiRuntimeHandle>> {
    let state = runtime.lock();
    let session = state
        .session
        .as_ref()
        .filter(|session| {
            session.generation == sync.generation && session.parent == Some(sync.parent)
        })
        .ok_or(PluginError::InvalidState)?;
    Ok(session.handle.clone())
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
