//! Wire format: `CCSB1 <body length> <head JSON>\n<body>`.
//!
//! The body carries command arguments and replies byte for byte, so large or binary replies are
//! never re-encoded. The marker lets the reader skip anything a login shell prints first.

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

const MARKER: &[u8] = b"CCSB1 ";
const MAX_HEAD: u64 = 64 * 1024;
const MAX_BODY: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Head {
    /// First frame from the daemon.
    Hello {
        build: String,
        version: String,
        home: String,
    },
    /// Run a command; the body is its JSON arguments.
    Req { id: u64, cmd: String },
    /// Reply to `Req`, `Put` or `Get`. `raw` bodies are bytes, others are JSON.
    Res { id: u64, ok: bool, raw: bool },
    /// A backend event; the body is its JSON payload.
    Event { name: String },
    /// A message on a streaming channel the UI passed to a command.
    Chan { id: u32, raw: bool },
    /// Upload the body as a temporary file; the reply is its path.
    Put { id: u64, name: String },
    /// Download (and delete) a temporary file.
    Get { id: u64, path: String },
    /// The server wants a terminal; the body is a JSON argv to run there.
    Term,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub head: Head,
    pub body: Vec<u8>,
}

impl Frame {
    pub fn new(head: Head, body: impl Into<Vec<u8>>) -> Self {
        Self {
            head,
            body: body.into(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let head = serde_json::to_string(&self.head).expect("frame heads always serialize");
        let mut out = MARKER.to_vec();
        out.extend(format!("{} {head}\n", self.body.len()).into_bytes());
        out.extend_from_slice(&self.body);
        out
    }
}

pub struct FrameReader<R> {
    inner: R,
    synced: bool,
}

impl<R: AsyncBufRead + Unpin> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            synced: false,
        }
    }

    /// The next frame, or `None` when the other side has gone.
    pub async fn next(&mut self) -> std::io::Result<Option<Frame>> {
        loop {
            let mut line = Vec::new();
            let read = (&mut self.inner)
                .take(MAX_HEAD)
                .read_until(b'\n', &mut line)
                .await?;
            if read == 0 {
                return Ok(None);
            }
            let start = line
                .windows(MARKER.len())
                .position(|window| window == MARKER);
            let Some(start) = start.filter(|start| !self.synced || *start == 0) else {
                if self.synced {
                    return Err(invalid("unexpected data between frames"));
                }
                continue;
            };
            self.synced = true;
            let (length, head) = parse_head(&line[start + MARKER.len()..])
                .ok_or_else(|| invalid("malformed frame head"))?;
            if length > MAX_BODY {
                return Err(invalid("frame is too large"));
            }
            let mut body = vec![0; length];
            self.inner.read_exact(&mut body).await?;
            return Ok(Some(Frame { head, body }));
        }
    }
}

fn parse_head(line: &[u8]) -> Option<(usize, Head)> {
    let line = std::str::from_utf8(line).ok()?.strip_suffix('\n')?;
    let (length, head) = line.split_once(' ')?;
    Some((length.parse().ok()?, serde_json::from_str(head).ok()?))
}

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}
