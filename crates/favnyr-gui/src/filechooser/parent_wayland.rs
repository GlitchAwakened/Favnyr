//! Import a foreign parent without reading or blocking Slint's display socket.

use anyhow::{Result, bail};
use slint::winit_030::winit::{platform::wayland::WindowExtWayland, window::Window};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_callback, wl_registry, wl_surface::WlSurface},
};
use wayland_protocols::xdg::{
    dialog::v1::client::{xdg_dialog_v1::XdgDialogV1, xdg_wm_dialog_v1::XdgWmDialogV1},
    foreign::zv2::client::{
        zxdg_imported_v2::{self, ZxdgImportedV2},
        zxdg_importer_v2::ZxdgImporterV2,
    },
    shell::client::xdg_toplevel::XdgToplevel,
};

pub(in crate::filechooser) struct Attachment {
    queue: EventQueue<State>,
    state: State,
    connection: Connection,
    started: Instant,
    // Kept last so all borrowed native proxies are dropped before the window.
    _owner: Arc<Window>,
}

struct State {
    registry: Option<wl_registry::WlRegistry>,
    sync: Option<wl_callback::WlCallback>,
    importer: Option<ZxdgImporterV2>,
    imported: Option<ZxdgImportedV2>,
    manager: Option<XdgWmDialogV1>,
    dialog: Option<XdgDialogV1>,
    globals_done: bool,
    attached: bool,
    destroyed: bool,
    handle: String,
    surface: WlSurface,
    toplevel: XdgToplevel,
    modal: bool,
}

impl Attachment {
    pub(super) fn new(
        owner: Arc<Window>,
        display: std::ptr::NonNull<std::ffi::c_void>,
        surface: std::ptr::NonNull<std::ffi::c_void>,
        handle: String,
        modal: bool,
    ) -> Result<Self> {
        let top = owner
            .xdg_toplevel()
            .ok_or_else(|| anyhow::anyhow!("Missing Wayland toplevel"))?;
        // The retained window owns the display, surface and toplevel. Guest mode
        // never disconnects that display, and no borrowed proxy is destroyed here.
        let backend = unsafe {
            wayland_backend::client::Backend::from_foreign_display(display.as_ptr().cast())
        };
        let connection = Connection::from_backend(backend);
        let surface_id = unsafe {
            wayland_backend::client::ObjectId::from_ptr(
                WlSurface::interface(),
                surface.as_ptr().cast(),
            )
        }?;
        let top_id = unsafe {
            wayland_backend::client::ObjectId::from_ptr(
                XdgToplevel::interface(),
                top.as_ptr().cast(),
            )
        }?;
        let surface = WlSurface::from_id(&connection, surface_id)?;
        let toplevel = XdgToplevel::from_id(&connection, top_id)?;
        let queue = connection.new_event_queue();
        let qh = queue.handle();
        let registry = connection.display().get_registry(&qh, ());
        let sync = connection.display().sync(&qh, false);
        let state = State {
            registry: Some(registry),
            sync: Some(sync),
            importer: None,
            imported: None,
            manager: None,
            dialog: None,
            globals_done: false,
            attached: false,
            destroyed: false,
            handle,
            surface,
            toplevel,
            modal,
        };
        let attachment = Self {
            queue,
            state,
            connection,
            started: Instant::now(),
            _owner: owner,
        };
        attachment.connection.flush()?;
        Ok(attachment)
    }

    pub(super) fn poll(&mut self) -> Result<bool> {
        // Winit reads the display; only events for our guest queue are dispatched.
        self.queue.dispatch_pending(&mut self.state)?;
        if self.state.destroyed {
            bail!("The exported parent window disappeared");
        }
        if !self.state.attached && self.started.elapsed() > Duration::from_secs(3) {
            bail!("Wayland parent attachment timed out");
        }
        if !self.state.globals_done {
            return Ok(false);
        }
        if self.state.imported.is_none() {
            let importer =
                self.state.importer.as_ref().ok_or_else(|| {
                    anyhow::anyhow!("The compositor does not support xdg-foreign v2")
                })?;
            let imported =
                importer.import_toplevel(self.state.handle.clone(), &self.queue.handle(), ());
            imported.set_parent_of(&self.state.surface);
            self.state.imported = Some(imported);
            if let Some(manager) = &self.state.manager {
                let dialog = manager.get_xdg_dialog(&self.state.toplevel, &self.queue.handle(), ());
                if self.state.modal {
                    dialog.set_modal();
                }
                self.state.dialog = Some(dialog);
            } else if self.state.modal {
                eprintln!(
                    "FileChooser: compositor has no xdg-dialog support; using transient parenting only"
                );
            }
            self.state.sync = Some(self.connection.display().sync(&self.queue.handle(), true));
            self.connection.flush()?;
        }
        Ok(self.state.attached)
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        if let Some(dialog) = self.state.dialog.take() {
            dialog.destroy();
        }
        if let Some(imported) = self.state.imported.take() {
            imported.destroy();
        }
        if let Some(manager) = self.state.manager.take() {
            manager.destroy();
        }
        if let Some(importer) = self.state.importer.take() {
            importer.destroy();
        }
        // These objects have no client-side protocol destructor.
        if let Some(registry) = self.state.registry.take() {
            let _ = self.connection.backend().destroy_object(&registry.id());
        }
        if let Some(sync) = self.state.sync.take() {
            let _ = self.connection.backend().destroy_object(&sync.id());
        }
        let _ = self.connection.flush();
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            match interface.as_str() {
                "zxdg_importer_v2" if state.importer.is_none() => {
                    state.importer = Some(registry.bind(name, 1, qh, ()))
                }
                "xdg_wm_dialog_v1" if state.manager.is_none() => {
                    state.manager = Some(registry.bind(name, 1, qh, ()))
                }
                _ => (),
            }
        }
    }
}
impl Dispatch<wl_callback::WlCallback, bool> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        attached: &bool,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if *attached {
            state.attached = true;
        } else {
            state.globals_done = true;
        }
    }
}
impl Dispatch<ZxdgImportedV2, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgImportedV2,
        event: zxdg_imported_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_imported_v2::Event::Destroyed = event {
            state.destroyed = true;
        }
    }
}
delegate_noop!(State: ignore ZxdgImporterV2);
delegate_noop!(State: ignore XdgWmDialogV1);
delegate_noop!(State: ignore XdgDialogV1);
