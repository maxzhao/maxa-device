//! One active file per transfer. Backpressure extends to the ADB socket.
use super::*;
use axum::body::{Body, Bytes};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

const PACKET_LOOKAHEAD: usize = 64 * 1024;

struct Lease {
    session: Arc<Session>,
    complete: bool,
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.session.progress.lock().unwrap().busy = false;
        if !self.complete {
            self.session
                .fail("COPY_INTERRUPTED: file was not committed");
        }
    }
}
impl Session {
    fn acquire(self: &Arc<Self>, index: usize, source: bool) -> Result<Lease> {
        if self.owner.source != source {
            return Err("COPY_DIRECTION_MISMATCH".into());
        }
        self.plan.file(index)?;
        let mut p = self.progress.lock().unwrap();
        self.owner.check()?;
        if !p.started || p.busy || p.done.contains_key(&index) || p.staged.is_some() {
            return Err(CONFLICT.into());
        }
        p.busy = true;
        Ok(Lease {
            session: self.clone(),
            complete: false,
        })
    }
}
fn count(n: u64, len: usize, expected: u64) -> Result<u64> {
    n.checked_add(len as u64)
        .filter(|&v| v <= expected && v <= MAX_FILE_BYTES)
        .ok_or_else(|| "COPY_SIZE_MISMATCH".into())
}
fn verify(receipt: &[u8], sha: &str, bytes: u64) -> Result<String> {
    let (version, digest) = std::str::from_utf8(receipt)
        .ok()
        .and_then(|v| v.split_once('\n'))
        .ok_or("INVALID_PHONE_RECEIPT")?;
    if plan::file_size(version)? != bytes || digest.split_whitespace().next() != Some(sha) {
        return Err("COPY_INTEGRITY_FAILURE".into());
    }
    Ok(version.into())
}
impl PhoneCopies {
    pub(crate) async fn download(
        &self,
        app: &Arc<AppState>,
        client: &str,
        chat: &str,
        id: &str,
        i: usize,
    ) -> Result<Body> {
        let s = self.get(client, chat, id)?;
        let mut lease = s.acquire(i, true)?;
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| "PHONE_COPY_BUSY")?;
        let app = app.clone();
        let (tx, mut rx) = mpsc::channel::<std::io::Result<Bytes>>(2);
        let mut pipe = s
            .owner
            .guard(&app, async {
                let dev = s.owner.device(&app).await?;
                let helper = Helper::ensure(&dev).await?;
                helper
                    .open(&[
                        "read",
                        &s.plan.file(i)?,
                        &s.plan.manifest.entries[i].version,
                    ])
                    .await
            })
            .await?;
        tokio::spawn(async move {
            let _slot = slot;
            let result = s
                .owner
                .guard(&app, async {
                    let entry = &s.plan.manifest.entries[i];
                    let mut hash = Sha256::new();
                    let mut bytes = 0u64;
                    while let Some(chunk) = pipe.next().await? {
                        s.owner.check()?;
                        bytes = count(bytes, chunk.len(), entry.bytes)?;
                        hash.update(&chunk);
                        tx.send(Ok(Bytes::from(chunk)))
                            .await
                            .map_err(|_| "COPY_INTERRUPTED")?;
                    }
                    if bytes != entry.bytes {
                        return Err("COPY_SOURCE_CHANGED".into());
                    }
                    s.owner.device(&app).await?;
                    s.complete(i, format!("{:x}", hash.finalize()));
                    Ok(())
                })
                .await;
            // Do not signal clean HTTP EOF until the helper has rechecked the
            // open file and its name and copy.status can return the source SHA.
            lease.complete = true;
            drop(lease);
            if let Err(e) = result {
                s.fail(&e);
                let _ = tx.send(Err(std::io::Error::other(e))).await;
            }
        });
        // Preserve the helper's exact failure on the HTTP error channel whenever
        // possible, before sending a successful response header. Bounded lookahead
        // also covers a failure after the last small frame (including empty files).
        let mut head = Vec::new();
        while head.len() <= PACKET_LOOKAHEAD {
            match rx.recv().await {
                Some(Ok(chunk)) => head.extend_from_slice(&chunk),
                Some(Err(error)) => return Err(error.to_string()),
                None => return Ok(Body::from(head)),
            }
        }
        Ok(Body::from_stream(async_stream::stream! {
            yield Ok::<_, std::io::Error>(Bytes::from(head));
            while let Some(item) = rx.recv().await { yield item; }
        }))
    }
    pub(crate) async fn upload(
        &self,
        app: &Arc<AppState>,
        client: &str,
        chat: &str,
        transfer: &str,
        i: usize,
        body: Body,
    ) -> Result<Value> {
        let _slot = self.slots.try_acquire().map_err(|_| "PHONE_COPY_BUSY")?;
        let s = self.get(client, chat, transfer)?;
        let mut lease = s.acquire(i, false)?;
        let o = &s.owner;
        let result = o
            .guard(app, async {
                let lock = app.phone_file_lock(&o.physical);
                let _writer = lock.lock().await;
                let dev = o.device(app).await?;
                let helper = Helper::ensure(&dev).await?;
                let entry = &s.plan.manifest.entries[i];
                let dst = s.plan.file(i)?;
                let path = plan::path(plan::parent(&dst)?, &format!(".maxa-copy-{}.tmp", id()))?;
                let mut pipe = helper
                    .open(&["stage", &path, &entry.bytes.to_string()])
                    .await?;
                if pipe.next().await?.as_deref() != Some(b"R") {
                    return Err("COPY_TEMP_CREATE".into());
                }
                app.store
                    .phone_temp(&o.physical, transfer, &path, Some("partial"))?;
                pipe.write(b"+").await?;
                let mut stream = body.into_data_stream();
                let mut hash = Sha256::new();
                let mut bytes = 0u64;
                while let Some(chunk) = stream.next().await {
                    o.check()?;
                    let chunk = chunk.map_err(|e| e.to_string())?;
                    bytes = count(bytes, chunk.len(), entry.bytes)?;
                    pipe.write(&chunk).await?;
                    hash.update(&chunk);
                }
                if bytes != entry.bytes {
                    return Err("COPY_SIZE_MISMATCH".into());
                }
                let sha256 = format!("{:x}", hash.finalize());
                let receipt = pipe.finish_upload().await?;
                let version = verify(&receipt, &sha256, bytes)?;
                app.store
                    .phone_temp(&o.physical, transfer, &path, Some(&version))?;
                o.device(app).await?;
                let response = json!({"sha256":sha256,"bytes":bytes});
                s.progress.lock().unwrap().staged = Some(Staged {
                    index: i,
                    path,
                    version,
                    sha256,
                });
                Ok(response)
            })
            .await;
        if let Err(e) = &result {
            s.fail(e);
        }
        lease.complete = true;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verify_receipt_and_64_bit_stream_length() {
        let digest = crate::model::digest(b"abc");
        let receipt = format!("f:3:1:1:1:1\n{digest}  -\n");
        assert!(verify(receipt.as_bytes(), &digest, 3).is_ok());
        assert!(verify(receipt.as_bytes(), "wrong", 3).is_err());
        assert!(verify(receipt.as_bytes(), &digest, 4).is_err());
        assert_eq!(
            count(MAX_FILE_BYTES - 1, 1, MAX_FILE_BYTES).unwrap(),
            MAX_FILE_BYTES
        );
        assert!(count(MAX_FILE_BYTES, 1, u64::MAX).is_err());
        assert!(count(0, 1, 0).is_err());
    }
}
