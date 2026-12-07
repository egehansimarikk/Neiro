//! Linux desktop integration: MPRIS2, the system tray, the file-chooser portal, reading a web
//! browser's YouTube session, install-type detection and the self-updater.

pub mod browser;
pub mod install;
pub mod mpris;
pub mod portal;
pub mod tray;
pub mod update;

use std::path::PathBuf;

use mpris_server::zbus;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("D-Bus: {0}")]
    Bus(#[from] zbus::Error),
    #[error("desktop portal: {0}")]
    Portal(&'static str),
    #[error("network: {0}")]
    Network(#[from] reqwest::Error),
    #[error("unexpected release information: {0}")]
    Release(&'static str),
    #[error("{path}: {source}")]
    File {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the download does not match its published checksum")]
    Checksum,
    /// Polkit refused, or there is no agent to ask for the password.
    #[error("not authorised")]
    NotAuthorised { command: String },
    #[error("installing failed: {detail}")]
    Install { detail: String, command: String },
}
