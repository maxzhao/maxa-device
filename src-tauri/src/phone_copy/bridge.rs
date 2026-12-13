//! Bounded shell-v2 raw frames. The only executable is our digest-pinned helper;
//! caller data is either a quoted argument or bytes on a dedicated stdin pipe.
use crate::{
    mobile::transport::cmd,
    model::{digest, id, Result},
};
use adbutils::AdbDevice;
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

const ARM: (&[u8], &str) = (
    include_bytes!("helper-aarch64"),
    "1ebbbfd0f2b08aff35b241f9a6c85499817fd0f860181b30371e4fa1ecd1f43f",
);
const X64: (&[u8], &str) = (
    include_bytes!("helper-x86_64"),
    "7b14a2646e30487d185db0a90d028838782fc33f2c7039c3284498c5d4ed5d87",
);
const IO: Duration = Duration::from_secs(45);
const PACKET: usize = 64 * 1024;
fn err(e: impl std::fmt::Display) -> String {
    format!("OUTCOME_UNKNOWN: phone copy pipe: {e}; do not replay")
}

pub(super) struct Helper {
    dev: AdbDevice,
    serial: String,
    path: String,
    sha: &'static str,
}

fn verify(path: &str, sha: &str) -> String {
    format!(
        r#"[ -f {path} ] && [ ! -L {path} ] && hash=$(/system/bin/sha256sum {path}) && [ "${{hash%% *}}" = {sha} ]"#
    )
}

impl Helper {
    pub async fn ensure(dev: &AdbDevice) -> Result<Self> {
        timeout(IO, async {
            // Do not reopen a later command by address: an ADB TCP port can be
            // reused by an unrelated phone during a multi-command operation.
            let serial = dev.serial().ok_or("PHONE_TRANSPORT_UNAVAILABLE")?.to_owned();
            let devices = dev.client().list(true).await.map_err(err)?;
            let mut matches = devices.iter().filter(|d| d.serial == serial && d.state == "device");
            let tid = matches.next().and_then(|d| d.tags.get("transport_id"))
                .and_then(|v|v.parse::<i64>().ok()).filter(|v| *v > 0 && matches.next().is_none())
                .ok_or("PHONE_TRANSPORT_UNAVAILABLE")?;
            let pinned = dev.client().device_with_transport_id(tid);
            let dev = &pinned;
            let abi = shell(dev, "/system/bin/getprop ro.product.cpu.abi", 128).await?;
            let (bytes, sha) = match abi.trim() {
                "arm64-v8a" => ARM,
                "x86_64" => X64,
                _ => return Err("PHONE_COPY_UNSUPPORTED_ABI".into()),
            };
            if digest(bytes) != sha { return Err("PHONE_HELPER_HASH_MISMATCH".into()); }
            let path = format!("/data/local/tmp/maxa-files-v1-{sha}");
            let probe = format!("if {}; then echo ok; elif [ -e {path} ] || [ -L {path} ]; then exit 1; else echo missing; fi",verify(&path,sha));
            match shell(dev, &probe, 64).await?.trim() {
                "ok" => (),
                "missing" => {
                    let tmp = format!("{path}.{}.tmp", id());
                    dev.sync().push_bytes(bytes, &tmp, 0o700).await.map_err(err)?;
                    let install = format!("{} && chmod 700 {tmp} && mv -f {tmp} {path} && {} || {{ rm -f {tmp}; exit 1; }}", verify(&tmp,sha), verify(&path,sha));
                    shell(dev,&install,64).await?;
                }
                _ => return Err("PHONE_HELPER_UNAVAILABLE".into()),
            }
            Ok(Self { dev: pinned, serial, path, sha })
        }).await.map_err(err)?
    }

    pub fn same_transport(&self, dev: &AdbDevice) -> bool {
        dev.serial() == Some(self.serial.as_str())
    }
    pub async fn open(&self, args: &[&str]) -> Result<Pipe> {
        let command = format!(
            "{} || exit 125; exec {} {}",
            verify(&self.path, self.sha),
            self.path,
            cmd(args)
        );
        timeout(IO, Pipe::open(&self.dev, &command))
            .await
            .map_err(err)?
    }

    pub async fn run(&self, args: &[&str], input: &[u8], limit: usize) -> Result<Vec<u8>> {
        let mut pipe = self.open(args).await?;
        timeout(IO, async {
            let (mut reader, mut writer) = pipe.0.split();
            let (_, data) = tokio::try_join!(
                async {
                    if !input.is_empty() {
                        send(&mut writer, input).await?;
                        eof(&mut writer).await?;
                    }
                    Ok(())
                },
                collect(&mut reader, limit)
            )?;
            Ok(data)
        })
        .await
        .map_err(err)?
    }
}

async fn shell(dev: &AdbDevice, command: &str, limit: usize) -> Result<String> {
    let mut p = Pipe::open(dev, command).await?;
    String::from_utf8(collect(&mut p.0, limit).await?).map_err(err)
}

pub(super) struct Pipe(TcpStream);
impl Pipe {
    async fn open(dev: &AdbDevice, command: &str) -> Result<Self> {
        let service = format!("shell,v2,raw:{command}");
        if service.len() > u16::MAX as usize || command.contains('\0') {
            return Err("INVALID_PHONE_COMMAND".into());
        }
        let mut conn = dev.open_transport(None, None).await.map_err(err)?;
        conn.send_command(&service).await.map_err(err)?;
        conn.check_okay().await.map_err(err)?;
        Ok(Self(conn.into_stream().map_err(err)?))
    }
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        timeout(IO, frame(&mut self.0)).await.map_err(err)?
    }
    pub async fn write(&mut self, data: &[u8]) -> Result<()> {
        timeout(IO, send(&mut self.0, data)).await.map_err(err)?
    }
    pub async fn finish_upload(mut self) -> Result<Vec<u8>> {
        timeout(IO, eof(&mut self.0)).await.map_err(err)??;
        // Device-side rehash may take much longer than a frame. The owner's
        // cancellation, expiry and physical-device watch remain active throughout.
        collect(&mut self.0, 512).await
    }
}
async fn send(writer: &mut (impl AsyncWriteExt + Unpin), data: &[u8]) -> Result<()> {
    for bytes in data.chunks(PACKET) {
        let mut packet = Vec::with_capacity(bytes.len() + 5);
        packet.push(0); // ID_STDIN
        packet.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        packet.extend_from_slice(bytes);
        writer.write_all(&packet).await.map_err(err)?;
    }
    Ok(())
}
async fn eof(writer: &mut (impl AsyncWriteExt + Unpin)) -> Result<()> {
    writer.write_all(&[4, 0, 0, 0, 0]).await.map_err(err)
}
async fn frame(reader: &mut (impl AsyncRead + Unpin)) -> Result<Option<Vec<u8>>> {
    let kind = reader.read_u8().await.map_err(err)?;
    let n = reader.read_u32_le().await.map_err(err)? as usize;
    if n == 0 || n > 1024 * 1024 {
        return Err("INVALID_PHONE_FRAME".into());
    }
    let mut bytes = vec![0; n];
    reader.read_exact(&mut bytes).await.map_err(err)?;
    match kind {
        1 => Ok(Some(bytes)),
        2 => Err(format!(
            "PHONE_COPY_FAILED: {}",
            String::from_utf8_lossy(&bytes[..n.min(1024)]).trim()
        )),
        3 if bytes == [0] => Ok(None),
        3 => Err(format!("PHONE_HELPER_FAILED: {}", bytes[0])),
        _ => Err("INVALID_PHONE_FRAME".into()),
    }
}
async fn collect(reader: &mut (impl AsyncRead + Unpin), limit: usize) -> Result<Vec<u8>> {
    let mut result = Vec::new();
    while let Some(data) = frame(reader).await? {
        if data.len() > limit - result.len() {
            return Err("PHONE_COPY_METADATA_TOO_LARGE".into());
        }
        result.extend(data);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pinned_helpers() {
        for (data, hash) in [ARM, X64] {
            assert_eq!(digest(data), hash);
        }
    }
    #[tokio::test]
    async fn raw_frames_are_bounded_and_require_clean_exit() {
        let mut packet = Vec::new();
        send(&mut packet, &vec![0xff; PACKET + 1]).await.unwrap();
        eof(&mut packet).await.unwrap();
        assert_eq!(&packet[..5], &[0, 0, 0, 1, 0]);
        assert_eq!(&packet[PACKET + 5..], &[0, 1, 0, 0, 0, 255, 4, 0, 0, 0, 0]);
        for b in [
            &b"\x01\xff\xff\xff\xff"[..],
            &b"\x01\x01\0\0\0x"[..],
            &b"\x03\x01\0\0\0\x01"[..],
        ] {
            assert!(collect(&mut &b[..], 1).await.is_err());
        }
        assert_eq!(
            collect(&mut &b"\x01\x02\0\0\0\0\xff\x03\x01\0\0\0\0"[..], 2)
                .await
                .unwrap(),
            [0, 255]
        );
    }
}
