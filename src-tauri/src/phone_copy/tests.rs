use super::*;
use crate::{store::Store, transfer::Entry};

fn session(copies: &PhoneCopies, source: bool) -> Arc<Session> {
    let owner = Arc::new(Owner {
        client: "alice".into(),
        chat: "chat".into(),
        device: "alias".into(),
        physical: "android:first".into(),
        source,
        stopped: watch::channel(false).0,
        expires: now() + LIFETIME,
    });
    let s = Arc::new(Session {
        id: format!("{PREFIX}{}", id()),
        owner,
        plan: Plan {
            root: "/storage/emulated/0/Download/name".into(),
            manifest: Manifest {
                directory: false,
                entries: vec![Entry {
                    path: "".into(),
                    bytes: 5,
                    directory: false,
                    version: "f:5:1:2:3:4".into(),
                    link_target: None,
                }],
                bytes: 5,
                link_windows: None,
            },
            versions: vec!["absent".into()],
        },
        progress: Mutex::default(),
    });
    copies.owners.lock().unwrap().push(Arc::downgrade(&s.owner));
    copies
        .sessions
        .lock()
        .unwrap()
        .insert(s.id.clone(), s.clone());
    s
}
#[test]
fn owner_and_selective_revocation() {
    let copies = PhoneCopies::default();
    let reader = session(&copies, true);
    let writer = session(&copies, false);
    assert!(is_phone(&reader.id));
    assert!(!is_phone(&id()));
    assert!(copies.get("alice", "chat", &reader.id).is_ok());
    assert!(copies.get("bob", "chat", &reader.id).is_err());
    assert!(copies.get("alice", "other", &reader.id).is_err());
    copies.cancel(Some("bob"), None, false);
    copies.cancel(None, Some("android:second"), false);
    assert!(writer.owner.check().is_ok());
    copies.cancel(None, Some("android:first"), true);
    assert!(writer.owner.check().is_err());
    assert!(reader.owner.check().is_ok());
    reader.complete(0, "sha".into());
    copies.cancel(Some("alice"), None, false);
    assert!(reader.owner.check().is_err());
    let status = reader.status(Some(0));
    assert_eq!(status["state"], "cancelled");
    assert_eq!(status["bytes"], 5);
    assert_eq!(status["sha256"], "sha");
    assert_eq!(writer.status(None)["completedFiles"], 0);
}
#[test]
fn journal_is_scoped_to_physical_phone_and_exact_transfer() {
    let directory = std::env::temp_dir().join(id());
    std::fs::create_dir(&directory).unwrap();
    let db = Store::open(&directory.join("journal.sqlite")).unwrap();
    let path = format!("/storage/emulated/0/Download/.maxa-copy-{}.tmp", id());
    assert!(owned_temp(&path));
    assert!(!owned_temp(
        "/storage/emulated/0/Download/.maxa-copy-other.tmp"
    ));
    db.phone_temp("android:first", "a", &path, Some("partial"))
        .unwrap();
    assert!(db.phone_temps("android:second").unwrap().is_empty());
    assert!(db.phone_temp("android:first", "b", &path, None).is_err());
    assert!(db
        .phone_temp("android:first", "b", &path, Some("partial"))
        .is_err());
    db.phone_temp("android:first", "a", &path, Some("f:5:1:2:3:4"))
        .unwrap();
    assert_eq!(db.phone_temps("android:first").unwrap()[0].2, "f:5:1:2:3:4");
    db.phone_temp("android:first", "a", &path, None).unwrap();
    assert!(db.phone_temps("android:first").unwrap().is_empty());
    drop(db);
    std::fs::remove_dir_all(directory).unwrap();
}
