//! Bounded ADB shell v2. adbutils' buffered shell_v2 duplicates every byte
//! and cannot feed stdin on demand; the file API's shell treats exit 1 as error.
use crate::model::Result;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) fn lost(e: impl std::fmt::Display) -> String {
    format!("OUTCOME_UNKNOWN: Android rg transport: {e}; do not replay")
}

pub(super) async fn exchange(
    mut io: impl AsyncRead + AsyncWrite + Unpin,
    mut upload: Option<&[u8]>,
) -> Result<(u8, String)> {
    let probe = upload.is_none();
    let mut ready = false;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    loop {
        let kind = io.read_u8().await.map_err(lost)?;
        let len = io.read_u32_le().await.map_err(lost)? as usize;
        if len > 1024 * 1024 || !(1..=3).contains(&kind) || (kind == 3 && len != 1) {
            return Err(lost("invalid shell v2 frame"));
        }
        let mut bytes = vec![0; len];
        io.read_exact(&mut bytes).await.map_err(lost)?;
        match kind {
            1 if len == 0 => continue,
            1 => {
                let mut data = bytes.as_slice();
                if !ready {
                    match data[0] {
                        b'P' if len == 1 && upload.is_some() => {
                            for chunk in upload.take().unwrap().chunks(32 * 1024) {
                                io.write_u8(0).await.map_err(lost)?;
                                io.write_u32_le(chunk.len() as u32).await.map_err(lost)?;
                                io.write_all(chunk).await.map_err(lost)?;
                            }
                            continue;
                        }
                        b'R' => {
                            ready = true;
                            data = &data[1..];
                        }
                        _ => return Err(lost("invalid rg handshake")),
                    }
                }
                if stdout.len() + data.len() > 32 * 1024 * 1024 {
                    return Err("phone rg output exceeds 32 MiB; narrow the search".into());
                }
                stdout.extend_from_slice(data);
            }
            2 => stderr.extend_from_slice(&bytes[..len.min(4096 - stderr.len())]),
            _ => {
                let code = bytes[0];
                if !ready || code > 1 || (probe && code != 0) || !stderr.is_empty() {
                    return Err(format!(
                        "phone rg failed ({code}): {}",
                        String::from_utf8_lossy(&stderr).trim()
                    ));
                }
                return Ok((
                    code,
                    String::from_utf8(stdout).map_err(|_| "non-UTF-8 phone rg output")?,
                ));
            }
        }
    }
}
