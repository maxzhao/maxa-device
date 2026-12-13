//! Primary shared storage on an already selected, authorized phone. The caller
//! owns serialization and cancellation; no background task owns an ADB stream.
use super::transport;
use crate::model::{digest, id, Result};
use adbutils::AdbDevice;
use serde_json::{json, Value};

mod shell;
use shell::Shell;

const ROOT: &str = "/storage/emulated/0";
const EDIT_LIMIT: usize = 16 * 1024 * 1024;
const PROTECTED: &[&str] = &[
    "Android",
    "DCIM",
    "Download",
    "Documents",
    "Pictures",
    "Movies",
    "Music",
];

// Never interpret a phone path as a Windows Path (in particular, a backslash
// is not a separator). The on-device walk checks each actual component too.
pub fn normalize(path: &str) -> Result<String> {
    for root in [ROOT, "/sdcard"] {
        if path == root {
            return Ok(ROOT.into());
        }
        let Some(rest) = path.strip_prefix(root).and_then(|p| p.strip_prefix('/')) else {
            continue;
        };
        if ROOT.len() + 1 + rest.len() >= 4096
            || rest.chars().any(char::is_control)
            || rest
                .split('/')
                .any(|s| matches!(s, "" | "." | "..") || s.len() > 255)
        {
            break;
        }
        let mut parts = rest.split('/');
        if parts.next().unwrap().eq_ignore_ascii_case("Android")
            && parts
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case("data") || s.eq_ignore_ascii_case("obb"))
        {
            return Err(
                "ANDROID_STORAGE_RESTRICTED: Android/data and Android/obb are inaccessible".into(),
            );
        }
        return Ok(format!("{ROOT}/{rest}"));
    }
    Err("Expected an absolute normalized /sdcard or /storage/emulated/0 path without control characters".into())
}

fn movable(path: &str) -> Result<String> {
    let path = normalize(path)?;
    let rest = path[ROOT.len()..].trim_start_matches('/');
    if rest.is_empty() || PROTECTED.iter().any(|name| rest.eq_ignore_ascii_case(name)) {
        return Err(
            "ANDROID_STORAGE_PROTECTED: cannot move or delete a protected directory".into(),
        );
    }
    Ok(path)
}

fn text<'a>(args: &'a Value, name: &str) -> Result<&'a str> {
    args.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string {name}"))
}

fn command(root: &str, op: &str, path: &str, extra: &[&str]) -> String {
    const SCRIPT: &str = include_str!("fs/storage.sh");
    let mut argv = vec!["sh", "-c", SCRIPT, "maxa-files", root, op, path];
    argv.extend_from_slice(extra);
    transport::cmd(&argv)
}

async fn query(dev: &AdbDevice, op: &str, path: &str, extra: &[&str]) -> Result<Vec<u8>> {
    let mut shell = Shell::open(dev, command(ROOT, op, path, extra)).await?;
    shell.collect(32).await
}

fn stat(path: &str, kind: &[u8]) -> Result<Value> {
    let (directory, target) = match kind {
        b"file" => path.rsplit_once('/').ok_or("missing parent")?,
        b"dir" => (path, "."),
        _ => return Err("invalid Android stat response".into()),
    };
    Ok(json!({"path":path,"directory":directory,"file":kind == b"file","target":target}))
}

async fn read(dev: &AdbDevice, path: &str, args: &Value) -> Result<Value> {
    let op = match args.get("allowAbsent") {
        None | Some(Value::Bool(false)) => "read",
        Some(Value::Bool(true)) => "allow-absent",
        _ => return Err("allowAbsent must be boolean".into()),
    };
    let mut shell = Shell::open(dev, command(ROOT, op, path, &[&EDIT_LIMIT.to_string()])).await?;
    let header = shell.line().await?;
    let (content, version) = if header == "absent" && op == "allow-absent" {
        shell.collect(0).await?;
        (String::new(), "absent".into())
    } else {
        let len = header
            .parse::<usize>()
            .map_err(|_| "invalid Android file size")?;
        if len > EDIT_LIMIT {
            return Err("edit source exceeds 16 MiB".into());
        }
        let bytes = shell.collect(len).await?;
        if bytes.len() != len {
            return Err("short Android file read".into());
        }
        if bytes.contains(&0) {
            return Err("NUL-containing text is unsupported".into());
        }
        let version = digest(&bytes);
        (
            String::from_utf8(bytes).map_err(|_| "file is not UTF-8")?,
            version,
        )
    };
    Ok(json!({"content":content,"version":version,"path":path,"temporary":false}))
}

async fn write(dev: &AdbDevice, path: &str, args: &Value) -> Result<Value> {
    let content = text(args, "content")?.as_bytes();
    if content.contains(&0) {
        return Err("NUL-containing text is unsupported".into());
    }
    let expected = match args.get("version") {
        None => "",
        Some(Value::String(s))
            if s == "absent" || (s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())) =>
        {
            s
        }
        _ => return Err("invalid file version".into()),
    };
    let tmp = format!(".maxa-{}.tmp", id());
    let stage = format!("{}/{tmp}", path.rsplit_once('/').ok_or("missing parent")?.0);
    if stage.len() >= 4096 || path == ROOT {
        return Err("invalid Android file destination".into());
    }
    let version = digest(content);
    let cmd = command(
        ROOT,
        "write",
        path,
        &[expected, &tmp, &content.len().to_string(), &version],
    );
    let mut shell = Shell::open(dev, cmd).await?;
    // The remote shell owns the temporary FD and keeps its cleanup trap active
    // until the commit finishes. Dropping this future closes that same session;
    // never reconnect to a serial/port to try to clean up an unknown phone.
    if shell.line().await? != "upload" {
        return Err("invalid Android upload handshake".into());
    }
    shell.send(content).await?;
    match shell.line().await?.as_str() {
        "create" => {
            let result = crate::phone_copy::rename_noreplace(dev, &stage, path).await;
            let ack: &[u8] = if result.is_ok() {
                b"committed\n"
            } else {
                b"abort\n"
            };
            let cleanup = shell.finish(ack).await;
            if let Err(e) = result {
                return Err(match cleanup {
                    Ok(()) => e,
                    Err(why) => format!("{e}; Android temporary cleanup unconfirmed: {why}"),
                });
            }
            cleanup?;
        }
        "replace" => shell.finish(b"replace\n").await?,
        _ => return Err("invalid Android commit handshake".into()),
    }
    Ok(json!({"path":path,"version":version}))
}

async fn mov(dev: &AdbDevice, args: &Value) -> Result<Value> {
    let src = movable(text(args, "path")?)?;
    let dst = movable(text(args, "new_path")?)?;
    if dst.eq_ignore_ascii_case(&src)
        || dst
            .to_ascii_lowercase()
            .starts_with(&(src.to_ascii_lowercase() + "/"))
    {
        return Err("destination overlaps source".into());
    }
    query(dev, "destination", &dst, &[]).await?;
    query(dev, "source", &src, &[]).await?;
    // The preflight is not a no-clobber primitive. Only the phone-side
    // no-replace operation may publish the source (including directories).
    crate::phone_copy::rename_noreplace(dev, &src, &dst).await?;
    Ok(json!({"path":src,"newPath":dst}))
}

async fn delete(dev: &AdbDevice, args: &Value) -> Result<Value> {
    let paths = args["paths"]
        .as_array()
        .filter(|ps| !ps.is_empty())
        .ok_or("nonempty paths array required")?;
    let paths = paths
        .iter()
        .map(|p| movable(p.as_str().ok_or("path must be string")?))
        .collect::<Result<Vec<_>>>()?;
    let mut checked = Vec::with_capacity(paths.len());
    for path in paths {
        let kind = match query(dev, "preflight", &path, &[]).await?.as_slice() {
            b"file" => Some("file"),
            b"dir" => Some("dir"),
            b"absent\n" => None,
            _ => return Err("invalid Android delete preflight".into()),
        };
        checked.push((path, kind));
    }
    let mut items = Vec::with_capacity(checked.len());
    let mut stopped = false;
    for (path, kind) in checked {
        let error = match kind {
            None => Some("path does not exist".into()),
            Some(_) if stopped => Some("not attempted after Android transport failure".into()),
            Some(kind) => query(dev, "delete", &path, &[kind]).await.err(),
        };
        stopped |= error
            .as_deref()
            .is_some_and(|e| e.starts_with("OUTCOME_UNKNOWN"));
        items.push(json!({"path":path,"error":error}));
    }
    Ok(json!({"items":items}))
}

pub async fn invoke(dev: &AdbDevice, op: &str, args: &Value) -> Result<Value> {
    match op {
        "file.delete" => return delete(dev, args).await,
        "file.move" => return mov(dev, args).await,
        _ => (),
    }
    let path = normalize(text(args, "path")?)?;
    match op {
        "file.stat" => stat(&path, &query(dev, "stat", &path, &[]).await?),
        "file.read" => read(dev, &path, args).await,
        "file.read_page" => {
            Shell::open(dev, command(ROOT, "page", &path, &[]))
                .await?
                .page(args)
                .await
        }
        "file.write" => write(dev, &path, args).await,
        _ => Err("unsupported Android file operation".into()),
    }
}

#[cfg(test)]
mod tests;
