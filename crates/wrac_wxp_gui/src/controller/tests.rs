use super::resize::{FrameBound, GuiResizePolicy};
use super::*;
use crate::dpi::GuiDpiPolicy;
use crate::runtime::WxpGuiRuntime;
use crate::window::ParentWindowHandle;
use wrac_clap_adapter::interface::HostGui;
use wrac_host_context::{DetectedHost, HostFamily};
use wxp::dpi::LogicalSize;

fn test_layout(dpi_policy: GuiDpiPolicy) -> HostGuiLayout {
    HostGuiLayout::with_dpi_policy(
        GuiSize {
            width: 600,
            height: 400,
        },
        GuiSizeLimits {
            min: GuiSize {
                width: 300,
                height: 200,
            },
            max: GuiSize {
                width: 900,
                height: 600,
            },
        },
        GuiResizePolicy::RESIZABLE,
        dpi_policy,
        Arc::new(UnusedHostGui),
    )
}

// These tests run without a GUI run loop, so posted host resize requests never execute.
struct UnusedHostGui;

impl HostGui for UnusedHostGui {
    fn request_resize(&self, _size: GuiSize) -> PluginResult<()> {
        Err(PluginError::InvalidState)
    }
}

fn test_controller(
    initial_size: GuiSize,
    limits: GuiSizeLimits,
    dpi_policy: GuiDpiPolicy,
    host: Arc<dyn HostGui>,
) -> WxpGuiController {
    let (context, _) = HostContext::new(
        DetectedHost {
            family: HostFamily::Unknown,
            display_name: "test".to_string(),
            process_name: "test".to_string(),
            process_path: String::new(),
            version: None,
        },
        PluginFormat::Vst3,
        wrac_host_context::SystemContext::detect(),
    );
    let resize_handle = WxpGuiResizeHandle::with_dpi_policy(initial_size, limits, dpi_policy, host);
    WxpGuiController::new(
        |_run_loop: &RunLoopLocal,
         _config: GuiConfig,
         _initial_size: GuiSize,
         _parent: ParentWindowHandle|
         -> PluginResult<Box<dyn WxpGuiRuntime>> { Err(PluginError::InvalidState) },
        resize_handle,
        context,
    )
}

enum ResizeResponse {
    Accept,
    Reject,
}

struct RecordingHost {
    requests: Mutex<Vec<(u32, u32)>>,
    response: ResizeResponse,
}

impl HostGui for RecordingHost {
    fn request_resize(&self, size: GuiSize) -> PluginResult<()> {
        self.requests.lock().push((size.width, size.height));
        match self.response {
            ResizeResponse::Accept => Ok(()),
            ResizeResponse::Reject => Err(PluginError::InvalidState),
        }
    }
}

fn size(width: u32, height: u32) -> GuiSize {
    GuiSize { width, height }
}

fn dimensions(size: GuiSize) -> (u32, u32) {
    (size.width, size.height)
}

const WINDOWS_PARENT: GuiParent = GuiParent::WindowsVst3(StoredParentWindow::Win32 { hwnd: 0 });

fn inferred_attachment_controller(
    response: ResizeResponse,
) -> (WxpGuiController, Arc<RecordingHost>) {
    let host = Arc::new(RecordingHost {
        requests: Mutex::new(Vec::new()),
        response,
    });
    let controller = test_controller(
        size(640, 360),
        GuiSizeLimits {
            min: size(640, 320),
            max: size(1600, 1000),
        },
        GuiDpiPolicy::Windows,
        host.clone(),
    );
    controller.create(default_gui_configuration()).unwrap();
    (controller, host)
}

fn begin_inferred_attachment(controller: &WxpGuiController, scale: f64) {
    let mut runtime = controller.runtime.lock();
    let session = runtime.session.as_mut().unwrap();
    session.parent = Some(WINDOWS_PARENT);
    controller
        .layout
        .begin_attachment(WindowScale::Parent(scale));
    // Simulate the posted task being queued. The test runs the frame decision
    // synchronously once the host's GUI callbacks have returned.
    session.frame_sync_queued = true;
}

fn dispatch_frame_resize(layout: &HostGuiLayout) -> PluginResult<()> {
    if let Some(size) = layout.take_frame_resize(FrameBound::Unbounded) {
        layout.request_host_resize(size, |_| Ok(()))?;
    }
    Ok(())
}

#[test]
fn same_scale_report_before_deferred_frame_check_keeps_pending_resize() {
    let (controller, host) = inferred_attachment_controller(ResizeResponse::Accept);
    let initial = controller.get_size().unwrap();
    begin_inferred_attachment(&controller, 1.25);
    controller.set_size(initial).unwrap();
    controller.set_scale(1.25).unwrap();
    assert_eq!(controller.runtime.lock().reported_scale, Some(1.25));

    dispatch_frame_resize(&controller.layout).unwrap();
    dispatch_frame_resize(&controller.layout).unwrap();
    assert_eq!(*host.requests.lock(), [(800, 450)]);
    assert_eq!(dimensions(controller.get_size().unwrap()), (800, 450));
}

#[test]
fn skips_resize_when_host_confirms_frame_during_scale_handoff() {
    for report_first in [true, false] {
        let (controller, host) = inferred_attachment_controller(ResizeResponse::Accept);
        begin_inferred_attachment(&controller, 1.25);
        if report_first {
            controller.set_scale(1.25).unwrap();
        }
        let applied = size(800, 450);
        controller.set_size(applied).unwrap();
        if !report_first {
            controller.set_scale(1.25).unwrap();
        }

        dispatch_frame_resize(&controller.layout).unwrap();
        assert!(host.requests.lock().is_empty());
        assert_eq!(dimensions(controller.get_size().unwrap()), (800, 450));
    }
}

#[test]
fn host_resize_before_scale_report_preserves_logical_baseline() {
    // The host may resize above the old scale's maximum before reporting the new DPI.
    for (scale, applied) in [(1.5, size(960, 540)), (3.0, size(1920, 1080))] {
        let (controller, host) = inferred_attachment_controller(ResizeResponse::Accept);
        controller.set_scale(1.0).unwrap();
        controller.runtime.lock().session.as_mut().unwrap().parent = Some(WINDOWS_PARENT);
        controller.layout.begin_attachment(WindowScale::Host(1.0));

        controller.set_size(applied).unwrap();
        controller.set_size(applied).unwrap();
        controller.set_scale(scale).unwrap();
        dispatch_frame_resize(&controller.layout).unwrap();
        assert!(host.requests.lock().is_empty());

        controller.create(default_gui_configuration()).unwrap();
        assert_eq!(
            dimensions(controller.get_size().unwrap()),
            dimensions(applied)
        );
    }
}

#[test]
fn keeps_host_frame_outside_constraints_without_saving_it_as_preference() {
    let (controller, host) = inferred_attachment_controller(ResizeResponse::Accept);
    controller.set_scale(1.25).unwrap();
    controller.runtime.lock().session.as_mut().unwrap().parent = Some(WINDOWS_PARENT);
    controller.layout.begin_attachment(WindowScale::Host(1.25));
    let preference = size(1000, 600);
    controller.set_size(preference).unwrap();
    dispatch_frame_resize(&controller.layout).unwrap();

    // A host can apply a resize without honoring the result of checkSizeConstraint.
    for proposed in [size(760, 550), size(2100, 700)] {
        assert_ne!(
            dimensions(controller.adjust_size(proposed).unwrap()),
            dimensions(proposed)
        );
        controller.set_size(proposed).unwrap();
        assert_eq!(
            dimensions(controller.get_size().unwrap()),
            dimensions(proposed)
        );
        dispatch_frame_resize(&controller.layout).unwrap();
    }
    assert!(host.requests.lock().is_empty());

    controller.destroy();
    controller.create(default_gui_configuration()).unwrap();
    assert_eq!(
        dimensions(controller.get_size().unwrap()),
        dimensions(preference)
    );
}

#[test]
fn rejected_frame_resize_is_not_requeued_until_effective_scale_changes() {
    let (controller, host) = inferred_attachment_controller(ResizeResponse::Reject);
    let initial = controller.get_size().unwrap();
    begin_inferred_attachment(&controller, 1.25);
    controller.set_size(initial).unwrap();

    assert!(dispatch_frame_resize(&controller.layout).is_err());
    controller.set_scale(1.25).unwrap();
    dispatch_frame_resize(&controller.layout).unwrap();
    assert_eq!(*host.requests.lock(), [(800, 450)]);
    assert_eq!(dimensions(controller.get_size().unwrap()), (640, 360));

    controller.set_scale(1.5).unwrap();
    assert!(dispatch_frame_resize(&controller.layout).is_err());
    assert_eq!(*host.requests.lock(), [(800, 450), (960, 540)]);
}

#[test]
fn explicit_one_hundred_percent_supersedes_different_parent_dpi() {
    let (controller, host) = inferred_attachment_controller(ResizeResponse::Accept);
    let initial = controller.get_size().unwrap();
    begin_inferred_attachment(&controller, 2.0);
    controller.set_scale(1.0).unwrap();
    controller.set_size(initial).unwrap();

    dispatch_frame_resize(&controller.layout).unwrap();
    assert!(host.requests.lock().is_empty());
    assert_eq!(controller.layout.scale(), 1.0);
    assert!(
        WINDOWS_PARENT
            .fallback_window(controller.runtime.lock().reported_scale)
            .is_none()
    );
}

#[test]
fn requests_resize_when_scale_changes_after_the_host_reads_the_initial_size() {
    let (controller, host) = inferred_attachment_controller(ResizeResponse::Accept);
    let initial = controller.get_size().unwrap();
    controller.set_scale(1.5).unwrap();
    controller.runtime.lock().session.as_mut().unwrap().parent = Some(WINDOWS_PARENT);
    let layout = &controller.layout;
    layout.begin_attachment(WindowScale::Host(1.5));
    // The wrapper still holds the rectangle offered before the scale report.
    controller.set_size(initial).unwrap();
    assert_eq!(dimensions(controller.get_size().unwrap()), (640, 360));
    dispatch_frame_resize(layout).unwrap();
    assert_eq!(*host.requests.lock(), [(960, 540)]);
}

#[test]
fn fits_opening_frame_for_both_early_and_late_scale_reports() {
    for early_report in [false, true] {
        let layout = test_layout(GuiDpiPolicy::Windows);
        if early_report {
            layout.set_scale_before_attach(2.0);
        } else {
            // The host has not yet made room for the scaled minimum.
            layout.store_accepted_size(size(500, 350));
        }
        let limit = size(968, 620);
        layout.begin_attachment(WindowScale::Host(2.0));
        let fitted = layout.take_frame_resize(FrameBound::Fit(limit)).unwrap();
        assert_eq!(dimensions(fitted), (968, 620));
        layout.store_accepted_size(fitted);
        layout.prepare_for_new_session();
        layout.begin_attachment(WindowScale::Host(2.0));
        assert!(layout.take_frame_resize(FrameBound::Unbounded).is_none());
        assert_eq!(dimensions(layout.host_size()), (968, 620));
    }
}

#[test]
fn frame_bound_never_forces_an_editor_below_its_minimum() {
    let layout = test_layout(GuiDpiPolicy::Windows);
    layout.begin_attachment(WindowScale::Host(1.0));
    let fitted = layout
        .take_frame_resize(FrameBound::Fit(size(250, 500)))
        .unwrap();
    assert_eq!(dimensions(fitted), (300, 400));
}

#[test]
fn accepts_host_size_after_reported_dpi_decreases() {
    let (controller, host) = inferred_attachment_controller(ResizeResponse::Accept);
    let layout = &controller.layout;
    layout.set_scale_before_attach(2.0);
    begin_inferred_attachment(&controller, 2.0);
    controller.set_scale(2.0).unwrap();
    controller.set_size(size(1280, 720)).unwrap();
    controller.set_scale(1.0).unwrap();
    controller.set_size(size(640, 360)).unwrap();
    dispatch_frame_resize(layout).unwrap();
    assert!(host.requests.lock().is_empty());
    assert_eq!(dimensions(controller.get_size().unwrap()), (640, 360));
}

#[test]
fn reconciles_preferred_size_at_parent_dpi_on_first_attach_and_reopen() {
    let layout = test_layout(GuiDpiPolicy::Windows);
    layout.begin_attachment(WindowScale::Parent(1.25));
    // This default is above the minimum. The preference still follows the native DPI.
    let preferred = layout.take_frame_resize(FrameBound::Unbounded).unwrap();
    assert_eq!(dimensions(preferred), (750, 500));
    layout.store_accepted_size(preferred);
    // A drag immediately after attachment must respect the new minimum even
    // when the unscaled opening frame was already larger than that minimum.
    assert_eq!(dimensions(layout.clamp_host_size(size(1, 1))), (375, 250));
    layout.prepare_for_new_session();
    layout.begin_attachment(WindowScale::Parent(1.25));
    assert!(layout.take_frame_resize(FrameBound::Unbounded).is_none());

    layout.prepare_for_new_session();
    layout.begin_attachment(WindowScale::Parent(1.0));
    let reopened = layout.take_frame_resize(FrameBound::Unbounded).unwrap();
    assert_eq!(dimensions(reopened), (600, 400));
}

#[test]
fn preserves_preference_when_host_truncates_resize_at_new_dpi_before_poll() {
    let layout = test_layout(GuiDpiPolicy::Windows);
    layout.store_accepted_size(size(603, 403));
    layout.begin_attachment(WindowScale::Parent(1.0));
    // VST3 queries adjust_size before set_size. Both must use the new effective DPI.
    let adjusted = layout.clamp_host_size_at_parent_dpi(size(753, 503), 1.25);
    layout.update_attached_scale(WindowScale::Parent(1.25), WINDOWS_PARENT);
    let accepted = layout.clamp_host_size(adjusted);
    layout.store_accepted_size(accepted);
    assert!(layout.take_frame_resize(FrameBound::Unbounded).is_none());

    layout.update_attached_scale(WindowScale::Parent(1.0), WINDOWS_PARENT);
    layout.prepare_for_new_session();
    assert_eq!(dimensions(layout.host_size()), (603, 403));
}

#[test]
fn tolerates_host_truncating_the_scaled_frame_before_reporting_scale() {
    // 641 * 1.5 = 961.5. The clamp rounds the minimum to 962, but a host that truncates
    // sends 961 before set_scale; that frame already fits and must not be scaled again.
    let layout = HostGuiLayout::with_dpi_policy(
        GuiSize {
            width: 641,
            height: 360,
        },
        GuiSizeLimits {
            min: GuiSize {
                width: 641,
                height: 320,
            },
            max: GuiSize {
                width: 1600,
                height: 1000,
            },
        },
        GuiResizePolicy::RESIZABLE,
        GuiDpiPolicy::Windows,
        Arc::new(UnusedHostGui),
    );
    layout.store_accepted_size(GuiSize {
        width: 961,
        height: 540,
    });
    layout.begin_attachment(WindowScale::Host(1.5));

    assert!(layout.take_frame_resize(FrameBound::Unbounded).is_none());
}

#[test]
fn never_requests_attached_scale_resize_on_macos_or_linux() {
    for policy in [GuiDpiPolicy::Macos, GuiDpiPolicy::Linux] {
        let layout = test_layout(policy);
        layout.begin_attachment(WindowScale::Host(2.0));
        assert!(layout.take_frame_resize(FrameBound::Unbounded).is_none());
    }
}

#[test]
fn clamps_logical_resize_request_per_platform_policy() {
    let windows_layout = test_layout(GuiDpiPolicy::Windows);
    windows_layout.set_scale_before_attach(1.5);
    assert_eq!(
        windows_layout.clamp_logical_size(LogicalSize::new(700.0, 100.0)),
        LogicalSize::new(700.0, 200.0)
    );

    let linux_layout = test_layout(GuiDpiPolicy::Linux);
    linux_layout.set_scale_before_attach(1.5);
    assert_eq!(
        linux_layout.clamp_logical_size(LogicalSize::new(700.0, 100.0)),
        LogicalSize::new(600.0, 200.0 / 1.5)
    );

    let macos_layout = test_layout(GuiDpiPolicy::Macos);
    macos_layout.set_scale_before_attach(2.0);
    assert_eq!(
        macos_layout.clamp_logical_size(LogicalSize::new(700.0, 100.0)),
        LogicalSize::new(700.0, 200.0)
    );
}

#[test]
fn scales_preferred_size_and_limits_on_windows() {
    let layout = test_layout(GuiDpiPolicy::Windows);

    layout.set_scale_before_attach(1.25);
    let size = layout.host_size();
    assert_eq!((size.width, size.height), (750, 500));

    let minimum = layout.clamp_host_size(GuiSize {
        width: 300,
        height: 200,
    });
    assert_eq!((minimum.width, minimum.height), (375, 250));

    layout.store_accepted_size(GuiSize {
        width: 850,
        height: 610,
    });
    layout.set_scale_before_attach(1.5);
    let size = layout.host_size();
    assert_eq!((size.width, size.height), (1020, 732));
}

#[test]
fn keeps_macos_and_linux_host_sizes_and_limits_unchanged_across_scale() {
    for policy in [GuiDpiPolicy::Macos, GuiDpiPolicy::Linux] {
        let layout = test_layout(policy);

        layout.set_scale_before_attach(2.0);
        let size = layout.host_size();
        assert_eq!((size.width, size.height), (600, 400));

        let clamped = layout.clamp_host_size(GuiSize {
            width: 200,
            height: 700,
        });
        assert_eq!((clamped.width, clamped.height), (300, 600));
    }
}

#[test]
fn avoids_rounding_drift_across_repeated_scale_changes() {
    let layout = HostGuiLayout::with_dpi_policy(
        GuiSize {
            width: 322,
            height: 381,
        },
        GuiSizeLimits {
            min: GuiSize {
                width: 320,
                height: 380,
            },
            max: GuiSize {
                width: 720,
                height: 720,
            },
        },
        GuiResizePolicy::RESIZABLE,
        GuiDpiPolicy::Windows,
        Arc::new(UnusedHostGui),
    );

    for scale in [1.25, 1.33, 1.75, 1.25, 1.0] {
        layout.set_scale_before_attach(scale);
    }

    let size = layout.host_size();
    assert_eq!((size.width, size.height), (322, 381));
}

#[test]
fn keeps_attached_frame_unclipped_and_reopen_accurate_after_late_scale_increase() {
    // Mirrors WRAC Gain (min == default == 320x380) when a Windows host creates a 100%
    // parent frame first and then updates scale (or Cubase 10 corrects scale in set_parent).
    let controller = test_controller(
        GuiSize {
            width: 320,
            height: 380,
        },
        GuiSizeLimits {
            min: GuiSize {
                width: 320,
                height: 380,
            },
            max: GuiSize {
                width: 720,
                height: 720,
            },
        },
        GuiDpiPolicy::Windows,
        Arc::new(UnusedHostGui),
    );
    let config = default_gui_configuration();

    controller.create(config).unwrap();
    let initial = controller.get_size().unwrap();
    assert_eq!((initial.width, initial.height), (320, 380));

    // Simulate an attached session whose host updates scale to 125% without enlarging the
    // 320x380 parent frame.
    controller.runtime.lock().session.as_mut().unwrap().parent =
        Some(GuiParent::HostManaged(StoredParentWindow::Win32 {
            hwnd: 1,
        }));
    controller.set_scale(1.25).unwrap();

    // Neither adjust_size nor set_size may push the child WebView above the 320x380 host
    // frame (which would clip the bottom-right area).
    let adjusted = controller
        .adjust_size(GuiSize {
            width: 320,
            height: 380,
        })
        .unwrap();
    assert_eq!((adjusted.width, adjusted.height), (320, 380));
    controller.set_size(adjusted).unwrap();
    let attached = controller.get_size().unwrap();
    assert_eq!((attached.width, attached.height), (320, 380));

    // Reopening at 125% or 100% still derives from the preserved 320x380 logical baseline.
    controller.destroy();
    controller.create(config).unwrap();
    let reopened_at_125 = controller.get_size().unwrap();
    assert_eq!((reopened_at_125.width, reopened_at_125.height), (400, 475));

    controller.set_scale(1.0).unwrap();
    let reopened_at_100 = controller.get_size().unwrap();
    assert_eq!((reopened_at_100.width, reopened_at_100.height), (320, 380));
}

#[test]
fn preserves_logical_baseline_when_attached_host_echoes_unscaled_frame() {
    // When default > min, echoing the existing 600x400 frame after a late scale update must
    // not overwrite the 600x400 logical baseline with 480x320.
    let controller = test_controller(
        GuiSize {
            width: 600,
            height: 400,
        },
        GuiSizeLimits {
            min: GuiSize {
                width: 300,
                height: 200,
            },
            max: GuiSize {
                width: 900,
                height: 600,
            },
        },
        GuiDpiPolicy::Windows,
        Arc::new(UnusedHostGui),
    );
    let config = default_gui_configuration();

    controller.create(config).unwrap();
    controller.runtime.lock().session.as_mut().unwrap().parent =
        Some(GuiParent::HostManaged(StoredParentWindow::Win32 {
            hwnd: 1,
        }));
    controller.set_scale(1.25).unwrap();
    controller
        .set_size(GuiSize {
            width: 600,
            height: 400,
        })
        .unwrap();

    controller.destroy();
    controller.create(config).unwrap();
    let reopened = controller.get_size().unwrap();
    assert_eq!((reopened.width, reopened.height), (750, 500));
}

#[test]
fn allows_attached_fixed_size_frame_to_grow_when_host_scales_parent() {
    let controller = test_controller(
        GuiSize {
            width: 320,
            height: 380,
        },
        GuiSizeLimits {
            min: GuiSize {
                width: 320,
                height: 380,
            },
            max: GuiSize {
                width: 320,
                height: 380,
            },
        },
        GuiDpiPolicy::Windows,
        Arc::new(UnusedHostGui),
    );
    let config = default_gui_configuration();

    controller.create(config).unwrap();
    controller.runtime.lock().session.as_mut().unwrap().parent =
        Some(GuiParent::HostManaged(StoredParentWindow::Win32 {
            hwnd: 1,
        }));
    controller.set_scale(1.25).unwrap();

    // If the host does resize its parent to 125% (400x475), the controller must accept it
    // instead of clamping back to 320x380.
    let adjusted = controller
        .adjust_size(GuiSize {
            width: 400,
            height: 475,
        })
        .unwrap();
    assert_eq!((adjusted.width, adjusted.height), (400, 475));
    controller.set_size(adjusted).unwrap();
    let grown = controller.get_size().unwrap();
    assert_eq!((grown.width, grown.height), (400, 475));
}
