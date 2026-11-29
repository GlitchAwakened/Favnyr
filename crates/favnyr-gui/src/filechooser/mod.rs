//! Experimental native Linux picker, compiled only on explicit opt-in.

mod choices;
mod filters;
pub(crate) mod integration;
mod parent;
mod process;
mod protocol;
mod save;
mod selection;
mod service;
mod ui;
mod wire;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use std::sync::Arc;

pub(super) fn run(dialog: bool) -> Result<()> {
    anyhow::ensure!(
        std::env::args_os().len() == 2,
        "Unexpected FileChooser backend arguments"
    );
    anyhow::ensure!(
        !crate::actions::in_flatpak(),
        "The FileChooser backend is not supported inside Flatpak"
    );
    if dialog {
        return process::run_dialog();
    }
    let address =
        std::env::var("DBUS_SESSION_BUS_ADDRESS").context("A session bus address is required")?;
    let hub = Arc::new(service::Hub::default());
    let service = service::Service::start(hub.clone(), &address)?;
    let result = process::run(&hub, &service);
    hub.shutdown();
    result
}
