use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gtk::{gdk, glib, prelude::*};
use vstvoice_core::{AudioBuffer, SAMPLE_RATE};
use vstvoice_pipewire::{Device, DeviceKind};

use crate::{model::Model, window::set_margins, x11::center_on_parent};

pub struct Options {
    pub dialog: gtk::Window,
    input: Rc<DevicePicker>,
    output: Rc<DevicePicker>,
    folders: gtk::Box,
    message: gtk::Label,
    model: Rc<Model>,
}

impl Options {
    pub fn new(window: &gtk::ApplicationWindow, model: Rc<Model>) -> Rc<Self> {
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 16);
        set_margins(&body, 20);
        scroll.set_child(Some(&body));

        let message = gtk::Label::new(None);
        message.set_xalign(0.0);
        message.set_wrap(true);
        message.add_css_class("caption");
        message.set_visible(false);

        body.append(&heading("Audio devices"));
        let devices = gtk::Box::new(gtk::Orientation::Vertical, 0);
        devices.add_css_class("vst-settings-card");
        let input = DevicePicker::new("Input device", model.clone(), DeviceKind::Input, &message);
        let output =
            DevicePicker::new("Output device", model.clone(), DeviceKind::Output, &message);
        devices.append(&input.row);
        devices.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        devices.append(&output.row);
        devices.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        devices.append(&buffer_picker(&model, &message));
        body.append(&devices);

        let folder_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = heading("Plugin folders");
        title.set_hexpand(true);
        folder_header.append(&title);
        let add = gtk::Button::with_label("Add Folder");
        folder_header.append(&add);
        body.append(&folder_header);
        let hint = gtk::Label::new(Some(
            "Folder changes take effect at the next launch or when you refresh the plugin catalog.",
        ));
        hint.set_wrap(true);
        hint.set_xalign(0.0);
        hint.add_css_class("dim-label");
        body.append(&hint);

        let show_all = gtk::CheckButton::with_label("Show all search folders");
        show_all.set_active(model.settings.borrow().show_all_plugin_folders);
        body.append(&show_all);

        let folders = gtk::Box::new(gtk::Orientation::Vertical, 0);
        folders.add_css_class("vst-settings-card");
        body.append(&folders);

        body.append(&message);

        let dialog = gtk::Window::builder()
            .title("Options")
            .transient_for(window)
            .destroy_with_parent(true)
            .modal(true)
            .default_width(540)
            .default_height(480)
            .child(&scroll)
            .build();
        center_on_parent(&dialog, window);
        dialog.add_css_class("vstvoice");
        let escape = gtk::EventControllerKey::new();
        let weak_dialog = dialog.downgrade();
        escape.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(dialog) = weak_dialog.upgrade()
            {
                dialog.close();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        dialog.add_controller(escape);
        let options = Rc::new(Self {
            dialog,
            input,
            output,
            folders,
            message,
            model,
        });
        options.refresh_folders();

        let weak = Rc::downgrade(&options);
        show_all.connect_toggled(move |button| {
            let Some(options) = weak.upgrade() else {
                return;
            };
            let active = button.is_active();
            if !options.update_folders(|settings| settings.show_all_plugin_folders = active) {
                let saved = options.model.settings.borrow().show_all_plugin_folders;
                button.set_active(saved);
            }
        });

        let parent = options.dialog.downgrade();
        let weak = Rc::downgrade(&options);
        add.connect_clicked(move |_| {
            let (Some(parent), Some(options)) = (parent.upgrade(), weak.upgrade()) else {
                return;
            };
            options.choose_folder(&parent);
        });
        options
    }

    pub fn refresh_devices(&self, devices: &[Device]) {
        self.input.refresh(devices);
        self.output.refresh(devices);
    }

    pub fn show_message(&self, message: Option<&str>) {
        set_message(&self.message, message);
    }

    #[allow(
        deprecated,
        reason = "The file chooser needs an X11 surface for centering"
    )]
    fn choose_folder(self: &Rc<Self>, parent: &gtk::Window) {
        let dialog = gtk::FileChooserDialog::builder()
            .title("Choose a Plugin Folder")
            .action(gtk::FileChooserAction::SelectFolder)
            .transient_for(parent)
            .destroy_with_parent(true)
            .modal(true)
            .default_width(720)
            .default_height(520)
            .build();
        dialog.add_button("Cancel", gtk::ResponseType::Cancel);
        dialog.add_button("Select", gtk::ResponseType::Accept);
        dialog.set_default_response(gtk::ResponseType::Accept);
        center_on_parent(&dialog, parent);
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            if response == gtk::ResponseType::Accept
                && let Some(options) = weak.upgrade()
            {
                if let Some(path) = dialog.file().and_then(|file| file.path()) {
                    options.add_folder(path);
                } else {
                    options.show_message(Some("Choose a local folder."));
                }
            }
            dialog.close();
        });
        dialog.present();
    }

    fn add_folder(self: &Rc<Self>, path: std::path::PathBuf) {
        let path = match path.canonicalize() {
            Ok(path) if path.is_dir() => path,
            Ok(_) => {
                self.show_message(Some("Choose a directory."));
                return;
            }
            Err(error) => {
                self.show_message(Some(&error.to_string()));
                return;
            }
        };

        if self
            .model
            .settings
            .borrow()
            .plugin_directories
            .contains(&path)
        {
            self.show_message(Some("This folder has already been added."));
            return;
        }
        self.update_folders(|settings| settings.add_plugin_directory(path));
    }

    fn update_folders(self: &Rc<Self>, change: impl FnOnce(&mut vstvoice_core::Settings)) -> bool {
        match self.model.save(change) {
            Ok(changed) => {
                if changed {
                    self.refresh_folders();
                    self.show_message(None);
                }
                true
            }
            Err(error) => {
                self.show_message(Some(&format!("Could not save settings. {error}")));
                false
            }
        }
    }

    pub fn refresh_folders(self: &Rc<Self>) {
        clear(&self.folders);
        let populated = self.model.plugin_folders();
        let settings = self.model.settings.borrow();
        let folders = settings.visible_plugin_directories(populated.as_deref().unwrap_or_default());
        if folders.is_empty() {
            let text = if populated.is_none()
                && self.model.is_scanning()
                && !settings.show_all_plugin_folders
            {
                "Scanning plugin folders…"
            } else {
                "No plugin folders to show"
            };
            let label = gtk::Label::new(Some(text));
            label.set_xalign(0.0);
            label.add_css_class("dim-label");
            set_margins(&label, 12);
            self.folders.append(&label);
            return;
        }

        for (index, path) in folders.into_iter().enumerate() {
            if index > 0 {
                self.folders
                    .append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            set_margins(&row, 12);
            let label = gtk::Label::new(Some(&path.to_string_lossy()));
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            label.set_hexpand(true);
            label.set_xalign(0.0);
            label.set_tooltip_text(Some(&path.to_string_lossy()));
            row.append(&label);

            let remove = gtk::Button::from_icon_name("list-remove-symbolic");
            remove.add_css_class("flat");
            remove.set_tooltip_text(Some("Remove Folder"));
            remove.update_property(&[gtk::accessible::Property::Label("Remove Folder")]);
            row.append(&remove);
            let weak = Rc::downgrade(self);
            remove.connect_clicked(move |_| {
                if let Some(options) = weak.upgrade() {
                    options.update_folders(|settings| settings.remove_plugin_directory(&path));
                }
            });
            self.folders.append(&row);
        }
    }
}

fn buffer_picker(model: &Rc<Model>, message: &gtk::Label) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    set_margins(&row, 12);
    let label = gtk::Label::new(Some("Audio buffer"));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    row.append(&label);

    let buffers = AudioBuffer::ALL.map(|buffer| {
        let frames = buffer.frames();
        let milliseconds = f64::from(frames) * 1000.0 / f64::from(SAMPLE_RATE);
        format!("{frames} frames · {milliseconds:.1} ms")
    });
    let select = gtk::DropDown::from_strings(&buffers.each_ref().map(String::as_str));
    select.set_width_request(190);
    select.set_tooltip_text(Some("Requested PipeWire buffer duration at 48 kHz"));
    select.update_relation(&[gtk::accessible::Relation::LabelledBy(&[label.upcast_ref()])]);
    let buffer_index = |buffer| {
        AudioBuffer::ALL
            .iter()
            .position(|&choice| choice == buffer)
            .unwrap() as u32
    };
    select.set_selected(buffer_index(model.settings.borrow().audio_buffer));
    let model = model.clone();
    let message = message.clone();
    select.connect_selected_notify(move |select| {
        let Some(&buffer) = AudioBuffer::ALL.get(select.selected() as usize) else {
            return;
        };
        let previous = model.settings.borrow().audio_buffer;
        if previous != buffer {
            match model.save(|settings| settings.audio_buffer = buffer) {
                Ok(_) => set_message(&message, None),
                Err(error) => {
                    set_message(&message, Some(&format!("Could not save settings. {error}")));
                    select.set_selected(buffer_index(previous));
                }
            }
        }
    });
    row.append(&select);
    row
}

struct DevicePicker {
    row: gtk::Box,
    select: gtk::DropDown,
    items: RefCell<Vec<(Option<String>, String)>>,
    updating: Cell<bool>,
    model: Rc<Model>,
    kind: DeviceKind,
    message: gtk::Label,
}

impl DevicePicker {
    fn new(label: &str, model: Rc<Model>, kind: DeviceKind, message: &gtk::Label) -> Rc<Self> {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        set_margins(&row, 12);
        let label = gtk::Label::new(Some(label));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        row.append(&label);

        let select = gtk::DropDown::from_strings(&[]);
        select.set_enable_search(true);
        select.set_width_request(190);
        select.update_relation(&[gtk::accessible::Relation::LabelledBy(&[label.upcast_ref()])]);
        row.append(&select);

        let picker = Rc::new(Self {
            row,
            select,
            items: RefCell::new(Vec::new()),
            updating: Cell::new(false),
            model,
            kind,
            message: message.clone(),
        });
        let weak = Rc::downgrade(&picker);
        picker.select.connect_selected_notify(move |select| {
            if let Some(picker) = weak.upgrade() {
                picker.selection_changed(select.selected() as usize);
            }
        });

        picker
    }

    fn selected(&self) -> Option<String> {
        let settings = self.model.settings.borrow();
        match self.kind {
            DeviceKind::Input => settings.input_device.clone(),
            DeviceKind::Output => settings.output_device.clone(),
        }
    }

    fn refresh(&self, devices: &[Device]) {
        let selected = self.selected();
        let mut items = vec![(None, "System Default".into())];
        items.extend(
            devices
                .iter()
                .filter(|device| device.kind == self.kind)
                .map(|device| (Some(device.name.clone()), device.description.clone())),
        );
        if let Some(saved) = &selected
            && !items.iter().any(|(name, _)| name.as_ref() == Some(saved))
        {
            items.push((Some(saved.clone()), format!("{saved} (unavailable)")));
        }
        if *self.items.borrow() == items {
            return;
        }
        let index = items
            .iter()
            .position(|(name, _)| name == &selected)
            .unwrap_or(0);
        let labels: Vec<_> = items.iter().map(|(_, label)| label.as_str()).collect();
        let list = gtk::StringList::new(&labels);

        self.updating.set(true);
        self.items.replace(items);
        self.select.set_model(Some(&list));
        self.select.set_selected(index as u32);
        self.updating.set(false);
    }

    fn selection_changed(&self, index: usize) {
        if self.updating.get() {
            return;
        }
        let Some((name, _)) = self.items.borrow().get(index).cloned() else {
            return;
        };
        let result = self.model.save(|settings| match self.kind {
            DeviceKind::Input => settings.input_device = name,
            DeviceKind::Output => settings.output_device = name,
        });
        match result {
            Ok(true) => set_message(&self.message, None),
            Ok(false) => {}
            Err(error) => {
                set_message(
                    &self.message,
                    Some(&format!("Could not save settings. {error}")),
                );
                let selected = self.selected();
                let index = self
                    .items
                    .borrow()
                    .iter()
                    .position(|(name, _)| name == &selected);
                if let Some(index) = index {
                    self.updating.set(true);
                    self.select.set_selected(index as u32);
                    self.updating.set(false);
                }
            }
        }
    }
}

fn heading(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("heading");
    label.set_xalign(0.0);
    label
}

fn set_message(label: &gtk::Label, message: Option<&str>) {
    label.set_text(message.unwrap_or_default());
    label.set_visible(message.is_some());
}

pub(crate) fn clear(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}
