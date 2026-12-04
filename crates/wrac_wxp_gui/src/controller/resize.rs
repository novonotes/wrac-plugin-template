use std::sync::Arc;

use parking_lot::Mutex;
use wrac_clap_adapter::interface::{GuiResizeHints, GuiSize, HostGui, PluginError, PluginResult};
use wxp::{WebViewDispatch, dpi::LogicalSize};

use crate::dpi::{DpiConverter, GuiDpiPolicy};

use super::GuiSizeLimits;
use super::scale::{GuiParent, WindowScale};

/// The opening suggestion also bootstraps the child. The host confirms its size
/// through onSize or by accepting a resize request.
enum HostFrame {
    Proposed(GuiSize),
    Confirmed(GuiSize),
}

impl HostFrame {
    fn size(&self) -> GuiSize {
        match *self {
            Self::Proposed(size) | Self::Confirmed(size) => size,
        }
    }
}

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
    /// The HWND may shrink after the host reports the lower scale.
    FollowSmallerParent,
}

pub(super) enum FrameDecision {
    /// Complete the check with the current geometry.
    Done,
    /// Check again after the host has had time to update its native frame.
    Recheck,
    /// Ask the host to apply the preferred frame for the active scale.
    Resize(GuiSize),
}

struct LayoutState {
    frame: HostFrame,
    // Count reentrant onSize confirmations even if they echo the existing frame.
    confirmation_revision: u64,
    // Consumed before entering the host. Only a new attachment or effective
    // scale change starts another negotiation after acceptance or rejection.
    frame_goal: Option<FrameGoal>,
    // Active host (or Cubase-corrected) DPI scale shared across CLAP callbacks and resize
    // commands.
    scale: f64,
    // Preferred editor size in 100% logical pixels. Storing the logical baseline instead of
    // rescaling rounded physical integers avoids rounding drift across DPI changes and keeps
    // reopen sizing accurate even when an attached host updates scale without sending set_size.
    preferred_logical_size: LogicalSize<f64>,
    // Scale last negotiated before parent attachment (or confirmed by a subsequent host
    // resize). While attached, a host may report a newer scale without enlarging its parent
    // frame; keeping the minimum clamp anchored to `negotiated_scale.min(scale)` prevents
    // `adjust_size` / `set_size` from expanding the child WebView past the host frame.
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
                frame: HostFrame::Proposed(size),
                confirmation_revision: 0,
                frame_goal: None,
                scale: 1.0,
                preferred_logical_size: LogicalSize::new(size.width as f64, size.height as f64),
                negotiated_scale: 1.0,
            }),
            limits,
            resize_policy,
            dpi_policy,
            host_gui,
        }
    }

    /// Returns the proposal before negotiation and the applied size afterwards.
    pub(super) fn host_size(&self) -> GuiSize {
        self.state.lock().frame.size()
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
            state.frame_goal = Some(match scale {
                WindowScale::Parent(_) => FrameGoal::PreserveLogicalSize,
                WindowScale::Host(new) if parent.dpi_window().is_some() && new < previous => {
                    FrameGoal::FollowSmallerParent
                }
                WindowScale::Host(_) => FrameGoal::PreventClipping,
            });
        }
        true
    }

    pub(super) fn frame_sync_pending(&self) -> bool {
        self.state.lock().frame_goal.is_some()
    }

    /// A completed negotiation is consumed before calling the host. A reentrant
    /// onSize or another deferred callback cannot issue the same resize again.
    pub(super) fn reconcile_frame(
        &self,
        native: Option<GuiSize>,
        can_recheck: bool,
    ) -> FrameDecision {
        let mut state = self.state.lock();
        let Some(goal) = state.frame_goal else {
            return FrameDecision::Done;
        };
        let preferred = self.preferred_size_at_active_scale(&state);
        let min = GuiSize {
            // A host can truncate its scaled frame. The floor avoids treating
            // this rounding difference as clipping.
            width: (self.limits.min.width as f64 * state.scale).floor() as u32,
            height: (self.limits.min.height as f64 * state.scale).floor() as u32,
        };
        let decision = frame_decision(goal, &state.frame, preferred, min, native, can_recheck);
        if !matches!(decision, FrameDecision::Recheck) {
            state.frame_goal = None;
        }
        decision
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
                return Ok(state.frame.size());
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
        let size = if self.dpi_policy.scales_layout_with_host_dpi() {
            self.preferred_size_at_active_scale(state)
        } else {
            state.frame.size()
        };
        state.frame = HostFrame::Proposed(size);
    }

    fn preferred_size_at_active_scale(&self, state: &LayoutState) -> GuiSize {
        let scale = state.scale;
        let dpi = DpiConverter::with_policy(scale, self.dpi_policy);
        let scaled = dpi.logical_size_to_gui(state.preferred_logical_size);
        let limits = GuiSizeLimits {
            min: self.scale_layout_size(self.limits.min, scale),
            max: self.scale_layout_size(self.limits.max, scale),
        };
        clamp_size_with_limits(scaled, limits)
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
            GuiSizeLimits {
                min: self.scale_layout_size(self.limits.min, scale),
                max: self.scale_layout_size(self.limits.max, scale),
            }
        } else {
            self.limits
        };
        let clamped = clamp_size_with_limits(host_size, limits);
        dpi.gui_size_to_logical(clamped)
    }

    pub(super) fn store_accepted_size(&self, size: GuiSize) {
        let mut state = self.state.lock();
        let previous = state.frame.size();
        let size_changed = previous.width != size.width || previous.height != size.height;
        if size_changed && self.dpi_policy.scales_layout_with_host_dpi() {
            let scale = state.scale;
            // During a DPI transition, a host that confirms the scaled preference can
            // round differently. Retain the logical baseline so monitor moves do not
            // accumulate rounding error or change the size at the original DPI.
            let confirms_scaled_preference = state.negotiated_scale != scale
                && sizes_within_rounding(size, self.preferred_size_at_active_scale(&state));
            if !confirms_scaled_preference {
                let dpi = DpiConverter::with_policy(scale, self.dpi_policy);
                state.preferred_logical_size = dpi.gui_size_to_logical(size);
            }
            // Once the host actually delivers a frame at least as large as the new scale's
            // minimum, promote `negotiated_scale` so subsequent resizes enforce the scaled
            // minimum as well.
            let min_at_scale = self.scale_layout_size(self.limits.min, scale);
            if size.width >= min_at_scale.width && size.height >= min_at_scale.height {
                state.negotiated_scale = scale;
            }
        }
        state.frame = HostFrame::Confirmed(size);
        state.confirmation_revision = state.confirmation_revision.wrapping_add(1);
    }

    pub(super) fn can_resize(&self) -> bool {
        self.resize_policy.can_resize()
    }

    pub(super) fn resize_hints(&self) -> GuiResizeHints {
        self.resize_policy.resize_hints()
    }
}

fn frame_decision(
    goal: FrameGoal,
    frame: &HostFrame,
    preferred: GuiSize,
    min: GuiSize,
    native: Option<GuiSize>,
    can_recheck: bool,
) -> FrameDecision {
    let child = frame.size();
    let parent = native.unwrap_or(child);
    let fits = |size: GuiSize| size.width >= min.width && size.height >= min.height;
    let child_at_preference = sizes_within_rounding(child, preferred);
    let parent_clips_child = parent.width.saturating_add(1) < child.width
        || parent.height.saturating_add(1) < child.height;
    match goal {
        FrameGoal::PreserveLogicalSize => {
            if !child_at_preference {
                return FrameDecision::Resize(preferred);
            }
            // Some hosts pass a container larger than the editor. Once the
            // child has the intended size, only a clipping parent needs action.
            if parent_clips_child {
                // onSize can finish before the host sizes its HWND.
                return if can_recheck && matches!(frame, HostFrame::Confirmed(_)) {
                    FrameDecision::Recheck
                } else {
                    FrameDecision::Resize(preferred)
                };
            }
        }
        FrameGoal::FollowSmallerParent | FrameGoal::PreventClipping => {
            if !fits(child) || !fits(parent) {
                return FrameDecision::Resize(preferred);
            }
            if matches!(goal, FrameGoal::FollowSmallerParent) {
                if parent_clips_child {
                    return FrameDecision::Resize(preferred);
                }
                if can_recheck && !child_at_preference {
                    return FrameDecision::Recheck;
                }
            }
        }
    }
    FrameDecision::Done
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
