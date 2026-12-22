//! HTTP range streamer. A tokio task downloads the file in bounded `Range` requests into an
//! in-memory buffer (YouTube audio streams are a few MB), starting wherever the decoder is
//! reading; the decoder thread reads it through a blocking `Read + Seek` view.
//!
//! Playback starts as soon as the demuxer has what it needs, while the rest keeps downloading.
//! For MP4 that is the head of the file, so the length is kept from symphonia's probe, which
//! would otherwise jump to the end first, looking for trailing tags MP4 does not have.

use std::{
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

use reqwest::{StatusCode, header};
use symphonia::core::io::MediaSource;

use super::Error;

/// Bytes per range request. Large enough to amortise request overhead, small enough to react to
/// seeks and to stay under per-request throttling of streaming CDNs.
const REQUEST_BYTES: u64 = 1024 * 1024;
/// A pending read further ahead than this from the download cursor restarts the download there.
const RESTART_DISTANCE: u64 = 256 * 1024;
/// Refuse to buffer anything larger than this in memory.
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const RETRIES: u32 = 3;
const WAIT_SLICE: Duration = Duration::from_millis(50);

/// Receives the whole file once every byte of it has arrived.
pub type OnComplete = Box<dyn FnOnce(Vec<u8>) + Send>;

/// Lets a blocked read give up early (track skipped or seeked).
pub trait Abort: Send + Sync {
    fn aborted(&self) -> bool;
}

#[derive(Default)]
struct State {
    /// Total length, once the server has told us.
    len: Option<u64>,
    /// Response headers seen (or the download failed).
    started: bool,
    data: Vec<u8>,
    /// Downloaded byte ranges, sorted and merged.
    have: Vec<Range<u64>>,
    /// Where the reader is waiting for data.
    want: u64,
    error: Option<String>,
    /// The reader is gone; stop downloading.
    closed: bool,
    /// The server honours `Range`.
    ranges: bool,
    /// Download finished (only meaningful without a known length).
    complete: bool,
}

/// Bytes that tell an MP4 apart: the size and type of its first box.
const MAGIC_BYTES: u64 = 8;

impl State {
    fn add(&mut self, range: Range<u64>) {
        self.have.push(range);
        self.have.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<u64>> = Vec::with_capacity(self.have.len());
        for r in self.have.drain(..) {
            match merged.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => merged.push(r),
            }
        }
        self.have = merged;
    }

    /// Enough has arrived to say what kind of file this is.
    fn identifiable(&self) -> bool {
        let wanted = self.len.map_or(MAGIC_BYTES, |len| len.min(MAGIC_BYTES));
        self.error.is_some() || (self.started && (self.complete || self.available_at(0) >= wanted))
    }

    fn is_mp4(&self) -> bool {
        self.available_at(0) >= MAGIC_BYTES && self.data.get(4..8) == Some(b"ftyp")
    }

    /// Every byte of the file is here.
    fn is_whole(&self) -> bool {
        self.error.is_none()
            && self
                .len
                .is_some_and(|len| len > 0 && self.data.len() as u64 == len)
            && self.have.len() == 1
            && self.have[0] == (0..self.data.len() as u64)
    }

    /// Contiguous bytes available from `pos`.
    fn available_at(&self, pos: u64) -> u64 {
        self.have
            .iter()
            .find(|r| r.start <= pos && pos < r.end)
            .map_or(0, |r| r.end - pos)
    }

    /// First byte not downloaded yet, preferring `from` onwards, then wrapping to the start.
    fn next_missing(&self, from: u64) -> Option<u64> {
        let len = self.len?;
        let first_gap_after = |start: u64| {
            let mut pos = start;
            for r in &self.have {
                if r.end <= pos {
                    continue;
                }
                if r.start > pos {
                    break;
                }
                pos = r.end;
            }
            (pos < len).then_some(pos)
        };
        first_gap_after(from.min(len)).or_else(|| first_gap_after(0))
    }
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A poisoned lock only means another thread panicked mid-update; the data is still bytes.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fail(&self, message: String) {
        let mut st = self.lock();
        st.error.get_or_insert(message);
        st.started = true;
        self.cv.notify_all();
    }
}

pub struct HttpSource {
    shared: Arc<Shared>,
    pos: u64,
    abort: Arc<dyn Abort>,
    mp4: bool,
}

impl HttpSource {
    /// Start downloading `url` and wait (on the calling thread, never the UI) for the response
    /// headers and first bytes, so the length and the kind of file are known before the demuxer
    /// probes. `on_complete` runs on the blocking pool if the download gets to the end.
    pub fn open(
        client: &reqwest::Client,
        runtime: &tokio::runtime::Handle,
        url: String,
        on_complete: Option<OnComplete>,
        abort: Arc<dyn Abort>,
    ) -> Result<Self, Error> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
        });
        let (client, downloading) = (client.clone(), Arc::clone(&shared));
        runtime.spawn(async move {
            download(client, url, Arc::clone(&downloading)).await;
            let Some(on_complete) = on_complete else {
                return;
            };
            let whole = {
                let state = downloading.lock();
                state.is_whole().then(|| state.data.clone())
            };
            if let Some(bytes) = whole {
                tokio::task::spawn_blocking(move || on_complete(bytes));
            }
        });

        let mut st = shared.lock();
        while !st.identifiable() {
            if abort.aborted() {
                st.closed = true;
                return Err(Error::Interrupted);
            }
            st = shared
                .cv
                .wait_timeout(st, WAIT_SLICE)
                .map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
        if let Some(err) = &st.error {
            let err = Error::Http(err.clone());
            st.closed = true;
            return Err(err);
        }
        let mp4 = st.is_mp4();
        drop(st);
        Ok(Self {
            shared,
            pos: 0,
            abort,
            mp4,
        })
    }

    /// The size of the whole file, once known.
    pub fn total_len(&self) -> Option<u64> {
        self.shared.lock().len
    }
}

impl Drop for HttpSource {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
    }
}

impl Read for HttpSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let shared = Arc::clone(&self.shared);
        let mut st = shared.lock();
        loop {
            let end_known = st.len.or(st.complete.then_some(st.data.len() as u64));
            if end_known.is_some_and(|len| self.pos >= len) {
                return Ok(0);
            }
            let available = st.available_at(self.pos);
            if available > 0 {
                let n = (available.min(buf.len() as u64)) as usize;
                let start = self.pos as usize;
                buf[..n].copy_from_slice(&st.data[start..start + n]);
                self.pos += n as u64;
                return Ok(n);
            }
            if let Some(err) = &st.error {
                return Err(io::Error::other(err.clone()));
            }
            if self.abort.aborted() {
                return Err(io::Error::other(Error::Interrupted));
            }
            st.want = self.pos;
            st = shared
                .cv
                .wait_timeout(st, WAIT_SLICE)
                .map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
    }
}

impl Seek for HttpSource {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let len = self.shared.lock().len;
        let target = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => len.and_then(|l| l.checked_add_signed(d)),
        };
        let target = target.ok_or_else(|| io::Error::other("invalid seek in HTTP stream"))?;
        self.pos = target;
        Ok(target)
    }
}

impl MediaSource for HttpSource {
    fn is_seekable(&self) -> bool {
        let st = self.shared.lock();
        st.ranges && st.len.is_some()
    }

    /// What symphonia is told (see the module documentation). Seeking from the end still works.
    fn byte_len(&self) -> Option<u64> {
        self.total_len().filter(|_| !self.mp4)
    }
}

/// Parse `Content-Range: bytes 0-1023/4096` → total length.
fn content_range_total(value: &str) -> Option<u64> {
    value
        .trim()
        .strip_prefix("bytes ")?
        .rsplit('/')
        .next()?
        .parse()
        .ok()
}

async fn download(client: reqwest::Client, url: String, shared: Arc<Shared>) {
    let mut failures = 0;
    loop {
        let (start, len) = {
            let st = shared.lock();
            if st.closed {
                return;
            }
            match (st.len, st.started) {
                (_, false) => (0, None),
                (Some(_), true) if st.ranges => match st.next_missing(st.want) {
                    Some(start) => (start, st.len),
                    None => return,
                },
                _ => return,
            }
        };
        let end = len.map_or(REQUEST_BYTES, |l| (start + REQUEST_BYTES).min(l)) - 1;

        match fetch(&client, &url, start, end, &shared).await {
            Ok(()) => failures = 0,
            Err(Fetch::Fatal(message)) => {
                tracing::warn!(%message, "stream download failed");
                shared.fail(message);
                return;
            }
            Err(Fetch::Retry(message)) => {
                failures += 1;
                if failures > RETRIES {
                    tracing::warn!(%message, "stream download failed after retries");
                    shared.fail(message);
                    return;
                }
                tracing::debug!(%message, failures, "retrying stream request");
                tokio::time::sleep(Duration::from_millis(300 * u64::from(failures))).await;
            }
        }
    }
}

enum Fetch {
    Retry(String),
    Fatal(String),
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    start: u64,
    end: u64,
    shared: &Shared,
) -> Result<(), Fetch> {
    let response = client
        .get(url)
        .header(header::RANGE, format!("bytes={start}-{end}"))
        .send()
        .await
        .map_err(|e| Fetch::Retry(e.to_string()))?;
    let status = response.status();

    {
        let mut st = shared.lock();
        match status {
            StatusCode::PARTIAL_CONTENT => {
                if st.len.is_none() {
                    let total = response
                        .headers()
                        .get(header::CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(content_range_total)
                        .ok_or_else(|| Fetch::Fatal("missing Content-Range".into()))?;
                    if total > MAX_BYTES {
                        return Err(Fetch::Fatal(format!("stream too large ({total} bytes)")));
                    }
                    st.len = Some(total);
                    st.data = vec![0; total as usize];
                    st.ranges = true;
                }
            }
            StatusCode::OK if start == 0 => {
                // No range support: take the whole body in one go; seeking waits for it.
                st.ranges = false;
                st.len = response.content_length().filter(|l| *l <= MAX_BYTES);
                st.data = Vec::with_capacity(st.len.unwrap_or(0) as usize);
            }
            StatusCode::OK => return Err(Fetch::Fatal("server ignored the range request".into())),
            s if s.is_server_error() => return Err(Fetch::Retry(format!("HTTP {s}"))),
            s => return Err(Fetch::Fatal(format!("HTTP {s}"))),
        }
        st.started = true;
        shared.cv.notify_all();
    }

    // Without range support a broken body cannot be resumed.
    let resumable = shared.lock().ranges;
    let mut response = response;
    let mut cursor = start;
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(e) if resumable => return Err(Fetch::Retry(e.to_string())),
            Err(e) => return Err(Fetch::Fatal(e.to_string())),
        };
        let mut st = shared.lock();
        if st.closed {
            return Ok(());
        }
        let n = chunk.len() as u64;
        if st.ranges {
            let room = st.data.len() as u64 - cursor.min(st.data.len() as u64);
            let n = n.min(room) as usize;
            let at = cursor as usize;
            st.data[at..at + n].copy_from_slice(&chunk[..n]);
            st.add(cursor..cursor + n as u64);
        } else {
            if st.data.len() as u64 + n > MAX_BYTES {
                return Err(Fetch::Fatal("stream too large".into()));
            }
            st.data.extend_from_slice(&chunk);
            let len = st.data.len() as u64;
            st.have.clear();
            st.have.push(0..len);
        }
        cursor += n;
        shared.cv.notify_all();
        // The reader jumped elsewhere: abandon this request and start where it waits.
        let want = st.want;
        if st.ranges
            && st.available_at(want) == 0
            && (want < start || want > cursor + RESTART_DISTANCE)
        {
            return Ok(());
        }
    }
    let mut st = shared.lock();
    if !st.ranges {
        st.complete = true;
        let downloaded = st.data.len() as u64;
        st.len.get_or_insert(downloaded);
    }
    shared.cv.notify_all();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stalled_range_resumes_at_the_first_missing_byte() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/audio", listener.local_addr().unwrap());
        let server = async {
            let mut held = Vec::new();
            for (start, body) in [(0, "abcd"), (4, "efgh")] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert_ne!(stream.read_line(&mut request).await.unwrap(), 0);
                }
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains(&format!("range: bytes={start}-"))
                );
                let reply = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-7/8\r\nContent-Length: {}\r\n\r\n{body}",
                    8 - start
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                // Leave the first connection open, with four promised bytes missing.
                held.push(stream);
            }
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .read_timeout(Duration::from_millis(250))
            .build()
            .unwrap();
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, download(client, url, Arc::clone(&shared)));
        })
        .await
        .unwrap();
        assert_eq!(shared.lock().data, b"abcdefgh");
    }

    #[test]
    fn merges_ranges_and_finds_gaps() {
        let mut st = State {
            len: Some(100),
            ..State::default()
        };
        st.add(10..20);
        st.add(0..5);
        st.add(18..30);
        st.add(5..10);
        assert_eq!(st.have, vec![0..30]);
        assert_eq!(st.available_at(25), 5);
        assert_eq!(st.available_at(30), 0);
        assert_eq!(st.next_missing(0), Some(30));
        st.add(50..100);
        assert_eq!(st.next_missing(60), Some(30));
        assert_eq!(st.next_missing(40), Some(40));
        st.add(30..50);
        assert_eq!(st.next_missing(0), None);
        // Only a buffer of the announced size counts as the whole file.
        assert!(!st.is_whole());
        st.data = vec![0; 100];
        assert!(st.is_whole());
        st.error = Some("broken".into());
        assert!(!st.is_whole());
    }

    #[test]
    fn parses_content_range() {
        assert_eq!(content_range_total("bytes 0-1023/4096"), Some(4096));
        assert_eq!(content_range_total("bytes */4096"), Some(4096));
        assert_eq!(content_range_total("bytes 0-1/*"), None);
    }
}
