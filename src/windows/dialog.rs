use std::path::PathBuf;

/// The shell dialog runs on a blocking worker, never inside Slint's event loop.
pub async fn pick_file(title: &str) -> Result<Option<PathBuf>, tokio::task::JoinError> {
    let title = title.to_owned();
    tokio::task::spawn_blocking(move || rfd::FileDialog::new().set_title(title).pick_file()).await
}
