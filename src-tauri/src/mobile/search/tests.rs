use super::*;
use tokio::io::{duplex, AsyncWriteExt};

#[test]
fn pack_and_runtime_agree() {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../../components.json")).unwrap();
    let rg = &manifest["runtimeSources"]["phone-rg"];
    assert_eq!(rg["artifact"], RG);
    assert_eq!(rg["sha256"], SHA256);
    assert!(LAUNCH.contains(&format!("'ripgrep {}'", rg["version"].as_str().unwrap())));
}

#[test]
fn builtin_modes_keep_patterns_and_root_in_separate_quoted_arguments() {
    let q = json!({"argv":["--color=never", "--no-config", "--engine=default", "--color=never",
        "--smart-case", "--fixed-strings", "--regexp=a'; echo BAD; '", "--regexp=--pre=x",
        "--json", "--glob=!**/.*"]});
    let opts = options(&q).unwrap();
    let path = normalize("/sdcard/a'bc").unwrap();
    let cmd = service(123, Some((&path, &opts))).unwrap();
    assert!(cmd.ends_with(r#"'--' '/storage/emulated/0/a'\''bc'"#));
    assert!(cmd.contains(r#"'--regexp=a'\''; echo BAD; '\'''"#));
    assert!(cmd.contains("'--no-follow'"));
    assert!(
        options(&json!({"argv":["--files", "--sort=path", "--hidden", "--no-ignore"]})).is_ok()
    );
    assert!(options(&json!({"argv":["--files-with-matches", "--regexp=a"]})).is_ok());
    assert!(service(123, Some((&path, &[&"'".repeat(18000)]))).is_err());
}

#[test]
fn rejects_paths_unsafe_flags_and_ambiguous_modes() {
    for value in [
        "/sdcard/../a",
        "/storage/emulated/0/Android/data",
        "/sdcard/android/OBB/x",
        "/data",
    ] {
        assert!(normalize(value).is_err());
    }
    for arg in [
        "--",
        "-",
        "..",
        "/etc",
        "--follow",
        "--pre=x",
        "--pre-glob=*",
        "--file=x",
        "--ignore-file=x",
        "--glob=*",
        "--iglob=**",
        "--engine=pcre2",
        "--regexp=\0x",
        "--json",
        "--files",
    ] {
        assert!(
            options(&json!({"argv":["--regexp=a", "--json", arg]})).is_err(),
            "{arg}"
        );
    }
    for argv in [
        json!([]),
        json!(["--files", 4]),
        json!(["--json"]),
        json!(["--regexp=x"]),
        json!(["--files", "--regexp=x"]),
    ] {
        assert!(options(&json!({"argv":argv})).is_err());
    }
}

async fn respond(bytes: &[u8]) -> Result<(u8, String)> {
    let (mut server, client) = duplex(256);
    server.write_all(bytes).await.unwrap();
    drop(server);
    wire::exchange(client, Some(b"rg")).await
}

#[tokio::test]
async fn separates_stderr_preserves_whitespace_and_requires_exit() {
    assert_eq!(
        respond(b"\x01\x04\0\0\0Rx \n\x03\x01\0\0\0\0")
            .await
            .unwrap(),
        (0, "x \n".into())
    );
    assert_eq!(
        respond(b"\x01\x01\0\0\0R\x03\x01\0\0\0\x01").await.unwrap(),
        (1, String::new())
    );
    let err = respond(b"\x01\x01\0\0\0R\x02\x06\0\0\0denied\x03\x01\0\0\0\x01")
        .await
        .unwrap_err();
    assert!(err.contains("denied"));
    assert!(respond(b"\x01\x01\0\0\0R").await.is_err());
    assert!(respond(b"\x01\xff\xff\xff\xff").await.is_err());
    assert!(respond(b"\x03\x01\0\0\0\0").await.is_err());
    assert!(respond(b"\x01\x01\0\0\0R\x03\x01\0\0\0\x02").await.is_err());
}

#[tokio::test]
async fn upload_only_once_on_demand_never_on_probe() {
    let (mut server, client) = duplex(256);
    server
        .write_all(b"\x01\x01\0\0\0P\x01\x01\0\0\0R\x03\x01\0\0\0\0")
        .await
        .unwrap();
    wire::exchange(client, Some(b"test")).await.unwrap();
    let mut bytes = vec![];
    server.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"\0\x04\0\0\0test");
    let (mut server, client) = duplex(256);
    server.write_all(b"\x01\x01\0\0\0P").await.unwrap();
    assert!(wire::exchange(client, None).await.is_err());
}
