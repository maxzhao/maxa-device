//! adbutils' shell_v2 buffers stdout, stderr and their concatenation. Use its
//! selected transport with the same framing, but stream stdout and raw stdin.
use super::{AdbDevice, Result, Value};
use std::{
    io::{self, Read},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
    time::timeout,
};

const IO: Duration = Duration::from_secs(30);
const MAX_FRAME: usize = 1024 * 1024;
const MAX_ERROR: usize = 4096;

fn lost(e: impl std::fmt::Display) -> String {
    format!("OUTCOME_UNKNOWN: Android file transport: {e}; do not replay")
}

pub(super) struct Shell<S = TcpStream> {
    stream: S,
    pending: Vec<u8>,
    stderr: Vec<u8>,
}

impl Shell {
    pub(super) async fn open(dev: &AdbDevice, cmd: String) -> Result<Self> {
        let service = format!("shell,v2,raw:{cmd}");
        if service.len() > u16::MAX as usize {
            return Err("Android file command too long".into());
        }
        let stream = timeout(IO, async {
            let mut conn = dev.open_transport(None, Some(IO)).await?;
            conn.send_command(&service).await?;
            conn.check_okay().await?;
            conn.into_stream()
        })
        .await
        .map_err(lost)?
        .map_err(lost)?;
        Ok(Self::new(stream))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Shell<S> {
    pub(super) fn new(stream: S) -> Self {
        Self {
            stream,
            pending: Vec::new(),
            stderr: Vec::new(),
        }
    }

    pub(super) async fn send(&mut self, input: &[u8]) -> Result<()> {
        for bytes in input.chunks(32 * 1024) {
            let mut frame = [0; 5]; // id 0: stdin
            frame[1..].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            timeout(IO, async {
                self.stream.write_all(&frame).await?;
                self.stream.write_all(bytes).await
            })
            .await
            .map_err(lost)?
            .map_err(lost)?;
        }
        Ok(())
    }

    // EOF is only a successful exit packet, never a closed connection.
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if !self.pending.is_empty() {
            return Ok(Some(std::mem::take(&mut self.pending)));
        }
        loop {
            let mut header = [0; 5];
            timeout(IO, self.stream.read_exact(&mut header))
                .await
                .map_err(lost)?
                .map_err(lost)?;
            let len = u32::from_le_bytes(header[1..].try_into().unwrap()) as usize;
            let kind = header[0];
            if len > MAX_FRAME || !matches!(kind, 1..=3) || (kind == 3 && len != 1) {
                return Err(lost("invalid shell v2 frame"));
            }
            let mut bytes = vec![0; len];
            timeout(IO, self.stream.read_exact(&mut bytes))
                .await
                .map_err(lost)?
                .map_err(lost)?;
            match kind {
                1 if len > 0 => return Ok(Some(bytes)),
                2 => self
                    .stderr
                    .extend_from_slice(&bytes[..len.min(MAX_ERROR - self.stderr.len())]),
                3 if bytes[0] == 0 => return Ok(None),
                3 => {
                    let err = String::from_utf8_lossy(&self.stderr);
                    return Err(if err.trim().is_empty() {
                        format!("Android file command failed ({})", bytes[0])
                    } else {
                        err.trim().to_owned()
                    });
                }
                _ => (),
            }
        }
    }

    pub(super) async fn line(&mut self) -> Result<String> {
        let mut line = Vec::new();
        while let Some(mut bytes) = self.next().await? {
            let end = bytes
                .iter()
                .position(|b| *b == b'\n')
                .unwrap_or(bytes.len());
            if line.len() + end > 32 {
                return Err(lost("oversized Android file header"));
            }
            line.extend_from_slice(&bytes[..end]);
            if end < bytes.len() {
                self.pending = bytes.split_off(end + 1);
                return String::from_utf8(line).map_err(lost);
            }
        }
        Err(lost("missing Android file header"))
    }

    pub(super) async fn collect(&mut self, limit: usize) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        while let Some(bytes) = self.next().await? {
            if bytes.len() > limit - data.len() {
                return Err(lost("unexpected Android file output or file growth"));
            }
            data.extend_from_slice(&bytes);
        }
        Ok(data)
    }

    pub(super) async fn finish(&mut self, decision: &[u8]) -> Result<()> {
        self.send(decision).await?;
        self.collect(0).await.map(|_| ())
    }

    pub(super) async fn page(mut self, args: &Value) -> Result<Value> {
        let mut remaining = self.line().await?.parse::<u64>().map_err(lost)?;
        let (tx, rx) = mpsc::channel(2);
        let args = args.clone();
        let mut worker = tokio::task::spawn_blocking(move || {
            let reader = PageReader {
                rx,
                current: Default::default(),
            };
            crate::files::read_page_from(reader, &args, false)
        });
        // Backpressure is bounded. Dropping the sender on cancel or failure
        // interrupts blocking_recv; only an explicit empty chunk means EOF.
        let pump = async {
            while let Some(chunk) = self.next().await? {
                remaining = remaining
                    .checked_sub(chunk.len() as u64)
                    .ok_or("Android file grew while reading")?;
                if tx.send(chunk).await.is_err() {
                    return Ok::<_, String>(());
                }
            }
            if remaining != 0 {
                return Err("short Android file read".into());
            }
            let _ = tx.send(Vec::new()).await;
            Ok(())
        };
        tokio::select! {
            result = &mut worker => result.map_err(|e| e.to_string())?,
            result = pump => {
                result?;
                worker.await.map_err(|e| e.to_string())?
            }
        }
    }
}

struct PageReader {
    rx: mpsc::Receiver<Vec<u8>>,
    current: io::Cursor<Vec<u8>>,
}
impl Read for PageReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !buf.is_empty() && self.current.position() == self.current.get_ref().len() as u64 {
            let bytes = self
                .rx
                .blocking_recv()
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
            self.current = io::Cursor::new(bytes);
        }
        Read::read(&mut self.current, buf)
    }
}
