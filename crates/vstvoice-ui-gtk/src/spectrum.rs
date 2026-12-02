use std::{
    cell::Cell,
    f64::consts::FRAC_PI_2,
    rc::Rc,
    time::{Duration, Instant},
};

use gtk::{cairo, gdk, prelude::*};
use vstvoice_core::{SPECTRUM_BANDS, Spectrum};

const MEDIUM_PEAK_DB: f32 = -18.0;
const CLIP_HOLD: Duration = Duration::from_millis(350);

pub struct SpectrumPanel {
    plot: gtk::DrawingArea,
    peak: gtk::Label,
    meter: gtk::LevelBar,
    clip_until: Cell<Option<Instant>>,
    spectrum: Rc<Cell<Spectrum>>,
}

impl SpectrumPanel {
    pub fn new() -> (gtk::Box, Self) {
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 14);
        panel.add_css_class("vst-spectrum");
        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        crate::window::set_margins(&content, 18);
        panel.append(&content);

        let headings = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let title = gtk::Label::new(Some("Output spectrum"));
        title.add_css_class("heading");
        title.set_hexpand(true);
        title.set_xalign(0.0);
        headings.append(&title);

        let level_label = gtk::Label::new(Some("Peak"));
        level_label.add_css_class("dim-label");
        headings.append(&level_label);

        let meter = gtk::LevelBar::for_interval(0.0, 1.0);
        meter.add_css_class("vst-peak-meter");
        meter.set_width_request(76);
        meter.set_valign(gtk::Align::Center);
        headings.append(&meter);
        let peak = gtk::Label::new(Some("−∞ dBFS"));
        peak.set_width_chars(9);
        peak.set_xalign(1.0);
        peak.add_css_class("vst-peak");
        headings.append(&peak);
        content.append(&headings);

        let plot = gtk::DrawingArea::new();
        plot.set_content_height(134);
        plot.set_hexpand(true);
        plot.add_css_class("vst-plot");
        let spectrum = Rc::new(Cell::new(Spectrum::default()));
        let readout = spectrum.clone();
        plot.set_draw_func(move |area, context, width, height| {
            // The plot's CSS foreground uses the same accent token as suggested-action.
            draw(
                context,
                width,
                height,
                readout.get(),
                title.color(),
                area.color(),
            );
        });
        content.append(&plot);

        let labels = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        labels.set_homogeneous(true);
        for (index, frequency) in ["45 Hz", "145 Hz", "470 Hz", "1.5 kHz", "5 kHz", "16 kHz"]
            .into_iter()
            .enumerate()
        {
            let label = gtk::Label::new(Some(frequency));
            label.add_css_class("caption");
            label.add_css_class("dim-label");
            label.set_xalign(index as f32 / 5.0);
            labels.append(&label);
        }
        content.append(&labels);
        (
            panel,
            Self {
                plot,
                peak,
                meter,
                clip_until: Cell::new(None),
                spectrum,
            },
        )
    }

    pub fn update(&self, spectrum: Spectrum) {
        let previous = self.spectrum.replace(spectrum);
        let now = Instant::now();
        let previous_clip = self.clip_until.get();
        let clip = if spectrum.peak_db >= 0.0 {
            Some(now + CLIP_HOLD)
        } else {
            previous_clip.filter(|deadline| *deadline > now)
        };
        self.clip_until.set(clip);

        let previous_style = peak_style(previous.peak_db, previous_clip.is_some());
        let style = peak_style(spectrum.peak_db, clip.is_some());
        if previous_style != style {
            if let Some(class) = previous_style {
                self.meter.remove_css_class(class);
            }
            if let Some(class) = style {
                self.meter.add_css_class(class);
            }
        }
        if previous_clip.is_some() != clip.is_some() || previous.peak_db != spectrum.peak_db {
            self.meter.set_value(if clip.is_some() {
                1.0
            } else {
                level(spectrum.peak_db)
            });
        }
        if previous == spectrum {
            return;
        }
        let text = if spectrum.peak_db <= -80.0 {
            "−∞ dBFS".to_owned()
        } else {
            format!("{:.0} dBFS", spectrum.peak_db)
        };
        if self.peak.label() != text {
            self.peak.set_label(&text);
        }
        self.plot.queue_draw();
    }
}

fn peak_style(db: f32, clipping: bool) -> Option<&'static str> {
    if clipping {
        Some("clipping")
    } else if db >= MEDIUM_PEAK_DB {
        Some("medium")
    } else {
        None
    }
}

fn level(db: f32) -> f64 {
    f64::from(((db + 80.0) / 80.0).clamp(0.0, 1.0))
}

fn draw(
    cr: &cairo::Context,
    width: i32,
    height: i32,
    spectrum: Spectrum,
    foreground: gdk::RGBA,
    accent: gdk::RGBA,
) {
    let width = f64::from(width);
    let height = f64::from(height);
    let step = width / SPECTRUM_BANDS as f64;

    set_color(cr, foreground, 0.14);
    for grid in [0.0, 0.25, 0.5, 0.75, 1.0] {
        let y = (grid * (height - 1.0)).round() + 0.5;
        cr.rectangle(0.0, y, width, 1.0);
    }
    let _ = cr.fill();

    cr.set_source_rgb(
        accent.red().into(),
        accent.green().into(),
        accent.blue().into(),
    );
    let bar_width = (step - 3.0).max(1.0);
    for (i, db) in spectrum.bands_db.into_iter().enumerate() {
        let bar_height = (level(db) * height).round();
        if bar_height <= 0.0 {
            continue;
        }
        let x = (i as f64 * step).round() + 1.0;
        let y = height - bar_height;
        let right = x + bar_width;
        let radius = 5.0_f64.min(bar_width / 2.0).min(bar_height / 2.0);
        cr.new_sub_path();
        cr.arc(right - radius, y + radius, radius, -FRAC_PI_2, 0.0);
        cr.arc(right - radius, height - radius, radius, 0.0, FRAC_PI_2);
        cr.arc(
            x + radius,
            height - radius,
            radius,
            FRAC_PI_2,
            2.0 * FRAC_PI_2,
        );
        cr.arc(
            x + radius,
            y + radius,
            radius,
            2.0 * FRAC_PI_2,
            3.0 * FRAC_PI_2,
        );
        cr.close_path();
    }
    let _ = cr.fill();
}

fn set_color(cr: &cairo::Context, color: gdk::RGBA, opacity: f64) {
    cr.set_source_rgba(
        color.red().into(),
        color.green().into(),
        color.blue().into(),
        opacity,
    );
}
