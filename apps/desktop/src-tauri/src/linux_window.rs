//! Место и размер окна на Linux одной просьбой.
//!
//! GTK двигает окно сразу, а новый размер просит позже, и оконный менеджер
//! прижимает к экрану окно ещё старого размера. Поэтому здесь X-окно просят
//! о месте и размере вместе, а потом смотрят, выполнена ли просьба.

use gtk::glib::ControlFlow;
use gtk::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

const TICK: Duration = Duration::from_millis(15);
/// Сколько тиков подряд окно должно простоять как просили.
const STEADY: u32 = 2;
/// Через сколько тиков просить снова.
const RETRY: u32 = 4;
/// Дольше не ждать: оконный менеджер решил по-своему.
const GIVE_UP: u32 = 40;
/// То же, пока окно не показали.
const GIVE_UP_HIDDEN: u32 = 130;

thread_local! {
    /// Номер последней просьбы по метке окна: новая отменяет прежнюю.
    static LAST: RefCell<HashMap<String, u64>> = RefCell::new(HashMap::new());
}

#[derive(Debug, PartialEq)]
enum Step {
    Wait,
    Again,
    Done,
}

#[derive(Default)]
struct Watch {
    hidden: u32,
    shown: u32,
    steady: u32,
}

impl Watch {
    fn step(&mut self, mapped: bool, in_place: bool) -> Step {
        if !mapped {
            self.hidden += 1;
            return if self.hidden >= GIVE_UP_HIDDEN {
                Step::Done
            } else {
                Step::Wait
            };
        }
        self.shown += 1;
        self.steady = if in_place { self.steady + 1 } else { 0 };
        if self.steady >= STEADY || self.shown >= GIVE_UP {
            Step::Done
        } else if !in_place && self.shown.is_multiple_of(RETRY) {
            Step::Again
        } else {
            Step::Wait
        }
    }
}

/// Поставить окно: место и размер в физических пикселях. `fixed` — человек
/// размер не меняет, а до места окно прозрачное, чтобы прыжка не было видно.
pub fn place(w: &tauri::WebviewWindow, at: (i32, i32), size: (u32, u32), fixed: bool) {
    let win = w.clone();
    let _ = w.run_on_main_thread(move || {
        let Ok(gtk) = win.gtk_window() else { return };
        let k = gtk.scale_factor().max(1);
        let at = (at.0 / k, at.1 / k);
        let size = ((size.0 as i32 / k).max(1), (size.1 as i32 / k).max(1));
        if fixed && !gtk.is_mapped() {
            // Пока X-окна нет, прозрачность до него не доходит.
            gtk.realize();
            gtk.set_opacity(0.0);
        }
        ask(&gtk, at, size, fixed);
        let label = win.label().to_string();
        let turn = LAST.with_borrow_mut(|l| {
            let n = l.entry(label.clone()).or_default();
            *n += 1;
            *n
        });
        let mut watch = Watch::default();
        gtk::glib::timeout_add_local(TICK, move || {
            if LAST.with_borrow(|l| l.get(&label) != Some(&turn)) {
                return ControlFlow::Break;
            }
            // Чистый Wayland места не сообщает: хватит размера.
            let in_place = gtk.window().is_some_and(|g| {
                (g.width(), g.height()) == size && (!on_x11(&g) || g.root_origin() == at)
            });
            match watch.step(gtk.is_mapped(), in_place) {
                Step::Wait => ControlFlow::Continue,
                Step::Again => {
                    ask(&gtk, at, size, fixed);
                    ControlFlow::Continue
                }
                Step::Done => {
                    if fixed {
                        gtk.set_opacity(1.0);
                    }
                    ControlFlow::Break
                }
            }
        });
    });
}

fn on_x11(g: &gtk::gdk::Window) -> bool {
    g.is::<gdkx11::X11Window>()
}

fn ask(gtk: &gtk::ApplicationWindow, at: (i32, i32), size: (i32, i32), fixed: bool) {
    let x11 = gtk.window().filter(on_x11);
    // У окна неизменяемого размера пределы равны нынешнему размеру, и оконный
    // менеджер прижал бы окно по нему. Новые пределы ставим прямо X-окну, чтобы
    // он узнал о них раньше, чем о новом размере.
    if fixed || !gtk.is_resizable() {
        let geometry = gtk::gdk::Geometry::new(
            size.0,
            size.1,
            size.0,
            size.1,
            0,
            0,
            0,
            0,
            0.0,
            0.0,
            gtk::gdk::Gravity::NorthWest,
        );
        let mask = gtk::gdk::WindowHints::MIN_SIZE | gtk::gdk::WindowHints::MAX_SIZE;
        if fixed {
            // Неизменяемое окно GTK не делает ниже 200 px: держат пределы.
            gtk.set_resizable(true);
            gtk.set_geometry_hints(None::<&gtk::Widget>, Some(&geometry), mask);
        }
        if let Some(g) = &x11 {
            g.set_geometry_hints(&geometry, mask);
        }
    }
    gtk.resize(size.0, size.1);
    // Показанное окно `move_` сдвинул бы сразу, ещё старого размера.
    if !gtk.is_mapped() || x11.is_none() {
        gtk.move_(at.0, at.1);
    }
    if let Some(g) = &x11 {
        g.move_resize(at.0, at.1, size.0, size.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_place_and_gives_up() {
        // Встало сразу: два тика подряд — и готово.
        let mut w = Watch::default();
        assert_eq!(w.step(true, true), Step::Wait);
        assert_eq!(w.step(true, true), Step::Done);

        // Сбилось после первого тика: счёт заново, на четвёртом просим снова.
        let mut w = Watch::default();
        assert_eq!(w.step(true, true), Step::Wait);
        assert_eq!(w.step(true, false), Step::Wait);
        assert_eq!(w.step(true, false), Step::Wait);
        assert_eq!(w.step(true, false), Step::Again);

        // Не встало совсем или не показали: ожидание всё равно кончается,
        // иначе напоминание осталось бы прозрачным.
        for mapped in [true, false] {
            let mut w = Watch::default();
            assert!((0..GIVE_UP_HIDDEN).any(|_| w.step(mapped, false) == Step::Done));
        }
    }
}
