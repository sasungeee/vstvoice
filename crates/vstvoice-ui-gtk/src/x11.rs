use std::{
    ffi::{c_int, c_uint, c_ulong, c_void},
    ptr::NonNull,
};

use gtk::{gdk, glib, glib::translate::ToGlibPtr, prelude::*};

unsafe extern "C" {
    fn gdk_x11_display_get_type() -> glib::ffi::GType;
    fn vstvoice_x11_editor_new(
        surface: *mut gdk::ffi::GdkSurface,
        error: *mut c_int,
    ) -> *mut c_void;
    fn vstvoice_x11_editor_display(editor: *mut c_void) -> *mut c_void;
    fn vstvoice_x11_editor_parent(editor: *mut c_void) -> c_ulong;
    fn vstvoice_x11_editor_place(
        editor: *mut c_void,
        x: c_int,
        y: c_int,
        width: c_uint,
        height: c_uint,
        source_width: c_uint,
        source_height: c_uint,
        visible: glib::ffi::gboolean,
    ) -> c_int;
    fn vstvoice_x11_editor_redraw(editor: *mut c_void);
    fn vstvoice_x11_editor_restore_host_focus(editor: *mut c_void, timestamp: c_uint);
    fn vstvoice_x11_editor_child_size(
        editor: *mut c_void,
        width: *mut c_uint,
        height: *mut c_uint,
    ) -> glib::ffi::gboolean;
    fn vstvoice_x11_editor_free(editor: *mut c_void);
    fn vstvoice_x11_mark_dialog(surface: *mut gdk::ffi::GdkSurface);
    fn vstvoice_x11_center_dialog(
        dialog: *mut gdk::ffi::GdkSurface,
        parent: *mut gdk::ffi::GdkSurface,
    );
}

pub fn is_x11(display: &gdk::Display) -> bool {
    use glib::translate::FromGlib;

    display
        .type_()
        .is_a(unsafe { glib::Type::from_glib(gdk_x11_display_get_type()) })
}

pub fn open_display() -> Option<gdk::Display> {
    let name = std::env::var("DISPLAY")
        .ok()
        .filter(|name| !name.is_empty())?;
    let manager = gdk::DisplayManager::get();
    manager
        .list_displays()
        .into_iter()
        .find(|display| is_x11(display) && display.name() == name)
        .or_else(|| gdk::Display::open(Some(&name)).filter(is_x11))
}

pub struct Window(NonNull<c_void>);

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub origin: (i32, i32),
    pub size: (u32, u32),
    pub source: Option<(u32, u32)>,
    pub visible: bool,
}

impl Window {
    pub fn new(surface: &gdk::Surface) -> Result<Self, String> {
        let mut error = 0;
        NonNull::new(unsafe { vstvoice_x11_editor_new(surface.to_glib_none().0, &mut error) })
            .map(Self)
            .ok_or_else(|| match error {
                -1 => "Embedding this editor requires an X11 surface.".into(),
                -2 => "The GTK window has already been closed.".into(),
                _ => format!("Creating the X11 parent window failed (X11 error {error})."),
            })
    }

    pub fn display(&self) -> *mut c_void {
        unsafe { vstvoice_x11_editor_display(self.0.as_ptr()) }
    }

    pub fn parent(&self) -> c_ulong {
        unsafe { vstvoice_x11_editor_parent(self.0.as_ptr()) }
    }

    pub fn place(&self, placement: Option<Placement>) -> Result<(), String> {
        let placement = placement.unwrap_or(Placement {
            origin: (0, 0),
            size: (0, 0),
            source: None,
            visible: false,
        });
        let (source_width, source_height) = placement.source.unwrap_or_default();
        let error = unsafe {
            vstvoice_x11_editor_place(
                self.0.as_ptr(),
                placement.origin.0,
                placement.origin.1,
                placement.size.0,
                placement.size.1,
                source_width,
                source_height,
                i32::from(placement.visible),
            )
        };
        match error {
            0 => Ok(()),
            -2 => Err("The GTK window has already been closed.".into()),
            -3 => Err("This X11 display does not support editor scaling.".into()),
            _ => Err(format!(
                "Positioning the embedded editor failed (X11 error {error})."
            )),
        }
    }

    pub fn redraw(&self) {
        unsafe { vstvoice_x11_editor_redraw(self.0.as_ptr()) };
    }

    pub fn restore_host_focus(&self, timestamp: u32) {
        unsafe { vstvoice_x11_editor_restore_host_focus(self.0.as_ptr(), timestamp) };
    }

    pub fn child_size(&self) -> Option<(u32, u32)> {
        let (mut width, mut height) = (0, 0);
        let mapped =
            unsafe { vstvoice_x11_editor_child_size(self.0.as_ptr(), &mut width, &mut height) };
        (mapped != 0).then_some((width, height))
    }
}

pub fn center_on_parent(dialog: &impl IsA<gtk::Window>, parent: &impl IsA<gtk::Window>) {
    let parent = parent.upcast_ref::<gtk::Window>().downgrade();
    let dialog = dialog.upcast_ref::<gtk::Window>();
    dialog.connect_realize(|dialog| {
        if let Some(surface) = dialog.surface() {
            unsafe { vstvoice_x11_mark_dialog(surface.to_glib_none().0) };
        }
    });
    dialog.connect_map(move |dialog| {
        if let (Some(dialog), Some(parent)) = (
            dialog.surface(),
            parent.upgrade().and_then(|parent| parent.surface()),
        ) {
            unsafe {
                vstvoice_x11_center_dialog(dialog.to_glib_none().0, parent.to_glib_none().0);
            }
        }
    });
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe { vstvoice_x11_editor_free(self.0.as_ptr()) };
    }
}
