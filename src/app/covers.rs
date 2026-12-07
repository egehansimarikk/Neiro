//! Artwork downloads: fetched and decoded on the I/O runtime, kept in memory (M4 adds the disk
//! cache), handed to the UI thread through the message channel.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use crossbeam::channel::Sender;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tokio::{runtime::Handle, sync::Semaphore};

use crate::ui::artwork::Artwork;

use super::Msg;

/// Requested pixel sizes: list rows, tiles, and the large views (also used for theming).
pub(super) const ROW: u32 = 120;
pub(super) const CARD: u32 = 360;
pub(super) const LARGE: u32 = 544;

const PARALLEL: usize = 8;
const MAX_BYTES: usize = 8 * 1024 * 1024;
/// Larger images are scaled down after decoding.
const MAX_SIDE: u32 = 600;
/// Forget everything beyond this many pictures.
const CACHE_LIMIT: usize = 700;

pub(super) struct Covers {
    http: reqwest::Client,
    runtime: Handle,
    tx: Sender<Msg>,
    permits: Arc<Semaphore>,
    cache: HashMap<String, (Artwork, Image)>,
    /// In flight, or failed (not retried until the cache is cleared).
    requested: HashSet<String>,
}

fn decode(bytes: &[u8]) -> Option<Artwork> {
    let mut picture = image::load_from_memory(bytes).ok()?;
    if picture.width().max(picture.height()) > MAX_SIDE {
        picture = picture.thumbnail(MAX_SIDE, MAX_SIDE);
    }
    let rgba = picture.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(Artwork::new(
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), width, height),
    ))
}

async fn fetch(http: reqwest::Client, url: String) -> Option<Artwork> {
    let response = http.get(url).send().await.ok()?.error_for_status().ok()?;
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BYTES as u64)
    {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    if bytes.len() > MAX_BYTES {
        return None;
    }
    tokio::task::spawn_blocking(move || decode(&bytes))
        .await
        .ok()?
}

impl Covers {
    pub fn new(runtime: Handle, tx: Sender<Msg>) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("neiro/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            http,
            runtime,
            tx,
            permits: Arc::new(Semaphore::new(PARALLEL)),
            cache: HashMap::new(),
            requested: HashSet::new(),
        })
    }

    /// The picture at `url` if we have it; otherwise a blank one, and a download is started.
    pub fn image(&mut self, url: &str) -> Image {
        if let Some((_, image)) = self.cache.get(url) {
            return image.clone();
        }
        if url.starts_with("https://") && self.requested.insert(url.to_owned()) {
            let (http, tx, url) = (self.http.clone(), self.tx.clone(), url.to_owned());
            let permits = Arc::clone(&self.permits);
            self.runtime.spawn(async move {
                // The semaphore is never closed.
                let _permit = permits.acquire_owned().await;
                let art = fetch(http, url.clone()).await;
                // The UI is gone if this fails.
                let _ = tx.send(Msg::Cover { url, art });
            });
        }
        Image::default()
    }

    pub fn artwork(&self, url: &str) -> Option<&Artwork> {
        self.cache.get(url).map(|(art, _)| art)
    }

    /// Store a finished download. UI thread only (it creates the Slint image).
    pub fn arrived(&mut self, url: &str, art: Artwork) -> Image {
        if self.cache.len() >= CACHE_LIMIT {
            self.cache.clear();
            self.requested.clear();
        }
        let image = art.to_image();
        self.cache.insert(url.to_owned(), (art, image.clone()));
        image
    }
}
