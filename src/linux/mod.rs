//! Linux desktop integration: MPRIS2, the system tray, the file-chooser portal, reading a web
//! browser's YouTube session, install-type detection and the self-updater.

pub mod browser;
pub mod install;
pub mod mpris;
pub mod portal;
pub mod tray;
pub mod update;

use mpris_server::zbus;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("D-Bus: {0}")]
    Bus(#[from] zbus::Error),
    #[error("desktop portal: {0}")]
    Portal(&'static str),
}
