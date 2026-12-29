//! Windows can report a bogus window size (a negative height read as u16, 65496)
//! after a move onto another monitor; the software renderer panics on sizes past i16.

use std::cell::Cell;
use std::path::PathBuf;

use slint::winit_030::winit::dpi::PhysicalSize;
use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};
use slint::winit_030::{EventResult, WinitWindowAccessor};

const MAX_SIDE: u32 = i16::MAX as u32;

pub enum DropEvent {
    Hover,
    Cancel,
    Drop(PathBuf),
    Maximized(bool),
    /// Windows switched between light and dark.
    ThemeChanged,
}

pub fn sane(w: u32, h: u32) -> bool {
    w <= MAX_SIDE && h <= MAX_SIDE
}

pub fn install(window: &slint::Window, mut on_drop: impl FnMut(DropEvent) + 'static) {
    let last = Cell::new(PhysicalSize::new(window.size().width, window.size().height));
    let last_max = Cell::new(false);
    let pointer = Cell::new((0.0, 0.0));
    window.on_winit_window_event(move |w, e| match e {
        WindowEvent::Resized(s) => {
            if sane(s.width, s.height) {
                last.set(*s);
                let mut is_max = last_max.get();
                w.with_winit_window(|ww| is_max = ww.is_maximized());
                if is_max != last_max.replace(is_max) {
                    on_drop(DropEvent::Maximized(is_max));
                }
                return EventResult::Propagate;
            }
            let back = last.get();
            if back.width > 0 && back.height > 0 {
                w.with_winit_window(|ww| ww.request_inner_size(back));
            }
            EventResult::PreventDefault
        }
        WindowEvent::RedrawRequested => {
            crate::frames::drawn();
            EventResult::Propagate
        }
        WindowEvent::ThemeChanged(_) => {
            on_drop(DropEvent::ThemeChanged);
            EventResult::Propagate
        }
        WindowEvent::HoveredFile(_) => {
            on_drop(DropEvent::Hover);
            EventResult::Propagate
        }
        WindowEvent::HoveredFileCancelled => {
            on_drop(DropEvent::Cancel);
            EventResult::Propagate
        }
        WindowEvent::DroppedFile(path) => {
            on_drop(DropEvent::Drop(path.clone()));
            EventResult::Propagate
        }
        WindowEvent::CursorMoved { position, .. } => {
            let at = position.to_logical::<f32>(f64::from(w.scale_factor().max(0.1)));
            pointer.set((at.x, at.y));
            crate::lists::pointer_moved(at.y);
            EventResult::Propagate
        }
        WindowEvent::MouseInput { state: ElementState::Pressed, .. } => {
            let (x, y) = pointer.get();
            crate::lists::pointer_pressed(x, y);
            EventResult::Propagate
        }
        WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } | WindowEvent::Focused(false) => {
            crate::lists::pointer_released();
            EventResult::Propagate
        }
        _ => EventResult::Propagate,
    });
}

#[cfg(test)]
mod tests {
    use super::sane;

    #[test]
    fn wrapped_negative_sizes_are_rejected() {
        assert!(sane(1484, 911));
        assert!(sane(32767, 32767));
        assert!(!sane(1484, 65496));
        assert!(!sane(65535, 900));
    }
}
