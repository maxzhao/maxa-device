//! Phone storage has its own authorization and cancellation lifetime. No UI lease.
use super::*;
use std::sync::{Mutex as StdMutex, Weak};
use tokio::sync::watch;

struct Operation {
    client: String,
    phone: String,
    write: bool,
    stopped: watch::Sender<bool>,
}

#[derive(Default)]
pub(super) struct Registry {
    locks: StdMutex<HashMap<String, Weak<Mutex<()>>>>,
    active: StdMutex<Vec<Weak<Operation>>>,
}

fn resolve(phones: &[PhoneInfo], key: &str) -> Result<(String, String)> {
    if key.trim().is_empty() {
        return Err("INVALID_TARGET_DEVICE".into());
    }
    let mut matches = phones.iter().filter(|p| {
        p.id == key
            || p.alias
                .as_deref()
                .is_some_and(|alias| alias.eq_ignore_ascii_case(key))
            || p.active_transport.as_deref() == Some(key)
    });
    let p = matches.next().ok_or("PHONE_UNAVAILABLE")?;
    if matches.next().is_some() {
        return Err("PHONE_AMBIGUOUS".into());
    }
    if p.removed || p.state != "device" || !p.id.starts_with("android:") {
        return Err("PHONE_UNAVAILABLE".into());
    }
    Ok((
        p.id.clone(),
        p.active_transport.clone().ok_or("PHONE_UNAVAILABLE")?,
    ))
}

impl AppState {
    pub fn phone_file_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.phone_files.locks.lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    pub(super) fn cancel_phone_files(
        &self,
        client: Option<&str>,
        phone: Option<&str>,
        writes_only: bool,
    ) {
        self.phone_copies.cancel(client, phone, writes_only);
        self.phone_files.active.lock().unwrap().retain(|entry| {
            let Some(op) = entry.upgrade() else {
                return false;
            };
            if client.is_none_or(|v| v == op.client)
                && phone.is_none_or(|v| v == op.phone)
                && (!writes_only || op.write)
            {
                op.stopped.send_replace(true);
            }
            true
        });
    }

    // Only the local desktop command can change this permission. Do not publish an RPC setter.
    pub async fn set_phone_storage_write(&self, enabled: bool) -> Result<()> {
        let _change = self.settings_change.lock().await;
        let mut current = self.preferences.lock().await;
        let mut next = current.clone();
        next.phone_storage_write = enabled;
        let saved = self.store.save_preferences(&next);
        if !enabled || saved.is_ok() {
            *current = next;
        }
        if !enabled {
            self.cancel_phone_files(None, None, true);
        }
        saved
    }

    pub async fn phone_file_device(
        &self,
        client: &str,
        device: &str,
        write: bool,
    ) -> Result<(String, adbutils::AdbDevice)> {
        if !cfg!(windows) {
            return Err("INVALID_TARGET_DEVICE: use System without device on Termux".into());
        }
        self.store.active(client)?;
        let (id, transport) = resolve(&self.phone_status().await, device)?;
        self.modules.phone_preflight(&id, &transport).await?;
        self.modules.ready("mobile").await?;
        if write && !self.preferences.lock().await.phone_storage_write {
            return Err("PHONE_WRITE_DISABLED".into());
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err("HOST_SHUTTING_DOWN".into());
        }
        self.store.active(client)?;
        if resolve(&self.phone_status().await, &id)?.1 != transport {
            return Err("PHONE_IDENTITY_CHANGED".into());
        }
        Ok((id, self.modules.adb_client().device(&transport)))
    }

    pub(super) async fn phone_file_status(&self) -> Vec<Value> {
        let mut result = Vec::new();
        let enabled = cfg!(windows) && self.modules.ready("mobile").await.is_ok();
        let writable = self.preferences.lock().await.phone_storage_write;
        for phone in self.phone_status().await {
            let mut value = json!(phone);
            if enabled
                && !phone.removed
                && phone.state == "device"
                && phone.id.starts_with("android:")
            {
                if let Some(transport) = phone.active_transport.as_deref() {
                    let dev = self.modules.adb_client().device(transport);
                    let root = self.modules.module_root("mobile");
                    let search = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        crate::mobile::search::available(&dev, &root),
                    )
                    .await
                    .unwrap_or(false);
                    value["filesystem"] = json!({"version":1,"roots":["/storage/emulated/0"],"read":true,"write":writable,"search":search,"copyVersion":1,"copyInternalSymlinks":false});
                }
            }
            result.push(value);
        }
        result
    }

    pub(super) async fn phone_file_call(
        self: &Arc<Self>,
        client: &ClientInfo,
        call: &Invocation,
    ) -> Result<Value> {
        let args = &call.arguments;
        let key = args["device"].as_str().ok_or("INVALID_TARGET_DEVICE")?;
        if !cfg!(windows) {
            return Err("INVALID_TARGET_DEVICE".into());
        }
        let op = call.operation.as_str();
        if op.starts_with("copy.") {
            return self.phone_copies.invoke(self, client, call).await;
        }
        let write = match op {
            "file.read_page" | "file.read" | "file.stat" | "search" => false,
            "file.move" | "file.delete" | "file.write" => true,
            _ => return Err("INVALID_TARGET_DEVICE".into()),
        };
        let (phone, _) = resolve(&self.phone_status().await, key)?;
        let (tx, mut rx) = watch::channel(false);
        let operation = Arc::new(Operation {
            client: client.id.clone(),
            phone: phone.clone(),
            write,
            stopped: tx,
        });
        {
            let mut pending = self.phone_files.active.lock().unwrap();
            pending.retain(|entry| entry.strong_count() > 0);
            pending.push(Arc::downgrade(&operation));
        }
        let lock = self.phone_file_lock(&phone);
        tokio::select! {
            biased;
            _=rx.changed()=>Err("CONTROL_STOPPED: mobile file operation cancelled; check partial effects before retrying".into()),
            r=async {
                let _guard=lock.lock().await;
                let (_,dev)=self.phone_file_device(&client.id,&phone,write).await?;
                if op=="search" {return crate::mobile::search::search(&dev,&self.modules.module_root("mobile"),args).await;}
                crate::mobile::fs::invoke(&dev,op,args).await
            }=>r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_selection_survives_transport_change_not_reassignment() {
        let mut p = PhoneInfo {
            id: "android:one".into(),
            name: "phone".into(),
            alias: Some("test-phone".into()),
            transports: vec![],
            active_transport: Some("wifi:1234".into()),
            removed: false,
            state: "device".into(),
            reason: None,
        };
        for key in ["test-phone", "Test-PHONE", "android:one", "wifi:1234"] {
            assert_eq!(resolve(std::slice::from_ref(&p), key).unwrap().0, p.id);
        }
        for key in ["ANDROID:one", "WIFI:1234"] {
            assert!(resolve(std::slice::from_ref(&p), key).is_err());
        }
        p.active_transport = Some("wifi:4567".into());
        assert!(resolve(std::slice::from_ref(&p), "wifi:1234").is_err());
        assert_eq!(
            resolve(std::slice::from_ref(&p), "test-phone").unwrap().1,
            "wifi:4567"
        );
        let mut other = p.clone();
        other.id = "android:two".into();
        other.alias = Some("TEST-phone".into());
        assert_eq!(
            resolve(&[p.clone(), other], "test-phone").unwrap_err(),
            "PHONE_AMBIGUOUS"
        );
        p.removed = true;
        assert!(resolve(&[p], "test-phone").is_err());
    }
}
