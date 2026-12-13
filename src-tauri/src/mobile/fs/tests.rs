use super::*;
use tokio::io::{duplex, AsyncWriteExt};

#[test]
fn canonical_paths_and_stat_are_platform_independent() {
    let file = normalize("/sdcard/Download/a '文$.txt").unwrap();
    assert_eq!(
        stat(&file, b"file").unwrap(),
        json!({
            "path":"/storage/emulated/0/Download/a '文$.txt",
            "directory":"/storage/emulated/0/Download", "target":"a '文$.txt", "file":true
        })
    );
    assert_eq!(
        stat(ROOT, b"dir").unwrap(),
        json!({"path":ROOT, "directory":ROOT, "file":false,"target":"."})
    );
    assert_eq!(normalize("/sdcard").unwrap(), ROOT);
    for bad in [
        "x",
        "/sdcard2",
        "/sdcard/",
        "/sdcard//x",
        "/sdcard/x/..",
        "/sdcard/./x",
        "/sdcard/x/",
        "/sdcard/a\u{80}b",
        "/sdcard/y\n",
        "/storage/emulated/01/x",
        "/data/local/tmp",
    ] {
        assert!(normalize(bad).is_err(), "{bad}");
    }
    for bad in [
        "/sdcard/ANDROID/Data",
        "/storage/emulated/0/Android/obb/game",
    ] {
        assert!(normalize(bad).unwrap_err().contains("RESTRICTED"));
    }
    assert!(movable(ROOT).is_err());
    for name in PROTECTED {
        assert!(movable(&format!("/sdcard/{}", name.to_lowercase())).is_err());
        assert!(movable(&format!("{ROOT}/{name}/ok")).is_ok());
    }
}

fn framed(frames: &[(u8, &[u8])]) -> Shell<tokio::io::DuplexStream> {
    let (mut tx, rx) = duplex(64);
    let mut data = Vec::new();
    for &(id, bytes) in frames {
        data.push(id);
        data.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        data.extend_from_slice(bytes);
    }
    tokio::spawn(async move {
        let _ = tx.write_all(&data).await;
    });
    Shell::new(rx)
}

#[tokio::test]
async fn page_uses_raw_frames_version_and_negative_lines() {
    let input = "old\n中文\n \n".as_bytes();
    let page = framed(&[
        (1, b"1"),
        (2, b"diagnostic"),
        (1, b"3\nold\n\xe4"),
        (1, &input[5..]),
        (3, &[0]),
    ])
    .page(&json!({"start_line":-2}))
    .await
    .unwrap();
    assert_eq!(page["content"], "中文\n \n");
    assert_eq!(page["version"], digest(input));
    assert_eq!(page["temporary"], false);
}

#[tokio::test]
async fn transport_denies_incomplete_or_failed_output() {
    for input in [
        b"100000000000\nx".as_slice(),
        b"1\nxx",
        b"1\n\xff",
        b"1\n\0",
    ] {
        assert!(framed(&[(1, input), (3, &[0])])
            .page(&json!({}))
            .await
            .is_err());
    }
    let err = framed(&[(1, b"1\nx"), (2, b"denied"), (3, &[1])])
        .page(&json!({}))
        .await
        .unwrap_err();
    assert_eq!(err, "denied");
    assert!(framed(&[(1, b"1\nx")])
        .page(&json!({}))
        .await
        .unwrap_err()
        .starts_with("OUTCOME_UNKNOWN"));
    assert!(framed(&[(1, b"abc"), (3, &[0])]).collect(2).await.is_err());
}

#[cfg(target_os = "linux")]
mod scripts {
    use super::*;
    use std::{
        fs,
        io::{BufRead, BufReader, Write},
        os::unix::fs::symlink,
        path::PathBuf,
        process::{Command, Output, Stdio},
    };

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().canonicalize().unwrap().join(id());
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
        fn cmd(&self, op: &str, name: &str, extra: &[&str]) -> Command {
            let mut c = Command::new("sh");
            c.args([
                "-c",
                &command(
                    self.0.to_str().unwrap(),
                    op,
                    self.0.join(name).to_str().unwrap(),
                    extra,
                ),
            ]);
            c
        }
        fn run(&self, op: &str, name: &str, extra: &[&str]) -> Output {
            self.cmd(op, name, extra).output().unwrap()
        }
        // Use a local pipe, not ADB. No decision is sent before the stage is
        // verified, so these tests can race a real outside writer at commit.
        fn upload(
            &self,
            version: &str,
            input: &[u8],
            action: impl FnOnce(&str) -> &'static str,
        ) -> Output {
            let mut child = self
                .cmd(
                    "write",
                    "sub/file",
                    &[version, ".stage", &input.len().to_string(), &digest(input)],
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let mut stdin = child.stdin.take().unwrap();
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            if line == "upload\n" {
                stdin.write_all(input).unwrap();
                line.clear();
                stdout.read_line(&mut line).unwrap();
                if !line.is_empty() {
                    stdin.write_all(action(line.trim()).as_bytes()).unwrap();
                }
            }
            drop(stdin);
            let out = child.wait_with_output().unwrap();
            assert!(!self.0.join("sub/.stage").exists());
            out
        }
    }
    fn ok(out: Output) -> Vec<u8> {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    #[test]
    fn literal_paths_bounded_read_and_no_links() {
        let f = Fixture::new();
        let name = "a'b $(false); *";
        let target = f.0.join(name);
        fs::write(&target, b" \r\na\n").unwrap();
        assert_eq!(ok(f.run("read", name, &["5"])), b"5\n \r\na\n");
        assert_eq!(
            ok(f.run("allow-absent", "missing/file", &["5"])),
            b"absent\n"
        );
        assert!(!f.run("read", name, &["4"]).status.success());
        fs::File::create(f.0.join("large"))
            .unwrap()
            .set_len(1u64 << 34)
            .unwrap();
        assert!(!f
            .run("read", "large", &[&EDIT_LIMIT.to_string()])
            .status
            .success());
        symlink(&target, f.0.join("link")).unwrap();
        symlink(&f.0, f.0.join("ancestor")).unwrap();
        symlink("missing", f.0.join("broken")).unwrap();
        for path in ["link", "ancestor/link", "broken"] {
            assert!(!f.run("allow-absent", path, &["8"]).status.success());
            assert!(!f.run("preflight", path, &[]).status.success());
        }
    }

    #[test]
    fn validate_before_delete_and_recheck_tree() {
        let f = Fixture::new();
        fs::create_dir(f.0.join("dir")).unwrap();
        fs::write(f.0.join("dir/file"), "keep").unwrap();
        assert_eq!(ok(f.run("preflight", "dir", &[])), b"dir");
        symlink("file", f.0.join("dir/link")).unwrap();
        for op in ["source", "destination", "delete"] {
            assert!(!f.run(op, "dir", &["dir"]).status.success());
        }
        assert!(f.0.join("dir/file").exists());
        fs::remove_file(f.0.join("dir/link")).unwrap();
        ok(f.run("delete", "dir", &["dir"]));
        assert!(!f.0.join("dir").exists());
    }

    #[test]
    fn verified_staging_abort_conflict_and_replacement() {
        let f = Fixture::new();
        let target = f.0.join("sub/file");
        let stage = f.0.join("sub/.stage");
        ok(f.upload("absent", b"hello", |event| {
            assert_eq!(event, "create");
            assert_eq!(fs::read(&stage).unwrap(), b"hello");
            fs::write(&target, "race").unwrap();
            "abort\n"
        }));
        assert_eq!(fs::read(&target).unwrap(), b"race");
        let out = f.upload("absent", b"ignored", |_| unreachable!());
        assert!(String::from_utf8_lossy(&out.stderr).starts_with("VERSION_CONFLICT"));
        let out = f.upload(&digest(b"race"), b"edit", |event| {
            assert_eq!(event, "replace");
            fs::write(&target, "external").unwrap();
            "replace\n"
        });
        assert!(String::from_utf8_lossy(&out.stderr).starts_with("VERSION_CONFLICT"));
        assert!(!f.upload("", b"edit", |_| "").status.success());
        assert!(!f
            .upload("", b"edit", |_| {
                fs::write(&stage, "fake").unwrap();
                "replace\n"
            })
            .status
            .success());
        assert_eq!(fs::read(&target).unwrap(), b"external");
        ok(f.upload(&digest(b"external"), b"new\r\ntext", |_| "replace\n"));
        assert_eq!(fs::read(&target).unwrap(), b"new\r\ntext");
        ok(f.upload("", b"", |_| "replace\n"));
        assert_eq!(fs::read(&target).unwrap(), b"");
    }
}
