use std::sync::{Arc, Weak};
use std::time::Duration;

use novonotes_run_loop::{RunLoop, RunLoopLocal};
use parking_lot::Mutex;
use wrac_clap_adapter::interface::{HostWindow, PluginError};
use wrac_host_context::PluginFormat;

use super::resize::FrameDecision;
use super::{GuiRuntimeState, GuiSession, HostGuiLayout};
use crate::runtime::GuiRuntimeHandle;
use crate::window::StoredParentWindow;

/// Only Windows VST3 consults the parent HWND for DPI and client bounds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GuiParent {
    HostManaged(StoredParentWindow),
    WindowsVst3(StoredParentWindow),
}

impl GuiParent {
    pub(super) fn new(window: HostWindow, plugin_format: PluginFormat) -> Self {
        let window = StoredParentWindow::from_host_window(window);
        if cfg!(windows) && plugin_format == PluginFormat::Vst3 {
            Self::WindowsVst3(window)
        } else {
            Self::HostManaged(window)
        }
    }

    pub(super) fn window(self) -> StoredParentWindow {
        match self {
            Self::HostManaged(window) | Self::WindowsVst3(window) => window,
        }
    }

    pub(super) fn dpi_window(self) -> Option<StoredParentWindow> {
        match self {
            Self::WindowsVst3(window) => Some(window),
            Self::HostManaged(_) => None,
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

impl Attachment {
    fn session(self, state: &mut GuiRuntimeState) -> Option<&mut GuiSession> {
        state.session.as_mut().filter(|session| {
            session.generation == self.generation && session.parent_revision == self.parent_revision
        })
    }
}

// The host can update its HWND a few UI turns after onSize or a lower scale report.
// Back off over 224 ms total and avoid claiming the host's frame before it settles.
const FRAME_RECHECKS: &[Duration] = &[
    Duration::from_millis(32),
    Duration::from_millis(64),
    Duration::from_millis(128),
];

// VST3 wrappers that omit scale reports have no DPI-change callback. Poll only
// while attached, and sample only while visible, when a DPI change affects the editor.
const PARENT_DPI_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Each tick schedules only its successor. The one-shot is owned by the run loop
/// because the controller is shared across threads and cannot own its local timer.
/// Weak references leave the controller and host GUI free to drop before the next tick.
pub(super) fn schedule_parent_scale_poll(
    run_loop: &RunLoopLocal,
    runtime: Weak<Mutex<GuiRuntimeState>>,
    layout: Weak<HostGuiLayout>,
    parent: GuiParent,
    handle: GuiRuntimeHandle,
) {
    run_loop
        .schedule(PARENT_DPI_POLL_INTERVAL, move |run_loop| {
            let (Some(runtime_state), Some(gui_layout)) = (runtime.upgrade(), layout.upgrade())
            else {
                return;
            };
            let scale = {
                let state = runtime_state.lock();
                let Some(session) = state.session.as_ref().filter(|session| {
                    parent.fallback_window(state.reported_scale).is_some()
                        && session.parent == Some(parent)
                        && session.handle.as_ref() == Some(&handle)
                }) else {
                    return;
                };
                if session.visible
                    && let Some(scale) = parent.inferred_scale(state.reported_scale)
                    && gui_layout.update_attached_scale(WindowScale::Parent(scale), parent)
                {
                    Some(scale)
                } else {
                    None
                }
            };
            if let Some(scale) = scale {
                if let Err(error) = handle.set_scale(scale) {
                    log::debug!("wxp controller: inferred parent scale was not applied: {error:?}");
                }
                post_frame_sync(&runtime_state, &gui_layout);
            }
            schedule_parent_scale_poll(run_loop, runtime, layout, parent, handle);
        })
        .detach();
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
        Attachment {
            generation: session.generation,
            parent_revision: session.parent_revision,
        }
    };
    let weak_runtime = Arc::downgrade(runtime);
    let weak_layout = Arc::downgrade(layout);
    if RunLoop::post(move |run_loop| {
        sync_attached_frame(
            run_loop,
            weak_runtime,
            weak_layout,
            attachment,
            FRAME_RECHECKS,
        );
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
    run_loop: &RunLoopLocal,
    weak_runtime: Weak<Mutex<GuiRuntimeState>>,
    weak_layout: Weak<HostGuiLayout>,
    attachment: Attachment,
    rechecks: &'static [Duration],
) {
    let (Some(runtime), Some(layout)) = (weak_runtime.upgrade(), weak_layout.upgrade()) else {
        return;
    };
    let decision = {
        let mut state = runtime.lock();
        let Some(session) = attachment.session(&mut state) else {
            return;
        };
        let native = session
            .parent
            .and_then(GuiParent::dpi_window)
            .and_then(StoredParentWindow::win32_client_size);
        let decision = layout.reconcile_frame(native, !rechecks.is_empty());
        session.frame_sync_queued = matches!(decision, FrameDecision::Recheck);
        decision
    };
    match decision {
        FrameDecision::Done => {}
        FrameDecision::Recheck => {
            let Some((&delay, remaining)) = rechecks.split_first() else {
                if let Some(session) = attachment.session(&mut runtime.lock()) {
                    session.frame_sync_queued = false;
                }
                debug_assert!(
                    false,
                    "frame reconciliation requested a recheck without a delay"
                );
                return;
            };
            run_loop
                .schedule(delay, move |run_loop| {
                    sync_attached_frame(run_loop, weak_runtime, weak_layout, attachment, remaining);
                })
                .detach();
        }
        FrameDecision::Resize(size) => {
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
