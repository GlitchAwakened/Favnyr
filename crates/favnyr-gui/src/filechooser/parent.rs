//! External window identities are validated before any native requests are sent.

use anyhow::{Result, bail};
use slint::winit_030::{
    WinitWindowAccessor,
    winit::raw_window_handle::{
        HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
    },
};
use std::{
    future::Future,
    task::{Context, Poll, Waker},
};

#[path = "parent_wayland.rs"]
mod wayland;

#[path = "parent_x11.rs"]
mod x11;

#[cfg(test)]
#[path = "parent_native_tests.rs"]
mod native_tests;

pub(super) enum Attachment {
    Wayland(Box<wayland::Attachment>),
    X11(Box<x11::Attachment>),
}

pub(super) fn native_window(
    window: &slint::Window,
) -> Result<Option<std::sync::Arc<slint::winit_030::winit::window::Window>>> {
    match std::pin::pin!(window.winit_window())
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(native) => Ok(Some(native?)),
        Poll::Pending => Ok(None),
    }
}

impl Attachment {
    pub(super) fn start(
        window: &slint::Window,
        parent: &Parent,
        modal: bool,
    ) -> Result<Option<Self>> {
        let Some(native) = native_window(window)? else {
            return Ok(None);
        };
        let handle = native.window_handle()?.as_raw();
        match (parent, handle, native.display_handle()?.as_raw()) {
            (
                Parent::Wayland(parent),
                RawWindowHandle::Wayland(surface),
                RawDisplayHandle::Wayland(display),
            ) => Ok(Some(Self::Wayland(Box::new(wayland::Attachment::new(
                native,
                display.display,
                surface.surface,
                parent.clone(),
                modal,
            )?)))),
            (Parent::X11(parent), RawWindowHandle::Xlib(handle), _) => {
                x11::Attachment::new(native, handle.window as u32, *parent, modal)
                    .map(|attachment| Some(Self::X11(Box::new(attachment))))
            }
            (Parent::X11(parent), RawWindowHandle::Xcb(handle), _) => {
                x11::Attachment::new(native, handle.window.get(), *parent, modal)
                    .map(|attachment| Some(Self::X11(Box::new(attachment))))
            }
            _ => bail!("The parent belongs to a different window system"),
        }
    }

    pub(super) fn poll(&mut self) -> Result<bool> {
        match self {
            Self::Wayland(attachment) => attachment.poll(),
            Self::X11(attachment) => attachment.poll(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Parent {
    None,
    X11(u32),
    Wayland(String),
}

impl Parent {
    pub(super) fn parse(value: &str) -> Result<Self, &'static str> {
        if value.is_empty() {
            return Ok(Self::None);
        }
        if let Some(id) = value.strip_prefix("x11:") {
            if id.is_empty() || id.len() > 8 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("Invalid X11 parent window");
            }
            return u32::from_str_radix(id, 16)
                .ok()
                .filter(|id| *id != 0)
                .map(Self::X11)
                .ok_or("Invalid X11 parent window");
        }
        if let Some(handle) = value.strip_prefix("wayland:") {
            if handle.is_empty() || handle.len() > 4096 || handle.chars().any(char::is_control) {
                return Err("Invalid Wayland parent window");
            }
            return Ok(Self::Wayland(handle.to_owned()));
        }
        Err("Unknown parent window system")
    }
}

#[cfg(test)]
mod tests {
    use super::Parent;

    #[test]
    fn external_ids_are_bounded_and_never_interpreted_as_paths() {
        assert_eq!(Parent::parse(""), Ok(Parent::None));
        assert_eq!(Parent::parse("x11:Ab12"), Ok(Parent::X11(0xab12)));
        assert_eq!(
            Parent::parse("wayland:handle01"),
            Ok(Parent::Wayland("handle01".into()))
        );
        for value in [
            "x11:",
            "x11:0",
            "x11:-1",
            "x11:0x12",
            "x11:100000000",
            "wayland:",
            "wayland:a\0b",
            "other:12",
        ] {
            assert!(Parent::parse(value).is_err());
        }
        assert!(Parent::parse(&format!("wayland:{}", "a".repeat(4097))).is_err());
    }
}
