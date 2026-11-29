//! Opt-in tests for an isolated native display, with no user configuration.

use super::*;
use slint::ComponentHandle;
use slint::winit_030::winit::window::Window;
use std::{
    cell::Cell,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection as WaylandConnection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_registry, wl_surface::WlSurface},
};
use wayland_protocols::xdg::foreign::zv2::client::{
    zxdg_exported_v2::{self, ZxdgExportedV2},
    zxdg_exporter_v2::ZxdgExporterV2,
};

#[derive(Default)]
struct ExportState {
    exporter: Option<ZxdgExporterV2>,
    handle: Option<String>,
}

struct Export {
    registry: wl_registry::WlRegistry,
    exported: Option<ZxdgExportedV2>,
    state: ExportState,
    queue: EventQueue<ExportState>,
    connection: WaylandConnection,
    surface: WlSurface,
    _owner: Arc<Window>,
}

impl Export {
    fn new(owner: Arc<Window>) -> Self {
        let RawWindowHandle::Wayland(surface) = owner.window_handle().unwrap().as_raw() else {
            panic!("Expected Wayland")
        };
        let RawDisplayHandle::Wayland(display) = owner.display_handle().unwrap().as_raw() else {
            panic!("Expected Wayland")
        };
        // The owner outlives every borrowed proxy and the guest connection.
        let backend = unsafe {
            wayland_backend::client::Backend::from_foreign_display(display.display.as_ptr().cast())
        };
        let connection = WaylandConnection::from_backend(backend);
        let id = unsafe {
            wayland_backend::client::ObjectId::from_ptr(
                WlSurface::interface(),
                surface.surface.as_ptr().cast(),
            )
        }
        .unwrap();
        let surface = WlSurface::from_id(&connection, id).unwrap();
        let queue = connection.new_event_queue();
        let registry = connection.display().get_registry(&queue.handle(), ());
        connection.flush().unwrap();
        Self {
            registry,
            exported: None,
            state: ExportState::default(),
            queue,
            connection,
            surface,
            _owner: owner,
        }
    }

    fn poll(&mut self) -> Option<String> {
        self.queue.dispatch_pending(&mut self.state).unwrap();
        if self.exported.is_none()
            && let Some(exporter) = &self.state.exporter
        {
            self.exported = Some(exporter.export_toplevel(&self.surface, &self.queue.handle(), ()));
            self.connection.flush().unwrap();
        }
        self.state.handle.clone()
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        if let Some(exported) = self.exported.take() {
            exported.destroy();
        }
        if let Some(exporter) = self.state.exporter.take() {
            exporter.destroy();
        }
        let _ = self
            .connection
            .backend()
            .destroy_object(&self.registry.id());
        let _ = self.connection.flush();
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for ExportState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &WaylandConnection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
            && interface == "zxdg_exporter_v2"
        {
            state.exporter = Some(registry.bind(name, 1, qh, ()));
        }
    }
}
impl Dispatch<ZxdgExportedV2, ()> for ExportState {
    fn event(
        state: &mut Self,
        _: &ZxdgExportedV2,
        event: zxdg_exported_v2::Event,
        _: &(),
        _: &WaylandConnection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_exported_v2::Event::Handle { handle } = event {
            state.handle = Some(handle);
        }
    }
}
delegate_noop!(ExportState: ignore ZxdgExporterV2);

fn x11_properties_match(window: &slint::Window, parent: Option<u32>, modal: bool) -> bool {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
    let (connection, _) = x11rb::connect(None).unwrap();
    let atom = |name: &[u8]| {
        connection
            .intern_atom(false, name)
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    window
        .with_winit_window(|window| {
            let id = match window.window_handle().unwrap().as_raw() {
                RawWindowHandle::Xlib(handle) => handle.window as u32,
                RawWindowHandle::Xcb(handle) => handle.window.get(),
                _ => unreachable!(),
            };
            let values = |name: &[u8]| {
                connection
                    .get_property(false, id, atom(name), AtomEnum::ANY, 0, 64)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .value32()
                    .map(Iterator::collect::<Vec<_>>)
                    .unwrap_or_default()
            };
            let actual_parent = values(b"WM_TRANSIENT_FOR");
            let actual_modal = values(b"_NET_WM_STATE").contains(&atom(b"_NET_WM_STATE_MODAL"));
            actual_parent == parent.into_iter().collect::<Vec<_>>() && actual_modal == modal
        })
        .unwrap_or(false)
}

#[test]
#[ignore = "requires an isolated FAVNYR_TEST_NATIVE_DISPLAY (wayland or x11)"]
fn native_parent_lifecycle() {
    let platform =
        std::env::var("FAVNYR_TEST_NATIVE_DISPLAY").expect("Use an isolated test display");
    let mut builder = slint::winit_030::winit::event_loop::EventLoop::with_user_event();
    match platform.as_str() {
        "wayland" => {
            slint::winit_030::winit::platform::wayland::EventLoopBuilderExtWayland::with_wayland(
                &mut builder,
            );
        }
        "x11" => {
            slint::winit_030::winit::platform::x11::EventLoopBuilderExtX11::with_x11(&mut builder);
        }
        _ => panic!("Unknown test display"),
    }
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_event_loop_builder(builder)
        .select()
        .unwrap();
    let mut parent_window = Some(crate::FileChooserWindow::new().unwrap());
    let child_window = crate::FileChooserWindow::new().unwrap();
    parent_window.as_ref().unwrap().show().unwrap();
    child_window.show().unwrap();
    let done = Rc::new(Cell::new(false));
    let completed = done.clone();
    let timer = slint::Timer::default();
    let mut export = None::<Export>;
    let mut parent = None;
    let mut attachment = None;
    let mut stage = 0;
    let executable = std::env::var_os("FAVNYR_TEST_DIALOG_EXE");
    let folder = executable
        .as_ref()
        .map(|_| crate::test_support::TestFolder::new());
    let mut child_test = None::<
        std::thread::JoinHandle<anyhow::Result<Option<crate::filechooser::protocol::Reply>>>,
    >;
    let started = Instant::now();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(30),
        move || {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "Native test timed out at stage {stage}"
            );
            if parent.is_none() {
                if platform == "wayland" {
                    if export.is_none() {
                        let Poll::Ready(native) =
                            std::pin::pin!(parent_window.as_ref().unwrap().window().winit_window())
                                .as_mut()
                                .poll(&mut Context::from_waker(Waker::noop()))
                        else {
                            return;
                        };
                        export = Some(Export::new(native.unwrap()));
                    }
                    parent = export.as_mut().unwrap().poll().map(Parent::Wayland);
                } else {
                    parent_window
                        .as_ref()
                        .unwrap()
                        .window()
                        .with_winit_window(|window| {
                            parent = Some(match window.window_handle().unwrap().as_raw() {
                                RawWindowHandle::Xlib(handle) => Parent::X11(handle.window as u32),
                                RawWindowHandle::Xcb(handle) => Parent::X11(handle.window.get()),
                                _ => panic!("Expected X11"),
                            });
                        });
                }
                return;
            }
            if stage == 4 {
                if child_test.as_ref().unwrap().is_finished() {
                    assert!(
                        child_test
                            .take()
                            .unwrap()
                            .join()
                            .unwrap()
                            .unwrap()
                            .is_none()
                    );
                    export = None;
                    parent_window.take().unwrap().hide().unwrap();
                    stage = 2;
                }
                return;
            }
            if stage < 2 {
                if attachment.is_none() {
                    attachment = Attachment::start(
                        child_window.window(),
                        parent.as_ref().unwrap(),
                        stage == 0,
                    )
                    .unwrap();
                }
                if attachment
                    .as_mut()
                    .is_some_and(|attachment| attachment.poll().unwrap())
                {
                    if let Some(Parent::X11(parent)) = &parent
                        && !x11_properties_match(child_window.window(), Some(*parent), stage == 0)
                    {
                        return;
                    }
                    if stage == 0 {
                        attachment = None;
                    } else {
                        if let Some(executable) = &executable {
                            use crate::filechooser::{protocol::Options, service::Request, wire};
                            use std::os::unix::ffi::OsStrExt;
                            let parent_id = match parent.as_ref().unwrap() {
                                Parent::X11(id) => format!("x11:{id:x}"),
                                Parent::Wayland(id) => format!("wayland:{id}"),
                                Parent::None => unreachable!(),
                            };
                            let mut path =
                                folder.as_ref().unwrap().0.as_os_str().as_bytes().to_vec();
                            path.push(0);
                            let options = Options::from([(
                                "current_folder".into(),
                                zbus::zvariant::Value::from(path).try_to_owned().unwrap(),
                            )]);
                            let payload = wire::encode_request(
                                wire::Method::Open,
                                "Choose",
                                &parent_id,
                                &options,
                            )
                            .unwrap();
                            let mut request =
                                Request::local(wire::decode_request(&payload).unwrap());
                            Arc::get_mut(&mut request).unwrap().payload = payload;
                            let mut command = std::process::Command::new(executable);
                            command.arg("--portal-filechooser-dialog");
                            child_test = Some(std::thread::spawn(move || {
                                let mut ready = false;
                                let result = crate::filechooser::process::exchange(
                                    &request,
                                    command,
                                    || {
                                        ready = true;
                                        request.completion.cancel();
                                    },
                                );
                                assert!(
                                    ready,
                                    "The native child did not attach to its parent: {result:?}"
                                );
                                result
                            }));
                            stage = 4;
                            return;
                        }
                        // Removing the export or the X11 parent must invalidate the attachment.
                        export = None;
                        parent_window.take().unwrap().hide().unwrap();
                    }
                    stage += 1;
                }
            } else if stage == 2 {
                if attachment.as_mut().unwrap().poll().is_err() {
                    attachment = None;
                    stage = 3;
                }
            } else {
                if platform == "x11" && !x11_properties_match(child_window.window(), None, false) {
                    return;
                }
                let invalid = if platform == "wayland" {
                    Parent::Wayland("invalid-test-handle".into())
                } else {
                    Parent::X11(u32::MAX)
                };
                let failed = if let Some(attachment) = &mut attachment {
                    attachment.poll().is_err()
                } else {
                    match Attachment::start(child_window.window(), &invalid, true) {
                        Ok(value) => {
                            attachment = value;
                            false
                        }
                        Err(_) => true,
                    }
                };
                if failed {
                    attachment = None;
                    child_window.hide().unwrap();
                    completed.set(true);
                    slint::quit_event_loop().unwrap();
                }
            }
        },
    );
    slint::run_event_loop_until_quit().unwrap();
    assert!(done.get());
}
