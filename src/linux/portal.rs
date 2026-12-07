//! The desktop's file chooser, through `org.freedesktop.portal.FileChooser`.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

use futures_util::StreamExt as _;
use mpris_server::zbus::{self, OwnedVariant, Variant};

use super::Error;

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";

/// Ask for one file. `Ok(None)` when the dialog was cancelled.
pub async fn pick_file(title: &str) -> Result<Option<PathBuf>, Error> {
    static REQUESTS: AtomicU32 = AtomicU32::new(0);
    let connection = zbus::Connection::session().await?;
    let token = format!("neiro{}", REQUESTS.fetch_add(1, Ordering::Relaxed));
    // The request's path is derived from our bus name, so we can listen before asking.
    let sender = connection
        .unique_name()
        .ok_or(Error::Portal("no bus name"))?
        .trim_start_matches(':')
        .replace('.', "_");
    let request = zbus::Proxy::new(
        &connection,
        DESTINATION,
        format!("{PATH}/request/{sender}/{token}"),
        "org.freedesktop.portal.Request",
    )
    .await?;
    let mut responses = request.receive_signal("Response").await?;

    let chooser = zbus::Proxy::new(
        &connection,
        DESTINATION,
        PATH,
        "org.freedesktop.portal.FileChooser",
    )
    .await?;
    let options = HashMap::from([("handle_token", Variant::from(token.as_str()))]);
    // "" is the parent window: none.
    chooser
        .call_method("OpenFile", &("", title, options))
        .await?;

    let response = responses
        .next()
        .await
        .ok_or(Error::Portal("the dialog never answered"))?;
    let (code, results): (u32, HashMap<String, OwnedVariant>) = response.body().deserialize()?;
    match code {
        0 => {}
        1 => return Ok(None),
        _ => return Err(Error::Portal("the file dialog failed")),
    }
    let uris = results
        .get("uris")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<String>::try_from(v).ok())
        .unwrap_or_default();
    let uri = uris.first().ok_or(Error::Portal("no file was returned"))?;
    reqwest::Url::parse(uri)
        .ok()
        .and_then(|url| url.to_file_path().ok())
        .map(Some)
        .ok_or(Error::Portal("not a local file"))
}
