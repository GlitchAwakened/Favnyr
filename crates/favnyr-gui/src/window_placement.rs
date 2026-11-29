//! Optional window placement, updated only by native geometry events.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use favnyr_core::{
    Config,
    config::{WindowMonitor, WindowPosition},
};
use slint::{
    ComponentHandle,
    winit_030::{EventResult, WinitWindowAccessor, winit},
};
use winit::{event::WindowEvent, monitor::MonitorHandle, window::Window};

use crate::MainWindow;

#[derive(Clone)]
pub(crate) struct Snapshot {
    pub position: WindowPosition,
    pub size: (u32, u32),
}

#[derive(Default)]
pub(crate) struct State {
    last_normal: RefCell<Option<Snapshot>>,
}

struct Screen {
    identity: WindowMonitor,
    work: (i32, i32, u32, u32),
    scale: f64,
    decoration: (u32, u32),
}

impl Screen {
    fn read(monitor: &MonitorHandle, window: &Window) -> Option<Self> {
        let origin = monitor.position();
        let size = monitor.size();
        if size.width == 0 || size.height == 0 {
            return None;
        }
        let scale = monitor.scale_factor();
        if !scale.is_finite() || scale <= 0.0 {
            return None;
        }
        let inner = window.inner_size();
        let outer = window.outer_size();
        let screen = Self {
            identity: WindowMonitor {
                name: monitor.name(),
                x: origin.x,
                y: origin.y,
                width: size.width,
                height: size.height,
            },
            work: (origin.x, origin.y, size.width, size.height),
            scale,
            decoration: (
                outer.width.saturating_sub(inner.width),
                outer.height.saturating_sub(inner.height),
            ),
        };
        #[cfg(windows)]
        let screen = {
            let mut screen = screen;
            if let Some(work) = crate::windows_work_area(
                Some((
                    origin.x.saturating_add((size.width / 2) as i32),
                    origin.y.saturating_add((size.height / 2) as i32),
                )),
                scale as f32,
            ) {
                screen.work = (
                    work.left,
                    work.top,
                    work.width() as u32,
                    work.height() as u32,
                );
                screen.scale = f64::from(work.scale);
                screen.decoration = (work.decoration_width as u32, work.decoration_height as u32);
            }
            screen
        };
        // Linux uses the native window frame extent and display bounds. The
        // window manager may additionally constrain placement around its panels.
        Some(screen)
    }
}

fn choose_screen<'a>(
    screens: &'a [Screen],
    primary: usize,
    saved: &WindowMonitor,
    same: bool,
) -> Option<&'a Screen> {
    let fallback = screens.get(primary).or_else(|| screens.first());
    if !same {
        return fallback;
    }
    if let Some(name) = saved.name.as_deref().filter(|name| !name.is_empty()) {
        let matching: Vec<_> = screens
            .iter()
            .filter(|screen| screen.identity.name.as_deref() == Some(name))
            .collect();
        if matching.len() == 1 {
            return matching.into_iter().next();
        }
        if let Some(screen) = matching
            .into_iter()
            .find(|screen| screen.identity == *saved)
        {
            return Some(screen);
        }
    }
    screens
        .iter()
        .find(|screen| {
            screen.identity.x == saved.x
                && screen.identity.y == saved.y
                && screen.identity.width == saved.width
                && screen.identity.height == saved.height
        })
        .or(fallback)
}

fn fit_axis(desired: i64, start: i32, available: u32, extent: u32) -> i32 {
    let low = i64::from(start);
    let high = low + i64::from(available.saturating_sub(extent));
    desired
        .clamp(low, high)
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn placement(
    screen: &Screen,
    saved: &WindowPosition,
    requested: (u32, u32),
) -> ((i32, i32), (u32, u32)) {
    let available = (
        screen.work.2.saturating_sub(screen.decoration.0).max(1),
        screen.work.3.saturating_sub(screen.decoration.1).max(1),
    );
    let logical_limit = (
        (f64::from(available.0) / screen.scale).floor().max(1.0) as u32,
        (f64::from(available.1) / screen.scale).floor().max(1.0) as u32,
    );
    let logical = crate::clamp_restored_size(requested, Some(logical_limit));
    let physical = (
        (f64::from(logical.0) * screen.scale).round().max(1.0) as u32,
        (f64::from(logical.1) * screen.scale).round().max(1.0) as u32,
    );
    let desired = (
        i64::from(screen.identity.x) + (f64::from(saved.x) * screen.scale).round() as i64,
        i64::from(screen.identity.y) + (f64::from(saved.y) * screen.scale).round() as i64,
    );
    (
        (
            fit_axis(
                desired.0,
                screen.work.0,
                screen.work.2,
                physical.0.saturating_add(screen.decoration.0),
            ),
            fit_axis(
                desired.1,
                screen.work.1,
                screen.work.3,
                physical.1.saturating_add(screen.decoration.1),
            ),
        ),
        physical,
    )
}

impl State {
    fn capture_native(&self, window: &Window) {
        if window.is_maximized()
            || window.is_minimized().unwrap_or(false)
            || window.fullscreen().is_some()
        {
            return;
        }
        let Some((position, monitor)) = window.outer_position().ok().zip(window.current_monitor())
        else {
            return;
        };
        let Some(screen) = Screen::read(&monitor, window) else {
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        *self.last_normal.borrow_mut() = Some(Snapshot {
            position: WindowPosition {
                x: ((f64::from(position.x) - f64::from(screen.identity.x)) / screen.scale).round()
                    as i32,
                y: ((f64::from(position.y) - f64::from(screen.identity.y)) / screen.scale).round()
                    as i32,
                monitor: screen.identity,
            },
            size: (
                (f64::from(size.width) / screen.scale).round() as u32,
                (f64::from(size.height) / screen.scale).round() as u32,
            ),
        });
    }

    pub fn capture(&self, window: &MainWindow) {
        window
            .window()
            .with_winit_window(|native| self.capture_native(native));
    }

    pub fn snapshot(&self) -> Option<Snapshot> {
        self.last_normal.borrow().clone()
    }
}

pub(crate) fn install(
    window: &MainWindow,
    state: Rc<State>,
    config: &Config,
    restore_on_startup: bool,
    enabled: impl Fn() -> bool + 'static,
    native_scale_changed: impl Fn(f32) + 'static,
) {
    let saved = config.window_position.clone();
    let same_screen = config.restore_window_monitor;
    let requested = (config.window_width, config.window_height);
    let restoring = restore_on_startup && config.restore_window_position;
    let initialized = Cell::new(false);
    let supported = Cell::new(false);
    let weak = window.as_weak();
    window.window().on_winit_window_event(move |window, event| {
        let first = !initialized.get();
        let scale_event = match event {
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => Some(*scale_factor as f32),
            _ => None,
        };
        if let Some(scale) = scale_event {
            native_scale_changed(scale);
        }
        // Ignore pointer, keyboard and redraw traffic. There is no timer or
        // work attached to file rows or Slint's per-frame view models.
        let geometry = matches!(
            event,
            WindowEvent::Moved(_)
                | WindowEvent::Resized(_)
                | WindowEvent::ScaleFactorChanged { .. }
        );
        if !first && (!geometry || !supported.get() || !enabled()) {
            return EventResult::Propagate;
        }
        window.with_winit_window(|native| {
            initialized.set(true);
            if first && scale_event.is_none() {
                native_scale_changed(native.scale_factor() as f32);
            }
            if first {
                let available = native.outer_position().is_ok();
                supported.set(available);
                if let Some(ui) = weak.upgrade() {
                    ui.set_window_position_available(available);
                }
                if available
                    && restoring
                    && let Some(saved) = saved.as_ref()
                {
                    *state.last_normal.borrow_mut() = Some(Snapshot {
                        position: saved.clone(),
                        size: requested,
                    });
                    let handles: Vec<_> = native.available_monitors().collect();
                    let primary = native
                        .primary_monitor()
                        .or_else(|| native.current_monitor());
                    let mut screens = Vec::new();
                    let mut primary_index = 0;
                    for handle in handles {
                        if let Some(screen) = Screen::read(&handle, native) {
                            if Some(&handle) == primary.as_ref() {
                                primary_index = screens.len();
                            }
                            screens.push(screen);
                        }
                    }
                    if let Some(screen) =
                        choose_screen(&screens, primary_index, &saved.monitor, same_screen)
                    {
                        let (position, size) = placement(screen, saved, requested);
                        window.set_size(slint::PhysicalSize::new(size.0, size.1));
                        native.set_outer_position(winit::dpi::PhysicalPosition::new(
                            position.0, position.1,
                        ));
                        return;
                    }
                }
            }
            if supported.get() && enabled() {
                state.capture_native(native);
            }
        });
        EventResult::Propagate
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(name: &str, x: i32, scale: f64) -> Screen {
        Screen {
            identity: WindowMonitor {
                name: Some(name.into()),
                x,
                y: 0,
                width: 1920,
                height: 1080,
            },
            work: (x, 40, 1920, 1040),
            scale,
            decoration: (16, 40),
        }
    }

    #[test]
    fn monitor_choice_respects_the_toggle_and_survives_rearrangement_or_removal() {
        let mut screens = vec![screen("Display01", 0, 1.0), screen("Display02", -1920, 1.5)];
        let saved = screens[1].identity.clone();
        assert_eq!(
            choose_screen(&screens, 0, &saved, false)
                .unwrap()
                .identity
                .name,
            Some("Display01".into())
        );
        assert_eq!(
            choose_screen(&screens, 0, &saved, true).unwrap().identity,
            saved
        );
        screens[1].identity.x = 1920;
        assert_eq!(
            choose_screen(&screens, 0, &saved, true).unwrap().identity.x,
            1920
        );
        screens.pop();
        assert_eq!(
            choose_screen(&screens, 0, &saved, true).unwrap().identity,
            screens[0].identity
        );
        assert!(choose_screen(&[], 0, &saved, true).is_none());
    }

    #[test]
    fn repeated_display_names_use_geometry_instead_of_list_order() {
        let screens = vec![screen("Display01", 0, 1.0), screen("Display01", -1920, 1.0)];
        assert_eq!(
            choose_screen(&screens, 0, &screens[1].identity, true)
                .unwrap()
                .identity
                .x,
            -1920
        );
    }

    #[test]
    fn logical_offsets_follow_the_selected_screen_and_its_dpi() {
        let target = screen("Display02", -1920, 1.5);
        let saved = WindowPosition {
            x: 100,
            y: 80,
            monitor: target.identity.clone(),
        };
        let (position, size) = placement(&target, &saved, (800, 500));
        assert_eq!(position, (-1770, 120));
        assert_eq!(size, (1200, 750));
        let primary = screen("Display01", 0, 1.0);
        assert_eq!(
            placement(&primary, &saved, (800, 500)),
            ((100, 80), (800, 500))
        );
    }

    #[test]
    fn out_of_bounds_saved_positions_keep_the_title_bar_and_normal_size_visible() {
        let screen = screen("Display01", -1920, 1.0);
        for offset in [i32::MIN, i32::MAX] {
            let saved = WindowPosition {
                x: offset,
                y: offset,
                monitor: screen.identity.clone(),
            };
            let ((x, y), (width, height)) = placement(&screen, &saved, (4000, 3000));
            assert!(x >= -1920 && y >= 40);
            assert!(i64::from(x) + i64::from(width) + 16 <= 0);
            assert!(i64::from(y) + i64::from(height) + 40 <= 1080);
        }
    }
}
