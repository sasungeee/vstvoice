use std::{cell::RefCell, rc::Rc};

use gtk::{gdk, glib, graphene, prelude::*};

pub fn connect(list: &gtk::ListBox, move_row: impl Fn(&gtk::ListBoxRow, usize) + 'static) {
    let gesture = gtk::GestureDrag::builder()
        .button(1)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let current = Rc::new(RefCell::new(None::<RowDrag>));

    let state = current.clone();
    gesture.connect_drag_begin(move |gesture, x, y| {
        let Some(list) = gesture.widget().and_downcast::<gtk::ListBox>() else {
            return;
        };
        let on_checkbox = list
            .pick(x, y, gtk::PickFlags::DEFAULT)
            .is_some_and(|widget| {
                widget.is::<gtk::CheckButton>()
                    || widget.ancestor(gtk::CheckButton::static_type()).is_some()
            });
        if !on_checkbox && let Some(row) = list.row_at_y(y as i32) {
            state.replace(Some(RowDrag {
                source: row,
                active: false,
                target: None,
            }));
        } else {
            gesture.set_state(gtk::EventSequenceState::Denied);
        }
    });

    let state = current.clone();
    gesture.connect_drag_update(move |gesture, dx, dy| {
        let (Some(list), Some((x, y))) = (
            gesture.widget().and_downcast::<gtk::ListBox>(),
            gesture.start_point(),
        ) else {
            return;
        };
        let x_end = x + dx;
        let y_end = y + dy;
        let active = state.borrow().as_ref().is_some_and(|drag| drag.active);
        if !active
            && (!list.drag_check_threshold(x as i32, y as i32, x_end as i32, y_end as i32)
                || !gesture.set_state(gtk::EventSequenceState::Claimed))
        {
            return;
        }
        if let Some(drag) = state.borrow_mut().as_mut() {
            if !drag.active {
                drag.active = true;
                drag.source.add_css_class("vst-drag-source");
            }
            drag.show_target(target_at(&list, x_end, y_end));
        }
    });

    let state = current.clone();
    gesture.connect_drag_end(move |gesture, dx, dy| {
        let Some(drag) = state.take() else { return };
        let source = drag.source.clone();
        let active = drag.active;
        drop(drag);
        if active
            && let Some(list) = gesture.widget().and_downcast::<gtk::ListBox>()
            && source.parent().as_ref() == Some(list.upcast_ref())
            && let Some((x, y)) = gesture.start_point()
            && let Some(target) = target_at(&list, x + dx, y + dy)
        {
            let insertion = target.row.index() + i32::from(!target.before);
            let destination = insertion - i32::from(source.index() < insertion);
            move_row(&source, destination as usize);
        }
    });

    let state = current.clone();
    gesture.connect_cancel(move |_, _| {
        state.take();
    });
    let keys = gtk::EventControllerKey::new();
    let cancel = gesture.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape && current.borrow().as_ref().is_some_and(|drag| drag.active) {
            current.take();
            if let Some(gesture) = cancel.upgrade() {
                gesture.reset();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    list.add_controller(keys);
    list.add_controller(gesture);
}

struct RowDrag {
    source: gtk::ListBoxRow,
    active: bool,
    target: Option<DropPosition>,
}

impl RowDrag {
    fn show_target(&mut self, target: Option<DropPosition>) {
        if self.target == target {
            return;
        }
        if let Some(previous) = self.target.take() {
            previous.row.remove_css_class(previous.css_class());
        }
        if let Some(target) = &target {
            target.row.add_css_class(target.css_class());
        }
        self.target = target;
    }
}

impl Drop for RowDrag {
    fn drop(&mut self) {
        self.source.remove_css_class("vst-drag-source");
        self.show_target(None);
    }
}

#[derive(PartialEq)]
struct DropPosition {
    row: gtk::ListBoxRow,
    before: bool,
}

impl DropPosition {
    fn css_class(&self) -> &'static str {
        if self.before {
            "vst-drop-before"
        } else {
            "vst-drop-after"
        }
    }
}

fn target_at(list: &gtk::ListBox, x: f64, y: f64) -> Option<DropPosition> {
    let viewport = list.ancestor(gtk::Viewport::static_type())?;
    let point = list.compute_point(&viewport, &graphene::Point::new(x as f32, y as f32))?;
    if !list.contains(x, y) || !viewport.contains(point.x().into(), point.y().into()) {
        return None;
    }

    let mut last = None;
    for index in 0.. {
        let Some(row) = list.row_at_index(index) else {
            break;
        };
        let bounds = row.compute_bounds(list)?;
        if y < f64::from(bounds.y() + bounds.height() / 2.0) {
            return Some(DropPosition { row, before: true });
        }
        last = Some(DropPosition { row, before: false });
    }
    last
}
