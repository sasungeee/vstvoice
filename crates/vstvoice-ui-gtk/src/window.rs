use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use gtk::{glib, prelude::*};
use vstvoice_core::{SlotId, SlotView};
use vstvoice_pipewire::{AudioStatus, StreamState};
use vstvoice_vst::{EditorError, PluginDescriptor, PluginInstance, ScanProgress, ScanReport};

use crate::{
    editor::{self, EmbeddedEditor},
    model::{Model, ScanUpdate},
    options::{Options, clear},
    reorder,
    spectrum::SpectrumPanel,
    x11::{center_on_parent, is_x11},
};

pub fn open(app: &gtk::Application) {
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("VSTVoice")
        .default_width(1000)
        .default_height(690)
        .width_request(640)
        .height_request(500)
        .build();
    let model = Rc::new(Model::new());
    let (workspace, view) = MainView::new(&window, model);
    window.set_child(Some(&workspace));
    window.add_css_class("vstvoice");
    window.present();
    view.model.scan();

    let weak = Rc::downgrade(&view);
    window.connect_close_request(move |_| {
        if let Some(view) = weak.upgrade() {
            view.native_editor.borrow_mut().take();
            view.model.save_plugin_states(None);
            if let Some(message) = view.model.config_message.borrow().as_deref() {
                eprintln!("{message}");
            }
        }
        glib::Propagation::Proceed
    });
    let weak = Rc::downgrade(&view);
    window.connect_unrealize(move |_| {
        if let Some(view) = weak.upgrade() {
            view.native_editor.borrow_mut().take();
        }
    });
    let window = window.downgrade();
    let mut next_status = std::time::Instant::now();
    let mut next_save = next_status + Duration::from_secs(2);
    glib::timeout_add_local(Duration::from_millis(33), move || {
        let Some(window) = window.upgrade() else {
            return glib::ControlFlow::Break;
        };

        view.spectrum.update(view.model.meter.snapshot());
        // GLVND rejects GLX on this thread while GTK's EGL context is current.
        if view.native_editor.borrow().is_some() {
            gtk::gdk::GLContext::clear_current();
        }
        view.model.poll_plugins();
        view.update_native_editor(&window);
        if let Some(update) = view.model.scan_update() {
            view.update_scan(update);
        }
        let now = std::time::Instant::now();
        if now >= next_save {
            // State capture can hold a plugin's processing lock for several audio blocks.
            if let Some(slot) = view.selected.get()
                && !view.model.audio.is_capturing()
            {
                view.model.save_plugin_states(Some(slot));
            }
            next_save = now + Duration::from_secs(2);
        }
        if now >= next_status {
            view.refresh_audio();
            next_status = now + Duration::from_millis(250);
        }
        glib::ControlFlow::Continue
    });
}

struct MainView {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    model: Rc<Model>,
    spectrum: SpectrumPanel,
    chain: gtk::ListBox,
    move_up: gtk::Button,
    move_down: gtk::Button,
    remove_dialog: glib::WeakRef<gtk::Window>,
    slot_ids: RefCell<Vec<SlotId>>,
    selected: Cell<Option<SlotId>>,
    editor_slot: Cell<Option<SlotId>>,
    rebuilding: Cell<bool>,
    plugin_panel: gtk::Box,
    editor_panel: gtk::Box,
    native_editor: RefCell<Option<(EmbeddedEditor, Rc<PluginInstance>)>>,
    catalog: gtk::ListBox,
    catalog_empty: gtk::Label,
    plugins: RefCell<Vec<PluginDescriptor>>,
    scan_dialog: RefCell<Option<ScanDialog>>,
    add_plugin: gtk::MenuButton,
    listen: gtk::Button,
    status: gtk::Label,
    config_status: gtk::Label,
    options: RefCell<Option<Rc<Options>>>,
    scan_message: RefCell<Option<String>>,
}

impl MainView {
    fn new(window: &gtk::ApplicationWindow, model: Rc<Model>) -> (gtk::Box, Rc<Self>) {
        let workspace = gtk::Box::new(gtk::Orientation::Vertical, 14);
        set_margins(&workspace, 16);

        let (spectrum_card, spectrum) = SpectrumPanel::new();
        workspace.append(&spectrum_card);

        let lower = gtk::Box::new(gtk::Orientation::Horizontal, 14);
        lower.set_vexpand(true);
        workspace.append(&lower);

        let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sidebar.add_css_class("vst-chain");
        sidebar.set_width_request(294);
        sidebar.set_hexpand(false);
        lower.append(&sidebar);

        let chain_content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        set_margins(&chain_content, 14);
        sidebar.append(&chain_content);

        let listen = gtk::Button::with_label(listen_label(model.settings.borrow().listening));
        listen.add_css_class("suggested-action");
        listen.set_tooltip_text(Some(
            "Monitor the processed microphone on the selected output",
        ));
        chain_content.append(&listen);

        let status = gtk::Label::new(Some("Connecting to PipeWire…"));
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        status.set_xalign(0.0);
        status.add_css_class("caption");
        status.add_css_class("dim-label");
        chain_content.append(&status);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.set_margin_top(9);
        let title = gtk::Label::new(Some("Plugin chain"));
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.add_css_class("heading");
        header.append(&title);

        let move_up = icon_button("go-up-symbolic", "Move Plugin Up");
        let move_down = icon_button("go-down-symbolic", "Move Plugin Down");
        header.append(&move_up);
        header.append(&move_down);

        let refresh_plugins = icon_button("view-refresh-symbolic", "Refresh Plugin Catalog");
        header.append(&refresh_plugins);

        let add_plugin = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("Add Plugin")
            .has_frame(false)
            .build();
        add_plugin.update_property(&[gtk::accessible::Property::Label("Add Plugin")]);
        let popover = gtk::Popover::new();
        popover.add_css_class("vst-catalog");
        let catalog_content = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search plugins")
            .build();
        let weak_popover = popover.downgrade();
        search.connect_stop_search(move |_| {
            if let Some(popover) = weak_popover.upgrade() {
                popover.popdown();
            }
        });
        catalog_content.append(&search);
        let catalog_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .width_request(440)
            .max_content_height(350)
            .propagate_natural_height(true)
            .build();
        catalog_scroll.add_css_class("vst-plugin-list");
        catalog_scroll.set_overflow(gtk::Overflow::Hidden);
        let catalog = gtk::ListBox::new();
        set_margins(&catalog, 12);
        catalog.set_selection_mode(gtk::SelectionMode::None);
        let catalog_empty = gtk::Label::new(Some("Scanning plugin folders…"));
        catalog_empty.add_css_class("dim-label");
        set_margins(&catalog_empty, 8);
        catalog.set_placeholder(Some(&catalog_empty));
        catalog_scroll.set_child(Some(&catalog));
        catalog_content.append(&catalog_scroll);
        popover.set_child(Some(&catalog_content));
        add_plugin.set_popover(Some(&popover));
        header.append(&add_plugin);
        chain_content.append(&header);

        let chain = gtk::ListBox::new();
        chain.add_css_class("navigation-sidebar");
        set_margins(&chain, 12);
        chain.set_selection_mode(gtk::SelectionMode::Single);
        let empty = gtk::Label::new(Some("No plugins in the chain"));
        empty.add_css_class("dim-label");
        empty.set_margin_top(10);
        empty.set_margin_bottom(10);
        chain.set_placeholder(Some(&empty));
        let chain_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&chain)
            .build();
        chain_scroll.add_css_class("vst-plugin-list");
        chain_scroll.set_overflow(gtk::Overflow::Hidden);
        chain_content.append(&chain_scroll);

        let options_button = gtk::Button::with_label("Options");
        chain_content.append(&options_button);

        let config_status = gtk::Label::new(None);
        config_status.set_xalign(0.0);
        config_status.set_wrap(true);
        config_status.add_css_class("caption");
        config_status.add_css_class("error");
        config_status.set_visible(false);
        chain_content.append(&config_status);

        let plugin_card = gtk::Box::new(gtk::Orientation::Vertical, 0);
        plugin_card.add_css_class("vst-plugin");
        plugin_card.set_hexpand(true);
        lower.append(&plugin_card);

        let editor_panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        editor_panel.set_vexpand(true);
        let plugin_panel = gtk::Box::new(gtk::Orientation::Vertical, 8);
        set_margins(&plugin_panel, 16);
        plugin_card.append(&plugin_panel);

        let view = Rc::new(Self {
            window: window.downgrade(),
            model,
            spectrum,
            chain,
            move_up,
            move_down,
            remove_dialog: glib::WeakRef::new(),
            slot_ids: RefCell::new(Vec::new()),
            selected: Cell::new(None),
            editor_slot: Cell::new(None),
            rebuilding: Cell::new(false),
            plugin_panel,
            editor_panel,
            native_editor: RefCell::new(None),
            catalog,
            catalog_empty,
            plugins: RefCell::new(Vec::new()),
            scan_dialog: RefCell::new(None),
            add_plugin,
            listen,
            status,
            config_status,
            options: RefCell::new(None),
            scan_message: RefCell::new(None),
        });

        let click = gtk::GestureClick::new();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&view);
        click.connect_pressed(move |click, _, _, _| {
            if let Some(view) = weak.upgrade()
                && let Some((editor, _)) = view.native_editor.borrow().as_ref()
            {
                editor.restore_host_focus(click.current_event_time());
            }
        });
        workspace.add_controller(click);

        let query = Rc::new(RefCell::new(String::new()));
        let weak = Rc::downgrade(&view);
        let filter_query = query.clone();
        view.catalog.set_filter_func(move |row| {
            let Some(view) = weak.upgrade() else {
                return false;
            };
            let plugins = view.plugins.borrow();
            let Some(plugin) = plugins.get(row.index() as usize) else {
                return false;
            };
            let query = filter_query.borrow();
            query.split_whitespace().all(|word| {
                plugin.name.to_lowercase().contains(word)
                    || plugin.format.to_string().to_lowercase().contains(word)
                    || plugin
                        .vendor
                        .as_ref()
                        .is_some_and(|vendor| vendor.to_lowercase().contains(word))
            })
        });
        let weak = Rc::downgrade(&view);
        search.connect_search_changed(move |entry| {
            if let Some(view) = weak.upgrade() {
                query.replace(entry.text().trim().to_lowercase());
                view.catalog.invalidate_filter();
                view.update_catalog_placeholder();
            }
        });
        let weak = Rc::downgrade(&view);
        view.catalog.connect_row_activated(move |_, row| {
            let Some(view) = weak.upgrade() else { return };
            let Some(plugin) = view.plugins.borrow().get(row.index() as usize).cloned() else {
                return;
            };
            view.add_plugin.popdown();
            let slot = view.model.add_plugin(plugin);
            view.selected.set(Some(slot));
            view.update_chain();
            if let Some(row) = view.chain.selected_row() {
                row.grab_focus();
            }
        });

        let weak = Rc::downgrade(&view);
        view.listen.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.model.toggle_listening();
                view.refresh_audio();
            }
        });

        let weak = Rc::downgrade(&view);
        view.chain.connect_row_selected(move |_, row| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            if !view.rebuilding.get() {
                let selected =
                    row.and_then(|row| view.slot_ids.borrow().get(row.index() as usize).copied());
                view.selected.set(selected);
                view.refresh_move_buttons();
                view.update_editor();
            }
        });

        let delete = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(&view);
        delete.connect_key_pressed(move |_, key, _, modifiers| {
            let plain = (modifiers & gtk::accelerator_get_default_mod_mask()).is_empty();
            if plain
                && matches!(key, gtk::gdk::Key::Delete | gtk::gdk::Key::KP_Delete)
                && let Some(view) = weak.upgrade()
                && let Some(slot) = view.selected.get()
            {
                view.confirm_remove(slot);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        view.chain.add_controller(delete);

        let weak = Rc::downgrade(&view);
        reorder::connect(&view.chain, move |row, destination| {
            if let Some(view) = weak.upgrade() {
                view.move_row(row, destination);
            }
        });

        for (button, direction) in [(&view.move_up, -1), (&view.move_down, 1)] {
            let weak = Rc::downgrade(&view);
            button.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade()
                    && let Some(row) = view.chain.selected_row()
                    && let Ok(destination) = usize::try_from(row.index() + direction)
                {
                    view.move_row(&row, destination);
                }
            });
        }

        let weak = Rc::downgrade(&view);
        refresh_plugins.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.refresh_plugins();
            }
        });

        let weak = Rc::downgrade(&view);
        options_button.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.open_options();
            }
        });

        view.update_chain();
        (workspace, view)
    }

    fn open_options(self: &Rc<Self>) {
        if let Some(open) = self.options.borrow().as_ref() {
            open.dialog.present();
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let options = Options::new(&window, self.model.clone());
        options.refresh_devices(&self.model.audio.status().devices);
        let message = self
            .model
            .config_message
            .borrow()
            .clone()
            .or_else(|| self.scan_message.borrow().clone());
        options.show_message(message.as_deref());
        let weak = Rc::downgrade(self);
        options.dialog.connect_close_request(move |_| {
            if let Some(view) = weak.upgrade() {
                view.options.borrow_mut().take();
            }
            glib::Propagation::Proceed
        });
        self.options.replace(Some(options.clone()));
        options.dialog.present();
    }

    fn refresh_plugins(&self) {
        if self.scan_dialog.borrow().is_some() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        self.add_plugin.popdown();
        let dialog = ScanDialog::new(&window);
        dialog.window.present();
        self.scan_dialog.replace(Some(dialog));
        self.model.scan();
    }

    fn update_scan(&self, update: ScanUpdate) {
        match update {
            ScanUpdate::Progress(progress) => {
                if let Some(dialog) = self.scan_dialog.borrow().as_ref() {
                    dialog.update(progress);
                }
                return;
            }
            ScanUpdate::Finished(report) => self.update_catalog(report),
            ScanUpdate::Failed => {
                self.set_scan_message(Some("The plugin scan stopped unexpectedly.".into()));
                self.update_catalog_placeholder();
            }
        }
        if let Some(dialog) = self.scan_dialog.take() {
            dialog.window.destroy();
        }
    }

    fn update_catalog(&self, report: ScanReport) {
        if let Some(options) = self.options.borrow().as_ref() {
            options.refresh_folders();
        }
        let message = report.issues.first().map(|issue| {
            let more = report.issues.len() - 1;
            let suffix = if more > 0 {
                format!(" ({more} more)")
            } else {
                String::new()
            };
            format!(
                "Could not scan {}. {}{suffix}",
                issue.path.display(),
                issue.error
            )
        });
        self.set_scan_message(message);

        while let Some(row) = self.catalog.row_at_index(0) {
            self.catalog.remove(&row);
        }
        self.plugins.replace(report.plugins);
        for plugin in self.plugins.borrow().iter() {
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&plugin_row(plugin, &plugin.name, 44, true)));
            row.set_tooltip_text(Some(&format!(
                "{} · {}\n{}",
                plugin.name,
                plugin.format,
                plugin.path.display()
            )));
            self.catalog.append(&row);
        }
        self.update_catalog_placeholder();
    }

    fn set_scan_message(&self, message: Option<String>) {
        if message != *self.scan_message.borrow() {
            if let Some(options) = self.options.borrow().as_ref() {
                let config_message = self.model.config_message.borrow();
                options.show_message(config_message.as_deref().or(message.as_deref()));
            }
            self.scan_message.replace(message);
        }
    }

    fn update_catalog_placeholder(&self) {
        let text = if !self.plugins.borrow().is_empty() {
            "No matching plugins."
        } else if self.model.is_scanning() {
            "Scanning plugin folders…"
        } else {
            "No plugins found in your folders."
        };
        self.catalog_empty.set_text(text);
    }

    fn update_chain(self: &Rc<Self>) {
        let slots = self.model.chain.slots();
        let ids: Vec<_> = slots.iter().map(|slot| slot.id).collect();
        self.rebuilding.set(true);
        while let Some(row) = self.chain.row_at_index(0) {
            self.chain.remove(&row);
        }

        let selected = self
            .selected
            .get()
            .and_then(|id| ids.iter().position(|slot| *slot == id));
        for slot in &slots {
            let row = gtk::ListBoxRow::new();
            let instance = self.model.loaded_plugin(slot.id);
            let name = instance
                .as_deref()
                .and_then(PluginInstance::name)
                .unwrap_or(&slot.plugin.name);
            let content = plugin_row(&slot.plugin, name, 28, false);
            content.add_css_class("vst-chain-slot");
            if slot.bypassed {
                content.add_css_class("bypassed");
            }

            let enabled = gtk::CheckButton::new();
            enabled.set_valign(gtk::Align::Center);
            enabled.set_active(!slot.bypassed);
            enabled.set_tooltip_text(Some("Enable or disable this plugin"));
            enabled.update_property(&[gtk::accessible::Property::Label(&format!("Enable {name}"))]);
            let id = slot.id;
            let model = self.model.clone();
            let weak_view = Rc::downgrade(self);
            let weak_content = content.downgrade();
            enabled.connect_toggled(move |button| {
                let enabled = button.is_active();
                let loaded = model.set_plugin_enabled(id, enabled);
                if let Some(content) = weak_content.upgrade() {
                    if enabled {
                        content.remove_css_class("bypassed");
                    } else {
                        content.add_css_class("bypassed");
                    }
                }
                if loaded
                    && let Some(view) = weak_view.upgrade()
                    && view.selected.get() == Some(id)
                {
                    view.update_editor();
                }
            });
            content.prepend(&enabled);
            row.set_child(Some(&content));
            self.chain.append(&row);
        }
        self.slot_ids.replace(ids);
        self.chain.select_row(
            selected
                .and_then(|i| self.chain.row_at_index(i as i32))
                .as_ref(),
        );
        self.rebuilding.set(false);
        self.refresh_move_buttons();
        self.update_editor();
    }

    fn refresh_move_buttons(&self) {
        let index = self.chain.selected_row().map(|row| row.index() as usize);
        self.move_up.set_sensitive(index.is_some_and(|i| i > 0));
        self.move_down
            .set_sensitive(index.is_some_and(|i| i + 1 < self.slot_ids.borrow().len()));
    }

    fn move_row(&self, row: &gtk::ListBoxRow, destination: usize) {
        let source = row.index() as usize;
        let Some(id) = self.slot_ids.borrow().get(source).copied() else {
            return;
        };
        if !self.model.move_plugin(id, destination) {
            return;
        }
        let selected = self.chain.selected_row();
        self.rebuilding.set(true);
        self.chain.remove(row);
        self.chain.insert(row, destination as i32);
        let mut ids = self.slot_ids.borrow_mut();
        ids.remove(source);
        ids.insert(destination, id);
        drop(ids);
        self.chain.select_row(selected.as_ref());
        self.rebuilding.set(false);
        self.refresh_move_buttons();
        if let Some(selected) = selected {
            selected.grab_focus();
        }
    }

    #[allow(
        deprecated,
        reason = "A GTK message dialog provides a centerable transient window"
    )]
    fn confirm_remove(self: &Rc<Self>, id: SlotId) {
        if let Some(dialog) = self.remove_dialog.upgrade() {
            dialog.present();
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(slot) = self
            .model
            .chain
            .slots()
            .into_iter()
            .find(|slot| slot.id == id)
        else {
            return;
        };
        let instance = self.model.loaded_plugin(id);
        let name = instance
            .as_deref()
            .and_then(PluginInstance::name)
            .unwrap_or(&slot.plugin.name);
        let dialog = gtk::MessageDialog::builder()
            .title("Remove Plugin")
            .text(format!("Remove “{name}” from the plugin chain?"))
            .transient_for(&window)
            .destroy_with_parent(true)
            .modal(true)
            .build();
        dialog.add_css_class("vstvoice");
        dialog.add_button("Cancel", gtk::ResponseType::Cancel);
        dialog
            .add_button("Remove", gtk::ResponseType::Accept)
            .add_css_class("destructive-action");
        dialog.set_default_response(gtk::ResponseType::Cancel);
        center_on_parent(&dialog, &window);
        self.remove_dialog.set(Some(dialog.upcast_ref()));
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            dialog.destroy();
            if let Some(view) = weak.upgrade() {
                view.remove_dialog.set(None);
                if response == gtk::ResponseType::Accept {
                    view.remove_slot(id);
                }
                if let Some(row) = view.chain.selected_row() {
                    row.grab_focus();
                }
            }
        });
        dialog.present();
    }

    fn remove_slot(self: &Rc<Self>, id: SlotId) {
        let Some(index) = self.slot_ids.borrow().iter().position(|slot| *slot == id) else {
            return;
        };
        self.native_editor.borrow_mut().take();
        self.model.remove_plugin(id);
        let slots = self.model.chain.slots();
        let next = slots.get(index).or_else(|| slots.last());
        self.selected.set(next.map(|slot| slot.id));
        self.update_chain();
    }

    fn update_editor(self: &Rc<Self>) {
        self.native_editor.borrow_mut().take();
        let selected = self.selected.get();
        if let Some(previous) = self.editor_slot.replace(selected) {
            self.model.save_plugin_states(Some(previous));
        }
        clear(&self.editor_panel);
        clear(&self.plugin_panel);
        let slot = self
            .model
            .chain
            .slots()
            .into_iter()
            .find(|slot| Some(slot.id) == selected);
        if let Some(slot) = slot {
            self.show_slot(slot);
        } else {
            let placeholder = gtk::Box::new(gtk::Orientation::Vertical, 10);
            placeholder.set_vexpand(true);
            placeholder.set_valign(gtk::Align::Center);
            let icon = gtk::Image::from_icon_name("audio-x-generic-symbolic");
            icon.set_pixel_size(42);
            icon.add_css_class("dim-label");
            let title = gtk::Label::new(Some("No plugin selected"));
            title.add_css_class("title-3");
            let description = gtk::Label::new(Some("Add or select a plugin in the chain."));
            description.add_css_class("dim-label");
            description.set_wrap(true);
            placeholder.append(&icon);
            placeholder.append(&title);
            placeholder.append(&description);
            self.plugin_panel.append(&placeholder);
        }
    }

    fn update_native_editor(&self, window: &gtk::ApplicationWindow) {
        let mut native = self.native_editor.borrow_mut();
        let Some((editor, instance)) = native.as_mut() else {
            return;
        };
        match editor.update(window.upcast_ref(), &self.editor_panel, instance) {
            Ok(()) => {}
            Err(error) => {
                let (editor, instance) = native.take().unwrap();
                drop(editor);
                if !matches!(error, EditorError::Closed) || is_x11(&RootExt::display(window)) {
                    editor::parameters(&self.editor_panel, Ok(instance), Some(&error.to_string()));
                }
            }
        }
    }

    fn show_slot(self: &Rc<Self>, slot: SlotView) {
        let instance = self.model.plugin_instance(slot.id);
        let display_name = instance
            .as_ref()
            .ok()
            .and_then(|plugin| plugin.name())
            .unwrap_or(&slot.plugin.name);
        let heading = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = gtk::Label::new(Some(display_name));
        title.add_css_class("title-2");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_tooltip_text(Some(display_name));
        title_row.append(&title);

        let remove = icon_button("user-trash-symbolic", "Remove Plugin");
        remove.add_css_class("destructive-action");
        let weak = Rc::downgrade(self);
        remove.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.confirm_remove(slot.id);
            }
        });
        title_row.append(&remove);
        heading.append(&title_row);

        let metadata = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let path = slot.plugin.path.to_string_lossy();
        let format = slot.plugin.format.to_string();
        let details = [
            Some(format.as_str()),
            slot.plugin.vendor.as_deref(),
            slot.plugin.version.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let kind = gtk::Label::new(Some(&details));
        kind.add_css_class("caption");
        kind.add_css_class("dim-label");
        kind.set_ellipsize(gtk::pango::EllipsizeMode::End);
        kind.set_max_width_chars(32);
        kind.set_tooltip_text(Some(&details));
        metadata.append(&kind);
        let file = gtk::Label::new(Some(&path));
        file.add_css_class("caption");
        file.add_css_class("dim-label");
        file.set_xalign(0.0);
        file.set_hexpand(true);
        file.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        file.set_tooltip_text(Some(&path));
        metadata.append(&file);
        heading.append(&metadata);
        self.plugin_panel.append(&heading);
        self.plugin_panel
            .append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        self.plugin_panel.append(&self.editor_panel);

        match instance {
            Ok(instance) => {
                let Some(window) = self.window.upgrade() else {
                    return;
                };
                if !is_x11(&RootExt::display(&window)) && !instance.has_no_editor() {
                    let open = gtk::Button::with_label("Open Plugin Editor");
                    title_row.append(&open);
                    editor::parameters(&self.editor_panel, Ok(instance.clone()), None);
                    let weak = Rc::downgrade(self);
                    let title = title.text();
                    open.connect_clicked(move |_| {
                        let Some(view) = weak.upgrade() else {
                            return;
                        };
                        let mut native = view.native_editor.borrow_mut();
                        if let Some((editor, _)) = native.as_ref() {
                            editor.present_separate();
                            return;
                        }
                        match EmbeddedEditor::open_separate(&title, &instance) {
                            Ok(editor) => {
                                *native = Some((editor, instance.clone()));
                                editor::parameters(&view.editor_panel, Ok(instance.clone()), None);
                            }
                            Err(error) => editor::parameters(
                                &view.editor_panel,
                                Ok(instance.clone()),
                                Some(&error.to_string()),
                            ),
                        }
                    });
                    return;
                }
                match EmbeddedEditor::new(window.upcast_ref(), &instance) {
                    Ok(editor) => {
                        self.native_editor.replace(Some((editor, instance)));
                    }
                    Err(error) => {
                        editor::parameters(
                            &self.editor_panel,
                            Ok(instance),
                            Some(&error.to_string()),
                        );
                    }
                }
            }
            Err(error) => editor::parameters(&self.editor_panel, Err(error), None),
        }
    }

    fn refresh_audio(&self) {
        let config_message = self.model.config_message.borrow();
        let scan_message = self.scan_message.borrow();
        let config = config_message
            .as_deref()
            .or(scan_message.as_deref())
            .unwrap_or_default();
        if self.config_status.label() != config {
            self.config_status.set_text(config);
            self.config_status.set_visible(!config.is_empty());
        }
        let state = self.model.audio.status();
        if let Some(options) = self.options.borrow().as_ref() {
            options.refresh_devices(&state.devices);
        }
        let listening = self.model.settings.borrow().listening;
        let label = listen_label(listening);
        if self.listen.label().as_deref() != Some(label) {
            self.listen.set_label(label);
        }
        let (text, details) = audio_label(&state, listening);
        if self.status.label() != text {
            self.status.set_text(text);
        }
        if self.status.tooltip_text().as_deref() != details {
            self.status.set_tooltip_text(details);
        }
    }
}

struct ScanDialog {
    window: gtk::Window,
    progress: gtk::ProgressBar,
}

impl ScanDialog {
    fn new(parent: &gtk::ApplicationWindow) -> Self {
        let progress = gtk::ProgressBar::builder()
            .show_text(true)
            .text("Preparing scan…")
            .build();
        set_margins(&progress, 24);
        let window = gtk::Window::builder()
            .title("Refreshing Plugin Catalog")
            .transient_for(parent)
            .destroy_with_parent(true)
            .modal(true)
            .deletable(false)
            .resizable(false)
            .default_width(360)
            .child(&progress)
            .build();
        window.add_css_class("vstvoice");
        center_on_parent(&window, parent);
        Self { window, progress }
    }

    fn update(&self, progress: ScanProgress) {
        let (completed, total, offset, label) = match progress {
            ScanProgress::Folders { completed, total } => {
                (completed, total, 0.0, "folders scanned")
            }
            ScanProgress::Modules { completed, total } => {
                (completed, total, 0.5, "plugin modules checked")
            }
        };
        let fraction = if total == 0 {
            1.0
        } else {
            completed as f64 / total as f64
        };
        self.progress.set_fraction(offset + fraction * 0.5);
        self.progress
            .set_text(Some(&format!("{completed} of {total} {label}")));
    }
}

fn icon_button(icon: &str, label: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.add_css_class("flat");
    button.set_tooltip_text(Some(label));
    button.update_property(&[gtk::accessible::Property::Label(label)]);
    button
}

fn listen_label(listening: bool) -> &'static str {
    if listening {
        "Stop Listening"
    } else {
        "Listen"
    }
}

fn audio_label(status: &AudioStatus, listening: bool) -> (&str, Option<&str>) {
    if let Some(error) = &status.connection_error {
        return ("PipeWire unavailable", Some(error));
    }
    if let StreamState::Error(error) = &status.capture {
        return ("Microphone unavailable", Some(error));
    }
    if let StreamState::Error(error) = &status.virtual_source {
        return ("Virtual microphone unavailable", Some(error));
    }
    if listening && let StreamState::Error(error) = &status.monitor {
        return ("Output unavailable", Some(error));
    }
    if status.capture == StreamState::Streaming {
        if status.monitor == StreamState::Streaming {
            ("Listening", None)
        } else if listening {
            ("Connecting to output…", None)
        } else {
            ("Microphone active", None)
        }
    } else if status.capture == StreamState::Offline {
        ("Connecting to PipeWire…", None)
    } else {
        ("Waiting for microphone…", None)
    }
}

fn plugin_row(
    plugin: &PluginDescriptor,
    display_name: &str,
    name_width: i32,
    show_vendor: bool,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_margin_start(14);
    row.set_margin_end(14);
    row.set_margin_top(8);
    row.set_margin_bottom(8);
    let name = gtk::Label::new(Some(display_name));
    name.set_hexpand(true);
    name.set_xalign(0.0);
    name.set_wrap(true);
    name.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    name.set_max_width_chars(name_width);
    if let Some(vendor) = plugin.vendor.as_deref().filter(|_| show_vendor) {
        let labels = gtk::Box::new(gtk::Orientation::Vertical, 2);
        labels.set_hexpand(true);
        labels.append(&name);
        let vendor = gtk::Label::new(Some(vendor));
        vendor.set_xalign(0.0);
        vendor.set_ellipsize(gtk::pango::EllipsizeMode::End);
        vendor.add_css_class("caption");
        vendor.add_css_class("dim-label");
        labels.append(&vendor);
        row.append(&labels);
    } else {
        row.append(&name);
    }

    let kind = gtk::Label::new(Some(&plugin.format.to_string()));
    kind.add_css_class("caption");
    row.append(&kind);
    row
}

pub(crate) fn set_margins(widget: &impl IsA<gtk::Widget>, size: i32) {
    widget.set_margin_top(size);
    widget.set_margin_bottom(size);
    widget.set_margin_start(size);
    widget.set_margin_end(size);
}
