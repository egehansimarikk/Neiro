//! Artwork: read from the disk cache or downloaded, decoded on the I/O runtime, kept in memory,
//! and handed to the UI thread through the message channel.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use crossbeam::channel::Sender;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tokio::{runtime::Handle, sync::Semaphore};

use crate::{
    shutdown,
    storage::{Cache, CacheKind},
    ui::artwork::Artwork,
};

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
    disk: Option<Cache>,
    /// The pixels, the picture and its blurred backdrop.
    cache: HashMap<String, (Artwork, Image, Image)>,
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

/// The cached picture; a broken file is dropped.
async fn from_disk(disk: Cache, url: String) -> Option<Artwork> {
    tokio::task::spawn_blocking(move || {
        let (bytes, _) = disk.read(CacheKind::Covers, &url)?;
        let art = decode(&bytes);
        if art.is_none() {
            disk.remove(CacheKind::Covers, &url);
        }
        art
    })
    .await
    .ok()?
}

async fn fetch(http: reqwest::Client, disk: Option<Cache>, url: String) -> Option<Artwork> {
    if let Some(disk) = &disk
        && let Some(art) = from_disk(disk.clone(), url.clone()).await
    {
        return Some(art);
    }
    let key = url.clone();
    let response = http.get(url).send().await.ok()?.error_for_status().ok()?;
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BYTES as u64)
    {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    if bytes.len() > MAX_BYTES || shutdown::closing() {
        return None;
    }
    tokio::task::spawn_blocking(move || {
        let art = decode(&bytes)?;
        if let Some(disk) = disk
            && let Err(err) = disk.write(CacheKind::Covers, &key, &bytes)
        {
            tracing::debug!(%err, "could not cache the picture");
        }
        Some(art)
    })
    .await
    .ok()?
}

impl Covers {
    pub fn new(
        runtime: Handle,
        tx: Sender<Msg>,
        disk: Option<Cache>,
    ) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("neiro/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            http,
            runtime,
            tx,
            permits: Arc::new(Semaphore::new(PARALLEL)),
            disk,
            cache: HashMap::new(),
            requested: HashSet::new(),
        })
    }

    /// The picture at `url` if it is in memory; blank otherwise, and nothing is downloaded.
    pub fn in_memory(&self, url: &str) -> Image {
        self.cache
            .get(url)
            .map_or_else(Image::default, |(_, image, _)| image.clone())
    }

    /// The picture at `url` if we have it; otherwise a blank one, and a download is started.
    pub fn image(&mut self, url: &str) -> Image {
        if let Some((_, image, _)) = self.cache.get(url) {
            return image.clone();
        }
        if url.starts_with("https://") && self.requested.insert(url.to_owned()) {
            let (http, tx, url) = (self.http.clone(), self.tx.clone(), url.to_owned());
            let permits = Arc::clone(&self.permits);
            let disk = self.disk.clone();
            self.runtime.spawn(async move {
                // The semaphore is never closed.
                let _permit = permits.acquire_owned().await;
                let art = fetch(http, disk, url.clone()).await;
                // The UI is gone if this fails.
                let _ = tx.send(Msg::Cover { url, art });
            });
        }
        Image::default()
    }

    /// Drop a picture from memory and disk (the signed-out account's).
    pub fn forget(&mut self, url: &str) {
        self.cache.remove(url);
        self.requested.remove(url);
        if let Some(disk) = self.disk.clone() {
            let url = url.to_owned();
            self.runtime
                .spawn_blocking(move || disk.remove(CacheKind::Covers, &url));
        }
    }

    /// Let failed downloads be tried again.
    pub fn forget_requests(&mut self) {
        self.requested.clear();
    }

    pub fn artwork(&self, url: &str) -> Option<&Artwork> {
        self.cache.get(url).map(|(art, ..)| art)
    }

    pub fn backdrop(&self, url: &str) -> Option<Image> {
        self.cache.get(url).map(|(_, _, backdrop)| backdrop.clone())
    }

    /// Store a finished download. UI thread only (it creates the Slint image).
    pub fn arrived(&mut self, url: &str, art: Artwork) -> Image {
        if self.cache.len() >= CACHE_LIMIT {
            self.cache.clear();
            self.requested.clear();
        }
        let image = art.to_image();
        let backdrop = art.to_backdrop();
        self.cache
            .insert(url.to_owned(), (art, image.clone(), backdrop));
        image
    }
}
