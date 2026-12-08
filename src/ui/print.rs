//! Print dialog — place the finished image on a sheet, then hand the
//! job to the system print dialog.
//!
//! This window owns the *placement*: paper, orientation, margins,
//! scaling, rotation and position. Printer, copies and quality stay
//! with `gtk::PrintOperation`'s own dialog, which opens on Print. The
//! placement is recomputed at draw time from the page the print dialog
//! actually settles on, so switching paper there still lands correctly
//! on the sheet.

use std::cell::{Cell, RefCell};
use std::f64::consts::FRAC_PI_2;
use std::rc::{Rc, Weak};

use relm4::gtk;
use relm4::gtk::cairo;
use relm4::gtk::gdk;
use relm4::gtk::gdk::prelude::GdkCairoContextExt;
use relm4::gtk::gdk_pixbuf::{Colorspace, InterpType, Pixbuf};
use relm4::gtk::prelude::*;
use relm4::gtk::{PageOrientation, PageSetup, PaperSize, PrintSettings, Unit};

use crate::configuration::APP_CONFIG;
use crate::notification::log_result;

/// Screenshot pixels are screen pixels and the desktop draws at 96 dpi,
/// so "100 %" puts the image on paper at the size it had on screen.
const REFERENCE_DPI: f64 = 96.0;
const PT_PER_MM: f64 = 72.0 / 25.4;

/// The preview redraws on every option change; resampling a full 4K
/// screenshot each time is wasted work, so it draws from a copy capped
/// at this edge length. The print job gets the full-size print copy.
const PREVIEW_MAX_EDGE: i32 = 1600;

/// The longest side the copy that goes to the printer may have. Cairo
/// refuses to create an image surface with a side over 32,767 pixels,
/// and a long scroll capture easily has one; handed such an image, the
/// print job drew nothing at all. The limit here sits under cairo's on
/// purpose: a raster target cannot sample a source that reaches right
/// up to it (its coordinates are 16.16 fixed point) and paints nothing,
/// with no error to catch. Measured, 32,767 fails at every scale and
/// 32,000 works down to a target 64 pixels long. See `cairo_safe_size`.
const PRINT_MAX_EDGE: i32 = 32_000;

/// Half of a spin button's last displayed digit. A `GtkSpinButton`
/// re-snaps its value to the shown precision whenever focus leaves it
/// and emits `value-changed` doing so, which would otherwise read as
/// the user typing a size and flip the mode to `Fit::Custom` just for
/// tabbing past the field. A change smaller than this is that echo.
const SPIN_EPSILON: f64 = 0.05;

/// Keep a dragged image at least this many points on the sheet — one
/// parked entirely off-page prints a blank sheet with no hint why.
const MIN_ON_PAGE: f64 = 20.0;

thread_local! {
    /// Printer, copies and quality carry across prints in one session;
    /// the GTK print dialog itself starts from scratch every time.
    static LAST_SETTINGS: RefCell<Option<PrintSettings>> = const { RefCell::new(None) };
    /// Same for the sheet — re-opening Print should not throw away the
    /// paper and margin the user just set up. The margin is the one in
    /// the panel, kept beside the page setup rather than written into
    /// it: the setup's own margins are what `margin_after_page_setup`
    /// reads a change of paper from.
    static LAST_SHEET: RefCell<Option<(PageSetup, f64)>> = const { RefCell::new(None) };
}

/// Keep the sheet as it is now for the next time the dialog opens.
fn remember_sheet(layout: &Layout) {
    LAST_SHEET.with(|slot| *slot.borrow_mut() = Some((layout.page.copy(), layout.image.margin_mm)));
}

/// The page setup and margin last kept by `remember_sheet`, if any.
fn remembered_sheet() -> Option<(PageSetup, f64)> {
    LAST_SHEET.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|(page, margin_mm)| (page.copy(), *margin_mm))
    })
}

/// How the image is sized against the printable area.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// Largest size that fits entirely inside the margins.
    Page,
    /// Cover the printable area; the overflowing edges are clipped.
    Fill,
    /// 100 % — one image pixel per 1/96 inch of paper.
    Actual,
    /// Whatever the scale / width / height fields say.
    Custom,
}

impl Fit {
    const LABELS: [&'static str; 4] = ["Fit to page", "Fill page", "Actual size", "Custom"];

    fn index(self) -> u32 {
        match self {
            Self::Page => 0,
            Self::Fill => 1,
            Self::Actual => 2,
            Self::Custom => 3,
        }
    }

    fn from_index(index: u32) -> Self {
        match index {
            1 => Self::Fill,
            2 => Self::Actual,
            3 => Self::Custom,
            _ => Self::Page,
        }
    }
}

/// Where the image goes on a sheet of a given size. Holds no GTK
/// object, so the geometry stands on its own — the page it is measured
/// against is always passed in, which is also what lets the printed
/// page use the paper the print dialog settled on rather than the one
/// the preview was drawn with.
#[derive(Clone)]
struct Placement {
    /// One margin on all four sides, in millimeters. `PageSetup`
    /// carries four, but a single spin button that means what it says
    /// beats four defaults the preview would silently disagree with.
    /// It starts at the page setup's largest side, which keeps the
    /// image clear of every margin that setup asks for; from there it
    /// is the user's, and stays what they typed until a page setup
    /// asks for something else (see `margin_after_page_setup`).
    margin_mm: f64,
    fit: Fit,
    /// 1.0 = the image at `REFERENCE_DPI`. Only read for `Fit::Custom`.
    scale: f64,
    /// Turn the image 90° clockwise on the sheet (the paper keeps its
    /// own orientation).
    rotate: bool,
    /// Top-left corner on the page, in points. `None` = follow `align`.
    offset: Option<(f64, f64)>,
    /// Horizontal and vertical alignment inside the printable area:
    /// 0.0 = start, 0.5 = center, 1.0 = end.
    align: (f64, f64),
    image_px: (f64, f64),
}

impl Placement {
    /// The printable rectangle (x, y, width, height) in points.
    fn area(&self, page_w: f64, page_h: f64) -> (f64, f64, f64, f64) {
        let margin = self.margin_mm * PT_PER_MM;
        (
            margin,
            margin,
            (page_w - 2.0 * margin).max(1.0),
            (page_h - 2.0 * margin).max(1.0),
        )
    }

    /// The image at 100 %, in points, with rotation applied.
    fn natural(&self) -> (f64, f64) {
        let (w, h) = self.image_px;
        let (w, h) = if self.rotate { (h, w) } else { (w, h) };
        (w * 72.0 / REFERENCE_DPI, h * 72.0 / REFERENCE_DPI)
    }

    fn scale_for(&self, page_w: f64, page_h: f64) -> f64 {
        let (nw, nh) = self.natural();
        if nw <= 0.0 || nh <= 0.0 {
            return 1.0;
        }
        let (_, _, aw, ah) = self.area(page_w, page_h);
        match self.fit {
            Fit::Page => (aw / nw).min(ah / nh),
            Fit::Fill => (aw / nw).max(ah / nh),
            Fit::Actual => 1.0,
            Fit::Custom => self.scale,
        }
    }

    /// Where the image lands on the page: (x, y, width, height) in points.
    fn image_rect(&self, page_w: f64, page_h: f64) -> (f64, f64, f64, f64) {
        let scale = self.scale_for(page_w, page_h);
        let (nw, nh) = self.natural();
        let (w, h) = (nw * scale, nh * scale);
        let (ax, ay, aw, ah) = self.area(page_w, page_h);
        let (x, y) = match self.offset {
            Some(offset) => offset,
            None => (ax + (aw - w) * self.align.0, ay + (ah - h) * self.align.1),
        };
        (x, y, w, h)
    }

    fn clamp_offset(&mut self, page_w: f64, page_h: f64) {
        let Some((x, y)) = self.offset else { return };
        let (pw, ph) = (page_w, page_h);
        let (_, _, w, h) = self.image_rect(pw, ph);
        self.offset = Some((
            x.clamp(MIN_ON_PAGE - w, (pw - MIN_ON_PAGE).max(MIN_ON_PAGE - w)),
            y.clamp(MIN_ON_PAGE - h, (ph - MIN_ON_PAGE).max(MIN_ON_PAGE - h)),
        ));
    }

    /// Dots per inch the printer is asked for at the current size.
    fn effective_dpi(&self, page_w: f64, page_h: f64) -> f64 {
        let (_, _, w, _) = self.image_rect(page_w, page_h);
        if w <= 0.0 {
            return 0.0;
        }
        let px = if self.rotate {
            self.image_px.1
        } else {
            self.image_px.0
        };
        px / (w / 72.0)
    }
}

/// A `Placement` bound to the sheet it is currently shown on. Cloned
/// into the print operation, so the dialog may close while the job runs.
#[derive(Clone)]
struct Layout {
    page: PageSetup,
    image: Placement,
}

impl Layout {
    fn page_size(&self) -> (f64, f64) {
        (
            self.page.paper_width(Unit::Points),
            self.page.paper_height(Unit::Points),
        )
    }

    fn clamp_offset(&mut self) {
        let (pw, ph) = self.page_size();
        self.image.clamp_offset(pw, ph);
    }
}

/// The widest margin the page setup asks for, in millimeters —
/// applied to all four sides. Shrinking any side to match a narrower
/// one could push the image into the printer's unprintable border.
fn uniform_margin(page: &PageSetup) -> f64 {
    [
        page.top_margin(Unit::Mm),
        page.right_margin(Unit::Mm),
        page.bottom_margin(Unit::Mm),
        page.left_margin(Unit::Mm),
    ]
    .into_iter()
    .fold(0.0, f64::max)
}

/// The margin to carry on with once Page Setup has returned.
///
/// `asked_before` and `asked_after` are the widest margin the page
/// setup itself asked for going in and coming out. Cancelling hands
/// back the setup it was given, and so does accepting it as it was; in
/// both cases the margin typed in the panel stands. Only a setup that
/// now asks for a different margin — other paper, usually — replaces
/// it.
fn margin_after_page_setup(typed: f64, asked_before: f64, asked_after: f64) -> f64 {
    if (asked_after - asked_before).abs() < SPIN_EPSILON {
        typed
    } else {
        asked_after
    }
}

/// Paper is white, and print backends vary in how they handle an alpha
/// channel; compositing here keeps that out of the job entirely.
fn flatten_on_white(image: &Pixbuf) -> Pixbuf {
    if !image.has_alpha() {
        return image.clone();
    }
    let Some(opaque) = Pixbuf::new(Colorspace::Rgb, false, 8, image.width(), image.height()) else {
        return image.clone();
    };
    opaque.fill(0xffffffff);
    image.composite(
        &opaque,
        0,
        0,
        image.width(),
        image.height(),
        0.0,
        0.0,
        1.0,
        1.0,
        InterpType::Nearest,
        255,
    );
    opaque
}

/// The size at which a `width` × `height` image can be handed to cairo:
/// unchanged when both sides fit `PRINT_MAX_EDGE`, otherwise scaled
/// down with the aspect ratio kept, so that the longer side is exactly
/// that limit.
fn cairo_safe_size(width: i32, height: i32) -> (i32, i32) {
    let longest = width.max(height);
    if longest <= PRINT_MAX_EDGE {
        return (width, height);
    }
    let factor = f64::from(PRINT_MAX_EDGE) / f64::from(longest);
    let scaled = |side: i32| ((f64::from(side) * factor).round() as i32).clamp(1, PRINT_MAX_EDGE);
    (scaled(width), scaled(height))
}

/// The image as the print job gets it: small enough for cairo, and
/// flattened onto white. Scaling comes first so the flattening works
/// on the smaller copy. Nothing visible is lost to it — even on a
/// sheet a metre long, 32,000 pixels is over 800 to the inch.
fn print_copy(image: &Pixbuf) -> Result<Pixbuf, String> {
    let (width, height) = (image.width(), image.height());
    let (safe_width, safe_height) = cairo_safe_size(width, height);
    if (safe_width, safe_height) == (width, height) {
        return Ok(flatten_on_white(image));
    }
    let scaled = image
        .scale_simple(safe_width, safe_height, InterpType::Bilinear)
        .ok_or_else(|| {
            format!(
                "The image is {width} × {height} pixels, more than can be printed in one \
                 piece, and there was not enough memory to scale it down."
            )
        })?;
    Ok(flatten_on_white(&scaled))
}

fn preview_copy(image: &Pixbuf) -> Pixbuf {
    let (w, h) = (image.width(), image.height());
    let longest = w.max(h);
    if longest <= PREVIEW_MAX_EDGE || longest <= 0 {
        return image.clone();
    }
    let factor = f64::from(PREVIEW_MAX_EDGE) / f64::from(longest);
    let scaled_w = ((f64::from(w) * factor).round() as i32).max(1);
    let scaled_h = ((f64::from(h) * factor).round() as i32).max(1);
    image
        .scale_simple(scaled_w, scaled_h, InterpType::Bilinear)
        .unwrap_or_else(|| image.clone())
}

/// Paint `image` into the (x, y, w, h) rectangle, optionally rotated a
/// quarter turn and clipped to `clip`. Shared by the preview and the
/// printed page so what is on screen is what comes out of the printer.
///
/// An error means nothing was painted. Cairo does not fail at the call
/// that went wrong: a source it could not take leaves the context in an
/// error state, which the fill then reports.
fn draw_image(
    cr: &cairo::Context,
    image: &Pixbuf,
    place: (f64, f64, f64, f64),
    rotate: bool,
    clip: Option<(f64, f64, f64, f64)>,
) -> Result<(), cairo::Error> {
    let (x, y, w, h) = place;
    let (iw, ih) = (f64::from(image.width()), f64::from(image.height()));
    if iw <= 0.0 || ih <= 0.0 || w <= 0.0 || h <= 0.0 {
        return Ok(());
    }
    cr.save()?;
    if let Some((cx, cy, cw, ch)) = clip {
        cr.rectangle(cx, cy, cw, ch);
        cr.clip();
    }
    if rotate {
        // Pivot around the target rectangle's top-right corner: after a
        // clockwise quarter turn the image's own width runs down the
        // page, so it spans `h`, and its height spans `w`.
        cr.translate(x + w, y);
        cr.rotate(FRAC_PI_2);
        cr.scale(h / iw, w / ih);
    } else {
        cr.translate(x, y);
        cr.scale(w / iw, h / ih);
    }
    cr.set_source_pixbuf(image, 0.0, 0.0);
    cr.source().set_filter(cairo::Filter::Good);
    cr.rectangle(0.0, 0.0, iw, ih);
    cr.fill()?;
    cr.restore()
}

struct Ui {
    layout: RefCell<Layout>,
    /// True while `refresh` writes the widgets from the layout, so the
    /// value-changed handlers don't read their own echo back.
    syncing: Cell<bool>,
    /// Page origin and scale of the last preview draw, in widget
    /// coordinates. The drag handler converts pointer motion with it.
    view: Cell<(f64, f64, f64)>,
    drag_start: Cell<(f64, f64)>,
    /// Runs once, when the job has been handed over. Closing the dialog
    /// any other way drops it unrun.
    on_printed: RefCell<Option<Box<dyn FnOnce()>>>,
    preview: gtk::DrawingArea,
    preview_image: Pixbuf,
    print_image: Pixbuf,
    paper_button: gtk::Button,
    orientation: gtk::DropDown,
    fit: gtk::DropDown,
    scale: gtk::SpinButton,
    width_mm: gtk::SpinButton,
    height_mm: gtk::SpinButton,
    margin: gtk::SpinButton,
    rotate: gtk::ToggleButton,
    align_buttons: Vec<gtk::ToggleButton>,
    info: gtk::Label,
}

/// Push the layout into every control and repaint the sheet. The single
/// direction — layout to widgets, never widget to widget — is what
/// keeps the four coupled size fields (fit, scale, width, height) from
/// chasing each other.
fn refresh(ui: &Rc<Ui>) {
    ui.syncing.set(true);
    {
        let layout = ui.layout.borrow();
        let (pw, ph) = layout.page_size();
        let (_, _, w, h) = layout.image.image_rect(pw, ph);

        ui.fit.set_selected(layout.image.fit.index());
        ui.scale.set_value(layout.image.scale_for(pw, ph) * 100.0);
        ui.width_mm.set_value(w / PT_PER_MM);
        ui.height_mm.set_value(h / PT_PER_MM);
        ui.margin.set_value(layout.image.margin_mm);
        ui.rotate.set_active(layout.image.rotate);
        ui.orientation
            .set_selected(match layout.page.orientation() {
                PageOrientation::Landscape | PageOrientation::ReverseLandscape => 1,
                _ => 0,
            });
        ui.paper_button.set_label(&format!(
            "{} — {:.0} × {:.0} mm",
            layout.page.paper_size().display_name(),
            layout.page.paper_width(Unit::Mm),
            layout.page.paper_height(Unit::Mm),
        ));

        for (index, button) in ui.align_buttons.iter().enumerate() {
            let anchor = ((index % 3) as f64 * 0.5, (index / 3) as f64 * 0.5);
            button.set_active(layout.image.offset.is_none() && layout.image.align == anchor);
        }

        // The dpi is about what the printer is sent, and for an image
        // too long for cairo that is a smaller copy (see `print_copy`).
        // For every other image the two are the same size.
        let sent = f64::from(ui.print_image.width().max(ui.print_image.height()))
            / layout.image.image_px.0.max(layout.image.image_px.1);
        ui.info.set_label(&format!(
            "{:.0} × {:.0} px  →  {:.1} × {:.1} mm at {:.0} dpi",
            layout.image.image_px.0,
            layout.image.image_px.1,
            w / PT_PER_MM,
            h / PT_PER_MM,
            layout.image.effective_dpi(pw, ph) * sent,
        ));
    }
    ui.syncing.set(false);
    ui.preview.queue_draw();
}

fn draw_preview(ui: &Rc<Ui>, cr: &cairo::Context, width: i32, height: i32) {
    let layout = ui.layout.borrow();
    let (pw, ph) = layout.page_size();
    if pw <= 0.0 || ph <= 0.0 {
        return;
    }
    let pad = 20.0;
    let avail_w = (f64::from(width) - 2.0 * pad).max(1.0);
    let avail_h = (f64::from(height) - 2.0 * pad).max(1.0);
    let scale = (avail_w / pw).min(avail_h / ph);
    let origin_x = (f64::from(width) - pw * scale) / 2.0;
    let origin_y = (f64::from(height) - ph * scale) / 2.0;
    ui.view.set((origin_x, origin_y, scale));

    let _ = cr.save();
    cr.translate(origin_x, origin_y);
    cr.scale(scale, scale);

    // The sheet: a soft drop shadow, white paper, then the image. Paper
    // is white in either theme — it is paper, not a UI surface.
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.18);
    cr.rectangle(3.0 / scale, 3.0 / scale, pw, ph);
    let _ = cr.fill();
    cr.set_source_rgb(1.0, 1.0, 1.0);
    cr.rectangle(0.0, 0.0, pw, ph);
    let _ = cr.fill();

    let place = layout.image.image_rect(pw, ph);
    let clip = (layout.image.fit == Fit::Fill).then(|| layout.image.area(pw, ph));
    // The preview copy is far inside cairo's limits, and a draw function
    // has nobody to report to; the next redraw is the retry.
    let _ = draw_image(cr, &ui.preview_image, place, layout.image.rotate, clip);

    let (ax, ay, aw, ah) = layout.image.area(pw, ph);
    cr.set_line_width(1.0 / scale);
    cr.set_dash(&[5.0 / scale, 4.0 / scale], 0.0);
    cr.set_source_rgba(0.25, 0.5, 0.95, 0.7);
    cr.rectangle(ax, ay, aw, ah);
    let _ = cr.stroke();
    cr.set_dash(&[], 0.0);

    cr.set_source_rgba(0.0, 0.0, 0.0, 0.45);
    cr.rectangle(0.0, 0.0, pw, ph);
    let _ = cr.stroke();
    let _ = cr.restore();
}

/// Where the page callback leaves the error when it could not draw: it
/// has no return value to put one in. Read once the operation has run.
type DrawFailure = Rc<Cell<Option<cairo::Error>>>;

/// Build the one-page job. Split out from `run_print` so the export
/// test drives the exact same drawing code the printer gets.
fn build_operation(layout: &Layout, image: &Pixbuf) -> (gtk::PrintOperation, DrawFailure) {
    let operation = gtk::PrintOperation::new();
    operation.set_n_pages(1);
    operation.set_unit(Unit::Points);
    // Lay out against the full sheet and apply our own margins, rather
    // than letting GTK inset the context by the page setup's margins on
    // top of the ones the preview already accounted for.
    operation.set_use_full_page(true);
    operation.set_embed_page_setup(true);
    operation.set_job_name("Tensaku screenshot");
    operation.set_default_page_setup(Some(&layout.page));

    let draw_failure = DrawFailure::default();
    let draw_layout = layout.clone();
    let draw_image_source = image.clone();
    let failure = draw_failure.clone();
    operation.connect_draw_page(move |operation, context, _| {
        let cr = context.cairo_context();
        // The print dialog may have moved the job onto different paper,
        // so lay out against what it settled on rather than the preview.
        let (pw, ph) = (context.width(), context.height());
        let place = draw_layout.image.image_rect(pw, ph);
        let clip = (draw_layout.image.fit == Fit::Fill).then(|| draw_layout.image.area(pw, ph));
        let drawn = draw_image(
            &cr,
            &draw_image_source,
            place,
            draw_layout.image.rotate,
            clip,
        );
        if let Err(error) = drawn {
            // The page is empty. Stop the job rather than send the
            // printer a blank sheet; whoever ran it reports the error.
            failure.set(Some(error));
            operation.cancel();
        }
    });

    (operation, draw_failure)
}

/// Answer the system dialog's Preview button from here. The flag that
/// comes back says whether the button was used.
///
/// The button comes back from the dialog as `Apply`, exactly like a
/// print. This signal is what tells the two apart: the operation emits
/// it for a preview and never for a print.
///
/// GTK's own handler is not left to run. It draws the page into a
/// temporary PDF and opens that in an external viewer, and GTK 4.24.2
/// frees the PDF's surface twice on the way (`preview_print_idle_done`
/// destroys it after `launch_preview` already has). On a cairo built
/// with assertions that aborts the app, and the annotations with it; a
/// bare GTK program with a print dialog dies the same way. Nothing is
/// lost by answering here instead: the dialog this was opened from is
/// the preview. So the preview is ended as soon as GTK has it ready,
/// nothing is drawn, and the user is back in front of our own.
fn end_previews_here(operation: &gtk::PrintOperation) -> Rc<Cell<bool>> {
    let previewed = Rc::new(Cell::new(false));
    {
        let previewed = previewed.clone();
        operation.connect_preview(move |_, _, context, _| {
            previewed.set(true);
            // GTK insists on a cairo context for a preview it does not
            // run itself, even though nothing is drawn on this one.
            let throwaway = cairo::ImageSurface::create(cairo::Format::Rgb24, 1, 1)
                .and_then(|surface| cairo::Context::new(&surface));
            match throwaway {
                Ok(cr) => {
                    context.set_cairo_context(&cr, 72.0, 72.0);
                    true
                }
                // Out of memory for a single pixel: nothing left to do
                // here but let GTK try.
                Err(_) => false,
            }
        });
    }
    operation.connect_ready(|preview, _| preview.end_preview());
    previewed
}

/// Run the system print dialog and, if the user confirms, the job.
/// Returns true when a job was sent — to a printer or, with Print to
/// File, to a file — and false for everything else, the dialog's own
/// Preview button included.
fn run_print(parent: &gtk::Window, layout: &Layout, image: &Pixbuf) -> bool {
    let (operation, draw_failure) = build_operation(layout, image);
    if let Some(settings) = LAST_SETTINGS.with(|settings| settings.borrow().clone()) {
        operation.set_print_settings(Some(&settings));
    }

    let previewed = end_previews_here(&operation);

    let outcome = operation.run(gtk::PrintOperationAction::PrintDialog, Some(parent));

    if let Some(settings) = operation.print_settings() {
        LAST_SETTINGS.with(|slot| *slot.borrow_mut() = Some(settings));
    }
    remember_sheet(layout);

    // Checked before the result: a page that could not be drawn cancels
    // the job, which on its own would read as the user backing out.
    if let Some(error) = draw_failure.get() {
        show_error(
            Some(parent),
            &format!("The page could not be drawn: {error}."),
        );
        return false;
    }

    match outcome {
        // The dialog's Preview button, not a print: say nothing and
        // leave our own dialog open, since the print is still to come.
        Ok(gtk::PrintOperationResult::Apply | gtk::PrintOperationResult::InProgress)
            if previewed.get() =>
        {
            false
        }
        Ok(gtk::PrintOperationResult::Apply | gtk::PrintOperationResult::InProgress) => {
            // True for a file as much as for a printer.
            log_result(
                "Print job sent.",
                !APP_CONFIG.read().disable_notifications(),
            );
            true
        }
        Ok(_) => false,
        Err(error) => {
            show_error(Some(parent), &error.to_string());
            false
        }
    }
}

/// Tell the user the image was not printed, and why. Every way a print
/// can fail ends here, so none of them fails quietly.
fn show_error(parent: Option<&gtk::Window>, detail: &str) {
    eprintln!("Printing failed: {detail}");
    let message = gtk::MessageDialog::builder()
        .modal(true)
        .message_type(gtk::MessageType::Error)
        .buttons(gtk::ButtonsType::Ok)
        .text("Could not print the image")
        .secondary_text(detail)
        .build();
    message.set_transient_for(parent);
    message.connect_response(|dialog, _| dialog.close());
    message.present();
}

fn labeled_row(label: &str, control: &impl IsA<gtk::Widget>) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let text = gtk::Label::builder()
        .label(label)
        .halign(gtk::Align::Start)
        .hexpand(true)
        .build();
    row.append(&text);
    row.append(control);
    row
}

fn section(title: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(title)
        .halign(gtk::Align::Start)
        .margin_top(6)
        .build();
    label.add_css_class("title-4");
    label
}

/// Open the print preview for `image`, parented on `parent`.
///
/// `on_printed` runs once the job has been handed to the system print
/// dialog and sent. It does not run when the preview is closed without
/// printing, so whatever the caller queues behind a print waits for a
/// print that actually happened.
pub fn open(image: &Pixbuf, parent: Option<&gtk::Window>, on_printed: impl FnOnce() + 'static) {
    match build(image, parent, on_printed) {
        Ok((window, _)) => window.present(),
        Err(detail) => show_error(parent, &detail),
    }
}

/// Build the dialog without showing it. Also returns a weak handle on
/// its state, which is how the teardown test sees that closing the
/// window frees everything.
fn build(
    image: &Pixbuf,
    parent: Option<&gtk::Window>,
    on_printed: impl FnOnce() + 'static,
) -> Result<(gtk::Window, Weak<Ui>), String> {
    let print_image = print_copy(image)?;
    let preview_image = preview_copy(&print_image);
    // The layout works from the image's own size, not the print copy's:
    // Actual size and the readout are about the image the user has.
    let image_px = (f64::from(image.width()), f64::from(image.height()));

    let (page, margin_mm) = remembered_sheet().unwrap_or_else(|| {
        let setup = PageSetup::new();
        setup.set_paper_size_and_default_margins(&PaperSize::new(None));
        // A wide screenshot on portrait paper wastes half the sheet;
        // start from the orientation that matches the image and let the
        // user override it. Only on the first open — after that the
        // remembered sheet wins.
        if image_px.0 > image_px.1 {
            setup.set_orientation(PageOrientation::Landscape);
        }
        let margin_mm = uniform_margin(&setup);
        (setup, margin_mm)
    });

    let layout = Layout {
        page: page.clone(),
        image: Placement {
            margin_mm,
            fit: Fit::Page,
            scale: 1.0,
            rotate: false,
            offset: None,
            align: (0.5, 0.5),
            image_px,
        },
    };

    let window = gtk::Window::builder()
        .title("Print")
        .modal(true)
        .destroy_with_parent(true)
        .default_width(900)
        .default_height(720)
        .build();
    if let Some(parent) = parent {
        window.set_transient_for(Some(parent));
    }

    let preview = gtk::DrawingArea::builder()
        .hexpand(true)
        .vexpand(true)
        .content_width(400)
        .content_height(440)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .tooltip_text("Drag the image to place it on the sheet")
        .build();

    let paper_button = gtk::Button::builder().hexpand(true).build();
    let orientation = gtk::DropDown::from_strings(&["Portrait", "Landscape"]);
    let fit = gtk::DropDown::from_strings(&Fit::LABELS);
    let scale = gtk::SpinButton::with_range(1.0, 2000.0, 5.0);
    scale.set_digits(1);
    let width_mm = gtk::SpinButton::with_range(1.0, 5000.0, 1.0);
    width_mm.set_digits(1);
    let height_mm = gtk::SpinButton::with_range(1.0, 5000.0, 1.0);
    height_mm.set_digits(1);
    let margin = gtk::SpinButton::with_range(0.0, 100.0, 1.0);
    margin.set_digits(1);
    let rotate = gtk::ToggleButton::with_label("Rotate 90°");
    let info = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .xalign(0.0)
        .build();
    info.add_css_class("dim-label");

    // Nine anchors, laid out the way they sit on the sheet.
    let align_grid = gtk::Grid::builder()
        .row_spacing(4)
        .column_spacing(4)
        .halign(gtk::Align::End)
        .build();
    let mut align_buttons = Vec::with_capacity(9);
    for (index, glyph) in ["↖", "↑", "↗", "←", "•", "→", "↙", "↓", "↘"]
        .into_iter()
        .enumerate()
    {
        let button = gtk::ToggleButton::builder()
            .label(glyph)
            .width_request(34)
            .height_request(30)
            .build();
        align_grid.attach(&button, (index % 3) as i32, (index / 3) as i32, 1, 1);
        align_buttons.push(button);
    }

    let ui = Rc::new(Ui {
        layout: RefCell::new(layout),
        syncing: Cell::new(false),
        view: Cell::new((0.0, 0.0, 1.0)),
        drag_start: Cell::new((0.0, 0.0)),
        on_printed: RefCell::new(Some(Box::new(on_printed))),
        preview: preview.clone(),
        preview_image,
        print_image,
        paper_button: paper_button.clone(),
        orientation: orientation.clone(),
        fit: fit.clone(),
        scale: scale.clone(),
        width_mm: width_mm.clone(),
        height_mm: height_mm.clone(),
        margin: margin.clone(),
        rotate: rotate.clone(),
        align_buttons: align_buttons.clone(),
        info: info.clone(),
    });

    // --- controls -------------------------------------------------
    let controls = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .width_request(300)
        .build();

    controls.append(&section("Paper"));
    controls.append(&paper_button);
    controls.append(&labeled_row("Orientation", &orientation));
    controls.append(&labeled_row("Margin (mm)", &margin));

    controls.append(&section("Size"));
    controls.append(&labeled_row("Scaling", &fit));
    controls.append(&labeled_row("Scale (%)", &scale));
    controls.append(&labeled_row("Width (mm)", &width_mm));
    controls.append(&labeled_row("Height (mm)", &height_mm));
    controls.append(&labeled_row("Image", &rotate));

    controls.append(&section("Position"));
    controls.append(&labeled_row("Anchor", &align_grid));
    controls.append(&info);

    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_width(true)
        .child(&controls)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    content.set_vexpand(true);
    content.append(&preview);
    content.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    content.append(&scroller);

    let cancel_button = gtk::Button::with_label("Cancel");
    let print_button = gtk::Button::with_label("Print…");
    print_button.add_css_class("suggested-action");
    let actions = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(16)
        .margin_end(16)
        .halign(gtk::Align::End)
        .build();
    actions.append(&cancel_button);
    actions.append(&print_button);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&content);
    root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    root.append(&actions);
    window.set_child(Some(&root));

    // --- behavior -------------------------------------------------
    // The `Ui` holds the widgets, so a handler on one of them that held
    // the `Ui` back would be a cycle keeping the whole dialog — and the
    // full-size image — alive after it closed. Every handler takes a
    // weak reference instead, to the `Ui` and to the window alike; the
    // one strong reference is the window's own, further down.
    {
        let ui = Rc::downgrade(&ui);
        preview.set_draw_func(move |_, cr, width, height| {
            if let Some(ui) = ui.upgrade() {
                draw_preview(&ui, cr, width, height);
            }
        });
    }

    let drag = gtk::GestureDrag::new();
    {
        let ui = Rc::downgrade(&ui);
        drag.connect_drag_begin(move |_, _, _| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let start = {
                let layout = ui.layout.borrow();
                let (pw, ph) = layout.page_size();
                let (x, y, _, _) = layout.image.image_rect(pw, ph);
                (x, y)
            };
            ui.drag_start.set(start);
        });
    }
    {
        let ui = Rc::downgrade(&ui);
        drag.connect_drag_update(move |_, dx, dy| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let (_, _, scale) = ui.view.get();
            if scale <= 0.0 {
                return;
            }
            let (start_x, start_y) = ui.drag_start.get();
            {
                let mut layout = ui.layout.borrow_mut();
                layout.image.offset = Some((start_x + dx / scale, start_y + dy / scale));
                layout.clamp_offset();
            }
            refresh(&ui);
        });
    }
    preview.add_controller(drag);

    {
        let ui = Rc::downgrade(&ui);
        let window = window.downgrade();
        paper_button.connect_clicked(move |_| {
            let (Some(ui), Some(window)) = (ui.upgrade(), window.upgrade()) else {
                return;
            };
            let settings = LAST_SETTINGS
                .with(|slot| slot.borrow().clone())
                .unwrap_or_default();
            let current = ui.layout.borrow().page.copy();
            let updated =
                gtk::print_run_page_setup_dialog(Some(&window), Some(&current), &settings);
            {
                let mut layout = ui.layout.borrow_mut();
                layout.image.margin_mm = margin_after_page_setup(
                    layout.image.margin_mm,
                    uniform_margin(&current),
                    uniform_margin(&updated),
                );
                layout.page = updated;
                layout.clamp_offset();
            }
            refresh(&ui);
        });
    }

    {
        let ui = Rc::downgrade(&ui);
        orientation.connect_selected_notify(move |dropdown| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            if ui.syncing.get() {
                return;
            }
            {
                let mut layout = ui.layout.borrow_mut();
                layout.page.set_orientation(if dropdown.selected() == 1 {
                    PageOrientation::Landscape
                } else {
                    PageOrientation::Portrait
                });
                // The sheet changed shape under it; re-anchor rather
                // than leave the image hanging off the new edge.
                layout.image.offset = None;
            }
            refresh(&ui);
        });
    }

    {
        let ui = Rc::downgrade(&ui);
        fit.connect_selected_notify(move |dropdown| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            if ui.syncing.get() {
                return;
            }
            {
                let mut layout = ui.layout.borrow_mut();
                let (pw, ph) = layout.page_size();
                // Switching *to* Custom keeps the size it had, so the
                // image doesn't jump the moment the mode changes.
                let current = layout.image.scale_for(pw, ph);
                layout.image.fit = Fit::from_index(dropdown.selected());
                if layout.image.fit == Fit::Custom {
                    layout.image.scale = current;
                }
                layout.image.offset = None;
            }
            refresh(&ui);
        });
    }

    {
        let ui = Rc::downgrade(&ui);
        scale.connect_value_changed(move |spin| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            if ui.syncing.get() {
                return;
            }
            {
                let mut layout = ui.layout.borrow_mut();
                let (pw, ph) = layout.page_size();
                if (spin.value() - layout.image.scale_for(pw, ph) * 100.0).abs() < SPIN_EPSILON {
                    return;
                }
                layout.image.fit = Fit::Custom;
                layout.image.scale = (spin.value() / 100.0).max(0.001);
                layout.clamp_offset();
            }
            refresh(&ui);
        });
    }

    {
        let ui = Rc::downgrade(&ui);
        width_mm.connect_value_changed(move |spin| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            if ui.syncing.get() {
                return;
            }
            {
                let mut layout = ui.layout.borrow_mut();
                let (pw, ph) = layout.page_size();
                let (_, _, shown, _) = layout.image.image_rect(pw, ph);
                if (spin.value() - shown / PT_PER_MM).abs() < SPIN_EPSILON {
                    return;
                }
                let (nw, _) = layout.image.natural();
                if nw > 0.0 {
                    layout.image.fit = Fit::Custom;
                    layout.image.scale = (spin.value() * PT_PER_MM / nw).max(0.001);
                    layout.clamp_offset();
                }
            }
            refresh(&ui);
        });
    }

    {
        let ui = Rc::downgrade(&ui);
        height_mm.connect_value_changed(move |spin| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            if ui.syncing.get() {
                return;
            }
            {
                let mut layout = ui.layout.borrow_mut();
                let (pw, ph) = layout.page_size();
                let (_, _, _, shown) = layout.image.image_rect(pw, ph);
                if (spin.value() - shown / PT_PER_MM).abs() < SPIN_EPSILON {
                    return;
                }
                let (_, nh) = layout.image.natural();
                if nh > 0.0 {
                    layout.image.fit = Fit::Custom;
                    layout.image.scale = (spin.value() * PT_PER_MM / nh).max(0.001);
                    layout.clamp_offset();
                }
            }
            refresh(&ui);
        });
    }

    {
        let ui = Rc::downgrade(&ui);
        margin.connect_value_changed(move |spin| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            if ui.syncing.get() {
                return;
            }
            {
                let mut layout = ui.layout.borrow_mut();
                if (spin.value() - layout.image.margin_mm).abs() < SPIN_EPSILON {
                    return;
                }
                layout.image.margin_mm = spin.value();
                layout.clamp_offset();
            }
            refresh(&ui);
        });
    }

    {
        let ui = Rc::downgrade(&ui);
        rotate.connect_toggled(move |button| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            if ui.syncing.get() {
                return;
            }
            {
                let mut layout = ui.layout.borrow_mut();
                layout.image.rotate = button.is_active();
                layout.image.offset = None;
            }
            refresh(&ui);
        });
    }

    for (index, button) in align_buttons.iter().enumerate() {
        let ui = Rc::downgrade(&ui);
        let anchor = ((index % 3) as f64 * 0.5, (index / 3) as f64 * 0.5);
        button.connect_toggled(move |button| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            if ui.syncing.get() {
                return;
            }
            // Clicking the active anchor again is a no-op: `refresh`
            // puts it straight back, since one anchor is always in
            // effect unless the image was dragged somewhere custom.
            if button.is_active() {
                let mut layout = ui.layout.borrow_mut();
                layout.image.align = anchor;
                layout.image.offset = None;
            }
            refresh(&ui);
        });
    }

    {
        let window = window.downgrade();
        cancel_button.connect_clicked(move |_| {
            if let Some(window) = window.upgrade() {
                window.close();
            }
        });
    }

    {
        let ui = Rc::downgrade(&ui);
        let window = window.downgrade();
        print_button.connect_clicked(move |_| {
            let (Some(ui), Some(window)) = (ui.upgrade(), window.upgrade()) else {
                return;
            };
            let layout = ui.layout.borrow().clone();
            if run_print(&window, &layout, &ui.print_image) {
                // Taken out first, so the borrow is over before it runs.
                let on_printed = ui.on_printed.borrow_mut().take();
                if let Some(on_printed) = on_printed {
                    on_printed();
                }
                window.close();
            }
        });
    }

    {
        let window_for_keys = window.downgrade();
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if key == gdk::Key::Escape
                && modifiers.is_empty()
                && let Some(window) = window_for_keys.upgrade()
            {
                window.close();
                return gtk::glib::Propagation::Stop;
            }
            gtk::glib::Propagation::Proceed
        });
        window.add_controller(keys);
    }

    // Enter prints, the way it confirms any other dialog. Focus has to
    // start on the button too: a focused button activates itself on
    // Enter, so leaving focus on the first control in the column would
    // hand Enter to Page Setup instead.
    print_button.set_receives_default(true);
    window.set_default_widget(Some(&print_button));
    gtk::prelude::GtkWindowExt::set_focus(&window, Some(&print_button));

    refresh(&ui);

    // The window owns the `Ui`: this handler holds the one strong
    // reference, and gives it up when the window is destroyed — or, if
    // that signal never comes, when GTK frees the handler with the
    // window. Nothing here refers back to the window, so no cycle.
    let weak_ui = Rc::downgrade(&ui);
    let owned_ui = RefCell::new(Some(ui));
    window.connect_destroy(move |_| {
        owned_ui.borrow_mut().take();
    });

    Ok((window, weak_ui))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A4 in points: 595.276 × 841.89.
    const A4_W: f64 = 210.0 * PT_PER_MM;
    const A4_H: f64 = 297.0 * PT_PER_MM;

    /// 10 mm margins and a 1000 × 500 px image.
    fn placement() -> Placement {
        Placement {
            margin_mm: 10.0,
            fit: Fit::Page,
            scale: 1.0,
            rotate: false,
            offset: None,
            align: (0.5, 0.5),
            image_px: (1000.0, 500.0),
        }
    }

    fn mm(points: f64) -> f64 {
        points / PT_PER_MM
    }

    #[test]
    fn fit_modes_size_the_image_against_the_printable_area() {
        let mut image = placement();
        // A4 portrait, 10 mm all round: 190 × 277 mm printable.
        let (ax, ay, aw, ah) = image.area(A4_W, A4_H);
        assert!((mm(ax) - 10.0).abs() < 0.01 && (mm(ay) - 10.0).abs() < 0.01);
        assert!((mm(aw) - 190.0).abs() < 0.01, "{}", mm(aw));
        assert!((mm(ah) - 277.0).abs() < 0.01, "{}", mm(ah));

        // A 2:1 image in a taller area — the width binds, and what is
        // left of the height is split above and below.
        let (x, y, w, h) = image.image_rect(A4_W, A4_H);
        assert!((mm(w) - 190.0).abs() < 0.01, "{}", mm(w));
        assert!((mm(h) - 95.0).abs() < 0.01, "{}", mm(h));
        assert!((mm(x) - 10.0).abs() < 0.01);
        assert!(
            (mm(y) - (10.0 + (277.0 - 95.0) / 2.0)).abs() < 0.01,
            "{}",
            mm(y)
        );

        // Fill covers the area instead, overflowing the other axis.
        image.fit = Fit::Fill;
        let (_, _, w, h) = image.image_rect(A4_W, A4_H);
        assert!((mm(w) - 554.0).abs() < 0.01, "{}", mm(w));
        assert!((mm(h) - 277.0).abs() < 0.01, "{}", mm(h));

        // Actual size: 1000 px at 96 dpi.
        image.fit = Fit::Actual;
        let (_, _, w, _) = image.image_rect(A4_W, A4_H);
        assert!((mm(w) - 1000.0 * 25.4 / 96.0).abs() < 0.01, "{}", mm(w));

        // Custom follows the scale field.
        image.fit = Fit::Custom;
        image.scale = 0.5;
        let (_, _, w, h) = image.image_rect(A4_W, A4_H);
        assert!((mm(w) - 500.0 * 25.4 / 96.0).abs() < 0.01, "{}", mm(w));
        assert!((mm(h) - 250.0 * 25.4 / 96.0).abs() < 0.01, "{}", mm(h));
    }

    #[test]
    fn rotating_swaps_the_binding_side_and_keeps_the_aspect_ratio() {
        let mut image = placement();
        image.rotate = true;
        let (_, _, w, h) = image.image_rect(A4_W, A4_H);
        // The 2:1 image stands on its side, so it reads 1:2 on the page
        // and the binding side flips with it: the 277 mm height now
        // limits the fit, where unrotated the 190 mm width did.
        assert!((mm(h) - 277.0).abs() < 0.01, "{}", mm(h));
        assert!((mm(w) - 138.5).abs() < 0.01, "{}", mm(w));
        assert!((w / h - 0.5).abs() < 0.001);
    }

    #[test]
    fn a_landscape_sheet_prints_the_same_image_larger() {
        let image = placement();
        let (_, _, portrait_w, _) = image.image_rect(A4_W, A4_H);
        let (_, _, landscape_w, _) = image.image_rect(A4_H, A4_W);
        assert!((mm(portrait_w) - 190.0).abs() < 0.01);
        assert!(
            (mm(landscape_w) - 277.0).abs() < 0.01,
            "{}",
            mm(landscape_w)
        );
    }

    #[test]
    fn alignment_and_dragging_place_the_image_and_keep_it_on_the_sheet() {
        let mut image = placement();

        image.align = (0.0, 0.0);
        let (x, y, _, _) = image.image_rect(A4_W, A4_H);
        assert!((mm(x) - 10.0).abs() < 0.01 && (mm(y) - 10.0).abs() < 0.01);

        image.align = (1.0, 1.0);
        let (x, y, w, h) = image.image_rect(A4_W, A4_H);
        assert!((mm(x + w) - 200.0).abs() < 0.01, "{}", mm(x + w));
        assert!((mm(y + h) - 287.0).abs() < 0.01, "{}", mm(y + h));

        // An explicit offset wins over the anchor…
        image.offset = Some((50.0, 60.0));
        let (x, y, _, _) = image.image_rect(A4_W, A4_H);
        assert_eq!((x, y), (50.0, 60.0));

        // …but dragging it clean off the sheet is pulled back to an
        // edge, so a job can never come out as an unexplained blank page.
        image.offset = Some((-10_000.0, 10_000.0));
        image.clamp_offset(A4_W, A4_H);
        let (x, y, w, _) = image.image_rect(A4_W, A4_H);
        assert!((x - (MIN_ON_PAGE - w)).abs() < 0.01, "{x}");
        assert!((y - (A4_H - MIN_ON_PAGE)).abs() < 0.01, "{y}");
    }

    /// End-to-end through GTK's own print plumbing: the same operation
    /// the Print button builds, exported to PDF instead of sent to a
    /// printer. Covers what the geometry tests cannot see — the page
    /// callback firing, the unit and full-page settings agreeing with
    /// the placement, and the pixbuf actually reaching the page.
    #[test]
    #[ignore = "requires a GTK display; run with --ignored"]
    fn exports_the_placed_image_as_a_one_page_pdf() {
        gtk::init().expect("gtk init");
        let image = Pixbuf::new(Colorspace::Rgb, false, 8, 400, 200).unwrap();
        image.fill(0xd23a2aff);

        let page = PageSetup::new();
        page.set_paper_size_and_default_margins(&PaperSize::new(Some("iso_a4")));
        let layout = Layout {
            page,
            image: Placement {
                image_px: (400.0, 200.0),
                ..placement()
            },
        };

        let path =
            std::env::temp_dir().join(format!("tensaku-print-test-{}.pdf", std::process::id()));
        let (operation, draw_failure) = build_operation(&layout, &image);
        operation.set_export_filename(&path);
        let outcome = operation
            .run(gtk::PrintOperationAction::Export, None::<&gtk::Window>)
            .expect("export");
        assert!(matches!(outcome, gtk::PrintOperationResult::Apply));
        assert_eq!(draw_failure.get(), None);

        let bytes = std::fs::read(&path).expect("exported pdf");
        std::fs::remove_file(&path).unwrap();
        assert!(bytes.starts_with(b"%PDF"), "not a PDF");
        // Cairo writes the pixbuf as an image XObject at its own pixel
        // size and scales it with the page transform, so these
        // dimensions are proof the image reached the page — a callback
        // that drew nothing still yields a valid, and blank, A4 sheet.
        let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(contains(b"/Subtype /Image"), "no image on the page");
        assert!(contains(b"/Width 400") && contains(b"/Height 200"));
    }

    /// The longest side cairo will make an image surface for.
    const CAIRO_HARD_LIMIT: i32 = 32_767;

    #[test]
    fn images_too_long_for_cairo_are_scaled_to_the_print_limit() {
        // Whatever fits is left alone, the limit itself included.
        assert_eq!(cairo_safe_size(1920, 1080), (1920, 1080));
        assert_eq!(cairo_safe_size(PRINT_MAX_EDGE, 200), (PRINT_MAX_EDGE, 200));
        assert_eq!(cairo_safe_size(200, PRINT_MAX_EDGE), (200, PRINT_MAX_EDGE));

        // Past it, the longer side lands exactly on the limit and the
        // other follows in proportion — whichever side that is.
        assert_eq!(
            cairo_safe_size(PRINT_MAX_EDGE + 1, 200),
            (PRINT_MAX_EDGE, 200)
        );
        assert_eq!(cairo_safe_size(1920, 40_000), (1536, PRINT_MAX_EDGE));
        assert_eq!(cairo_safe_size(40_000, 1920), (PRINT_MAX_EDGE, 1536));
        assert_eq!(
            cairo_safe_size(64_000, 64_000),
            (PRINT_MAX_EDGE, PRINT_MAX_EDGE)
        );

        // An image cairo could still hold, but not sample to its end,
        // is scaled as well.
        assert_eq!(cairo_safe_size(100, CAIRO_HARD_LIMIT), (98, PRINT_MAX_EDGE));

        // A sliver is never scaled away to nothing.
        assert_eq!(cairo_safe_size(1, 1_000_000), (1, PRINT_MAX_EDGE));
    }

    /// Cairo itself, no display needed: the image as captured is more
    /// than it will take, and that has to come back as an error rather
    /// than as a page that silently stays empty. The print copy of the
    /// same image draws, and its paint really is on the surface — on a
    /// raster one, which is the target that is fussiest about how long
    /// a source may be.
    #[test]
    fn the_print_copy_draws_where_the_original_is_an_error() {
        let image = Pixbuf::new(Colorspace::Rgb, true, 8, 16, CAIRO_HARD_LIMIT + 1).unwrap();
        image.fill(0xd23a2aff);
        let mut surface = cairo::ImageSurface::create(cairo::Format::Rgb24, 8, 64).unwrap();
        let place = (0.0, 0.0, 8.0, 64.0);

        let cr = cairo::Context::new(&surface).unwrap();
        let unscaled = flatten_on_white(&image);
        assert!(draw_image(&cr, &unscaled, place, false, None).is_err());
        drop(cr);

        let copy = print_copy(&image).expect("print copy");
        assert_eq!((copy.width(), copy.height()), (16, PRINT_MAX_EDGE));
        assert!(!copy.has_alpha());
        let cr = cairo::Context::new(&surface).unwrap();
        draw_image(&cr, &copy, place, false, None).expect("the print copy draws");
        drop(cr);

        // The middle pixel, stored as native-endian 0x00RRGGBB.
        let offset = 32 * surface.stride() as usize + 4 * 4;
        let data = surface.data().expect("surface data");
        let pixel = u32::from_ne_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        let channels = [(pixel >> 16) & 0xff, (pixel >> 8) & 0xff, pixel & 0xff];
        for (channel, expected) in channels.into_iter().zip([0xd2_u32, 0x3a, 0x2a]) {
            assert!(channel.abs_diff(expected) <= 2, "{pixel:#08x}");
        }
    }

    /// The other half, through GTK's own print plumbing: a page that
    /// cannot be drawn must stop the job and leave the error where
    /// `run_print` looks for it, not come back as a finished print.
    #[test]
    #[ignore = "requires a GTK display; run with --ignored"]
    fn a_page_that_cannot_be_drawn_stops_the_job_and_is_reported() {
        gtk::init().expect("gtk init");
        let image = Pixbuf::new(Colorspace::Rgb, false, 8, 16, CAIRO_HARD_LIMIT + 1).unwrap();
        image.fill(0xd23a2aff);

        let page = PageSetup::new();
        page.set_paper_size_and_default_margins(&PaperSize::new(Some("iso_a4")));
        let layout = Layout {
            page,
            image: Placement {
                image_px: (16.0, f64::from(CAIRO_HARD_LIMIT + 1)),
                ..placement()
            },
        };

        let path = std::env::temp_dir().join(format!(
            "tensaku-print-failure-test-{}.pdf",
            std::process::id()
        ));
        // Deliberately the image itself, not its print copy.
        let (operation, draw_failure) = build_operation(&layout, &image);
        operation.set_export_filename(&path);
        let outcome = operation.run(gtk::PrintOperationAction::Export, None::<&gtk::Window>);
        let _ = std::fs::remove_file(&path);

        assert!(draw_failure.get().is_some(), "the failure went unreported");
        assert!(
            !matches!(outcome, Ok(gtk::PrintOperationResult::Apply)),
            "an empty page counted as printed"
        );
    }

    #[test]
    fn page_setup_replaces_the_typed_margin_only_when_it_asks_for_another() {
        // Cancelled, or accepted as it was: the setup asks for what it
        // asked for before, and the 3 mm typed in the panel stands.
        assert_eq!(margin_after_page_setup(3.0, 14.224, 14.224), 3.0);
        // The copy GTK hands back may differ in the last bits.
        assert_eq!(margin_after_page_setup(3.0, 14.224, 14.224_000_1), 3.0);
        // Nothing typed: the margin was the setup's own and stays so.
        assert_eq!(margin_after_page_setup(14.224, 14.224, 14.224), 14.224);
        // Other paper asking for another margin: that one takes over.
        assert_eq!(margin_after_page_setup(3.0, 14.224, 6.35), 6.35);
    }

    /// The system dialog's Preview button, through GTK's own print
    /// plumbing: it has to come back as a preview that was asked for,
    /// with nothing drawn and no external viewer started. Left to GTK
    /// 4.24.2's handler, this run aborts the process.
    #[test]
    #[ignore = "requires a GTK display; run with --ignored"]
    fn the_system_dialogs_preview_is_answered_here() {
        gtk::init().expect("gtk init");
        let image = Pixbuf::new(Colorspace::Rgb, false, 8, 400, 200).unwrap();
        image.fill(0xd23a2aff);

        let page = PageSetup::new();
        page.set_paper_size_and_default_margins(&PaperSize::new(Some("iso_a4")));
        let layout = Layout {
            page,
            image: Placement {
                image_px: (400.0, 200.0),
                ..placement()
            },
        };

        let (operation, draw_failure) = build_operation(&layout, &image);
        let previewed = end_previews_here(&operation);
        let pages_drawn = Rc::new(Cell::new(0));
        {
            let pages_drawn = pages_drawn.clone();
            operation.connect_draw_page(move |_, _, _| pages_drawn.set(pages_drawn.get() + 1));
        }

        let outcome = operation
            .run(gtk::PrintOperationAction::Preview, None::<&gtk::Window>)
            .expect("preview");

        assert!(matches!(outcome, gtk::PrintOperationResult::Apply));
        assert!(previewed.get(), "the preview went unnoticed");
        assert_eq!(
            pages_drawn.get(),
            0,
            "a preview that is handed back draws nothing"
        );
        assert_eq!(draw_failure.get(), None);
    }

    /// The margin typed in the panel comes back with the sheet the next
    /// time the dialog opens, rather than being reset to the page
    /// setup's own.
    #[test]
    #[ignore = "requires a GTK display; run with --ignored"]
    fn the_typed_margin_is_remembered_with_the_sheet() {
        gtk::init().expect("gtk init");
        let image = Pixbuf::new(Colorspace::Rgb, false, 8, 400, 200).unwrap();
        image.fill(0xd23a2aff);

        let page = PageSetup::new();
        page.set_paper_size_and_default_margins(&PaperSize::new(Some("iso_a5")));
        remember_sheet(&Layout {
            page,
            image: Placement {
                margin_mm: 3.0,
                ..placement()
            },
        });

        let (window, ui) = build(&image, None, || {}).expect("build the dialog");
        {
            let ui = ui.upgrade().expect("dialog state");
            let layout = ui.layout.borrow();
            assert_eq!(layout.image.margin_mm, 3.0);
            assert_eq!(layout.page.paper_size().name(), "iso_a5");
            assert!((ui.margin.value() - 3.0).abs() < SPIN_EPSILON);
        }
        window.destroy();
    }

    /// Closing the dialog has to free it — the window, its state, and
    /// with that the full-size image and whatever the caller's callback
    /// holds. A handler keeping a strong reference to either would
    /// leave all three alive. The dialog is built but never presented,
    /// so nothing is put on screen.
    #[test]
    #[ignore = "requires a GTK display; run with --ignored"]
    fn destroying_the_dialog_frees_its_state() {
        gtk::init().expect("gtk init");
        let image = Pixbuf::new(Colorspace::Rgb, true, 8, 400, 200).unwrap();
        image.fill(0xd23a2aff);

        let held_by_callback = Rc::new(());
        let (window, ui) = {
            let held = held_by_callback.clone();
            build(&image, None, move || drop(held)).expect("build the dialog")
        };
        let window_ref = window.downgrade();
        assert!(ui.upgrade().is_some(), "alive for as long as the window");
        assert_eq!(Rc::strong_count(&held_by_callback), 2);

        window.destroy();
        drop(window);
        // Let anything GTK deferred run before judging what is left.
        let context = gtk::glib::MainContext::default();
        while context.iteration(false) {}

        assert!(window_ref.upgrade().is_none(), "the window was kept");
        assert!(ui.upgrade().is_none(), "the dialog state was kept");
        assert_eq!(
            Rc::strong_count(&held_by_callback),
            1,
            "the callback was kept"
        );
    }

    #[test]
    fn effective_dpi_reports_what_the_printer_is_asked_for() {
        let mut image = placement();
        // Actual size is 96 dpi by definition.
        image.fit = Fit::Actual;
        assert!((image.effective_dpi(A4_W, A4_H) - 96.0).abs() < 0.01);
        // Half the size packs the same pixels into half the paper.
        image.fit = Fit::Custom;
        image.scale = 0.5;
        assert!((image.effective_dpi(A4_W, A4_H) - 192.0).abs() < 0.01);
        // Rotation measures the side that actually runs across the page.
        image.rotate = true;
        assert!((image.effective_dpi(A4_W, A4_H) - 192.0).abs() < 0.01);
    }
}
