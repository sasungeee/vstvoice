//! The small subset of libadwaita's C API used by this GTK frontend.

use std::ffi::{CStr, c_char};

use gtk::{gio, glib, glib::translate::from_glib_full, prelude::*};

const APPLICATION_ID: &CStr = c"io.github.sasungeee.vstvoice";

unsafe extern "C" {
    fn adw_get_minor_version() -> u32;
    fn adw_application_new(
        id: *const c_char,
        flags: gio::ffi::GApplicationFlags,
    ) -> *mut gtk::ffi::GtkApplication;
}

pub fn application() -> gtk::Application {
    // AdwApplication derives GtkApplication. The constructor transfers ownership.
    unsafe { from_glib_full(adw_application_new(APPLICATION_ID.as_ptr(), 0)) }
}

#[allow(
    deprecated,
    reason = "GTK 4.10 has no replacement for named theme color lookup"
)]
fn install_theme(custom_gtk_theme: bool) {
    let display = gtk::gdk::Display::default().expect("GTK application display");
    let provider = gtk::CssProvider::new();
    let mut css = include_str!("style.css").to_owned();
    let modern_gtk = gtk::check_version(4, 16, 0).is_none();
    let modern_adwaita = modern_gtk && unsafe { adw_get_minor_version() } >= 6;
    let settings_widget = gtk::Label::new(None);
    let context = settings_widget.style_context();
    for (name, legacy) in [
        ("window_bg_color", "theme_bg_color"),
        ("window_fg_color", "theme_fg_color"),
        ("view_bg_color", "theme_base_color"),
        ("view_fg_color", "theme_text_color"),
        ("sidebar_bg_color", "theme_bg_color"),
        ("sidebar_fg_color", "theme_fg_color"),
        ("sidebar_backdrop_color", "theme_unfocused_bg_color"),
        ("card_bg_color", "theme_base_color"),
        ("card_fg_color", "theme_text_color"),
        ("accent_bg_color", "theme_selected_bg_color"),
    ] {
        let reference = format!("@{name}");
        let variable = format!("--{}", name.replace('_', "-"));
        if custom_gtk_theme {
            if context.lookup_color(name).is_none() {
                if modern_gtk {
                    css = css.replace(&reference, &format!("var({variable}, @{legacy})"));
                } else {
                    css = css.replace(&reference, &format!("@{legacy}"));
                }
            }
        } else if modern_adwaita {
            css = css.replace(&reference, &format!("var({variable})"));
        }
    }
    if modern_adwaita && !custom_gtk_theme {
        css = css.replace("@borders", "var(--border-color)");
    }
    provider.load_from_data(&css);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

pub fn run() -> glib::ExitCode {
    // Linux plugin editors use X11 embedding, including in Wayland sessions with XWayland.
    gtk::gdk::set_allowed_backends("x11,wayland,*");
    if let Err(error) = gtk::init() {
        eprintln!("Could not initialize GTK: {error}");
        return glib::ExitCode::FAILURE;
    }
    // AdwApplication installs Adwaita as the GTK theme. Keep the user's chosen GTK
    // stylesheet when the desktop uses a different theme for its GTK applications.
    let theme_override = std::env::var_os("GTK_THEME").is_some_and(|name| !name.is_empty());
    let custom_gtk_theme = theme_override
        || gtk::Settings::default()
            .and_then(|settings| settings.gtk_theme_name())
            .is_some_and(|name| {
                !matches!(
                    name.as_str(),
                    "Adwaita" | "Adwaita-empty" | "Default" | "HighContrast"
                )
            });
    let app = if custom_gtk_theme {
        gtk::Application::builder()
            .application_id(APPLICATION_ID.to_str().expect("valid GTK application ID"))
            .build()
    } else {
        application()
    };
    app.connect_startup(move |_| install_theme(custom_gtk_theme));
    app.connect_activate(|app| {
        if let Some(window) = app.active_window() {
            window.present();
        } else {
            crate::window::open(app);
        }
    });
    app.run()
}
