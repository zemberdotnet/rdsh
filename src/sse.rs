//! Cursor-based Server-Sent Events (`data:`) framer and async stream reader.

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures_util::{Stream, StreamExt};

/// Compact the internal buffer once the dead prefix reaches at least this many bytes and half the
/// buffer length, giving amortized O(1) framing without per-line `Vec::drain` memmoves.
const COMPACT_THRESHOLD: usize = 4096;

/// Incremental, cursor-based framer for SSE `data:` payloads.
#[derive(Default, Debug)]
pub struct SseFramer {
    buf: Vec<u8>,
    pos: usize,
}

impl SseFramer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `chunk` and invokes `on_data` for each complete `data:` payload.
    ///
    /// Returning `Ok(true)` from `on_data` signals the stream is complete and stops processing
    /// remaining lines in the chunk. Returns `Ok(true)` when `on_data` signaled completion.
    pub fn feed<F>(&mut self, chunk: &[u8], mut on_data: F) -> Result<bool>
    where
        F: FnMut(&str) -> Result<bool>,
    {
        self.buf.extend_from_slice(chunk);
        while let Some(rel) = self.buf[self.pos..].iter().position(|&b| b == b'\n') {
            let line_end = self.pos + rel;
            let line_bytes = &self.buf[self.pos..line_end];
            self.pos = line_end + 1;
            if emit_line(line_bytes, &mut on_data)? {
                self.compact_if_needed();
                return Ok(true);
            }
        }
        self.compact_if_needed();
        Ok(false)
    }

    /// Flushes any trailing buffered line that did not end with `\n` at EOF.
    ///
    /// Returns `Ok(true)` if `on_data` signaled completion.
    pub fn finish<F>(&mut self, mut on_data: F) -> Result<bool>
    where
        F: FnMut(&str) -> Result<bool>,
    {
        let done = if self.pos < self.buf.len() {
            let trailing = &self.buf[self.pos..];
            self.pos = self.buf.len();
            emit_line(trailing, &mut on_data)?
        } else {
            false
        };
        self.buf.clear();
        self.pos = 0;
        Ok(done)
    }

    fn compact_if_needed(&mut self) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= COMPACT_THRESHOLD && self.pos * 2 >= self.buf.len() {
            self.buf.copy_within(self.pos.., 0);
            self.buf.truncate(self.buf.len() - self.pos);
            self.pos = 0;
        }
    }
}

fn emit_line<F>(line_bytes: &[u8], on_data: &mut F) -> Result<bool>
where
    F: FnMut(&str) -> Result<bool>,
{
    let line = String::from_utf8_lossy(line_bytes);
    let line = line.trim_end_matches(['\r', '\n']);
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(false);
    };
    let data = data.trim();
    if data.is_empty() {
        return Ok(false);
    }
    on_data(data)
}

/// Reads chunks from `stream` enforcing `idle_timeout` per chunk, framing SSE `data:` payloads
/// and invoking `on_data` for each one. Stops early if `on_data` returns `Ok(true)`, and flushes
/// any trailing line without `\n` when the stream reaches EOF.
pub async fn read_stream<S, B, E, F>(
    mut stream: S,
    idle_timeout: Duration,
    mut on_data: F,
) -> Result<()>
where
    S: Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::error::Error + Send + Sync + 'static,
    F: FnMut(&str) -> Result<bool>,
{
    let mut framer = SseFramer::new();
    loop {
        let next = tokio::time::timeout(idle_timeout, stream.next())
            .await
            .map_err(|_| anyhow!("model stream idle for {}s", idle_timeout.as_secs()))?;
        match next {
            Some(chunk) => {
                let chunk = chunk.context("reading model stream")?;
                if framer.feed(chunk.as_ref(), &mut on_data)? {
                    return Ok(());
                }
            }
            None => {
                framer.finish(&mut on_data)?;
                return Ok(());
            }
        }
    }
}

/// Reads a `reqwest::Response` byte stream as SSE with `idle_timeout`.
pub async fn read_response<F>(
    resp: reqwest::Response,
    idle_timeout: Duration,
    on_data: F,
) -> Result<()>
where
    F: FnMut(&str) -> Result<bool>,
{
    let stream = resp.bytes_stream();
    tokio::pin!(stream);
    read_stream(stream, idle_timeout, on_data).await
}

#[cfg(test)]
mod tests {
    use std::io;

    use futures_util::stream;

    use super::*;

    #[test]
    fn mid_line_splits_and_crlf() {
        let mut framer = SseFramer::new();
        let mut seen = Vec::new();
        let raw = b"event: msg\r\ndata: first\r\n: keepalive\n\ndata: second\ndata:   \ndata: third\r\n";
        for chunk in raw.chunks(5) {
            let done = framer
                .feed(chunk, |d| {
                    seen.push(d.to_owned());
                    Ok(false)
                })
                .unwrap();
            assert!(!done);
        }
        framer
            .finish(|d| {
                seen.push(d.to_owned());
                Ok(false)
            })
            .unwrap();
        assert_eq!(seen, vec!["first", "second", "third"]);
    }

    #[test]
    fn flushes_trailing_line_without_newline_at_eof() {
        let mut framer = SseFramer::new();
        let mut seen = Vec::new();
        framer
            .feed(b"data: one\ndata: trailing-no-nl", |d| {
                seen.push(d.to_owned());
                Ok(false)
            })
            .unwrap();
        assert_eq!(seen, vec!["one"]);
        let done = framer
            .finish(|d| {
                seen.push(d.to_owned());
                Ok(d == "trailing-no-nl")
            })
            .unwrap();
        assert!(done);
        assert_eq!(seen, vec!["one", "trailing-no-nl"]);
    }

    #[test]
    fn compacts_cursor_periodically_without_losing_partial_line() {
        let mut framer = SseFramer::new();
        let mut count = 0usize;
        // Feed many lines where every chunk ends mid-line so `pos != buf.len()` and compaction runs.
        let payload = "x".repeat(500);
        let mut combined = String::new();
        for _ in 0..20 {
            combined.push_str(&format!("data: {payload}\n"));
        }
        combined.push_str("data: final-tail");
        for chunk in combined.as_bytes().chunks(333) {
            framer
                .feed(chunk, |_| {
                    count += 1;
                    Ok(false)
                })
                .unwrap();
            assert!(framer.pos < COMPACT_THRESHOLD * 2, "cursor did not compact: pos={}", framer.pos);
        }
        let mut tail = String::new();
        framer
            .finish(|d| {
                tail = d.to_owned();
                Ok(false)
            })
            .unwrap();
        assert_eq!(count, 20);
        assert_eq!(tail, "final-tail");
    }

    #[tokio::test]
    async fn read_stream_flushes_eof_and_stops_on_done() {
        let chunks: Vec<std::result::Result<&[u8], io::Error>> = vec![
            Ok(b"data: a\nda"),
            Ok(b"ta: b\ndata: final"),
        ];
        let mut seen = Vec::new();
        read_stream(stream::iter(chunks), Duration::from_secs(5), |d| {
            seen.push(d.to_owned());
            Ok(false)
        })
        .await
        .unwrap();
        assert_eq!(seen, vec!["a", "b", "final"]);

        // Early stop when callback returns true.
        let chunks: Vec<std::result::Result<&[u8], io::Error>> = vec![
            Ok(b"data: one\ndata: [DONE]\ndata: ignored\n"),
        ];
        let mut seen = Vec::new();
        read_stream(stream::iter(chunks), Duration::from_secs(5), |d| {
            seen.push(d.to_owned());
            Ok(d == "[DONE]")
        })
        .await
        .unwrap();
        assert_eq!(seen, vec!["one", "[DONE]"]);
    }

    #[tokio::test]
    async fn read_stream_enforces_idle_timeout() {
        let stalled = stream::pending::<std::result::Result<Vec<u8>, io::Error>>();
        let err = read_stream(stalled, Duration::from_millis(30), |_| Ok(false))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("model stream idle"), "{err}");
    }
}
