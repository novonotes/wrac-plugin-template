use std::sync::{Arc, Weak};
use std::time::Duration;

use novonotes_run_loop::{RunLoop, RunLoopLocal};
use parking_lot::Mutex;
use wrac_clap_adapter::interface::{GuiSize, PluginError, PluginResult};

use super::{GuiRuntimeState, HostGuiLayout};
use crate::runtime::GuiRuntimeHandle;
use crate::window::StoredParentWindow;

/// Poll the attached window while the host leaves scale tracking to the plugin.
/// Each tick schedules just one successor so a scale report or a replaced runtime
/// ends the poll without a separate timer registry.
pub(super) fn schedule_parent_scale_poll(
    run_loop: &RunLoopLocal,
    runtime: Weak<Mutex<GuiRuntimeState>>,
    layout: Arc<HostGuiLayout>,
    parent: StoredParentWindow,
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
                    state.reported_scale.is_none()
                        && session.parent == Some(parent)
                        && session.handle.as_ref() == Some(&handle)
                }) else {
                    return;
                };
                let current = layout.scale();
                let changed_scale = session
                    .visible
                    .then(|| native_scale_for_parent(parent))
                    .flatten()
                    .filter(|scale| *scale != current);
                if let Some(scale) = changed_scale {
                    layout.set_scale_while_attached(scale);
                }
                (
                    session.generation,
                    changed_scale.map(|scale| (current, scale)),
                )
            };
            if let Some((previous, scale)) = changed_scale {
                if let Err(error) = handle.set_scale(scale) {
                    log::debug!("wxp controller: inferred parent scale was not applied: {error:?}");
                }
                sync_attached_scale(
                    &state,
                    &layout,
                    generation,
                    Some(parent),
                    (scale < previous).then_some(scale),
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
    generation: u64,
    parent: Option<StoredParentWindow>,
    decreased_to: Option<f64>,
) {
    if parent.is_none()
        && layout
            .host_size_to_unclip_at_active_scale(layout.accepted_size())
            .is_none()
    {
        return;
    }
    let runtime = runtime.clone();
    let layout = layout.clone();
    if RunLoop::post(move |_| {
        sync_attached_scale(&runtime, &layout, generation, parent, decreased_to);
    })
    .is_err()
    {
        log::warn!("wxp controller: attached scale sync could not be posted");
    }
}

fn sync_attached_scale(
    runtime: &Mutex<GuiRuntimeState>,
    layout: &HostGuiLayout,
    generation: u64,
    parent: Option<StoredParentWindow>,
    decreased_to: Option<f64>,
) {
    if attached_runtime(runtime, generation, parent).is_err() {
        return;
    }
    // The accepted size tracks the child. The native frame can change independently
    // of VST3 onSize when Windows scales the host's window.
    let accepted = layout.accepted_size();
    let frame = parent
        .and_then(StoredParentWindow::win32_client_size)
        .map_or(accepted, |native| GuiSize {
            width: native.width.min(accepted.width),
            height: native.height.min(accepted.height),
        });
    let shrink = decreased_to.and_then(|scale| layout.host_size_for_shrunk_parent(frame, scale));
    let Some(size) = shrink.or_else(|| layout.host_size_to_unclip_at_active_scale(frame)) else {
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
    let apply_size = |size| match attached_runtime(runtime, generation, parent)? {
        Some(handle) => handle.set_size(size),
        None => Ok(()),
    };
    if let Err(error) = layout.request_host_resize(size, apply_size) {
        log::debug!("wxp controller: attached scale resize was not applied: {error:?}");
        if shrink.is_some()
            && let Ok(Some(handle)) = attached_runtime(runtime, generation, parent)
            && let Some(native) = parent.and_then(StoredParentWindow::win32_client_size)
            && decreased_to
                .is_some_and(|scale| layout.host_size_for_shrunk_parent(native, scale).is_some())
        {
            // The host can reject the preferred size after Windows already shrank its
            // HWND. Fit the WebView to the remaining client area in that case.
            match handle.set_size(native) {
                Ok(()) => layout.store_native_frame_size(native),
                Err(error) => log::debug!("wxp controller: native size was not applied: {error:?}"),
            }
        }
    }
}

fn attached_runtime(
    runtime: &Mutex<GuiRuntimeState>,
    generation: u64,
    parent: Option<StoredParentWindow>,
) -> PluginResult<Option<GuiRuntimeHandle>> {
    let state = runtime.lock();
    let session = state
        .session
        .as_ref()
        .filter(|session| {
            session.generation == generation
                && session
                    .parent
                    .is_some_and(|attached| parent.is_none_or(|expected| expected == attached))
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
