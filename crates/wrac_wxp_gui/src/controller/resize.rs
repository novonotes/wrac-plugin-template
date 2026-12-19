use std::sync::Arc;

use parking_lot::Mutex;
use wrac_clap_adapter::interface::{GuiResizeHints, GuiSize, HostGui, PluginError, PluginResult};
use wxp::{WebViewDispatch, dpi::LogicalSize};

use crate::dpi::{DpiConverter, GuiDpiPolicy};

use super::GuiSizeLimits;
use super::scale::{GuiParent, WindowScale};

#[derive(Clone, Copy)]
enum FrameGoal {
    /// Keep a usable host frame after a late scale report. Ableton Live can send
    /// the report after attachment and onSize with Auto-Scale Plug-In Window off.
    /// Other hosts may already have scaled the frame before reporting. In that
    /// order the saved preference can include the host's resize at the old scale,
    /// so requesting it again could scale the editor twice. Accept a frame above
    /// the scaled minimum even if the editor opens smaller than its preference.
    PreventClipping,
    /// Keep the editor's logical preference when following the parent DPI.
    PreserveLogicalSize,
}

struct LayoutState {
    // The opening proposal bootstraps the child until the host supplies a frame.
    frame: GuiSize,
    // Count reentrant onSize confirmations even if they echo the existing frame.
    confirmation_revision: u64,
    // Consumed before entering the host. Only a new attachment or effective
    // scale change starts another negotiation after acceptance or rejection.
    frame_goal: Option<FrameGoal>,
    // Effective DPI scale shared across CLAP callbacks and resize commands.
    scale: f64,
    // Preferred editor size in 100% logical pixels. Storing the logical baseline instead of
    // rescaling rounded physical integers avoids rounding drift across DPI changes and keeps
    // reopen sizing accurate even when an attached host updates scale without sending set_size.
    preferred_logical_size: LogicalSize<f64>,
    // A changed onSize can arrive just before the host reports the DPI it used.
    // Keep the previous preference until the next effective scale change or new proposal.
    preference_before_resize: Option<LogicalSize<f64>>,
    // Scale last negotiated before parent attachment (or confirmed by a subsequent host
    // resize). While attached, a host may report a newer scale without enlarging its parent
    // frame. Allow tentative host sizes at either scale while the host is applying the
    // new frame.
    negotiated_scale: f64,
}

pub(super) struct HostGuiLayout {
    state: Mutex<LayoutState>,
    limits: GuiSizeLimits,
    resize_policy: GuiResizePolicy,
    dpi_policy: GuiDpiPolicy,
    // Both frontend resize commands and the controller's attached-scale resize go through
    // `request_host_resize`, so the host handle lives with the layout it negotiates.
    host_gui: Arc<dyn HostGui>,
}

#[derive(Clone)]
pub struct WxpGuiResizeHandle {
    pub(super) layout: Arc<HostGuiLayout>,
}

impl HostGuiLayout {
    pub(super) fn new(
        size: GuiSize,
        limits: GuiSizeLimits,
        resize_policy: GuiResizePolicy,
        host_gui: Arc<dyn HostGui>,
    ) -> Self {
        Self::with_dpi_policy(
            size,
            limits,
            resize_policy,
            GuiDpiPolicy::current(),
            host_gui,
        )
    }

    pub(super) fn with_dpi_policy(
        size: GuiSize,
        limits: GuiSizeLimits,
        resize_policy: GuiResizePolicy,
        dpi_policy: GuiDpiPolicy,
        host_gui: Arc<dyn HostGui>,
    ) -> Self {
        let size = clamp_size_with_limits(size, limits);
        Self {
            state: Mutex::new(LayoutState {
                frame: size,
                confirmation_revision: 0,
                frame_goal: None,
                scale: 1.0,
                preferred_logical_size: LogicalSize::new(size.width as f64, size.height as f64),
                negotiated_scale: 1.0,
                preference_before_resize: None,
            }),
            limits,
            resize_policy,
            dpi_policy,
            host_gui,
        }
    }

    /// Returns the proposal before negotiation and the applied size afterwards.
    pub(super) fn host_size(&self) -> GuiSize {
        self.state.lock().frame
    }

    pub(super) fn scale(&self) -> f64 {
        self.state.lock().scale
    }

    /// Before attachment, get_size should propose the preference at the reported scale.
    pub(super) fn set_scale_before_attach(&self, scale: f64) {
        let mut state = self.state.lock();
        state.scale = scale;
        self.prepare_size_proposal(&mut state);
    }

    /// Start frame negotiation at the effective scale for the new parent.
    /// The host may still be applying the opening size it got before attachment.
    pub(super) fn begin_attachment(&self, scale: WindowScale) {
        let mut state = self.state.lock();
        state.scale = scale.value();
        state.frame_goal = self
            .dpi_policy
            .scales_layout_with_host_dpi()
            .then_some(match scale {
                WindowScale::Parent(_) => FrameGoal::PreserveLogicalSize,
                WindowScale::Host(_) => FrameGoal::PreventClipping,
            });
    }

    /// Record the effective scale independently of the host frame. A same-scale
    /// report can change the source of truth while geometry work is still pending.
    pub(super) fn update_attached_scale(&self, scale: WindowScale, parent: GuiParent) -> bool {
        let mut state = self.state.lock();
        let previous = state.scale;
        state.scale = scale.value();
        if previous == state.scale {
            return false;
        }
        if self.dpi_policy.scales_layout_with_host_dpi() {
            let previous_preference = state.preference_before_resize.take();
            if parent.dpi_window().is_some()
                && matches!(scale, WindowScale::Host(_))
                && let Some(preference) = previous_preference
                && sizes_within_rounding(
                    state.frame,
                    self.preferred_size_at_scale(preference, state.scale),
                )
            {
                // The host applied this view at the new DPI before reporting it.
                // Keep the logical baseline for the next editor opening.
                state.preferred_logical_size = preference;
                state.negotiated_scale = state.scale;
            }
            state.frame_goal = Some(match scale {
                WindowScale::Parent(_) => FrameGoal::PreserveLogicalSize,
                WindowScale::Host(_) => FrameGoal::PreventClipping,
            });
        }
        true
    }

    pub(super) fn frame_sync_pending(&self) -> bool {
        self.state.lock().frame_goal.is_some()
    }

    /// Consume pending geometry work before entering the host, even if it refuses.
    pub(super) fn take_frame_resize(&self, live_work_area: Option<GuiSize>) -> Option<GuiSize> {
        let mut state = self.state.lock();
        let goal = state.frame_goal.take()?;
        let preferred = self.preferred_size_at_scale(state.preferred_logical_size, state.scale);
        let actual = state.frame;
        let needs_resize = match goal {
            FrameGoal::PreserveLogicalSize => !sizes_within_rounding(actual, preferred),
            FrameGoal::PreventClipping => {
                // Hosts may truncate a frame already sized for the new DPI.
                actual.width < (self.limits.min.width as f64 * state.scale).floor() as u32
                    || actual.height < (self.limits.min.height as f64 * state.scale).floor() as u32
            }
        };
        let Some(area) = live_work_area else {
            return needs_resize.then_some(preferred);
        };
        // Live's floating window needs space for both borders and the title bar
        // (about 16 x 40 logical pixels in total). Only cap automatic proposals,
        // never user resizes. An editor's minimum still wins on a tiny screen.
        let chrome = self.scale_layout_size(
            GuiSize {
                width: 16,
                height: 40,
            },
            state.scale,
        );
        let min = self.scaled_limits(state.scale).min;
        let target = if needs_resize { preferred } else { actual };
        let fitted = GuiSize {
            width: target
                .width
                .min(area.width.saturating_sub(chrome.width).max(min.width)),
            height: target
                .height
                .min(area.height.saturating_sub(chrome.height).max(min.height)),
        };
        (actual.width != fitted.width || actual.height != fitted.height).then_some(fitted)
    }

    /// Asks the host for `size` and returns the host size that is in effect afterwards.
    ///
    /// Logic's AUv2 wrapper applies the NSView frame inside `request_resize()`, calls
    /// `set_size()` re-entrantly, and then returns false to CLAP. That re-entrant `set_size()`
    /// is the ground truth; optimistically resizing the WebView here would race geometry with
    /// the host and cause visual jitter during grip dragging. Some hosts accept the request but
    /// never call `set_size()`; then `apply` mirrors `size` to the WebView and it is recorded
    /// as accepted. A genuine rejection keeps the last host-confirmed size.
    ///
    /// `[main-thread]`: enters the host GUI extension, so call it only from GUI commands or
    /// run-loop tasks, never from inside a CLAP GUI callback.
    pub(super) fn request_host_resize(
        &self,
        size: GuiSize,
        apply: impl FnOnce(GuiSize) -> PluginResult<()>,
    ) -> PluginResult<GuiSize> {
        let previous_revision = self.state.lock().confirmation_revision;
        let resize_result = self.host_gui.request_resize(size);
        {
            let state = self.state.lock();
            if state.confirmation_revision != previous_revision {
                return Ok(state.frame);
            }
        }
        resize_result?;
        apply(size)?;
        self.store_accepted_size(size);
        Ok(size)
    }

    /// Reopening starts a fresh negotiation at the last effective scale.
    pub(super) fn prepare_for_new_session(&self) {
        self.prepare_size_proposal(&mut self.state.lock());
    }

    pub(super) fn clamp_host_size(&self, size: GuiSize) -> GuiSize {
        let state = self.state.lock();
        self.clamp_host_size_at_scale(size, state.scale, state.negotiated_scale)
    }

    /// adjust_size can arrive before the poll observes the parent DPI. Apply the
    /// prospective bounds without changing the active scale from a size query.
    pub(super) fn clamp_host_size_at_parent_dpi(&self, size: GuiSize, scale: f64) -> GuiSize {
        let state = self.state.lock();
        self.clamp_host_size_at_scale(size, scale, state.negotiated_scale)
    }

    fn clamp_host_size_at_scale(
        &self,
        size: GuiSize,
        scale: f64,
        negotiated_scale: f64,
    ) -> GuiSize {
        if !self.dpi_policy.scales_layout_with_host_dpi() {
            return clamp_size_with_limits(size, self.limits);
        }
        // Accept bounds at either scale while the host is applying its new frame.
        let limits = GuiSizeLimits {
            min: self.scale_layout_size(self.limits.min, negotiated_scale.min(scale)),
            max: self.scale_layout_size(self.limits.max, negotiated_scale.max(scale)),
        };
        clamp_size_with_limits(size, limits)
    }

    fn prepare_size_proposal(&self, state: &mut LayoutState) {
        state.negotiated_scale = state.scale;
        state.frame_goal = None;
        state.preference_before_resize = None;
        let size = if self.dpi_policy.scales_layout_with_host_dpi() {
            self.preferred_size_at_scale(state.preferred_logical_size, state.scale)
        } else {
            state.frame
        };
        state.frame = size;
    }

    fn preferred_size_at_scale(&self, logical_size: LogicalSize<f64>, scale: f64) -> GuiSize {
        let dpi = DpiConverter::with_policy(scale, self.dpi_policy);
        let scaled = dpi.logical_size_to_gui(logical_size);
        clamp_size_with_limits(scaled, self.scaled_limits(scale))
    }

    fn scaled_limits(&self, scale: f64) -> GuiSizeLimits {
        GuiSizeLimits {
            min: self.scale_layout_size(self.limits.min, scale),
            max: self.scale_layout_size(self.limits.max, scale),
        }
    }

    fn scale_layout_size(&self, size: GuiSize, scale: f64) -> GuiSize {
        let dpi = DpiConverter::with_policy(scale, self.dpi_policy);
        dpi.logical_size_to_gui(LogicalSize::new(size.width as f64, size.height as f64))
    }

    pub(super) fn clamp_logical_size(&self, size: LogicalSize<f64>) -> LogicalSize<f64> {
        let scale = self.scale();
        let dpi = DpiConverter::with_policy(scale, self.dpi_policy);
        // Resize commands receive frontend logical pixels. Convert through the host
        // boundary unit before clamping so limits remain comparable to host callbacks.
        let host_size = dpi.logical_size_to_gui(size);
        let limits = if self.dpi_policy.scales_layout_with_host_dpi() {
            self.scaled_limits(scale)
        } else {
            self.limits
        };
        let clamped = clamp_size_with_limits(host_size, limits);
        dpi.gui_size_to_logical(clamped)
    }

    pub(super) fn store_accepted_size(&self, size: GuiSize) {
        let mut state = self.state.lock();
        let previous = state.frame;
        let size_changed = previous.width != size.width || previous.height != size.height;
        if size_changed && self.dpi_policy.scales_layout_with_host_dpi() {
            let scale = state.scale;
            let limits = self.scaled_limits(scale);
            let fits = (limits.min.width..=limits.max.width).contains(&size.width)
                && (limits.min.height..=limits.max.height).contains(&size.height);
            // During a DPI transition, a host that confirms the scaled preference can
            // round differently. Retain the logical baseline so monitor moves do not
            // accumulate rounding error or change the size at the original DPI.
            let confirms_scaled_preference = state.negotiated_scale != scale
                && sizes_within_rounding(
                    size,
                    self.preferred_size_at_scale(state.preferred_logical_size, scale),
                );
            // onSize can deliver an unconstrained frame. Mirror it to the child, but
            // keep a supported logical preference for reopening and future DPI changes.
            state.preference_before_resize = Some(state.preferred_logical_size);
            if fits && !confirms_scaled_preference {
                let dpi = DpiConverter::with_policy(scale, self.dpi_policy);
                state.preferred_logical_size = dpi.gui_size_to_logical(size);
            }
            // A frame within the new scale's limits completes negotiation so subsequent
            // resize constraints use that scale.
            if fits {
                state.negotiated_scale = scale;
            }
        }
        state.frame = size;
        state.confirmation_revision = state.confirmation_revision.wrapping_add(1);
    }

    pub(super) fn can_resize(&self) -> bool {
        self.resize_policy.can_resize()
    }

    pub(super) fn resize_hints(&self) -> GuiResizeHints {
        self.resize_policy.resize_hints()
    }
}

fn sizes_within_rounding(a: GuiSize, b: GuiSize) -> bool {
    a.width.abs_diff(b.width) <= 1 && a.height.abs_diff(b.height) <= 1
}

impl WxpGuiResizeHandle {
    /// Creates a resize handle from the preferred editor size and resize limits.
    ///
    /// On Windows, sizes are interpreted as 100% logical pixels and scaled into host pixels.
    /// On macOS, sizes are Cocoa logical points. On Linux, sizes remain in host units.
    ///
    /// `host_gui` is the plugin instance's host GUI extension. Resize requests from frontend
    /// commands and from attached scale changes are sent through it.
    pub fn new(initial_size: GuiSize, limits: GuiSizeLimits, host_gui: Arc<dyn HostGui>) -> Self {
        Self {
            layout: Arc::new(HostGuiLayout::new(
                initial_size,
                limits,
                GuiResizePolicy::RESIZABLE,
                host_gui,
            )),
        }
    }

    #[cfg(test)]
    pub(super) fn with_dpi_policy(
        initial_size: GuiSize,
        limits: GuiSizeLimits,
        dpi_policy: GuiDpiPolicy,
        host_gui: Arc<dyn HostGui>,
    ) -> Self {
        Self {
            layout: Arc::new(HostGuiLayout::with_dpi_policy(
                initial_size,
                limits,
                GuiResizePolicy::RESIZABLE,
                dpi_policy,
                host_gui,
            )),
        }
    }

    /// Requests a host-approved resize from the GUI event path and mirrors accepted bounds to wxp.
    ///
    /// `WxpGuiResizeHandle` is `Send + Sync` so command registration can share it, but this method
    /// enters the host GUI resize extension and must only be called from GUI commands/events.
    pub fn request_resize(
        &self,
        requested: LogicalSize<f64>,
        web_view: &WebViewDispatch,
    ) -> PluginResult<LogicalSize<f64>> {
        let scale = self.layout.scale();
        let logical_size = self.layout.clamp_logical_size(requested);
        let dpi = DpiConverter::with_policy(scale, self.layout.dpi_policy);
        let gui_size = dpi.logical_size_to_gui(logical_size);

        // Pass `WebViewDispatch` rather than the native owner so the command handler can
        // resize without extending the lifetime of a closing editor.
        let accepted = self.layout.request_host_resize(gui_size, |_| {
            web_view
                .post_set_bounds(dpi.create_webview_bounds(logical_size))
                .map_err(|_| PluginError::Message("failed to resize webview".into()))
        })?;
        Ok(dpi.gui_size_to_logical(accepted))
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct GuiResizePolicy {
    can_resize: bool,
}

impl GuiResizePolicy {
    pub(super) const RESIZABLE: Self = Self { can_resize: true };

    fn can_resize(self) -> bool {
        self.can_resize
    }

    fn resize_hints(self) -> GuiResizeHints {
        GuiResizeHints {
            can_resize_horizontally: self.can_resize,
            can_resize_vertically: self.can_resize,
            preserve_aspect_ratio: false,
            aspect_ratio_width: 0,
            aspect_ratio_height: 0,
        }
    }
}

fn clamp_size_with_limits(size: GuiSize, limits: GuiSizeLimits) -> GuiSize {
    GuiSize {
        width: size.width.clamp(limits.min.width, limits.max.width),
        height: size.height.clamp(limits.min.height, limits.max.height),
    }
}
