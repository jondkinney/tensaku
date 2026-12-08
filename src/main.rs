//! Tensaku — a modern screenshot annotation tool, forked from Satty.

use configuration::{APP_CONFIG, Configuration};
use std::io::{Read, Write};
use std::process::{Command, Stdio, exit};
use std::sync::LazyLock;
use std::{fs, ptr};
use std::{io, time::Duration};

use relm4::gtk::gdk_pixbuf::{Pixbuf, PixbufLoader};
use relm4::gtk::gio::{Application, ApplicationFlags};
use relm4::gtk::prelude::*;

use relm4::gtk::gdk::Rectangle;

use relm4::{
    Component, ComponentController, ComponentParts, ComponentSender, Controller, RelmApp,
    gtk::{self, CssProvider, Window, gdk::DisplayManager, gdk::FullscreenMode, gdk::Toplevel},
};

use anyhow::{Context, Result, anyhow};
use tensaku_cli::command_line::{Fullscreen, Resize, ScrollCaptureTest};

use sketch_board::{ContentSizeChangeSource, SketchBoardOutput};
use ui::toolbars::{
    RobustTooltipExt, StyleToolbar, StyleToolbarInput, ToolbarEvent, ToolsToolbar,
    ToolsToolbarInput,
};
use ui::welcome::{WelcomeDialog, WelcomeDialogInit, WelcomeDialogInput, WelcomeDialogOutput};
use ui::zoom_indicator::{ZoomIndicator, ZoomIndicatorInput, ZoomIndicatorOutput};
use xdg::BaseDirectories;

mod capture;
mod chord_capture;
mod configuration;
mod desktop_install;
mod display;
mod doctor;
mod femtovg_area;
mod glyph_font;
mod hypr;
mod hypr_bind;
mod icons;
mod image_export;
mod ime;
mod math;
mod notification;
mod omarchy_wrapper;
mod panic_log;
mod pin;
mod region_capture;
mod scroll_capture;
mod sketch_board;
mod state;
mod style;
mod text_bands;
mod tools;
mod ui;
mod windows;

use crate::sketch_board::{SketchBoard, SketchBoardInput};
use crate::tools::Tools;

pub static START_TIME: LazyLock<chrono::DateTime<chrono::Local>> =
    LazyLock::new(chrono::Local::now);

macro_rules! generate_profile_output {
    ($e: expr) => {
        if (APP_CONFIG.read().profile_startup()) {
            eprintln!(
                "{:5} ms time elapsed: {}",
                (chrono::Local::now() - *START_TIME).num_milliseconds(),
                $e
            );
        }
    };
}

struct AppInit {
    image: Pixbuf,
    initial_toast: Option<String>,
}

struct App {
    /// The editor window itself, held so pinning can step it aside and
    /// the pin's Edit button can bring it back.
    main_window: gtk::Window,
    image_dimensions: (i32, i32),
    sketch_board: Controller<SketchBoard>,
    tools_toolbar: Controller<ToolsToolbar>,
    style_toolbar: Controller<StyleToolbar>,
    zoom_indicator: Controller<ZoomIndicator>,
    outer_box: gtk::Box,
    overlay: gtk::Overlay,
    bottom_row: gtk::CenterBox,
    /// Set when neither config.toml nor the CLI supplied an explicit
    /// `annotation_size_factor` and the welcome dialog still needs to run.
    /// Consumed by the `Realized` handler so the dialog appears once the
    /// main window is on-screen
    /// (and clears so it doesn't relaunch on subsequent realizes).
    welcome_pending: bool,
    /// Detected display scale to pre-fill the welcome dialog with.
    /// Falls back to 1.0 if no signal is available.
    detected_scale: f32,
    /// Whether `detected_scale` came from an actual probe (currently
    /// just Hyprland via `hyprctl`) or just the fallback. Controls the
    /// wording of the dialog's hint text.
    scale_detected: bool,
    /// Holds the welcome dialog controller alive while it's showing.
    /// Cleared on Saved so the window's widgets can be dropped.
    welcome_controller: Option<Controller<WelcomeDialog>>,
    /// Shared handle to the Preferences dialog's annotation-size SpinButton
    /// (plus its `value-changed` signal id, used to block re-emission when
    /// App pushes a value in). `None` while Preferences isn't open. The
    /// dialog populates this on open and clears it on close so App's
    /// cross-update from the welcome modal can safely no-op when the
    /// other surface isn't visible.
    prefs_factor_spin:
        std::rc::Rc<std::cell::RefCell<Option<(gtk::SpinButton, gtk::glib::SignalHandlerId)>>>,
    /// "Snap to edges" checkbox for the crop tool, mounted in the
    /// bottom-left cluster alongside the zoom indicator. Visible only
    /// when the crop tool is active — follows the convention of aplacement.
    snap_to_edges_check: gtk::CheckButton,
    /// Hint label that appears next to the snap checkbox while crop
    /// is active. Keeps the affordance discoverable.
    snap_to_edges_hint: gtk::Label,
    /// Horizontal cluster used as `bottom_row.start_widget`: zoom
    /// indicator + snap checkbox + "Hold Alt…" hint. Stored so the
    /// relm4 view! macro can reference it without re-creating widgets
    /// on every update.
    start_cluster: gtk::Box,
    /// "Revert to Original" button mounted in `bottom_row.end_widget`.
    /// Outside the StyleToolbar so its visibility toggling doesn't
    /// shift the centered toolbar's width.
    revert_button: gtk::Button,
    /// Output dimensions label (`WIDTHxHEIGHT`) shown in the
    /// bottom-right corner — opposite the zoom indicator. Lives
    /// outside the StyleToolbar so it stays visible during Crop
    /// mode (the StyleToolbar hides while cropping).
    output_dimensions_label: gtk::Label,
    /// Container Box for `bottom_row.end_widget`. Wraps the output
    /// dimensions label + the Revert button so both can occupy the
    /// CenterBox's single end slot.
    end_cluster: gtk::Box,
    /// Active drawing tool. App tracks it locally so revert-button
    /// visibility can combine "we have a crop" with "we're in crop
    /// mode" — Revert only appears on the dedicated crop bottom bar.
    current_tool: Tools,
    /// Whether a crop region currently exists (committed or in-edit).
    /// Combined with `current_tool == Crop` to gate the Revert button.
    has_crop: bool,
    /// Horizontal scrollbar overlaid on the bottom of the canvas.
    /// Hidden until the image is zoomed in past the canvas's width;
    /// otherwise there's nothing to scroll.
    scrollbar_h: gtk::Scrollbar,
    /// Vertical scrollbar overlaid on the right side of the canvas.
    scrollbar_v: gtk::Scrollbar,
    /// Set true while `sync_scrollbars` is programmatically updating
    /// the scrollbar adjustments. Read by the `value_changed`
    /// callbacks so they ignore those changes — otherwise the
    /// "renderer pans → sync scrollbar → callback → ask renderer to
    /// pan → renderer pans …" feedback would loop indefinitely.
    /// `Rc<Cell<bool>>` because the callbacks are independent
    /// closures captured separately from the App model.
    applying_scrollbar: std::rc::Rc<std::cell::Cell<bool>>,
    /// Center-of-canvas toast surfaced when the user double-taps a
    /// tool shortcut and the cycle promotes a new variant (e.g.
    /// "Arrow: Curved"). The label sits inside a Revealer so it
    /// fades in/out; the SourceId tracks the live hide-timer so
    /// rapid-fire cycles restart the countdown instead of stacking
    /// callbacks.
    cycle_toast_label: gtk::Label,
    cycle_toast_revealer: gtk::Revealer,
    cycle_toast_timer: std::rc::Rc<std::cell::RefCell<Option<gtk::glib::SourceId>>>,
    /// Mirror of the top toolbar's responsive layout. Lives on
    /// App so the resize handler can apply hysteresis around each
    /// breakpoint without round-tripping through the toolbar
    /// Controller every frame width moves.
    tools_toolbar_layout: ui::toolbars::TopBarLayout,
    /// Cached natural width (CSS px) of the top toolbar in its
    /// single-row layout — the width it wants to lay `[left | tools |
    /// right]` out on one line. Refreshed every frame the bar is on a
    /// single row; `None` until the first such measurement. This width
    /// is the wrap breakpoint: once the window is narrower, left and
    /// right drop to a row below (and the tool FlowBox itself wraps).
    ///
    /// Kept PER MODE: the crop-mode top bar (tiny indicator vs the wide
    /// Cancel/Crop cluster) wants a very different width than the normal
    /// tool bar, so a single shared cache made one view inherit the
    /// other's breakpoint — e.g. visiting Crop then returning left the
    /// main bar stacked at a width where it actually fits on one row.
    toolbar_single_row_min_width: Option<i32>,
    /// Crop-mode counterpart of `toolbar_single_row_min_width`.
    toolbar_single_row_min_width_crop: Option<i32>,
}

#[derive(Debug)]
enum AppInput {
    Realized,
    SetToolbarsDisplay(bool),
    ToggleToolbarsDisplay,
    /// Window width changed (interactive resize). The handler
    /// applies a small hysteresis around the top toolbar's
    /// three-section natural minimum and only emits
    /// `ToolsToolbarInput::SetNarrowMode` when the mode actually
    /// flips, so notify-storms during a drag-resize don't spam
    /// the toolbar with re-parent work.
    WindowWidthChanged(i32),
    ToolSwitchShortcut(Tools),
    ColorSwitchShortcut(u64),
    ScaleFactorChanged,
    FullscreenChanged(bool),
    DimensionsUpdate(Option<(i32, i32)>),
    /// Sketch board changed the active tool's size — forward to the
    /// style toolbar so its slider mirrors the new value.
    ToolSizeChanged(crate::style::Size),
    /// The canvas's intrinsic content size changed (crop commit /
    /// re-enter crop edit / revert). Re-fit the window around the
    /// new content with the same padding-and-90 %-cap logic the
    /// startup path uses.
    ContentSizeChanged {
        width: f32,
        height: f32,
        source: ContentSizeChangeSource,
    },
    /// Background-image dimensions changed (startup, rotate, resize).
    /// Forwarded to ToolsToolbar so the "Image size: W × H px"
    /// MenuButton label and resize-popover entries stay in sync.
    ImageDimensionsChanged {
        width: i32,
        height: i32,
    },
    /// Fill-Shape toggled from outside the StyleToolbar (`F`
    /// keyboard shortcut). Forwarded so the toolbar's button
    /// state updates in lockstep with sketch_board's `style.fill`.
    FillShapesChanged {
        current: bool,
        rect: bool,
        ellipse: bool,
    },
    /// Crop rect dimensions during a drag / typed set — pushed
    /// only to the top toolbar's W/H entries (the bottom-right
    /// output-dims readout doesn't watch this; it tracks the
    /// committed output, not the in-edit rect).
    CropEditDimensions {
        width: i32,
        height: i32,
    },
    /// Canvas Tab navigation. `FocusTopBarStart` focuses the first control
    /// of the top toolbar (Tab from the canvas); `FocusBottomBarEnd` the
    /// last control of the bottom bar (Shift+Tab). The bars' own seam
    /// controllers carry the cycle the rest of the way. `FocusZoomIndicator`
    /// is the legacy crop hand-off into the bottom bar's zoom control.
    FocusTopBarStart,
    FocusBottomBarEnd,
    FocusZoomIndicator,
    /// Open the Preferences dialog (gear button or Ctrl+,).
    OpenPreferences,
    /// Re-launch the welcome dialog. Triggered by the "?" button
    /// next to the annotation size factor in Preferences so the
    /// user can revisit the onboarding explanation after the
    /// first-run.
    OpenWelcomeDialog,
    /// First-run welcome dialog Save handler. Persists the chosen
    /// `annotation_size_factor` through the active config file and
    /// notifies the style toolbar so its display matches.
    WelcomeDialogSaved(f32),
    /// Centralized annotation-factor change. Either the Preferences
    /// spin or the welcome dialog's spin emits this on every value
    /// change; App persists it through the active config file and pushes the
    /// value into whichever surface didn't originate the change so both stay
    /// in sync.
    AnnotationFactorChanged(f32),
    /// Live preview from the welcome guide. This updates the canvas and an
    /// open Preferences spin, but deliberately does not persist: the guide's
    /// "Save and continue" action is the commit point.
    AnnotationFactorPreviewChanged(f32),
    /// "Snap to edges" checkbox toggled. Forwards as a toolbar event
    /// so sketch_board can route it into `CropTool::set_snap_to_edges`
    /// and persist via `state::save_snap_to_edges`.
    SnapToEdgesToggled(bool),
    /// "Revert to Original" clicked. Lives outside the StyleToolbar
    /// now (in `bottom_row.end_widget`) so its appearance/disappearance
    /// doesn't shift the centered StyleToolbar's width.
    RevertCropClicked,
    /// Renderer reports a new effective scale; forwarded to the
    /// zoom-indicator widget so its label stays in sync with scroll-zoom.
    ZoomChanged(f32),
    /// Crop presence (edit OR committed) — drives the bottom toolbar's
    /// "Revert to Original" button visibility.
    CropPresenceChanged(bool),
    /// Renderer pan state changed (wheel scroll or programmatic
    /// reset). Updates the overlaid scrollbars' visibility + values.
    PanChanged(sketch_board::PanInfo),
    /// User dragged one of the scrollbars. The boolean is true for
    /// the horizontal axis, false for vertical. The f32 is the new
    /// adjustment value (canvas pixels of scroll offset).
    ScrollbarChanged(bool, f32),
    /// Selected drawable's style — forwarded from sketch_board so
    /// the StyleToolbar (size slider, etc.) can sync to whatever
    /// shape the user just selected. `None` means cleared / multi.
    SelectionStyleChanged(Option<style::Style>),
    /// Per-property "do all the multi-selected drawables share this
    /// value?" report from sketch_board, forwarded to the toolbar so
    /// its sliders can either reflect a shared value (Some) or
    /// disable themselves (None) when the selection is mixed. The
    /// smoothness slider additionally hides entirely when the
    /// selection contains a non-brush drawable
    /// (`SmoothLevelMulti::NotApplicable`).
    SelectionMultiAgreement {
        size: Option<style::Size>,
        smooth: sketch_board::SmoothLevelMulti,
    },
    /// Tool-specific style was cycled in sketch_board via the
    /// double-tap keyboard shortcut. The StyleToolbar's menu /
    /// dropdown for that tool follows so the on-screen affordance
    /// agrees with the variant now in use.
    ArrowStyleCycled(crate::tools::ArrowStyle),
    BlurStyleCycled(crate::tools::BlurStyle),
    TextBackgroundCycled(crate::tools::TextBackground),
    HighlighterStyleCycled(crate::tools::HighlighterStyle),
    /// Show a transient toast announcing the just-cycled variant.
    /// Drives `cycle_toast_revealer` and (re)schedules the hide
    /// timer. Independent of the structured `*Cycled` events so
    /// other UI surfaces don't have to know about presentation.
    ShowCycleToast(String),
    /// Longer-lived warning for a scroll-capture seam the user explicitly
    /// chose to keep even though its alignment was not uniquely verifiable.
    ShowWarningToast(String),
    /// Selected text drawable's background style — forwarded into
    /// the StyleToolbar so its dropdown re-seeds. Distinct from
    /// `TextBackgroundCycled` (which fires a toast + reapplies)
    /// because this is a UI-sync-only event.
    SelectionTextBackgroundChanged(crate::tools::TextBackground),
    SelectionArrowStyleChanged(crate::tools::ArrowStyle),
    SelectionBlurStyleChanged(crate::tools::BlurStyle),
    /// Selection-sync for Brush: the just-selected drawable's smoothing
    /// level. App forwards into `StyleToolbarInput::SetBrushPostSmooth`
    /// (the silent slider-snap path) so the slider mirrors the selected
    /// annotation without re-applying anything.
    SelectionBrushPostSmoothChanged(usize),
    /// Slider snapback events fired by sketch_board's ToolSelected
    /// handler when re-entering Spotlight or Highlighter — discard
    /// the previous session's in-flight slider value and read the
    /// saved default off `state.toml`.
    SpotlightDarknessReset(f32),
    SpotlightMagnificationReset(f32),
    /// The shot has been pinned: step the editor window aside, since
    /// the pin is now the thing on screen.
    PinOpened,
    /// The pin's Edit button: bring the editor back, annotations and
    /// all — it never left, it was only hidden.
    PinEditRequested,
    HighlighterOpacityReset(f32),
    BrushPostSmoothReset(usize),
}

#[derive(Debug)]
enum AppCommandOutput {
    ResetResizable,
}

/// Hysteresis margin (CSS px) added on top of the top bar's measured
/// single-row width before a wrapped bar springs back to one row.
/// The wrap-*down* point is the measured width itself (icons just
/// touching); this gap only delays the wrap-*up* so a drag-resize
/// hovering at the boundary doesn't flicker between layouts. Kept small
/// so the bar pops back to one line almost as soon as it fits — the
/// measurement is deterministic, so only a thin anti-jitter buffer is
/// needed.
const TOP_BAR_WRAP_HYSTERESIS: i32 = 16;

/// Slack (CSS px) added to the measured single-row width when
/// flooring the *initial* window size, so compositor rounding around
/// the launch configure can't open the window a hair too narrow and
/// wrap the bar on the first frame.
const TOP_BAR_LAUNCH_SLACK: i32 = 16;

/// Fallback for the top bar's single-row width, used only when the
/// live measurement (`measure_toolbar_single_row`) can't be taken.
/// Generously above the measured value (~870 px on a standard theme)
/// so even a fallback launch still opens on a single row.
const TOP_BAR_SINGLE_ROW_FALLBACK_WIDTH: i32 = 900;

fn should_resize_editor_window(
    source: ContentSizeChangeSource,
    resize_window_to_content_on_crop: bool,
) -> bool {
    source != ContentSizeChangeSource::Crop || resize_window_to_content_on_crop
}

impl App {
    fn show_toast(&mut self, text: &str, duration_ms: u64) {
        self.cycle_toast_label.set_text(text);
        self.cycle_toast_revealer.set_reveal_child(true);
        if let Some(id) = self.cycle_toast_timer.borrow_mut().take() {
            id.remove();
        }
        let revealer = self.cycle_toast_revealer.clone();
        let timer_slot = self.cycle_toast_timer.clone();
        let id = gtk::glib::timeout_add_local_once(
            std::time::Duration::from_millis(duration_ms),
            move || {
                revealer.set_reveal_child(false);
                *timer_slot.borrow_mut() = None;
            },
        );
        *self.cycle_toast_timer.borrow_mut() = Some(id);
    }

    /// Inline "Hold Alt to disable snapping." hint visibility. It
    /// only ever shows in Crop mode AND when the top bar still
    /// fits in its 3-section Normal layout — once the window
    /// narrows enough to wrap the top bar, the hint collapses
    /// (the tooltip on the snap checkbox carries the wording from
    /// there).
    fn update_snap_hint_visibility(&self) {
        use ui::toolbars::TopBarLayout;
        let visible = self.current_tool == Tools::Crop
            && matches!(self.tools_toolbar_layout, TopBarLayout::Normal);
        self.snap_to_edges_hint.set_visible(visible);
    }

    /// Launch the first-run welcome dialog. Shared between the
    /// initial `welcome_pending` path and the "?" help button next
    /// to the annotation size factor row in Preferences — Save
    /// always re-persists the chosen factor (idempotent for an
    /// unchanged value), so reuse is safe.
    fn show_welcome_dialog(&mut self, root: &Window, sender: ComponentSender<Self>) {
        let builder = WelcomeDialog::builder();
        // Relm4's transient_for() defers parenting to the main loop, but
        // WelcomeDialog presents during init. Parent it before it is mapped
        // so the compositor can stack the modal above the editor immediately.
        builder.widget().set_transient_for(Some(root));
        builder.widget().set_destroy_with_parent(true);
        let connector = builder.launch(WelcomeDialogInit {
            detected_scale: self.detected_scale,
            detected: self.scale_detected,
        });
        let controller = connector.forward(sender.input_sender(), |out| match out {
            WelcomeDialogOutput::Saved(value) => AppInput::WelcomeDialogSaved(value),
            WelcomeDialogOutput::ValueChanged(value) => {
                // Preview and mirror while the guide is open, but don't make
                // first-run onboarding count as completed until Save.
                AppInput::AnnotationFactorPreviewChanged(value)
            }
        });
        // Re-opening the guide after a factor has been configured should
        // start from that effective value. On a genuine first run, leave the
        // dialog's detected-scale prefill alone; replacing it with the 1.0
        // built-in default would defeat the display probe that prompted the
        // guide in the first place.
        let configured_factor = {
            let config = APP_CONFIG.read();
            config
                .annotation_size_factor_is_explicit()
                .then(|| config.annotation_size_factor())
        };
        if let Some(value) = configured_factor {
            let _ = controller
                .sender()
                .send(WelcomeDialogInput::SetValue(value));
        }
        self.welcome_controller = Some(controller);
    }

    /// Revert is shown only on the dedicated crop bottom bar — i.e.
    /// when there's a crop AND the crop tool is active. Switching to
    /// any other tool hides it (the crop persists; the user reverts
    /// by switching back to Crop). Without this, Revert would clutter
    /// the regular drawing-mode toolbar after the first commit.
    fn update_revert_visibility(&self) {
        self.revert_button
            .set_visible(self.has_crop && self.current_tool == Tools::Crop);
    }

    /// Sync the canvas scrollbars to the renderer's current pan state.
    /// Visible only on axes where the scaled image exceeds the
    /// canvas (`upper > page_size`); otherwise there's nothing to
    /// scroll, so showing the bar would be pure noise.
    ///
    /// We flip `applying_scrollbar` while writing the adjustments so
    /// the `value_changed` callbacks ignore the programmatic updates
    /// — without this, the "renderer pans → scrollbar value updates
    /// → callback asks renderer to pan to that value → renderer
    /// pans" cycle would loop indefinitely.
    fn sync_scrollbars(&self, info: sketch_board::PanInfo) {
        self.applying_scrollbar.set(true);
        let configure = |bar: &gtk::Scrollbar, drag: f32, image_scaled: f32, canvas: f32| {
            let needs = image_scaled > canvas + 0.5;
            bar.set_visible(needs);
            if !needs {
                return;
            }
            let adj = bar.adjustment();
            let excess = (image_scaled - canvas).max(0.0);
            // Scrollbar value = how far we've scrolled from the
            // top/left of the content. drag is the centered-pan
            // offset (positive moves image right/down within the
            // canvas), so value = excess/2 − drag.
            let value = (excess / 2.0 - drag).clamp(0.0, excess);
            adj.set_lower(0.0);
            adj.set_upper(image_scaled as f64);
            adj.set_page_size(canvas as f64);
            adj.set_step_increment((canvas as f64 * 0.1).max(1.0));
            adj.set_page_increment(canvas as f64);
            adj.set_value(value as f64);
        };
        configure(
            &self.scrollbar_h,
            info.drag_x,
            info.image_w_scaled,
            info.canvas_w,
        );
        configure(
            &self.scrollbar_v,
            info.drag_y,
            info.image_h_scaled,
            info.canvas_h,
        );
        self.applying_scrollbar.set(false);
    }

    /// Logical geometry of the monitor the window should be sized
    /// against. The direct GTK probe only works once the compositor
    /// has told GTK which output the surface entered — which on
    /// Wayland is routinely AFTER the initial-show sizing code runs,
    /// so a `None` here used to silently skip the 90%-of-screen cap
    /// and let a tall capture stretch the window past the desktop.
    /// Fall back to the focused Hyprland monitor, then to any monitor
    /// GTK knows, so a cap is effectively always available.
    fn get_monitor_size(root: &Window) -> Option<Rectangle> {
        root.surface()
            .and_then(|surface| {
                DisplayManager::get()
                    .default_display()
                    .and_then(|display| display.monitor_at_surface(&surface))
                    .map(|monitor| monitor.geometry())
            })
            .or_else(|| {
                display::hyprland_focused_logical_size().map(|(w, h)| Rectangle::new(0, 0, w, h))
            })
            .or_else(|| {
                let display = WidgetExt::display(root);
                display
                    .monitors()
                    .item(0)
                    .and_then(|obj| obj.downcast::<gtk::gdk::Monitor>().ok())
                    .map(|monitor| monitor.geometry())
            })
    }

    /// Integer scale factor reported by GTK — the larger of the
    /// window's and its monitor's `scale_factor()`. The monitor probe
    /// handles Wayland fractional-scaling outputs where the root
    /// surface can report `1`. Used only as the fallback when
    /// `capture_scale` can't determine the real fractional scale
    /// (non-Hyprland).
    fn gtk_integer_scale(root: &Window) -> i32 {
        let root_scale = root.scale_factor().max(1);
        let monitor_scale = root
            .surface()
            .and_then(|s| {
                DisplayManager::get()
                    .default_display()
                    .and_then(|d| d.monitor_at_surface(&s))
            })
            .map(|m| m.scale_factor())
            .unwrap_or(1)
            .max(1);
        root_scale.max(monitor_scale)
    }

    /// Fractional scale the screenshot was captured at — divides
    /// capture-native pixels into logical ("1×") pixels so a
    /// 1498 × 218 image taken on a 2× HiDPI screen reads as 749 × 109.
    /// Prefers the real fractional scale (an `input_scale` override,
    /// else the focused Hyprland monitor); falls back to GTK's integer
    /// `scale_factor` off-Hyprland. Returns a non-integer on
    /// fractional-scaling outputs (e.g. 1.07×), which GTK's own
    /// `scale_factor()` rounds up to 2 and would halve the image.
    fn capture_scale(root: &Window) -> f32 {
        display::capture_scale().unwrap_or_else(|| Self::gtk_integer_scale(root) as f32)
    }

    /// Compute the window size to wrap `content_w × content_h` pixels
    /// (in CSS px, already DPR-corrected) with the standard image
    /// padding + toolbar chrome, capped to 90 % of `monitor` on each
    /// axis so the window never dominates the desktop. Shared between
    /// the initial-resize path and the `ContentSizeChanged` handler
    /// (which fires on crop commit / re-enter / revert).
    fn window_size_for_content(
        content_w: f64,
        content_h: f64,
        monitor: Option<Rectangle>,
    ) -> (i32, i32) {
        // Reserve the SAME per-side padding the renderer pads the
        // canvas with — if this is smaller the window is too small
        // for the renderer's padding and the image renders below
        // 100%. Single source of truth: `femtovg_area::CANVAS_PADDING_CSS`.
        let image_pad = femtovg_area::CANVAS_PADDING_CSS as f64;
        const TOOLBAR_CHROME_CSS: f64 = 120.0;
        let padded_w = content_w + 2.0 * image_pad;
        let padded_h = content_h + 2.0 * image_pad + TOOLBAR_CHROME_CSS;
        let (final_w, final_h) = if let Some(m) = monitor {
            let max_w = m.width() as f64 * 0.90;
            let max_h = m.height() as f64 * 0.90;
            (padded_w.min(max_w), padded_h.min(max_h))
        } else {
            (padded_w, padded_h)
        };
        (final_w as i32, final_h as i32)
    }

    /// Width (CSS px) the top toolbar needs for its single-row
    /// layout — its natural width. Below this, the main `GtkCenterBox`
    /// squeezes the centered tool `FlowBox` and it wraps in place, so
    /// this is the width at which to switch to the proper two-row
    /// layout instead.
    ///
    /// `GtkCenterBox`'s natural width reserves symmetric side padding
    /// (`2×max(start,end)+center`) to keep the tools dead-centered.
    /// That's only the true packed width when the left and right
    /// clusters are about equal — which the toolbar deliberately
    /// keeps them (see the trimmed left cluster in `toolbars.rs`); if
    /// they diverged, this would read wider than the real wrap point.
    ///
    /// Callers must only consult this in Normal layout: in Wrap the
    /// side clusters are re-parented onto a second row, so the bar no
    /// longer measures its one-row width.
    fn measure_toolbar_single_row(&self) -> Option<i32> {
        // The top bar's outer Box wraps a `CenterBox` (start | center | end).
        // Measuring the outer/CenterBox NATURAL width gives `center +
        // 2×max(start, end)` — it reserves symmetric side room to keep the
        // tools dead-centered — which is wider than where the bar actually
        // wraps. The bar fits on one row down to the PACKED width
        // `start + center + end` (at which the center slot still equals the
        // tools' one-row natural); below that the center FlowBox wraps. So sum
        // the three slots. This value is used as BOTH the wrap threshold and
        // the crop-resize width floor, so the window can shrink to where the
        // bar is genuinely tight without wrapping it. A few px of slack keeps
        // it off the exact wrap boundary.
        let centerbox = self
            .tools_toolbar
            .widget()
            .first_child()
            .and_then(|c| c.downcast::<gtk::CenterBox>().ok())?;
        let packed: i32 = [
            centerbox.start_widget(),
            centerbox.center_widget(),
            centerbox.end_widget(),
        ]
        .into_iter()
        .flatten()
        .map(|slot| slot.measure(gtk::Orientation::Horizontal, -1).1)
        .sum();
        (packed > 0).then_some(packed)
    }

    fn resize_window_initial(&self, root: &Window, sender: ComponentSender<Self>) {
        let fullscreen = APP_CONFIG.read().fullscreen();
        let resize = APP_CONFIG.read().resize();
        let floating_hack = APP_CONFIG.read().floating_hack();

        // Convert image dimensions from PIXELS (capture-native, what
        // grim hands us — device px on HiDPI displays) to the GTK
        // window's CSS-px coordinate system. `capture_scale` is the
        // fractional scale the screenshot was taken at: an explicit
        // `input_scale` override, else the focused Hyprland monitor's
        // scale, else GTK's integer `scale_factor`. Using the
        // fractional value matters on outputs like 1.07× — GTK's own
        // `scale_factor()` rounds those to 2 and would size the
        // window for a half-scale image.
        let scale = Self::capture_scale(root) as f64;
        let image_width = self.image_dimensions.0 as f64 / scale;
        let image_height = self.image_dimensions.1 as f64 / scale;

        if fullscreen == Some(Fullscreen::All)
            && let Some(surface) = root.surface()
            && let Ok(toplevel) = surface.downcast::<Toplevel>()
        {
            toplevel.set_fullscreen_mode(FullscreenMode::AllMonitors);
        }

        let monitor_size_opt = Self::get_monitor_size(root);
        // Padding around the image — the SAME per-side amount the
        // renderer pads the canvas with (`femtovg_area::CANVAS_PADDING_CSS`,
        // the single source of truth) — plus a generous estimate for
        // the top/bottom toolbar chrome. The renderer scales the image
        // to fit whatever canvas size GTK gives it, so an over-estimate
        // just means a little extra breathing room — under-estimating
        // causes the image to render at <100% even when it should fit
        // at 1:1.
        let image_pad = femtovg_area::CANVAS_PADDING_CSS as f64;
        const TOOLBAR_CHROME_CSS: f64 = 120.0;
        let padded_image_w = image_width + 2.0 * image_pad;
        let padded_image_h = image_height + 2.0 * image_pad + TOOLBAR_CHROME_CSS;

        // Width floor so the top toolbar opens on a single row no
        // matter how narrow the image is. Measured live — the toolbar
        // is realized by the time `connect_show` fires this — so it
        // tracks the real one-row width instead of a guessed constant;
        // a fixed fallback covers the case where the measure fails.
        // Only the *initial* size is floored; `pin_size` drops the
        // size request after 50 ms, so a manual drag or a tiling WM
        // can still take the window narrower and let the bar wrap.
        let single_row_floor = self
            .measure_toolbar_single_row()
            .map(|w| w + TOP_BAR_LAUNCH_SLACK)
            .unwrap_or(TOP_BAR_SINGLE_ROW_FALLBACK_WIDTH) as f64;

        let size_with_screen_cap = |max_w: f64, max_h: f64| -> (f64, f64) {
            // If padded image fits within caps, use it as-is so the
            // image renders at 1:1 with full padding. Otherwise clamp
            // to the cap on whichever axis is constrained — the
            // renderer will drop padding on that axis and scale the
            // image down to fit.
            let final_h = padded_image_h.min(max_h);
            let final_w = padded_image_w.min(max_w).max(single_row_floor);
            (final_w, final_h)
        };

        // Force a real resize, not just a default-size hint. By the
        // time `connect_show` fires the window is already mapped at
        // the construction-time `set_default_size: (500, 500)`, and
        // Wayland compositors generally ignore later `set_default_size`
        // calls on a mapped surface — they only honor the initial
        // configure. So we hard-pin the size via `set_size_request`
        // to force the next configure round-trip to use these
        // dimensions, then clear the request 50 ms later so the user
        // can still drag the window's edges to resize. Same pattern
        // we use in `ContentSizeChanged` (crop commit / revert) —
        // documented there at length.
        let pin_size = |w: i32, h: i32| {
            root.set_default_size(w, h);
            root.set_size_request(w, h);
            let root_clone = root.clone();
            // Release the forced size so the user can resize freely.
            // The vertical floor (image can't shrink below 10 % zoom)
            // is enforced by the canvas widget's own minimum height,
            // not here — see `FemtoVGArea`'s `measure` override.
            gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(50), move || {
                root_clone.set_size_request(-1, -1);
            });
        };

        match resize {
            Some(Resize::Smart) if monitor_size_opt.is_some() => {
                let monitor_size = monitor_size_opt.unwrap();
                // Cap at 90% of the screen so the window doesn't
                // dominate the desktop. Match the user-facing spec:
                // "the satty window should render at 90% of screen
                // height" when the image doesn't fit at 100%.
                let max_w = monitor_size.width() as f64 * 0.90;
                let max_h = monitor_size.height() as f64 * 0.90;
                let (w, h) = size_with_screen_cap(max_w, max_h);
                pin_size(w as i32, h as i32);
            }
            Some(Resize::Size { width, height }) => {
                pin_size(width, height);
            }
            _ => {
                // Default path (no `--resize` flag): same 90%-cap +
                // padded behavior as Smart so users get the
                // breathing-room layout without an explicit config.
                if let Some(monitor_size) = monitor_size_opt {
                    let max_w = monitor_size.width() as f64 * 0.90;
                    let max_h = monitor_size.height() as f64 * 0.90;
                    let (w, h) = size_with_screen_cap(max_w, max_h);
                    pin_size(w as i32, h as i32);
                } else {
                    // No monitor info — still floor the width so the
                    // top bar opens single-row (see `size_with_screen_cap`).
                    pin_size(
                        padded_image_w.max(single_row_floor) as i32,
                        padded_image_h as i32,
                    );
                }
            }
        }

        if floating_hack {
            root.set_resizable(false);
        }

        match fullscreen {
            Some(Fullscreen::All) | Some(Fullscreen::CurrentScreen) => {
                root.fullscreen();
            }
            _ => {}
        }

        if floating_hack {
            // this is a horrible hack to let sway recognize the window as "not resizable" and
            // place it floating mode. We then re-enable resizing to let if fit fullscreen (if requested)
            sender.command(|out, shutdown| {
                shutdown
                    .register(async move {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        out.emit(AppCommandOutput::ResetResizable);
                    })
                    .drop_on_shutdown()
            });
        }
    }

    fn apply_style() {
        let css_provider = CssProvider::new();
        css_provider.load_from_data(include_str!("assets/default.css"));

        let css_provider_override = if let Some(overrides) = read_css_overrides() {
            let css_provider2 = CssProvider::new();
            css_provider2.load_from_data(&overrides);
            Some(css_provider2)
        } else {
            None
        };

        match DisplayManager::get().default_display() {
            Some(display) => {
                // Priority `1` was below GTK's default theme (600), so any
                // rule that conflicted with Adwaita's (e.g. button
                // `min-height`) silently lost. Use the documented
                // STYLE_PROVIDER_PRIORITY_APPLICATION (800) so our rules
                // outrank the theme but stay under user-level overrides.
                gtk::style_context_add_provider_for_display(
                    &display,
                    &css_provider,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
                if let Some(css_provider2) = css_provider_override {
                    // User overrides win over our defaults — keep the
                    // ladder at +1.
                    gtk::style_context_add_provider_for_display(
                        &display,
                        &css_provider2,
                        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
                    );
                }
            }
            None => println!("Cannot apply style"),
        }
    }
}

#[relm4::component]
impl Component for App {
    type Init = AppInit;
    type Input = AppInput;
    type Output = ();
    type CommandOutput = AppCommandOutput;

    view! {
        main_window = gtk::Window {
            set_decorated: !APP_CONFIG.read().no_window_decoration(),
            set_default_size: (500, 500),
            add_css_class: "root",
            set_title: Some(
                APP_CONFIG
                    .read()
                    .title()
                    .map(String::as_str)
                    .unwrap_or("Tensaku"),
            ),

            #[local_ref]
            outer_box_clone -> gtk::Box {
                add_css_class: "outer_box",
                append = model.tools_toolbar.widget(),
                #[local_ref]
                overlay_clone -> gtk::Overlay {
                    add_css_class: "overlay",
                    model.sketch_board.widget(),
                    add_overlay: &model.scrollbar_h,
                    add_overlay: &model.scrollbar_v,
                },
                // Bottom row CenterBox places the StyleToolbar
                // at the window's geometric center (the request:
                // centered on the window, not on the midpoint
                // between zoom and dims). The min-width clamp on
                // `outer_box` keeps the floating-window floor
                // above the point where the centered toolbar
                // would visually collide with the side widgets,
                // so the row never needs to wrap to a second
                // line under interactive resize.
                #[local_ref]
                bottom_row_clone -> gtk::CenterBox {
                    add_css_class: "bottom_row",
                    set_valign: gtk::Align::End,
                    set_halign: gtk::Align::Fill,
                    set_hexpand: true,
                    set_start_widget: Some(&model.start_cluster),
                    set_center_widget: Some(model.style_toolbar.widget()),
                    set_end_widget: Some(&model.end_cluster),
                },
            },

            connect_show[sender] => move |_| {
                generate_profile_output!("gui show event");
                sender.input(AppInput::Realized);
            },
        }
    }

    fn update(&mut self, message: Self::Input, sender: ComponentSender<Self>, root: &Self::Root) {
        match message {
            AppInput::Realized => {
                self.resize_window_initial(root, sender.clone());
                // Make sure the canvas owns keyboard focus on startup —
                // GTK can otherwise auto-focus a toolbar widget (the
                // unified color picker MenuButton was a repeat offender),
                // breaking single-key shortcuts until the user clicks
                // the canvas or tabs past the toolbar.
                self.sketch_board
                    .sender()
                    .emit(SketchBoardInput::FocusCanvas);
                // First-run: launch the welcome dialog now that the
                // main window is on-screen so we have a parent to
                // attach it to. The dialog re-routes close requests
                // through Save so the user always exits with a
                // committed value.
                if self.welcome_pending {
                    self.welcome_pending = false;
                    self.show_welcome_dialog(root, sender.clone());
                }
            }
            AppInput::OpenWelcomeDialog => {
                self.show_welcome_dialog(root, sender.clone());
            }
            AppInput::WelcomeDialogSaved(value) => {
                let save_result = APP_CONFIG.write().save_annotation_size_factor(value);
                match save_result {
                    Ok(()) => {
                        // Push directly to sketch_board so `self.style` and the
                        // active tool's preview pick up the new factor. The
                        // toolbar no longer hosts a multiplier widget — the
                        // value lives in Preferences and APP_CONFIG only.
                        self.sketch_board
                            .sender()
                            .emit(SketchBoardInput::SetAnnotationFactor(value));
                    }
                    Err(error) => {
                        eprintln!("Warning: could not save annotation-size-factor: {error}");
                    }
                }
                self.welcome_controller = None;
            }
            AppInput::SnapToEdgesToggled(value) => {
                // Route into the standard ToolbarEvent path so
                // sketch_board's handler persists state + updates the
                // CropTool. Keeps the snap state in one place rather
                // than having the checkbox drive it from main.rs and
                // ALSO the toolbar (which it isn't part of anyway).
                self.sketch_board
                    .sender()
                    .emit(SketchBoardInput::ToolbarEvent(
                        ToolbarEvent::SnapToEdgesChanged(value),
                    ));
            }
            AppInput::WindowWidthChanged(width) => {
                use ui::toolbars::TopBarLayout;
                // Wrap the top bar exactly when a single row no longer
                // fits — the width where the controls' hit boxes just
                // touch (see `measure_toolbar_single_row`). Re-measure
                // every Normal frame; in Wrap layout the bar can't be
                // measured for this, so the last value stays cached.
                // Crop and normal views measure into SEPARATE caches so
                // neither inherits the other's (very different) breakpoint.
                let is_crop = self.current_tool == Tools::Crop;
                if self.tools_toolbar_layout == TopBarLayout::Normal
                    && let Some(single_row) = self.measure_toolbar_single_row()
                {
                    if is_crop {
                        self.toolbar_single_row_min_width_crop = Some(single_row);
                    } else {
                        self.toolbar_single_row_min_width = Some(single_row);
                    }
                }
                let wrap_at = if is_crop {
                    self.toolbar_single_row_min_width_crop
                } else {
                    self.toolbar_single_row_min_width
                }
                .unwrap_or(TOP_BAR_SINGLE_ROW_FALLBACK_WIDTH);
                // Two-state hysteresis: drop to two rows the moment
                // the window is narrower than that width; spring
                // back only once it clears that width plus a margin.
                let target = match self.tools_toolbar_layout {
                    TopBarLayout::Normal => {
                        if width < wrap_at {
                            TopBarLayout::Wrap
                        } else {
                            TopBarLayout::Normal
                        }
                    }
                    TopBarLayout::Wrap => {
                        if width >= wrap_at + TOP_BAR_WRAP_HYSTERESIS {
                            TopBarLayout::Normal
                        } else {
                            TopBarLayout::Wrap
                        }
                    }
                };
                if target != self.tools_toolbar_layout {
                    self.tools_toolbar_layout = target;
                    self.tools_toolbar
                        .sender()
                        .emit(ToolsToolbarInput::SetLayout(target));
                    // Top bar's wrap state also drives the inline
                    // crop-mode snap hint — once the bar wraps,
                    // the hint collapses into a tooltip.
                    self.update_snap_hint_visibility();
                }

                // Bottom bar stays single-row at every width.
                // The min-width clamp on `outer_box` keeps the
                // floating-window floor above where the centered
                // StyleToolbar would collide with the side
                // widgets; below that floor (tiled / non-floating
                // mode where the compositor overrides the hint)
                // we accept some clipping rather than jump to a
                // second row mid-resize.
            }
            AppInput::SetToolbarsDisplay(visible) => {
                self.tools_toolbar
                    .sender()
                    .emit(ToolsToolbarInput::SetVisibility(visible));
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetVisibility(visible));
            }
            AppInput::ToggleToolbarsDisplay => {
                self.tools_toolbar
                    .sender()
                    .emit(ToolsToolbarInput::ToggleVisibility);
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::ToggleVisibility);
                // Also flip the whole bottom row (CenterBox holding
                // start_cluster / style_toolbar / end_cluster). The
                // style_toolbar message above only hides the centered
                // widget — without this, the start cluster (zoom
                // indicator, snap-to-edges hint) and end cluster
                // (dimensions, prefs, revert) would stay on-screen
                // when the user wants a chrome-free canvas. Hiding
                // bottom_row itself also covers Crop mode, where the
                // style_toolbar is already hidden by its own gate so
                // toggling its `visible` flag has no visible effect.
                self.bottom_row.set_visible(!self.bottom_row.is_visible());
            }
            AppInput::ToolSwitchShortcut(tool) => {
                self.tools_toolbar
                    .sender()
                    .emit(ToolsToolbarInput::SwitchSelectedTool(tool));
                // Style toolbar adjusts which tool-specific controls are shown
                // (e.g. arrow-style dropdown) based on the active tool.
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::ToolChanged(tool));
                // Update `current_tool` BEFORE the visibility refreshes
                // — both `update_snap_hint_visibility` and
                // `update_revert_visibility` read it, so the order
                // matters. Without this the hint and Revert button
                // tracked the prior tool for one beat (e.g. Crop →
                // Pointer left the "Hold Alt…" hint stuck visible).
                self.current_tool = tool;
                // Show the snap-to-edges checkbox + hint only while
                // cropping.
                let is_crop = tool == Tools::Crop;
                self.snap_to_edges_check.set_visible(is_crop);
                self.update_snap_hint_visibility();
                self.update_revert_visibility();
            }
            AppInput::ColorSwitchShortcut(index) => {
                // When the user has hidden the default palette, the
                // 1–9, 0 shortcut keys pick from the first column of
                // saved-custom colors instead — that column is now
                // the picker's "primary" set.
                let button = if APP_CONFIG.read().hide_default_palette() {
                    ui::toolbars::ColorButtons::CustomSaved(index)
                } else {
                    ui::toolbars::ColorButtons::Palette(index)
                };
                self.tools_toolbar
                    .sender()
                    .emit(ToolsToolbarInput::ColorButtonSelected(button));
            }
            AppInput::ScaleFactorChanged => {
                self.sketch_board
                    .sender()
                    .emit(SketchBoardInput::ScaleFactorChanged);
            }
            AppInput::PinOpened => {
                // Hidden, not closed: the SketchBoard component and
                // every drawable in it stay alive, which is what lets
                // Edit come back to a live document rather than a
                // flattened picture of one.
                self.main_window.set_visible(false);
            }
            AppInput::PinEditRequested => {
                self.main_window.set_visible(true);
                self.main_window.present();
            }
            AppInput::FullscreenChanged(fullscreen) => {
                let tools = self.tools_toolbar.widget();
                if fullscreen {
                    self.outer_box.remove(tools);
                    self.outer_box.remove(&self.bottom_row);
                    self.overlay.add_overlay(tools);
                    self.overlay.add_overlay(&self.bottom_row);
                } else {
                    self.overlay.remove_overlay(tools);
                    self.overlay.remove_overlay(&self.bottom_row);
                    self.outer_box.prepend(tools);
                    self.outer_box.append(&self.bottom_row);
                }
            }
            AppInput::DimensionsUpdate(dimensions) => {
                let d = dimensions.unwrap_or(self.image_dimensions);
                // Show the dimensions in the same coordinate system
                // the user perceives — divide by the capture scale
                // so a 1498×218 image captured on a 2× HiDPI screen
                // reads as 749×109 (the visual size of the region
                // they framed), not the doubled device-pixel count.
                let scale = Self::capture_scale(root);
                self.output_dimensions_label.set_text(&format!(
                    "{} x {}",
                    (d.0 as f32 / scale).round() as i32,
                    (d.1 as f32 / scale).round() as i32
                ));
                // (NB: the crop-mode toolbar W/H entries get their
                // live values via `CropEditDimensions` instead, so
                // they update on every drag without making the
                // bottom-right output-dims readout thrash too —
                // the readout fires only on commit / revert /
                // un-commit, when the OUTPUT actually changes.)
            }
            AppInput::CropEditDimensions { width, height } => {
                self.tools_toolbar
                    .sender()
                    .emit(ToolsToolbarInput::CropDimensionsChanged { width, height });
            }
            AppInput::FocusTopBarStart => {
                focus_first(&self.tools_toolbar.widget().clone().upcast::<gtk::Widget>());
            }
            AppInput::FocusBottomBarEnd => {
                focus_last(&self.bottom_row.clone().upcast::<gtk::Widget>());
            }
            AppInput::FocusZoomIndicator => {
                self.zoom_indicator.widget().grab_focus();
            }
            AppInput::OpenPreferences => {
                ui::preferences::open(
                    root,
                    self.sketch_board.sender().clone(),
                    self.prefs_factor_spin.clone(),
                );
            }
            AppInput::AnnotationFactorChanged(value) => {
                // Persist + broadcast — same effect as the
                // WelcomeDialogSaved path but driven by either
                // surface's live edits.
                let save_result = APP_CONFIG.write().save_annotation_size_factor(value);
                let effective_value = match save_result {
                    Ok(()) => value,
                    Err(error) => {
                        eprintln!("Warning: could not save annotation-size-factor: {error}");
                        APP_CONFIG.read().annotation_size_factor()
                    }
                };
                self.sketch_board
                    .sender()
                    .emit(SketchBoardInput::SetAnnotationFactor(effective_value));
                // Mirror into the OTHER surface so both stay in sync.
                // Block the prefs spin's `value-changed` while we
                // programmatically set it; otherwise this handler
                // would re-trigger and bounce the value back into the
                // welcome dialog, etc. Setting to the same float value
                // is technically a no-op (GTK only fires when the
                // value actually changes), but block-then-set is the
                // robust way to prove the loop can't close.
                if let Some((spin, handler)) = self.prefs_factor_spin.borrow().as_ref() {
                    spin.block_signal(handler);
                    spin.set_value(effective_value as f64);
                    spin.unblock_signal(handler);
                }
                if let Some(controller) = self.welcome_controller.as_ref() {
                    let _ = controller
                        .sender()
                        .send(WelcomeDialogInput::SetValue(effective_value));
                }
            }
            AppInput::AnnotationFactorPreviewChanged(value) => {
                self.sketch_board
                    .sender()
                    .emit(SketchBoardInput::SetAnnotationFactor(value));
                if let Some((spin, handler)) = self.prefs_factor_spin.borrow().as_ref() {
                    spin.block_signal(handler);
                    spin.set_value(value as f64);
                    spin.unblock_signal(handler);
                }
            }
            AppInput::ZoomChanged(scale) => {
                self.zoom_indicator
                    .sender()
                    .emit(ZoomIndicatorInput::SetCurrentZoom(scale));
            }
            AppInput::CropPresenceChanged(present) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::CropPresenceChanged(present));
                self.has_crop = present;
                self.update_revert_visibility();
            }
            AppInput::RevertCropClicked => {
                self.sketch_board
                    .sender()
                    .emit(SketchBoardInput::ToolbarEvent(ToolbarEvent::RevertCrop));
            }
            AppInput::PanChanged(info) => {
                self.sync_scrollbars(info);
            }
            AppInput::ScrollbarChanged(is_horizontal, value) => {
                self.sketch_board
                    .sender()
                    .emit(SketchBoardInput::ScrollbarSet(is_horizontal, value));
            }
            AppInput::SelectionStyleChanged(style) => {
                if let Some(style) = style {
                    self.style_toolbar
                        .sender()
                        .emit(StyleToolbarInput::SyncFromSelection(style));
                } else {
                    // Selection went empty — pop the toolbar back
                    // to the active tool's saved default size.
                    self.style_toolbar
                        .sender()
                        .emit(StyleToolbarInput::SyncToToolDefault);
                }
            }
            AppInput::SelectionMultiAgreement { size, smooth } => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SyncMultiAgreement { size, smooth });
            }
            AppInput::ToolSizeChanged(size) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetCurrentSize(size));
            }
            AppInput::ContentSizeChanged {
                width,
                height,
                source,
            } => {
                // A crop has already updated the renderer/canvas before
                // this notification arrives. The preference suppresses only
                // the outer editor-window resize; the cropped image still
                // re-fits within the existing canvas.
                if !should_resize_editor_window(
                    source,
                    APP_CONFIG.read().resize_window_to_content_on_crop(),
                ) {
                    return;
                }
                // Fit the window around the new content (crop commit / revert /
                // auto-grow). Uses the same fractional `capture_scale` as the
                // initial-resize path to convert capture-native pixels into the
                // window's logical-px coord system.
                let scale = Self::capture_scale(root) as f64;
                let scaled_w = width as f64 / scale;
                let scaled_h = height as f64 / scale;
                let monitor = Self::get_monitor_size(root);
                let (w, h) = Self::window_size_for_content(scaled_w, scaled_h, monitor);
                // Floor the width at the top bar's single-row width so a
                // programmatic resize (e.g. committing a crop) never forces the
                // bar to wrap to two rows — "the act of cropping sets the width
                // too". Take the wider of the measured normal/crop bar widths
                // so neither wraps, capped at 90% of the screen. The user can
                // still drag the window narrower (a manual choice; GTK's
                // natural min permits the wrap), and a tiling WM forcing a
                // narrow width still wraps — we only set the floor for the
                // resize WE perform.
                let single_row = self
                    .toolbar_single_row_min_width
                    .into_iter()
                    .chain(self.toolbar_single_row_min_width_crop)
                    .max()
                    .unwrap_or(TOP_BAR_SINGLE_ROW_FALLBACK_WIDTH);
                let single_row = match monitor {
                    Some(m) => single_row.min((m.width() as f64 * 0.90) as i32),
                    None => single_row,
                };
                let w = w.max(single_row);
                // Prefer Hyprland's own resize dispatch: because the compositor
                // performs the resize it updates the window's STORED floating
                // size, so the new size survives a later move. The portable
                // path below (`set_default_size` + a transient `size_request`
                // pin) is only a request — the compositor reverts it to the
                // stored size on the next configure, which is the long-standing
                // "window snaps back when you move it" problem. `resize_self`
                // is best-effort and returns false off-Hyprland or on any IPC
                // error, so we degrade cleanly to the portable behaviour.
                if !hypr::resize_self(w, h) {
                    root.set_default_size(w, h);
                    // `set_default_size` is mostly a hint once mapped, so force
                    // a configure round-trip by pinning the size, then clear it
                    // after the resize settles so the user can still drag the
                    // window edges.
                    root.set_size_request(w, h);
                    let root_clone = root.clone();
                    gtk::glib::timeout_add_local_once(
                        std::time::Duration::from_millis(50),
                        move || {
                            root_clone.set_size_request(-1, -1);
                        },
                    );
                }
            }
            AppInput::ImageDimensionsChanged { width, height } => {
                // Update the underlying image_dimensions field so the
                // crop-mode toolbar's "Image size" label and resize
                // popover both reflect the live value. Also push
                // through to ToolsToolbar.
                self.image_dimensions = (width, height);
                self.tools_toolbar
                    .sender()
                    .emit(ToolsToolbarInput::ImageDimensionsChanged { width, height });
            }
            AppInput::FillShapesChanged {
                current,
                rect,
                ellipse,
            } => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetFillShapes(current));
                // The two shape buttons live in the tools toolbar and
                // each shows its own fill, so they need both values.
                self.tools_toolbar
                    .sender()
                    .emit(ToolsToolbarInput::SetShapeFill { rect, ellipse });
            }
            AppInput::ArrowStyleCycled(style) => {
                // Update the toolbar's local mirror + MenuButton
                // preview. The handler also re-emits ArrowStyleSelected
                // upstream, which lands back in sketch_board and
                // idempotently re-applies the same style — the cost
                // is a redundant state.toml write, never an infinite
                // loop (sketch_board doesn't re-emit on apply).
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetArrowStyle {
                        style,
                        emit_upstream: true,
                    });
            }
            AppInput::BlurStyleCycled(style) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetBlurStyle {
                        style,
                        emit_upstream: true,
                    });
            }
            AppInput::TextBackgroundCycled(bg) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetTextBackground {
                        bg,
                        emit_upstream: true,
                    });
            }
            AppInput::HighlighterStyleCycled(style) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetHighlighterStyle(style));
            }
            AppInput::SelectionTextBackgroundChanged(bg) => {
                // Silent dropdown update — no toast, no reapply.
                // Just push the value into the StyleToolbar so its
                // dropdown shows the selected drawable's current
                // background.
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetTextBackground {
                        bg,
                        emit_upstream: false,
                    });
            }
            AppInput::SelectionArrowStyleChanged(style) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetArrowStyle {
                        style,
                        emit_upstream: false,
                    });
            }
            AppInput::SelectionBlurStyleChanged(style) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetBlurStyle {
                        style,
                        emit_upstream: false,
                    });
            }
            AppInput::SelectionBrushPostSmoothChanged(value) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetBrushPostSmooth(value));
            }
            AppInput::SpotlightDarknessReset(value) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetSpotlightDarkness(value));
            }
            AppInput::SpotlightMagnificationReset(value) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetSpotlightMagnification(value));
            }
            AppInput::HighlighterOpacityReset(value) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetHighlighterOpacity(value));
            }
            AppInput::BrushPostSmoothReset(value) => {
                self.style_toolbar
                    .sender()
                    .emit(StyleToolbarInput::SetBrushPostSmooth(value));
            }
            AppInput::ShowCycleToast(text) => {
                self.show_toast(&text, 1200);
            }
            AppInput::ShowWarningToast(text) => {
                self.show_toast(&text, 4000);
            }
        }
    }

    fn update_cmd(
        &mut self,
        command: AppCommandOutput,
        _: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        match command {
            AppCommandOutput::ResetResizable => root.set_resizable(true),
        }
    }

    fn init(
        init: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        Self::apply_style();
        let AppInit {
            image,
            initial_toast,
        } = init;
        let image_dimensions = (image.width(), image.height());

        // SketchBoard
        let sketch_board =
            SketchBoard::builder()
                .launch(image)
                .forward(sender.input_sender(), |t| match t {
                    SketchBoardOutput::ToggleToolbarsDisplay => AppInput::ToggleToolbarsDisplay,
                    SketchBoardOutput::ToolSwitchShortcut(tool) => {
                        AppInput::ToolSwitchShortcut(tool)
                    }
                    SketchBoardOutput::ColorSwitchShortcut(index) => {
                        AppInput::ColorSwitchShortcut(index)
                    }
                    SketchBoardOutput::DimensionsUpdate(dimensions) => {
                        AppInput::DimensionsUpdate(dimensions)
                    }
                    SketchBoardOutput::ZoomChanged(scale) => AppInput::ZoomChanged(scale),
                    SketchBoardOutput::CropPresenceChanged(present) => {
                        AppInput::CropPresenceChanged(present)
                    }
                    SketchBoardOutput::PanChanged(info) => AppInput::PanChanged(info),
                    SketchBoardOutput::SelectionStyleChanged(style) => {
                        AppInput::SelectionStyleChanged(style)
                    }
                    SketchBoardOutput::SelectionMultiAgreement { size, smooth } => {
                        AppInput::SelectionMultiAgreement { size, smooth }
                    }
                    SketchBoardOutput::ToolSizeChanged(size) => AppInput::ToolSizeChanged(size),
                    SketchBoardOutput::ContentSizeChanged {
                        width,
                        height,
                        source,
                    } => AppInput::ContentSizeChanged {
                        width,
                        height,
                        source,
                    },
                    SketchBoardOutput::ImageDimensionsChanged { width, height } => {
                        AppInput::ImageDimensionsChanged { width, height }
                    }
                    SketchBoardOutput::FillShapesChanged {
                        current,
                        rect,
                        ellipse,
                    } => AppInput::FillShapesChanged {
                        current,
                        rect,
                        ellipse,
                    },
                    SketchBoardOutput::CropEditDimensions { width, height } => {
                        AppInput::CropEditDimensions { width, height }
                    }
                    SketchBoardOutput::FocusTopBarStart => AppInput::FocusTopBarStart,
                    SketchBoardOutput::FocusBottomBarEnd => AppInput::FocusBottomBarEnd,
                    SketchBoardOutput::FocusZoom => AppInput::FocusZoomIndicator,
                    SketchBoardOutput::OpenPreferences => AppInput::OpenPreferences,
                    SketchBoardOutput::OpenWelcomeDialog => AppInput::OpenWelcomeDialog,
                    SketchBoardOutput::AnnotationFactorChanged(v) => {
                        AppInput::AnnotationFactorChanged(v)
                    }
                    SketchBoardOutput::ArrowStyleCycled(style) => AppInput::ArrowStyleCycled(style),
                    SketchBoardOutput::BlurStyleCycled(style) => AppInput::BlurStyleCycled(style),
                    SketchBoardOutput::TextBackgroundCycled(bg) => {
                        AppInput::TextBackgroundCycled(bg)
                    }
                    SketchBoardOutput::HighlighterStyleCycled(style) => {
                        AppInput::HighlighterStyleCycled(style)
                    }
                    SketchBoardOutput::ShowCycleToast(text) => AppInput::ShowCycleToast(text),
                    SketchBoardOutput::SelectionTextBackgroundChanged(bg) => {
                        AppInput::SelectionTextBackgroundChanged(bg)
                    }
                    SketchBoardOutput::SelectionArrowStyleChanged(s) => {
                        AppInput::SelectionArrowStyleChanged(s)
                    }
                    SketchBoardOutput::SelectionBlurStyleChanged(s) => {
                        AppInput::SelectionBlurStyleChanged(s)
                    }
                    SketchBoardOutput::SelectionBrushPostSmoothChanged(v) => {
                        AppInput::SelectionBrushPostSmoothChanged(v)
                    }
                    SketchBoardOutput::PinOpened => AppInput::PinOpened,
                    SketchBoardOutput::PinEditRequested => AppInput::PinEditRequested,
                    SketchBoardOutput::SpotlightMagnificationReset(v) => {
                        AppInput::SpotlightMagnificationReset(v)
                    }
                    SketchBoardOutput::SpotlightDarknessReset(v) => {
                        AppInput::SpotlightDarknessReset(v)
                    }
                    SketchBoardOutput::HighlighterOpacityReset(v) => {
                        AppInput::HighlighterOpacityReset(v)
                    }
                    SketchBoardOutput::BrushPostSmoothReset(v) => AppInput::BrushPostSmoothReset(v),
                });

        // Toolbars
        let tools_toolbar = ToolsToolbar::builder()
            .launch(())
            .forward(sketch_board.sender(), SketchBoardInput::ToolbarEvent);

        let style_toolbar = StyleToolbar::builder()
            .launch(())
            .forward(sketch_board.sender(), SketchBoardInput::ToolbarEvent);

        let zoom_indicator =
            ZoomIndicator::builder()
                .launch(1.0)
                .forward(sketch_board.sender(), |out| match out {
                    ZoomIndicatorOutput::Command(cmd) => SketchBoardInput::ZoomCommand(cmd),
                    ZoomIndicatorOutput::FocusCanvas => SketchBoardInput::FocusCanvas,
                });

        let outer_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        // Hard min-width clamps interactive (floating-window) drag
        // resize to the wrap-layout floor where every tool icon
        // still renders without clipping. Both bars wrap by then;
        // shrinking further only makes sense in tiled / non-
        // floating mode where the compositor overrides GTK's
        // min-size hint anyway, so the "super narrow" path is
        // implicitly the tile-mode path. Floating drags clamp here.
        outer_box.set_width_request(600);
        let outer_box_clone = outer_box.clone();
        let overlay = gtk::Overlay::new();
        let overlay_clone = overlay.clone();
        let bottom_row = gtk::CenterBox::new();
        // Fixed row height — keeps the bar identical across every tool
        // and in crop mode (StyleToolbar gets hidden in Crop, but the
        // row's height stays put so the canvas doesn't shift). 58 px is
        // the size slider's natural height including its XS–XXL detent
        // labels — the tallest content any tool puts in the row — so
        // every tool matches it instead of the slider tools rendering
        // a few px taller than Pointer / Spotlight / Crop.
        bottom_row.set_height_request(58);
        // Honour `default_hide_toolbars` at startup so first-launch and
        // post-Ctrl+T states agree (the toolbars themselves already gate
        // on this flag — see `set_visible: !default_hide_toolbars()`
        // bindings in src/ui/toolbars.rs).
        bottom_row.set_visible(!APP_CONFIG.read().default_hide_toolbars());
        let bottom_row_clone = bottom_row.clone();

        // Canvas scrollbars. The adjustments are managed dynamically
        // from the `PanChanged` handler (which updates upper /
        // page_size / value when the zoom or pan changes). We start
        // them hidden — they reveal themselves automatically the
        // moment the image's scaled width or height exceeds the
        // canvas. Both are overlaid on the canvas Overlay (not in the
        // outer Box) so they sit on top of the drawing surface and
        // hug its edges rather than carving out vertical space from
        // the bottom toolbar.
        let h_adj = gtk::Adjustment::new(0.0, 0.0, 1.0, 1.0, 10.0, 1.0);
        let v_adj = gtk::Adjustment::new(0.0, 0.0, 1.0, 1.0, 10.0, 1.0);
        let scrollbar_h = gtk::Scrollbar::new(gtk::Orientation::Horizontal, Some(&h_adj));
        scrollbar_h.set_visible(false);
        scrollbar_h.set_valign(gtk::Align::End);
        scrollbar_h.set_halign(gtk::Align::Fill);
        let scrollbar_v = gtk::Scrollbar::new(gtk::Orientation::Vertical, Some(&v_adj));
        scrollbar_v.set_visible(false);
        scrollbar_v.set_valign(gtk::Align::Fill);
        scrollbar_v.set_halign(gtk::Align::End);
        let applying_scrollbar = std::rc::Rc::new(std::cell::Cell::new(false));
        {
            let sender_clone = sender.clone();
            let applying = applying_scrollbar.clone();
            h_adj.connect_value_changed(move |adj| {
                if applying.get() {
                    return;
                }
                sender_clone.input(AppInput::ScrollbarChanged(true, adj.value() as f32));
            });
        }
        {
            let sender_clone = sender.clone();
            let applying = applying_scrollbar.clone();
            v_adj.connect_value_changed(move |adj| {
                if applying.get() {
                    return;
                }
                sender_clone.input(AppInput::ScrollbarChanged(false, adj.value() as f32));
            });
        }

        // Snap-to-edges cluster: lives in bottom_row.start_widget
        // alongside the zoom indicator. The checkbox + hint label
        // only show while the crop tool is active so they don't
        // add noise during regular annotation. Initial value pulled
        // from state (defaults to true).
        let snap_initial = state::load_snap_to_edges().unwrap_or(true);
        let snap_to_edges_check = gtk::CheckButton::builder()
            .label("Snap to edges")
            .active(snap_initial)
            .focusable(true)
            // Center vertically (like the zoom indicator / revert button)
            // so it keeps its natural height instead of stretching to the
            // 58 px row — otherwise its keyboard focus ring spans the
            // whole row height and reads as oversized.
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        // Custom CSS class trims the indicator + label down to match the
        // compact bottom-row chrome — defaults are sized for full-window
        // dialogs and read as oversized in the slim crop bar.
        snap_to_edges_check.add_css_class("snap-toggle");
        // The inline "Hold Alt…" hint moonlights as a tooltip on the
        // checkbox itself so the affordance survives the narrow-mode
        // hide of the hint label.
        snap_to_edges_check.install_tooltip_above("Hold Alt to disable snapping.");
        let snap_to_edges_hint = gtk::Label::builder()
            .label("Hold Alt to disable snapping.")
            .visible(false)
            .margin_start(8)
            // No wrapping + ellipsize at the right edge so a narrow
            // crop-bottom-row stays single-line even when the hint
            // text would otherwise overflow into a second line and
            // grow the whole row's height.
            .wrap(false)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        snap_to_edges_hint.add_css_class("dim-label");
        snap_to_edges_hint.add_css_class("snap-hint");
        {
            let sender_clone = sender.clone();
            snap_to_edges_check.connect_toggled(move |btn| {
                sender_clone.input(AppInput::SnapToEdgesToggled(btn.is_active()));
            });
        }
        // Single horizontal cluster — zoom indicator, snap checkbox,
        // and the "Hold Alt…" hint sit in one row. The crop tool now
        // has its own dedicated bottom bar (StyleToolbar hides when
        // `current_tool == Crop`), so the cluster growing wider on
        // crop entry can't push the central toolbar around — there's
        // nothing in the center to push.
        let start_cluster = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .build();
        start_cluster.append(zoom_indicator.widget());
        start_cluster.append(&snap_to_edges_check);
        start_cluster.append(&snap_to_edges_hint);

        // "Revert to Original" lives outside the centered StyleToolbar
        // so its visibility toggling doesn't shift the toolbar's
        // width. Mounted as `bottom_row.end_widget`; CropPresenceChanged
        // flips visibility from main.rs's update.
        //
        // `valign: Center` + margin_top/bottom keeps it from
        // stretching to the bottom row's full height — without these,
        // the CenterBox's end-widget slot would expand it vertically.
        let revert_button = gtk::Button::builder()
            .label("Revert to Original")
            .focusable(true)
            .hexpand(false)
            .visible(false)
            .valign(gtk::Align::Center)
            .margin_top(8)
            .margin_bottom(8)
            .margin_end(8)
            .tooltip_text("Remove the crop and show the full image")
            .build();

        // Bottom-right end cluster — output dimensions label sits
        // opposite the zoom indicator (bottom-left), and the Revert
        // button tucks alongside it when a crop is present. The
        // dimensions label stays visible during Crop mode so the
        // user can see the cropped output size live as they drag.
        let output_dimensions_label = gtk::Label::builder()
            .focusable(false)
            .hexpand(false)
            // 13 chars fits "WWWW x HHHHH" comfortably (the new spaced
            // "WxH" form is three chars wider than the prior tight one).
            .width_chars(13)
            .margin_end(12)
            .valign(gtk::Align::Center)
            .build();
        output_dimensions_label.add_css_class("dim-label");
        // Custom hover-tooltip (750 ms delay) instead of GTK's built-in
        // — matches the rest of the toolbar chrome.
        output_dimensions_label.install_tooltip_above("Output dimensions (width × height)");
        let end_cluster = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .valign(gtk::Align::Center)
            .build();
        // Revert sits first (left), output dimensions stays on the
        // right edge of the bottom row. Without this swap the
        // dimensions label visually jumped between the two views as
        // Revert appeared / disappeared with crop presence.
        end_cluster.append(&revert_button);
        end_cluster.append(&output_dimensions_label);
        {
            let sender_clone = sender.clone();
            revert_button.connect_clicked(move |_| {
                sender_clone.input(AppInput::RevertCropClicked);
            });
        }

        // Determine whether config.toml or the CLI supplied an explicit
        // annotation_size_factor. If neither did, we'll surface the welcome
        // dialog on Realized. The detected scale is captured here so
        // the dialog can pre-fill its SpinButton — we look at Hyprland
        // first since it's the only Wayland compositor exposing
        // fractional scales reliably; everything else falls back to
        // 1.0× and the user picks their own value.
        let welcome_pending = !APP_CONFIG.read().annotation_size_factor_is_explicit();
        let detected = display::detect_hyprland_scale();
        let detected_scale = detected.unwrap_or(1.0);
        let scale_detected = detected.is_some();

        // Center-of-canvas toast for cycle announcements. Built once,
        // added to the canvas overlay below the scrollbars so they
        // still hit-test on top. Label text is set per-event; the
        // Revealer fades the label in/out via Crossfade.
        let cycle_toast_label = gtk::Label::builder()
            .label("")
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        cycle_toast_label.add_css_class("cycle-toast-label");
        let cycle_toast_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .transition_duration(150)
            .reveal_child(false)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            // The Revealer steals pointer events when it sits on top
            // of the canvas, which would block click-to-draw mid-toast.
            // Pass-through everything so the toast is purely visual.
            .can_target(false)
            .build();
        cycle_toast_revealer.set_child(Some(&cycle_toast_label));
        overlay.add_overlay(&cycle_toast_revealer);
        let cycle_toast_timer =
            std::rc::Rc::new(std::cell::RefCell::new(None::<gtk::glib::SourceId>));

        // Model
        let model = App {
            main_window: root.clone(),
            sketch_board,
            tools_toolbar,
            style_toolbar,
            zoom_indicator,
            image_dimensions,
            outer_box,
            overlay,
            bottom_row,
            welcome_pending,
            detected_scale,
            scale_detected,
            welcome_controller: None,
            prefs_factor_spin: std::rc::Rc::new(std::cell::RefCell::new(None)),
            snap_to_edges_check,
            snap_to_edges_hint,
            start_cluster,
            revert_button,
            output_dimensions_label,
            end_cluster,
            current_tool: APP_CONFIG.read().initial_tool(),
            has_crop: false,
            scrollbar_h,
            scrollbar_v,
            applying_scrollbar,
            cycle_toast_label,
            cycle_toast_revealer,
            cycle_toast_timer,
            tools_toolbar_layout: ui::toolbars::TopBarLayout::Normal,
            toolbar_single_row_min_width: None,
            toolbar_single_row_min_width_crop: None,
        };

        // Apply the initial tool's snap-control visibility — these
        // are otherwise only refreshed by `ToolSwitchShortcut`,
        // which doesn't fire on first launch. Without this, an
        // app started with `--initial-tool crop` boots with the
        // snap checkbox and hint stuck hidden.
        model
            .snap_to_edges_check
            .set_visible(model.current_tool == Tools::Crop);
        model.update_snap_hint_visibility();

        // Seed the bottom-right output dimensions label with the
        // full image size so something's visible immediately —
        // sketch_board republishes via DimensionsUpdate whenever the
        // crop changes. Format must match the spaced "W x H" form
        // used in the DimensionsUpdate handler above. Divide by the
        // capture scale here too so the seeded value isn't doubled
        // compared to what the user sees rendered on screen.
        let display_scale = Self::capture_scale(&root);
        model.output_dimensions_label.set_text(&format!(
            "{} x {}",
            (image_dimensions.0 as f32 / display_scale).round() as i32,
            (image_dimensions.1 as f32 / display_scale).round() as i32,
        ));

        // Seed the ToolsToolbar's image_dimensions mirror so the
        // crop-mode "Image size: W × H px" MenuButton label shows
        // the correct values from launch (not 0×0). Subsequent
        // changes flow via SketchBoardOutput::ImageDimensionsChanged.
        // Push the display DPR FIRST so the seeding code below
        // applies it (otherwise the entries get image-pixel values
        // until the first manual change).
        model
            .tools_toolbar
            .sender()
            .emit(ToolsToolbarInput::SetDisplayScale(display_scale));
        model
            .tools_toolbar
            .sender()
            .emit(ToolsToolbarInput::ImageDimensionsChanged {
                width: image_dimensions.0,
                height: image_dimensions.1,
            });

        let widgets = view_output!();

        // Keyboard focus loop: top bar → bottom bar → wrap, skipping the
        // canvas. GTK already traverses *within* each bar for free (tree
        // order) and wraps at the window's first/last focusable widget,
        // but the canvas sits between the two bars in the tree, so plain
        // Tab/Shift+Tab at a bar's edge lands on it. These two seam
        // controllers detect when focus is at a bar's first/last focusable
        // control and hop straight to the other bar, bypassing the canvas.
        // Mode-agnostic: in Crop mode the bars expose the crop controls,
        // in Normal mode the tool/colour controls — `collect_focusable`
        // walks whatever is currently visible, so it follows the controls
        // as they appear and disappear. The canvas itself routes its own
        // Tab/Shift+Tab into the bars (see SketchBoard's key controller →
        // FocusTopBarStart / FocusBottomBarEnd).
        {
            let top = model.tools_toolbar.widget().clone().upcast::<gtk::Widget>();
            let bottom = model.bottom_row.clone().upcast::<gtk::Widget>();
            let sketch = model.sketch_board.sender().clone();
            let snap = model.snap_to_edges_check.clone();
            install_loop_controller(&top, bottom.clone(), sketch.clone(), snap.clone());
            install_loop_controller(&bottom, top, sketch, snap);
        }

        if APP_CONFIG.read().focus_toggles_toolbars() {
            let motion_controller = gtk::EventControllerMotion::builder().build();

            let sender_clone = sender.clone();
            motion_controller.connect_enter(move |_, _, _| {
                sender_clone.input(AppInput::SetToolbarsDisplay(true));
            });

            let sender_clone = sender.clone();
            motion_controller.connect_leave(move |_| {
                sender_clone.input(AppInput::SetToolbarsDisplay(false));
            });

            root.add_controller(motion_controller);
        }

        let sender_clone = sender.clone();
        root.connect_map(move |r| {
            let sender_clone = sender_clone.clone();
            if let Some(surface) = r.surface() {
                surface.connect_notify_local(Some("scale-factor"), move |_, _| {
                    sender_clone.input(AppInput::ScaleFactorChanged);
                });
            }
        });

        let sender_clone = sender.clone();
        root.connect_notify(Some("fullscreened"), move |window, _| {
            if window.is_fullscreen() {
                sender_clone.input(AppInput::FullscreenChanged(true));
            } else {
                sender_clone.input(AppInput::FullscreenChanged(false));
            }
        });

        // Responsive top toolbar: poll the toplevel's allocated
        // width every frame and emit `WindowWidthChanged`. Two
        // reasons we always fire (rather than only on width
        // change): (1) `notify::default-width` doesn't track
        // compositor-driven resize on Wayland (Hyprland in
        // particular), so we need a polled signal anyway, and
        // (2) the StyleToolbar's natural width changes on tool /
        // selection changes too — width may stay constant while
        // the bar's collision threshold drops, and the
        // re-evaluation needs to catch that to unwrap the bottom
        // bar when the new tool's controls fit. The handler
        // short-circuits when the target layout matches the
        // current, so the per-frame measure + compare is the
        // entire cost on a steady-state frame.
        let sender_clone = sender.clone();
        root.add_tick_callback(move |window, _clock| {
            let width = window.width();
            if width > 0 {
                sender_clone.input(AppInput::WindowWidthChanged(width));
            }
            gtk::glib::ControlFlow::Continue
        });

        if let Some(message) = initial_toast {
            let sender = sender.clone();
            gtk::glib::idle_add_local_once(move || {
                sender.input(AppInput::ShowWarningToast(message));
            });
        }

        generate_profile_output!("app init end");

        relm4::gtk::glib::idle_add_local_once(move || {
            generate_profile_output!("main loop idle");
        });

        ComponentParts { model, widgets }
    }
}

/// Depth-first collect every currently tab-reachable control under `w`, in
/// tree (Tab) order. A focusable widget is treated as ATOMIC — we push it
/// and do NOT descend into it (matching GTK: you tab to a control, not into
/// its internals). Whole subtrees whose root is hidden are skipped, so the
/// list tracks exactly what Tab can land on right now — controls that come
/// and go (crop vs normal clusters, per-tool style pickers, the
/// conditionally-shown Save/Revert buttons) are included or dropped
/// automatically.
fn collect_focusable(w: &gtk::Widget, out: &mut Vec<gtk::Widget>) {
    if !w.get_visible() {
        return;
    }
    // A GtkFlowBoxChild (the wrapper the tool FlowBox puts around each
    // button) is focusable, but we want the inner button to be the stop —
    // treat the wrapper as transparent and descend through it.
    if w.is_focusable() && !w.is::<gtk::FlowBoxChild>() {
        out.push(w.clone());
        return;
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        collect_focusable(&c, out);
        child = c.next_sibling();
    }
}

/// Focus the first / last currently tab-reachable control in `container`.
fn focus_first(container: &gtk::Widget) {
    let mut list = Vec::new();
    collect_focusable(container, &mut list);
    if let Some(w) = list.first() {
        w.grab_focus();
    }
}
fn focus_last(container: &gtk::Widget) {
    let mut list = Vec::new();
    collect_focusable(container, &mut list);
    if let Some(w) = list.last() {
        w.grab_focus();
    }
}

/// Install a capture-phase keyboard handler that drives the focus loop for
/// one bar (`this`) and wraps into the other (`other`), bypassing the
/// canvas that sits between them in the widget tree.
///
/// Tab stepping is driven EXPLICITLY off `collect_focusable` rather than
/// GTK's native traversal: `grab_focus` is called on the next/previous
/// collected control. This is what makes each tool button a discrete stop
/// even though they live in a FlowBox (whose native focus model treats the
/// whole group as one Tab stop with arrow-key nav). At a bar's edge, focus
/// wraps to the other bar's first/last control.
///
/// Esc refocuses the canvas, but only outside Crop mode (gated on the snap
/// checkbox's visibility) — in Crop, Esc still cancels the crop via the
/// toolbar's own handler.
fn install_loop_controller(
    this: &gtk::Widget,
    other: gtk::Widget,
    sketch: relm4::Sender<SketchBoardInput>,
    snap_check: gtk::CheckButton,
) {
    let this_for = this.clone();
    let key = gtk::EventControllerKey::new();
    key.set_propagation_phase(gtk::PropagationPhase::Capture);
    key.connect_key_pressed(move |_, keyval, _, state| {
        use gtk::gdk::{Key, ModifierType};

        if keyval == Key::Escape {
            // Let an open popover (zoom menu, colour picker, …) swallow Esc
            // to close itself rather than acting on the bar.
            let in_popover = {
                let mut node = this_for
                    .root()
                    .and_then(|r| relm4::gtk::prelude::RootExt::focus(&r));
                let mut found = false;
                while let Some(w) = node {
                    if w.is::<gtk::Popover>() {
                        found = true;
                        break;
                    }
                    node = w.parent();
                }
                found
            };
            if in_popover {
                return gtk::glib::Propagation::Proceed;
            }
            if snap_check.get_visible() {
                // Crop mode: Esc cancels the crop from ANY focused control.
                // The top bar's own controller already does this, but the
                // bottom bar (reachable by Tab/arrows) had no Esc handler,
                // so the crop — and its edit handles — never cleared.
                sketch.emit(SketchBoardInput::ToolbarEvent(ToolbarEvent::CancelCrop));
            } else {
                sketch.emit(SketchBoardInput::FocusCanvas);
            }
            return gtk::glib::Propagation::Stop;
        }

        // Arrow-key navigation: Left/Up = previous control, Right/Down =
        // next, behaving exactly like Tab/Shift+Tab — at a bar's edge they
        // cross into the other bar (e.g. Right off the settings cog jumps to
        // the bottom row). GTK gives the plain-box clusters this for free
        // (directional focus), but the tool FlowBox swallows arrows for its
        // own child nav — which our explicit grab-focus setup breaks.
        // Driving arrows off `collect_focusable` makes every control, tools
        // included, arrow-reachable and consistent. Only plain (unmodified)
        // arrows, and skipped when focus is in a control that uses arrows
        // itself (text entry, slider, dropdown) so those keep native arrows.
        let mods = state
            & (ModifierType::CONTROL_MASK
                | ModifierType::SHIFT_MASK
                | ModifierType::ALT_MASK
                | ModifierType::SUPER_MASK);
        let arrow_prev = matches!(keyval, Key::Left | Key::Up) && mods.is_empty();
        let arrow_next = matches!(keyval, Key::Right | Key::Down) && mods.is_empty();
        if arrow_prev || arrow_next {
            let Some(focused) = this_for
                .root()
                .and_then(|r| relm4::gtk::prelude::RootExt::focus(&r))
            else {
                return gtk::glib::Propagation::Proceed;
            };
            let mut node = Some(focused.clone());
            while let Some(w) = node {
                if w.is::<gtk::Entry>()
                    || w.is::<gtk::Text>()
                    || w.is::<gtk::Scale>()
                    || w.is::<gtk::SpinButton>()
                    || w.is::<gtk::DropDown>()
                {
                    return gtk::glib::Propagation::Proceed;
                }
                node = w.parent();
            }
            let mut list = Vec::new();
            collect_focusable(&this_for, &mut list);
            let Some(pos) = list
                .iter()
                .position(|w| *w == focused || focused.is_ancestor(w))
            else {
                return gtk::glib::Propagation::Proceed;
            };
            // Same edge behaviour as Tab/Shift+Tab: cross into the other
            // bar rather than cycling within this one.
            if arrow_next {
                if pos + 1 == list.len() {
                    focus_first(&other);
                } else {
                    list[pos + 1].grab_focus();
                }
            } else if pos == 0 {
                focus_last(&other);
            } else {
                list[pos - 1].grab_focus();
            }
            return gtk::glib::Propagation::Stop;
        }

        let is_tab = keyval == Key::Tab || keyval == Key::ISO_Left_Tab;
        if !is_tab {
            return gtk::glib::Propagation::Proceed;
        }
        // Shift+Tab surfaces either as Tab+SHIFT or the ISO_Left_Tab keyval
        // depending on the layout — accept both.
        let shift = state.contains(ModifierType::SHIFT_MASK) || keyval == Key::ISO_Left_Tab;

        let Some(focused) = this_for
            .root()
            .and_then(|r| relm4::gtk::prelude::RootExt::focus(&r))
        else {
            return gtk::glib::Propagation::Proceed;
        };
        let mut list = Vec::new();
        collect_focusable(&this_for, &mut list);
        // Match the focused widget to a collected control by identity OR
        // ancestry: compound controls (MenuButton, DropDown) delegate focus
        // to an inner child, so `root().focus()` returns that descendant
        // rather than the outer widget we collected.
        let Some(pos) = list
            .iter()
            .position(|w| *w == focused || focused.is_ancestor(w))
        else {
            return gtk::glib::Propagation::Proceed;
        };

        if shift {
            if pos == 0 {
                focus_last(&other); // wrap to end of the other bar
            } else {
                list[pos - 1].grab_focus();
            }
        } else if pos + 1 == list.len() {
            focus_first(&other); // wrap to start of the other bar
        } else {
            list[pos + 1].grab_focus();
        }
        gtk::glib::Propagation::Stop
    });
    this.add_controller(key);
}

fn read_css_overrides() -> Option<String> {
    let dirs = BaseDirectories::with_prefix(env!("CARGO_PKG_NAME"));
    let path = dirs.get_config_file("overrides.css")?;

    if !path.exists() {
        return None;
    }

    match fs::read_to_string(&path) {
        Ok(content) => Some(content),
        Err(e) => {
            eprintln!(
                "failed to read CSS overrides from {} with error: {}",
                path.display(),
                e
            );
            None
        }
    }
}

fn load_gl() -> Result<()> {
    // Load GL pointers from epoxy (GL context management library used by GTK).
    #[cfg(target_os = "macos")]
    let library = unsafe { libloading::os::unix::Library::new("libepoxy.0.dylib") }?;
    #[cfg(all(unix, not(target_os = "macos")))]
    let library = unsafe { libloading::os::unix::Library::new("libepoxy.so.0") }?;
    #[cfg(windows)]
    let library = libloading::os::windows::Library::open_already_loaded("libepoxy-0.dll")
        .or_else(|_| libloading::os::windows::Library::open_already_loaded("epoxy-0.dll"))?;

    epoxy::load_with(|name| {
        unsafe { library.get::<_>(name.as_bytes()) }
            .map(|symbol| *symbol)
            .unwrap_or(ptr::null())
    });

    Ok(())
}

fn run_satty() -> Result<()> {
    let needs_launcher = {
        let config = APP_CONFIG.read();
        config.input_filename().is_empty() && config.scroll_capture_test().is_none()
    };
    let image = if needs_launcher {
        let Some((image, path)) = ui::launcher::choose_image()? else {
            return Ok(());
        };
        let source_format = image_export::ImageFormat::from_file(&path).unwrap_or_default();
        let mut config = APP_CONFIG.write();
        config.set_input_filename(path.to_string_lossy().into_owned());
        config.set_source_format(source_format);
        image
    } else {
        load_input_image()?
    };
    // load OpenGL
    load_gl()?;
    generate_profile_output!("loaded gl");

    start_gui(image)
}

fn load_input_image() -> Result<Pixbuf> {
    // Snapshot config values into owned locals so we can drop the read
    // guard before any GUI startup. `app.run` later blocks for the app
    // lifetime; holding a read guard across it deadlocks any later
    // `APP_CONFIG.write()` (e.g. welcome dialog persisting prefs).
    let (input_filename, scroll_capture_test) = {
        let config = APP_CONFIG.read();
        (
            config.input_filename().to_string(),
            config.scroll_capture_test().copied(),
        )
    };
    generate_profile_output!("loading image");
    if let Some(spec) = scroll_capture_test {
        // Same output the scroll-capture overlay would use: the focused
        // Hyprland monitor, else the first advertised output.
        let output = display::hyprland_focused_monitor().map(|monitor| monitor.name);
        match spec {
            ScrollCaptureTest::Full => capture::capture_output(output.as_deref()),
            ScrollCaptureTest::Region {
                x,
                y,
                width,
                height,
            } => capture::capture_region(
                capture::Rect {
                    x,
                    y,
                    width,
                    height,
                },
                output.as_deref(),
            ),
        }
    } else if input_filename == "-" {
        let mut buf = Vec::<u8>::new();
        io::stdin().lock().read_to_end(&mut buf)?;
        let pb_loader = PixbufLoader::new();
        pb_loader.write(&buf)?;
        pb_loader.close()?;
        let format = pb_loader
            .format()
            .and_then(|format| format.name())
            .and_then(|name| image_export::ImageFormat::from_name(&name))
            .unwrap_or_default();
        APP_CONFIG.write().set_source_format(format);
        pb_loader
            .pixbuf()
            .ok_or(anyhow!("Conversion to Pixbuf failed"))
            .map(image_export::apply_exif_orientation)
    } else {
        let image = Pixbuf::from_file(&input_filename).context("couldn't load image")?;
        let image = image_export::apply_exif_orientation(image);
        let format = image_export::ImageFormat::from_file(std::path::Path::new(&input_filename))
            .unwrap_or_default();
        APP_CONFIG.write().set_source_format(format);
        Ok(image)
    }
}

fn start_gui(image: Pixbuf) -> Result<()> {
    start_gui_with_toast(image, None)
}

/// Choose what to capture, take it, and open the editor on it.
///
/// The overlay decides and this takes the picture, which is what keeps
/// the overlay out of every shot and makes switching to scrolling
/// capture free: at the moment of the switch, nothing has been
/// captured yet.
fn run_region_capture() -> Result<()> {
    run_capture_flow(false)
}

/// Choose what to capture, take it, and open the editor on it.
///
/// A loop rather than two functions calling each other, because each
/// overlay can hand over to the other -- S from the area overlay, A
/// from the scrolling one -- and neither has captured anything at the
/// moment it does. Recursion would work until someone changed their
/// mind twice.
fn run_capture_flow(mut scrolling: bool) -> Result<()> {
    /// After one overlay hands over to the other, wait this long
    /// before capturing.
    ///
    /// The area overlay freezes the screen at startup, and the
    /// compositor doesn't remove a layer surface the moment its
    /// application exits — so a capture taken immediately after a
    /// handover contains the previous overlay's dim, and the screen
    /// ends up shaded twice. Measured: a single shade leaves 55% of
    /// the original brightness, a doubled one 39%.
    ///
    /// A settle rather than a guarantee: the two overlays are separate
    /// applications, so there is no frame callback spanning both to
    /// wait on. It only costs anything on an explicit mode switch,
    /// where a tenth of a second is invisible next to the keypress
    /// that asked for it.
    const HANDOVER_SETTLE: std::time::Duration = std::time::Duration::from_millis(150);
    let mut handed_over = false;

    loop {
        if scrolling {
            match scroll_capture::run()? {
                scroll_capture::ScrollRun::Cancelled => return Ok(()),
                scroll_capture::ScrollRun::SwitchToArea => {
                    scrolling = false;
                    handed_over = true;
                    continue;
                }
                scroll_capture::ScrollRun::Captured(outcome) => {
                    if APP_CONFIG.read().auto_copy() {
                        copy_capture_to_clipboard(&outcome.image);
                    }
                    load_gl()?;
                    return start_gui_with_toast(outcome.image, outcome.warning);
                }
            }
        }

        if std::mem::take(&mut handed_over) {
            std::thread::sleep(HANDOVER_SETTLE);
        }
        let output = crate::display::hyprland_focused_monitor().map(|m| m.name);
        // Take the picture BEFORE the overlay exists. Capturing
        // afterwards means racing the compositor to unmap a layer
        // surface, and losing that race puts the selection UI in the
        // screenshot.
        let frozen = capture::capture_output(output.as_deref())?;
        let image = match region_capture::run(frozen.clone())? {
            region_capture::RegionOutcome::Cancelled => return Ok(()),
            region_capture::RegionOutcome::Fullscreen => frozen,
            region_capture::RegionOutcome::Region(rect) => {
                // Already in the capture's own pixels, so this is a
                // crop rather than a second trip to the compositor.
                frozen.new_subpixbuf(rect.x, rect.y, rect.width, rect.height)
            }
            region_capture::RegionOutcome::Scroll => {
                scrolling = true;
                handed_over = true;
                continue;
            }
        };
        if APP_CONFIG.read().auto_copy() {
            copy_capture_to_clipboard(&image);
        }
        load_gl()?;
        return start_gui_with_toast(image, None);
    }
}

/// Put the freshly taken capture on the clipboard before the editor opens.
///
/// Not every screenshot gets annotated, so the clipboard should already
/// hold the raw capture the moment the region is picked; `auto-copy`
/// re-copies after every annotation change, so later edits simply
/// overwrite it. The GTK clipboard is not an option here — no display
/// has been opened yet — hence the same external helper
/// `save_bytes_to_external_process` uses.
fn copy_capture_to_clipboard(image: &Pixbuf) {
    let command = APP_CONFIG
        .read()
        .copy_command()
        .cloned()
        .unwrap_or_else(|| "wl-copy --type image/png".to_string());

    let copy = || -> Result<()> {
        let data = image.save_to_bufferv("png", &[])?;
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(&command)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .context("clipboard command provided no stdin")?;
        stdin.write_all(&data)?;
        drop(stdin);
        if !child.wait()?.success() {
            return Err(anyhow!("clipboard command '{command}' failed"));
        }
        Ok(())
    };

    // Never fatal: a missing clipboard helper must not cost the user the
    // screenshot they just took.
    if let Err(e) = copy() {
        eprintln!("Could not copy the capture to the clipboard: {e}");
    }
}

fn start_gui_with_toast(image: Pixbuf, initial_toast: Option<String>) -> Result<()> {
    let app_id_pref = APP_CONFIG.read().app_id().map(|s| s.to_string());
    generate_profile_output!("image loaded, starting gui");
    // Pre-compute the text-band detection once on the loaded image.
    // The Highlighter tool reads this cache via `text_bands::bands()`
    // for both the snap-on-drag and hover-preview features. Done
    // before relm4 launches so the bands are available the first
    // time the user hovers the canvas — the scan is fast enough
    // (~20 ms on a 4K capture) that the user can't tell it ran.
    text_bands::init_from_pixbuf(&image);
    generate_profile_output!("text bands detected");
    let app = relm4::main_application();
    let app_id = match app_id_pref.as_deref() {
        Some(id) if Application::id_is_valid(id) => Some(id),
        Some(id) => {
            eprintln!("Invalid app id: {}, using fallback", id);
            Some("dev.tensaku.Tensaku")
        }
        None => Some("dev.tensaku.Tensaku"),
    };
    app.set_application_id(app_id);
    app.set_flags(ApplicationFlags::NON_UNIQUE);
    // Register the bundled Adwaita Sans face with fontconfig before any
    // text is laid out so the toolbar tooltips can render ⌃ ⇧ ⌥ modifier
    // glyphs in the same face the cohort apps use.
    glyph_font::install();
    let app = RelmApp::from_app(app).with_args(vec![]);
    icons::register();
    app.run::<App>(AppInit {
        image,
        initial_toast,
    });
    Ok(())
}

fn main() -> Result<()> {
    // First, so that a panic anywhere after this line is recorded.
    panic_log::install();
    let _ = *START_TIME;
    // TEMP DIAGNOSTIC: TENSAKU_CAPTURE_PROBE="x,y,w,h:/out.png" captures that
    // output-logical region via the screencopy backend and exits, bypassing
    // GTK entirely. Used to isolate blank-capture reports to backend vs overlay.
    if let Ok(spec) = std::env::var("TENSAKU_CAPTURE_PROBE") {
        let (rect_s, path) = spec.split_once(':').expect("probe spec: x,y,w,h:/out.png");
        let v: Vec<i32> = rect_s
            .split(',')
            .map(|s| s.trim().parse().unwrap())
            .collect();
        let rect = capture::Rect {
            x: v[0],
            y: v[1],
            width: v[2],
            height: v[3],
        };
        let output = display::hyprland_focused_monitor().map(|monitor| monitor.name);
        let pixbuf = capture::capture_region(rect, output.as_deref())?;
        pixbuf.savev(path, "png", &[])?;
        eprintln!(
            "probe: saved {}x{} to {path}",
            pixbuf.width(),
            pixbuf.height()
        );
        exit(0);
    }
    // populate the APP_CONFIG from commandline and
    // config file. this might exit, if an error occurred.
    Configuration::load();
    if APP_CONFIG.read().man() {
        print!(include_str!(concat!(env!("OUT_DIR"), "/tensaku.1")));
        exit(0);
    }
    if APP_CONFIG.read().license() {
        print!(include_str!("../LICENSE"));
        exit(0);
    }
    if APP_CONFIG.read().install_desktop() {
        return desktop_install::run();
    }
    if APP_CONFIG.read().doctor() {
        return doctor::run();
    }
    if APP_CONFIG.read().install_omarchy_wrapper() {
        return omarchy_wrapper::run();
    }
    if APP_CONFIG.read().wire_omarchy() {
        return omarchy_wrapper::wire();
    }
    if let Some(key) = APP_CONFIG.read().wire_capture_key() {
        return omarchy_wrapper::wire_capture_key(key);
    }
    if APP_CONFIG.read().profile_startup() {
        eprintln!(
            "startup timestamp was {}",
            START_TIME.format("%s.%f %Y-%m-%d %H:%M:%S")
        );
    }
    generate_profile_output!("configuration loaded");

    // First-launch desktop integration: a `cargo install`ed binary
    // ships no .desktop entry, so Tensaku wouldn't appear in launchers.
    // Do it silently on the first normal launch — best-effort, never
    // blocks startup. --install-desktop stays the explicit, verbose path.
    desktop_install::ensure_first_launch();

    // Manual/cargo-install recovery: if an Omarchy session has no packaged
    // tensaku-edit adapter, place a user-local copy once. Current Omarchy
    // package installs already provide and select the wrapper by default.
    omarchy_wrapper::ensure_first_launch();

    // Keep an already-recorded system shortcut pointed at the stable capture
    // launcher. In particular, migrate bindings that were recorded while a
    // local `target/debug` build happened to be running.
    hypr_bind::reconcile_saved_shortcut();

    if APP_CONFIG.read().capture() {
        return run_region_capture();
    }

    if APP_CONFIG.read().scroll_capture() {
        return match run_capture_flow(true) {
            Err(e) => {
                eprintln!("Error: {e}");
                Err(e)
            }
            ok => ok,
        };
    }

    if APP_CONFIG.read().auto_scroll_test() {
        return match scroll_capture::auto_scroll::smoke_test() {
            Err(e) => {
                eprintln!("Error: {e}");
                Err(e)
            }
            Ok(()) => Ok(()),
        };
    }

    // run the application
    match run_satty() {
        Err(e) => {
            eprintln!("Error: {e}");
            Err(e)
        }
        Ok(v) => Ok(v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_resize_follows_positive_preference() {
        assert!(should_resize_editor_window(
            ContentSizeChangeSource::Crop,
            true
        ));
        assert!(!should_resize_editor_window(
            ContentSizeChangeSource::Crop,
            false
        ));
    }

    #[test]
    fn canvas_resize_is_never_suppressed_by_crop_preference() {
        assert!(should_resize_editor_window(
            ContentSizeChangeSource::Canvas,
            false
        ));
        assert!(should_resize_editor_window(
            ContentSizeChangeSource::Canvas,
            true
        ));
    }
}
