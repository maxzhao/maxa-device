//! Copy v1 phone endpoint: separate ownership domain from System transfers.
mod bridge;
mod plan;
mod stream;
#[cfg(test)]
mod tests;

use crate::{
    mobile::fs::normalize,
    model::{id, now, ClientInfo, Invocation, Result},
    state::AppState,
    transfer::{Manifest, MAX_FILE_BYTES},
};
use adbutils::AdbDevice;
use bridge::Helper;
use plan::Plan;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::sync::{watch, Semaphore};

const LIFETIME: u64 = 24 * 3600 * 1000;
const STOPPED: &str = "COPY_CANCELLED_OR_EXPIRED";
const CONFLICT: &str = "COPY_FILE_STATE_CONFLICT";
const PREFIX: &str = "phone-";
pub(crate) fn is_phone(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// Also used by mobile text/move. The caller owns the physical write lock and
/// checks its operation-specific policies; this primitive never emulates a rename.
pub async fn rename_noreplace(dev: &AdbDevice, src: &str, dst: &str) -> Result<()> {
    plan::path(src, "")?;
    plan::path(dst, "")?;
    Helper::ensure(dev)
        .await?
        .run(&["move", src, dst], &[], 0)
        .await?;
    Ok(())
}

pub struct PhoneCopies {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    owners: Mutex<Vec<Weak<Owner>>>,
    slots: Arc<Semaphore>,
}
impl Default for PhoneCopies {
    fn default() -> Self {
        Self {
            sessions: Mutex::default(),
            owners: Mutex::default(),
            slots: Arc::new(Semaphore::new(4)),
        }
    }
}
struct Owner {
    client: String,
    chat: String,
    device: String,
    physical: String,
    source: bool,
    stopped: watch::Sender<bool>,
    expires: u64,
}
struct Session {
    id: String,
    owner: Arc<Owner>,
    plan: Plan,
    progress: Mutex<Progress>,
}
#[derive(Default)]
struct Progress {
    started: bool,
    busy: bool,
    done: HashMap<usize, String>,
    staged: Option<Staged>,
    bytes: u64,
    error: Option<String>,
}
#[derive(Clone)]
struct Staged {
    index: usize,
    path: String,
    version: String,
    sha256: String,
}
fn text<'a>(a: &'a Value, key: &str) -> Result<&'a str> {
    a[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{key} required"))
}
fn index(a: &Value) -> Result<usize> {
    a["index"]
        .as_u64()
        .and_then(|n| n.try_into().ok())
        .ok_or_else(|| "COPY_FILE_INDEX".into())
}

impl Owner {
    fn cancelled(&self) -> bool {
        *self.stopped.borrow() || now() >= self.expires
    }
    fn stop(&self) {
        self.stopped.send_replace(true);
    }
    fn check(&self) -> Result<()> {
        if self.cancelled() {
            Err(STOPPED.into())
        } else {
            Ok(())
        }
    }
    async fn device(&self, app: &AppState) -> Result<AdbDevice> {
        self.check()?;
        let (physical, dev) = app
            .phone_file_device(&self.client, &self.device, !self.source)
            .await?;
        if physical != self.physical {
            return Err("PHONE_IDENTITY_CHANGED".into());
        }
        self.check()?;
        Ok(dev)
    }
    async fn guard<T>(&self, app: &AppState, work: impl Future<Output = Result<T>>) -> Result<T> {
        let mut rx = self.stopped.subscribe();
        self.check()?;
        let monitor = async {
            loop {
                tokio::time::sleep(Duration::from_secs(3)).await;
                self.device(app).await?;
            }
        };
        tokio::select! {biased;
            _=rx.changed()=>Err(STOPPED.into()),
            _=tokio::time::sleep(Duration::from_millis(self.expires.saturating_sub(now())))=>Err(STOPPED.into()),
            e=monitor=>e,
            result=work=>result,
        }
    }
}

impl PhoneCopies {
    pub fn cancel(&self, client: Option<&str>, phone: Option<&str>, writes_only: bool) {
        self.owners.lock().unwrap().retain(|weak| {
            let Some(o) = weak.upgrade() else {
                return false;
            };
            if client.is_none_or(|v| v == o.client)
                && phone.is_none_or(|v| v == o.physical || v == o.device)
                && (!writes_only || !o.source)
            {
                o.stop();
            }
            true
        });
    }
    fn get(&self, client: &str, chat: &str, id: &str) -> Result<Arc<Session>> {
        let s = self
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or("UNKNOWN_COPY_TRANSFER")?;
        if s.owner.client != client || s.owner.chat != chat {
            return Err("COPY_OWNER_MISMATCH".into());
        }
        if now() >= s.owner.expires {
            return Err("COPY_EXPIRED".into());
        }
        Ok(s)
    }
    pub async fn invoke(
        &self,
        app: &Arc<AppState>,
        client: &ClientInfo,
        call: &Invocation,
    ) -> Result<Value> {
        let args = &call.arguments;
        let device = text(args, "device")?;
        let op = call.operation.as_str();
        if op == "copy.prepare" {
            return self
                .prepare(app, &client.id, &call.chat_id, device, args)
                .await;
        }
        let s = self.get(&client.id, &call.chat_id, text(args, "transferId")?)?;
        let o = &s.owner;
        if device != o.device && device != o.physical {
            return Err("COPY_DEVICE_MISMATCH".into());
        }
        if op == "copy.cancel" || op == "copy.status" {
            // Only control-plane progress is available on a cancelled session.
            if op == "copy.cancel" {
                o.stop();
            } else if !o.cancelled() {
                o.device(app).await?;
            }
            return Ok(s.status(index(args).ok()));
        }
        o.check()?;
        let _slot = self.slots.try_acquire().map_err(|_| "PHONE_COPY_BUSY")?;
        let result = o
            .guard(app, async {
                let lock = app.phone_file_lock(&o.physical);
                let _writer = if o.source {
                    None
                } else {
                    Some(lock.lock().await)
                };
                let dev = o.device(app).await?;
                let helper = Helper::ensure(&dev).await?;
                match op {
                    "copy.start" => {
                        if !s.progress.lock().unwrap().started {
                            s.plan.recheck(&helper, o.source).await?;
                            if !o.source {
                                o.device(app).await?;
                                s.plan.create_dirs(&helper).await?;
                            }
                            s.progress.lock().unwrap().started = true;
                        }
                        Ok(s.status(None))
                    }
                    "copy.commit" => s.commit(app, &helper, args).await,
                    "copy.link" => Err("COPY_SYMLINK_DENIED".into()),
                    "copy.finish" => {
                        let v = s.status(None);
                        if v["state"] != "ready" || v["completedFiles"] != v["files"] {
                            return Err(format!("COPY_INCOMPLETE: {v}"));
                        }
                        if o.source {
                            s.plan.recheck(&helper, true).await?;
                        }
                        self.sessions.lock().unwrap().remove(&s.id);
                        Ok(v)
                    }
                    _ => Err("unsupported phone copy operation".into()),
                }
            })
            .await;
        if let Err(e) = &result {
            s.fail(e);
        }
        result
    }
    async fn prepare(
        &self,
        app: &Arc<AppState>,
        client: &str,
        chat: &str,
        device: &str,
        args: &Value,
    ) -> Result<Value> {
        let _slot = self.slots.try_acquire().map_err(|_| "PHONE_COPY_BUSY")?;
        let root = normalize(text(args, "path")?)?;
        let source = args["source"]
            .as_bool()
            .ok_or("copy source flag required")?;
        let (physical, _) = app.phone_file_device(client, device, !source).await?;
        let owner = Arc::new(Owner {
            client: client.into(),
            chat: chat.into(),
            device: device.into(),
            physical,
            source,
            stopped: watch::channel(false).0,
            expires: now() + LIFETIME,
        });
        {
            let mut owners = self.owners.lock().unwrap();
            owners.retain(|o| o.strong_count() > 0);
            owners.push(Arc::downgrade(&owner));
        }
        let input = if source {
            None
        } else {
            if let Some(id) = args["sourceTransfer"].as_str() {
                let src = self.get(client, chat, id)?;
                src.owner.check()?;
                if !src.owner.source
                    || (src.owner.physical == owner.physical
                        && plan::overlap(&src.plan.root, &root, src.plan.manifest.directory))
                {
                    return Err("COPY_PATH_OVERLAP".into());
                }
            }
            Some(
                serde_json::from_value::<Manifest>(args["manifest"].clone())
                    .map_err(|e| e.to_string())?,
            )
        };
        let plan = owner
            .guard(app, async {
                let lock = app.phone_file_lock(&owner.physical);
                let _writer = if source {
                    None
                } else {
                    Some(lock.lock().await)
                };
                let dev = owner.device(app).await?;
                let helper = Helper::ensure(&dev).await?;
                if !source {
                    self.reap(app, &owner, &helper).await?;
                }
                Plan::prepare(
                    &helper,
                    root,
                    input,
                    args["recursive"] == true,
                    args["overwrite"] == true,
                )
                .await
            })
            .await?;
        owner.check()?;
        let id = format!("{PREFIX}{}", id());
        let result = json!({"transferId":id,"manifest":plan.manifest,"maxFileBytes":MAX_FILE_BYTES,"expiresAt":owner.expires});
        let s = Arc::new(Session {
            id: id.clone(),
            owner,
            plan,
            progress: Mutex::default(),
        });
        self.sessions.lock().unwrap().insert(id.clone(), s.clone());
        Self::watch(app, &s);
        Ok(result)
    }
    // Do not retain AppState or an expired manifest. Shutdown and permission
    // revocation may make cleanup impossible: keep the journal until reauthorized.
    fn watch(app: &Arc<AppState>, s: &Arc<Session>) {
        let app = Arc::downgrade(app);
        let mut stopped = s.owner.stopped.subscribe();
        let expires = s.owner.expires;
        let weak = Arc::downgrade(s);
        tokio::spawn(async move {
            let deadline = tokio::time::sleep(Duration::from_millis(expires.saturating_sub(now())));
            tokio::pin!(deadline);
            tokio::select! {
                result=stopped.wait_for(|v|*v)=>if result.is_err(){return;},
                _=&mut deadline=>()
            }
            if let (Some(app), Some(s)) = (app.upgrade(), weak.upgrade()) {
                s.owner.stop();
                if !s.owner.source
                    && app
                        .store
                        .phone_temps(&s.owner.physical)
                        .is_ok_and(|rows| rows.iter().any(|(transfer, _, _)| *transfer == s.id))
                {
                    let lock = app.phone_file_lock(&s.owner.physical);
                    let _guard = lock.lock().await;
                    if let Ok((physical, dev)) = app
                        .phone_file_device(&s.owner.client, &s.owner.physical, true)
                        .await
                    {
                        if physical == s.owner.physical {
                            if let Ok(helper) = Helper::ensure(&dev).await {
                                let _ = app.phone_copies.reap(&app, &s.owner, &helper).await;
                            }
                        }
                    }
                }
            }
            deadline.await;
            if let (Some(app), Some(s)) = (app.upgrade(), weak.upgrade()) {
                app.phone_copies.sessions.lock().unwrap().remove(&s.id);
            }
        });
    }
    async fn reap(&self, app: &AppState, owner: &Owner, helper: &Helper) -> Result<()> {
        let physical = &owner.physical;
        for (transfer, path, version) in app.store.phone_temps(physical)? {
            if self
                .sessions
                .lock()
                .unwrap()
                .get(&transfer)
                .is_some_and(|s| !s.owner.cancelled())
            {
                continue;
            }
            if plan::path(&path, "").is_err() || !owned_temp(&path) {
                continue;
            }
            let (current, dev) = app.phone_file_device(&owner.client, physical, true).await?;
            if current != *physical || !helper.same_transport(&dev) {
                return Err("PHONE_IDENTITY_CHANGED".into());
            }
            if helper
                .run(&["clean", &path, &version], &[], 0)
                .await
                .is_ok()
            {
                app.store.phone_temp(physical, &transfer, &path, None)?;
            }
        }
        Ok(())
    }
}
fn owned_temp(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .and_then(|name| name.strip_prefix(".maxa-copy-"))
        .and_then(|name| name.strip_suffix(".tmp"))
        .is_some_and(|s| s.len() == 36 && uuid::Uuid::parse_str(s).is_ok())
}
impl Session {
    fn status(&self, index: Option<usize>) -> Value {
        let p = self.progress.lock().unwrap();
        let m = &self.plan.manifest;
        let files = m.entries.iter().filter(|e| !e.directory).count();
        let state = if self.owner.cancelled() {
            "cancelled"
        } else if p.busy {
            "transferring"
        } else if !p.started {
            "prepared"
        } else {
            "ready"
        };
        let mut v = json!({"transferId":self.id,"state":state,"files":files,"directories":m.entries.len()-files,"symlinks":0,"completedFiles":p.done.len(),"completedSymlinks":0,"bytes":p.bytes,"error":p.error});
        if let Some(i) = index {
            v["sha256"] = json!(p.done.get(&i));
        }
        v
    }
    fn fail(&self, error: &str) {
        self.progress.lock().unwrap().error = Some(error.into());
        self.owner.stop();
    }
    fn complete(&self, index: usize, sha: String) {
        let mut p = self.progress.lock().unwrap();
        p.staged = None;
        if p.done.insert(index, sha).is_none() {
            p.bytes += self.plan.manifest.entries[index].bytes;
        }
    }
    async fn commit(&self, app: &AppState, helper: &Helper, args: &Value) -> Result<Value> {
        if self.owner.source {
            return Err("COPY_DIRECTION_MISMATCH".into());
        }
        let i = index(args)?;
        let dst = self.plan.file(i)?;
        let sha = text(args, "sha256")?;
        let answer = json!({"sha256":sha,"bytes":self.plan.manifest.entries[i].bytes});
        let staged = {
            let p = self.progress.lock().unwrap();
            if p.busy || !p.started {
                return Err(CONFLICT.into());
            }
            if p.done.get(&i).is_some_and(|h| h == sha) {
                return Ok(answer);
            }
            p.staged
                .clone()
                .filter(|f| f.index == i)
                .ok_or("COPY_NOT_STAGED")?
        };
        if staged.sha256 != sha {
            return Err("COPY_INTEGRITY_FAILURE".into());
        }
        let mut pipe = helper
            .open(&[
                "publish",
                &staged.path,
                &dst,
                &staged.version,
                &self.plan.versions[i],
            ])
            .await?;
        if pipe.next().await?.as_deref() != Some(b"C") {
            return Err("OUTCOME_UNKNOWN: phone publish; do not replay".into());
        }
        // The helper acknowledges the rename before checking the published
        // object: preserve actual committed counts even if that check fails.
        self.complete(i, staged.sha256);
        app.store
            .phone_temp(&self.owner.physical, &self.id, &staged.path, None)?;
        if pipe.next().await?.is_some() {
            return Err("COPY_INTEGRITY_FAILURE".into());
        }
        Ok(answer)
    }
}
