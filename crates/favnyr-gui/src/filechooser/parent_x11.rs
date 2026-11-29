//! Transient parenting without replacing unrelated window-manager state.

use anyhow::{Result, bail};
use slint::winit_030::winit::window::Window;
use std::sync::Arc;
use x11rb::{
    connection::Connection,
    protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, PropMode},
    wrapper::ConnectionExt as _,
};

pub(in crate::filechooser) struct Attachment {
    connection: x11rb::rust_connection::RustConnection,
    window: u32,
    root: u32,
    transient: u32,
    state: u32,
    modal_atom: u32,
    _owner: Arc<Window>,
}

impl Attachment {
    pub(super) fn new(owner: Arc<Window>, window: u32, parent: u32, modal: bool) -> Result<Self> {
        let (connection, _) = x11rb::connect(None)?;
        connection.get_window_attributes(parent)?.reply()?;
        let root = connection.get_geometry(window)?.reply()?.root;
        anyhow::ensure!(
            connection.get_geometry(parent)?.reply()?.root == root && parent != window,
            "Invalid X11 parent relationship"
        );
        let atom =
            |name: &[u8]| -> Result<u32> { Ok(connection.intern_atom(false, name)?.reply()?.atom) };
        let transient = atom(b"WM_TRANSIENT_FOR")?;
        let window_type = atom(b"_NET_WM_WINDOW_TYPE")?;
        let dialog = atom(b"_NET_WM_WINDOW_TYPE_DIALOG")?;
        let state = atom(b"_NET_WM_STATE")?;
        let modal_atom = atom(b"_NET_WM_STATE_MODAL")?;
        let attachment = Self {
            connection,
            window,
            root,
            transient,
            state,
            modal_atom,
            _owner: owner,
        };
        attachment
            .connection
            .change_property32(
                PropMode::REPLACE,
                window,
                transient,
                AtomEnum::WINDOW,
                &[parent],
            )?
            .check()?;
        attachment
            .connection
            .change_property32(
                PropMode::REPLACE,
                window,
                window_type,
                AtomEnum::ATOM,
                &[dialog],
            )?
            .check()?;
        attachment.set_modal(modal)?;
        attachment
            .connection
            .change_window_attributes(
                parent,
                &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::STRUCTURE_NOTIFY),
            )?
            .check()?;
        attachment.connection.flush()?;
        attachment._owner.focus_window();
        Ok(attachment)
    }

    fn set_modal(&self, modal: bool) -> Result<()> {
        self.connection.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
            ClientMessageEvent::new(
                32,
                self.window,
                self.state,
                [u32::from(modal), self.modal_atom, 0, 1, 0],
            ),
        )?;
        Ok(())
    }

    pub(super) fn poll(&mut self) -> Result<bool> {
        while let Some(event) = self.connection.poll_for_event()? {
            if matches!(event, x11rb::protocol::Event::DestroyNotify(_)) {
                bail!("The parent window disappeared");
            }
        }
        Ok(true)
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        // Slint may reuse a hidden native window for the following request.
        let _ = (|| -> Result<()> {
            self.connection
                .delete_property(self.window, self.transient)?;
            self.set_modal(false)?;
            // Wait for processing before closing this separate connection.
            // Flushing alone can leave these final requests unprocessed.
            self.connection.get_input_focus()?.reply()?;
            Ok(())
        })();
    }
}
