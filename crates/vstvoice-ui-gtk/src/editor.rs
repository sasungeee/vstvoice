use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use gtk::{pango, prelude::*};
use vstvoice_vst::{EditorError, NativeEditor, ParameterControl, PluginInstance};

use crate::{
    options::clear,
    x11::{self, Placement, Window},
};

type Size = (u32, u32);

pub struct EmbeddedEditor {
    // Drop the plugin editor before destroying its X11 parent.
    editor: Option<Box<dyn NativeEditor>>,
    native: Window,
    separate: Option<EditorWindow>,
    placement: Option<Placement>,
    attachment_deadline: Option<Instant>,
    scaling: Option<EditorScale>,
}

impl EmbeddedEditor {
    pub fn new(window: &gtk::Window, instance: &PluginInstance) -> Result<Self, EditorError> {
        if instance.has_no_editor() {
            return Err(EditorError::NoEditor);
        }
        let native = window
            .surface()
            .ok_or_else(|| "The GTK window has no native surface yet.".to_owned())
            .and_then(|surface| Window::new(&surface))
            .map_err(EditorError::Open)?;
        Ok(Self {
            editor: None,
            native,
            separate: None,
            placement: None,
            attachment_deadline: None,
            scaling: None,
        })
    }

    pub fn open_separate(title: &str, instance: &PluginInstance) -> Result<Self, EditorError> {
        let display = x11::open_display()
            .ok_or("This editor requires XWayland. An X11 display could not be opened.")?;
        let window = gtk::Window::builder()
            .display(&display)
            .title(title)
            .default_width(960)
            .default_height(640)
            .hide_on_close(true)
            .build();
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        window.set_child(Some(&panel));
        let separate = EditorWindow { window, panel };
        WidgetExt::realize(&separate.window);
        let mut editor = Self::new(&separate.window, instance)?;
        separate.window.present();
        editor.separate = Some(separate);
        Ok(editor)
    }

    pub fn present_separate(&self) {
        if let Some(separate) = &self.separate {
            separate.window.present();
        }
    }

    pub fn update(
        &mut self,
        window: &gtk::Window,
        panel: &gtk::Box,
        instance: &PluginInstance,
    ) -> Result<(), EditorError> {
        let (window, panel) = match &self.separate {
            Some(separate) if separate.window.is_visible() => (&separate.window, &separate.panel),
            Some(_) => return Err(EditorError::Closed),
            None => (window, panel),
        };
        let Some((origin, limits)) = panel_bounds(window, panel) else {
            self.place(None)?;
            return Ok(());
        };
        let now = Instant::now();
        let Some(editor) = &self.editor else {
            // Some editors connect to X11 themselves and expect a viewable, sized parent.
            self.place(Some(Placement {
                origin,
                size: bounded_size((640, 360), limits),
                source: None,
                visible: true,
            }))?;
            self.editor =
                Some(unsafe { instance.embed_x11(self.native.display(), self.native.parent()) }?);
            self.attachment_deadline = Some(now + Duration::from_secs(2));
            return Ok(());
        };

        editor.poll();
        if editor.is_closed() {
            return Err(EditorError::Closed);
        }
        let Some(size) = self.native.child_size() else {
            if self
                .attachment_deadline
                .is_some_and(|deadline| now >= deadline)
            {
                return Err(editor.attachment_error().into());
            }
            // Leave the parent viewable while the plugin creates its child.
            let size = bounded_size(editor.size().unwrap_or((640, 360)), limits);
            self.place(Some(Placement {
                origin,
                size,
                source: None,
                visible: self.attachment_deadline.is_some(),
            }))?;
            return Ok(());
        };
        self.attachment_deadline = None;

        self.scaling
            .get_or_insert_with(|| EditorScale::new(size))
            .update(size, limits, |scale| editor.set_scale(scale));
        // The child may resize asynchronously or reject the native scale request.
        // Fit its observed size until the new geometry arrives.
        let factor = fit_scale(size, limits);
        let scaled = (factor < 1.0).then(|| scale_size(size, factor));
        self.place(Some(Placement {
            origin,
            size: scaled.unwrap_or(size),
            source: scaled.map(|_| size),
            visible: true,
        }))?;
        if scaled.is_some() {
            self.native.redraw();
        }
        Ok(())
    }

    pub fn restore_host_focus(&self, timestamp: u32) {
        if self.separate.is_none() {
            self.native.restore_host_focus(timestamp);
        }
    }

    fn place(&mut self, placement: Option<Placement>) -> Result<(), EditorError> {
        if self.placement != placement {
            self.native.place(placement).map_err(EditorError::Open)?;
            self.placement = placement;
        }
        Ok(())
    }
}

struct EditorWindow {
    window: gtk::Window,
    panel: gtk::Box,
}

impl Drop for EditorWindow {
    fn drop(&mut self) {
        self.window.destroy();
    }
}

struct EditorScale {
    natural_size: Size,
    observed_size: Size,
    applied: f64,
    requested: f64,
}

impl EditorScale {
    fn new(size: Size) -> Self {
        Self {
            natural_size: size,
            observed_size: size,
            applied: 1.0,
            requested: 1.0,
        }
    }

    fn update(&mut self, size: Size, limits: Size, set_scale: impl FnOnce(f64) -> bool) {
        // Read new native dimensions at full scale once the child geometry changes.
        if self.applied == 1.0 && size != self.observed_size {
            self.natural_size = size;
        }
        self.observed_size = size;

        let scale = fit_scale(self.natural_size, limits);
        if scale != self.requested {
            self.requested = scale;
            if scale != self.applied && set_scale(scale) {
                self.applied = scale;
            }
        }
    }
}

fn panel_bounds(window: &gtk::Window, panel: &gtk::Box) -> Option<((i32, i32), Size)> {
    if !panel.is_mapped() {
        return None;
    }
    let bounds = panel.compute_bounds(window)?;
    let (surface_x, surface_y) = window.surface_transform();
    let scale = panel.scale_factor().max(1) as f32;
    let px = |value: f32| (value * scale).round() as i32;
    let x = bounds.x() - surface_x as f32;
    let y = bounds.y() - surface_y as f32;
    let origin = (px(x), px(y));
    let width = (px(x + bounds.width()) - origin.0).clamp(0, i16::MAX.into()) as u32;
    let height = (px(y + bounds.height()) - origin.1).clamp(0, i16::MAX.into()) as u32;
    (width > 0 && height > 0).then_some((origin, (width, height)))
}

fn bounded_size(size: Size, limits: Size) -> Size {
    (size.0.min(limits.0), size.1.min(limits.1))
}

fn fit_scale(size: Size, limits: Size) -> f64 {
    (f64::from(limits.0) / f64::from(size.0))
        .min(f64::from(limits.1) / f64::from(size.1))
        .min(1.0)
}

fn scale_size(size: Size, factor: f64) -> Size {
    let pixels = |length: u32| (f64::from(length) * factor).round().max(1.0) as u32;
    (pixels(size.0), pixels(size.1))
}

pub fn parameters(
    panel: &gtk::Box,
    instance: Result<Rc<PluginInstance>, String>,
    editor_message: Option<&str>,
) {
    clear(panel);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    panel.append(&body);
    let instance = match instance {
        Ok(instance) => instance,
        Err(error) => {
            append_message(&body, &format!("Could not start the plugin. {error}"));
            return;
        }
    };
    if let Some(message) = editor_message {
        append_message(&body, message);
    }
    let controls: Vec<_> = instance
        .parameters()
        .into_iter()
        .filter(|control| instance.value(control).is_some())
        .map(Rc::new)
        .collect();
    match controls.as_slice() {
        [] => append_message(&body, "This plugin exposes no parameters to the host."),
        [control] => show_control(&body, &instance, control.clone(), true),
        _ => {
            let names: Vec<_> = controls
                .iter()
                .map(|control| control.name.as_str())
                .collect();
            let select = gtk::DropDown::from_strings(&names);
            select.set_expression(Some(gtk::PropertyExpression::new(
                gtk::StringObject::static_type(),
                gtk::Expression::NONE,
                "string",
            )));
            select.set_enable_search(true);
            select.update_property(&[gtk::accessible::Property::Label("Plugin Parameter")]);
            let factory = gtk::SignalListItemFactory::new();
            factory.connect_setup(|_, object| {
                let item = object.downcast_ref::<gtk::ListItem>().unwrap();
                let label = gtk::Label::new(None);
                label.set_xalign(0.0);
                label.set_ellipsize(pango::EllipsizeMode::End);
                item.set_child(Some(&label));
            });
            factory.connect_bind(|_, object| {
                let item = object.downcast_ref::<gtk::ListItem>().unwrap();
                let label = item.child().and_downcast::<gtk::Label>().unwrap();
                let name = item.item().and_downcast::<gtk::StringObject>().unwrap();
                label.set_text(&name.string());
            });
            select.set_factory(Some(&factory));
            body.append(&select);

            let current = gtk::Box::new(gtk::Orientation::Vertical, 0);
            body.append(&current);
            show_control(&current, &instance, controls[0].clone(), false);
            select.connect_selected_notify(move |select| {
                clear(&current);
                if let Some(control) = controls.get(select.selected() as usize) {
                    show_control(&current, &instance, control.clone(), false);
                }
            });
        }
    }
}

impl Drop for EmbeddedEditor {
    fn drop(&mut self) {
        gtk::gdk::GLContext::clear_current();
    }
}

fn append_message(body: &gtk::Box, text: &str) {
    let message = gtk::Label::new(Some(text));
    message.set_xalign(0.0);
    message.set_wrap(true);
    message.set_wrap_mode(pango::WrapMode::WordChar);
    message.set_lines(3);
    message.set_ellipsize(pango::EllipsizeMode::End);
    message.set_tooltip_text(Some(text));
    message.set_selectable(true);
    body.append(&message);
}

fn show_control(
    body: &gtk::Box,
    instance: &Rc<PluginInstance>,
    control: Rc<ParameterControl>,
    show_name: bool,
) {
    let Some(initial) = instance.value(&control) else {
        append_message(body, "Could not read the parameter.");
        return;
    };
    let parameter = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    if show_name {
        let name = gtk::Label::new(Some(&control.name));
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(pango::EllipsizeMode::End);
        header.append(&name);
    }
    let value = gtk::Label::new(None);
    value.set_ellipsize(pango::EllipsizeMode::End);
    value.add_css_class("dim-label");
    show_value(&value, instance, &control, initial);
    header.append(&value);
    parameter.append(&header);

    if control.writable {
        let scale = gtk::Scale::with_range(
            gtk::Orientation::Horizontal,
            control.min,
            control.max,
            control.step,
        );
        scale.set_draw_value(false);
        scale.set_round_digits(-1);
        scale.set_value(initial);
        scale.update_property(&[gtk::accessible::Property::Label(&control.name)]);
        let instance = instance.clone();
        scale.connect_value_changed(move |scale| {
            let position = scale.value();
            let steps = ((position - control.min) / control.step).round();
            let target = (control.min + steps * control.step).clamp(control.min, control.max);
            if !instance.set_value(&control, target) {
                value.set_text("Could not change value");
                return;
            }
            show_value(
                &value,
                &instance,
                &control,
                instance.value(&control).unwrap_or(target),
            );
        });
        parameter.append(&scale);
    }
    body.append(&parameter);
}

fn show_value(
    label: &gtk::Label,
    instance: &PluginInstance,
    control: &ParameterControl,
    value: f64,
) {
    let text = instance
        .display_value(control, value)
        .unwrap_or_else(|| format!("{value:.3}"));
    label.set_text(&text);
}

#[cfg(test)]
mod tests {
    use super::{EditorScale, fit_scale, scale_size};

    #[test]
    fn constrains_scale_by_the_tighter_panel_dimension() {
        assert_eq!(fit_scale((1000, 600), (500, 450)), 0.5);
        assert_eq!(fit_scale((1000, 600), (1000, 150)), 0.25);
    }

    #[test]
    fn keeps_the_scale_when_an_editor_already_fits() {
        assert_eq!(fit_scale((500, 300), (800, 400)), 1.0);
    }

    #[test]
    fn fits_a_fixed_size_editor_without_cropping() {
        let size = (1200, 660);
        assert_eq!(scale_size(size, fit_scale(size, (626, 311))), (565, 311));
        assert_eq!(scale_size(size, fit_scale(size, (320, 500))), (320, 176));
        assert_eq!(scale_size((320, 1), fit_scale((320, 1), (1, 500))), (1, 1));
    }

    #[test]
    fn restores_native_scale_as_the_panel_grows() {
        let mut scaling = EditorScale::new((1200, 660));
        let mut requests = Vec::new();
        let mut set_scale = |scale| {
            requests.push(scale);
            true
        };
        scaling.update((1200, 660), (600, 330), &mut set_scale);
        scaling.update((600, 330), (900, 495), &mut set_scale);
        scaling.update((900, 495), (1250, 700), &mut set_scale);
        scaling.update((900, 495), (1250, 700), &mut set_scale);
        scaling.update((1200, 660), (1250, 700), &mut set_scale);
        assert_eq!(requests, [0.5, 0.75, 1.0]);
    }
}
