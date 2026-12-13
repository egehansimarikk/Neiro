//! A whole stream in one go, for caching it ahead. Playing streams it instead (`audio::http`).

use reqwest::{StatusCode, header};

use super::Error;

/// Bytes per range request, as when playing.
const REQUEST_BYTES: u64 = 1024 * 1024;
/// Refuse to hold anything larger in memory.
const MAX_BYTES: u64 = 512 * 1024 * 1024;

/// The total length from `Content-Range: bytes 0-1023/4096`.
fn total_of(value: &str) -> Option<u64> {
    value
        .strip_prefix("bytes ")?
        .rsplit('/')
        .next()?
        .trim()
        .parse()
        .ok()
}

fn refused(status: StatusCode) -> Error {
    Error::Status {
        status: status.as_u16(),
        message: "the stream was refused".into(),
    }
}

pub async fn whole(http: &reqwest::Client, url: &str) -> Result<Vec<u8>, Error> {
    let mut data = Vec::new();
    let mut total = None;
    loop {
        let start = data.len() as u64;
        let end = total.map_or(REQUEST_BYTES, |t| (start + REQUEST_BYTES).min(t)) - 1;
        let response = http
            .get(url)
            .header(header::RANGE, format!("bytes={start}-{end}"))
            .send()
            .await?;
        let status = response.status();
        if status != StatusCode::PARTIAL_CONTENT {
            return Err(refused(status));
        }
        let length = response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(total_of)
            .filter(|&t| t <= MAX_BYTES)
            .ok_or(Error::Parse("a stream of unknown or excessive length"))?;
        total = Some(length);
        let part = response.bytes().await?;
        if part.is_empty() || start + part.len() as u64 > length {
            return Err(Error::Parse("a stream part that does not fit"));
        }
        data.extend_from_slice(&part);
        if data.len() as u64 == length {
            return Ok(data);
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    use super::*;

    /// Answers range requests for `body` on the loopback.
    async fn serve(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/stream", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0; 1024];
                    loop {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        request.extend_from_slice(&buf[..n]);
                        if !request.ends_with(b"\r\n\r\n") {
                            continue;
                        }
                        let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                        let range = text.split("range: bytes=").nth(1).unwrap();
                        let (from, to) =
                            range.split("\r\n").next().unwrap().split_once('-').unwrap();
                        let from: usize = from.parse().unwrap();
                        let to = to.parse::<usize>().unwrap().min(body.len() - 1);
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\n\
                             Content-Range: bytes {from}-{to}/{}\r\n\r\n",
                            to - from + 1,
                            body.len()
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(&body[from..=to]).await;
                        request.clear();
                    }
                });
            }
        });
        url
    }

    #[tokio::test]
    async fn puts_the_parts_together() {
        let body: Vec<u8> = (0..REQUEST_BYTES * 2 + 5)
            .map(|i| (i % 253) as u8)
            .collect();
        let url = serve(body.clone()).await;
        let got = whole(&reqwest::Client::new(), &url).await.unwrap();
        assert_eq!(got, body);
        assert_eq!(total_of("bytes 0-1/9"), Some(9));
        assert_eq!(total_of("bytes 0-1/*"), None);
    }
}
