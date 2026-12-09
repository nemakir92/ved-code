//! Server-sent events: POST with retry until the stream starts, then read `event:`/`data:` frames.

use anyhow::{anyhow, Result};
use std::time::Duration;

/// A chunk of a streamed reply, passed to the caller as it arrives.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamDelta {
    Text(String),
    /// Reasoning text as it arrives.
    Thinking(String),
    /// The stream broke and is being retried from the start: discard text shown so far.
    Reset,
}

/// How long the server may stay silent mid-stream before the attempt is abandoned.
const IDLE: Duration = Duration::from_secs(180);

pub struct SseReader {
    resp: reqwest::Response,
    buf: Vec<u8>,
    done: bool,
}

#[derive(Debug, PartialEq)]
pub struct Frame {
    pub event: String,
    pub data: String,
}

impl SseReader {
    pub fn new(resp: reqwest::Response) -> Self {
        Self {
            resp,
            buf: vec![],
            done: false,
        }
    }

    /// Next frame, or None at end of stream.
    pub async fn next(&mut self) -> Result<Option<Frame>> {
        loop {
            if let Some(f) = take_frame(&mut self.buf) {
                return Ok(Some(f));
            }
            if self.done {
                // Leftover bytes without the closing blank line: the connection dropped mid-event.
                if !self.buf.iter().all(|b| b.is_ascii_whitespace()) {
                    return Err(anyhow!("stream interrupted: connection closed mid-event"));
                }
                return Ok(None);
            }
            match tokio::time::timeout(IDLE, self.resp.chunk()).await {
                Err(_) => return Err(anyhow!("the model stream stalled for {}s", IDLE.as_secs())),
                Ok(Err(e)) => {
                    return Err(anyhow!(
                        "stream interrupted: {}",
                        crate::net::error_chain(&e)
                    ))
                }
                Ok(Ok(Some(b))) => self.buf.extend_from_slice(&b),
                Ok(Ok(None)) => self.done = true,
            }
        }
    }
}

/// Split one complete frame off the front of `buf` (frames end with a blank line).
pub fn take_frame(buf: &mut Vec<u8>) -> Option<Frame> {
    loop {
        let (end, sep) = find_blank_line(buf)?;
        let raw: Vec<u8> = buf.drain(..end + sep).collect();
        let text = String::from_utf8_lossy(&raw[..end]).replace("\r\n", "\n");
        let mut event = String::new();
        let mut data: Vec<&str> = vec![];
        for line in text.split('\n') {
            if line.starts_with(':') {
                continue; // comment / keep-alive
            }
            let (k, v) = line.split_once(':').unwrap_or((line, ""));
            let v = v.strip_prefix(' ').unwrap_or(v);
            match k {
                "event" => event = v.to_string(),
                "data" => data.push(v),
                _ => {}
            }
        }
        if data.is_empty() && event.is_empty() {
            continue; // only comments: keep looking
        }
        return Some(Frame {
            event,
            data: data.join("\n"),
        });
    }
}

fn find_blank_line(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some((i, 2));
        }
        if i + 3 < buf.len() && &buf[i..i + 4] == b"\r\n\r\n" {
            return Some((i, 4));
        }
        i += 1;
    }
    None
}

/// POST and return the response once the server has accepted the request, retrying 429/5xx and
/// network errors like the non-streaming path.
pub(crate) async fn post_with_retry(
    rb: impl Fn() -> reqwest::RequestBuilder,
    body: &serde_json::Value,
) -> Result<reqwest::Response> {
    let mut delay = Duration::from_millis(800);
    for attempt in 0..4 {
        match rb()
            .header("accept", "text/event-stream")
            .json(body)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
                }
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(Duration::from_secs);
                let text = resp.text().await.unwrap_or_default();
                let retryable =
                    status.as_u16() == 429 || status.as_u16() == 529 || status.is_server_error();
                if !retryable || attempt == 3 {
                    return Err(anyhow!(
                        "model API error {status}: {}",
                        super::truncate(&text, 2000)
                    ));
                }
                tokio::time::sleep(retry_after.unwrap_or(delay)).await;
            }
            Err(e) => {
                if attempt == 3 || e.is_builder() {
                    let chain = crate::net::error_chain(&e);
                    let hint = crate::net::hint(&chain)
                        .map(|h| format!("\n  hint: {h}"))
                        .unwrap_or_default();
                    return Err(anyhow!("network error calling model API: {chain}{hint}"));
                }
                tokio::time::sleep(delay).await;
            }
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
    unreachable!()
}

/// Whether a response is really a stream (some compatible servers ignore `stream: true`).
pub fn is_event_stream(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/event-stream"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_split_across_chunks_and_comments() {
        let mut b =
            b": ping\n\nevent: a\ndata: {\"x\":1}\n\ndata: one\r\ndata: two\r\n\r\nevent: tail"
                .to_vec();
        assert_eq!(
            take_frame(&mut b),
            Some(Frame {
                event: "a".into(),
                data: "{\"x\":1}".into()
            })
        );
        assert_eq!(
            take_frame(&mut b),
            Some(Frame {
                event: "".into(),
                data: "one\ntwo".into()
            })
        );
        assert_eq!(take_frame(&mut b), None);
        b.extend_from_slice(b"\ndata: x\n\n");
        assert_eq!(take_frame(&mut b).unwrap().event, "tail");
    }
}
