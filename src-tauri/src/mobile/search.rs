//! Phone glob/search on the already authorized ADB transport. No System or UI worker.
use super::{fs::normalize, transport};
use crate::model::{digest, Result};
use adbutils::AdbDevice;
use serde_json::{json, Value};
use std::{path::Path, time::Duration};
use tokio::{io::AsyncReadExt, time::timeout};

mod wire;

const RG: &str = "phone-rg-15.1.0-maxa.2-aarch64-linux-android";
const SHA256: &str = "bee8ad01e36e17c6a2119672ad9513d21d1082142f1f4447001e1797ff39e4c7";
const LAUNCH: &str = include_str!("search/launch.sh");
const PACK_LIMIT: u64 = 8 * 1024 * 1024;

// Same query-only vocabulary as state::search. Require an explicit output mode
// and attached patterns: a missing pattern must never consume the locked path.
fn options(args: &Value) -> Result<Vec<&str>> {
    let input = args["argv"].as_array().ok_or("rg argv required")?;
    let mut result = vec![
        "--no-config",
        "--engine=default",
        "--color=never",
        "--no-follow",
        "--no-ignore-parent",
        "--no-ignore-global",
        "--no-ignore-exclude",
        "--threads=1",
        "--no-mmap",
    ];
    let mut mode = None;
    let mut has_pattern = false;
    let mut size = 0;
    for arg in input {
        let arg = arg.as_str().ok_or("rg arguments must be strings")?;
        size += arg.len() + 3;
        if size > u16::MAX as usize || arg.contains('\0') {
            return Err("invalid or oversized phone rg arguments".into());
        }
        match arg {
            "--no-config" | "--engine=default" | "--color=never" => continue,
            "--files" | "--json" | "--files-with-matches" => {
                if mode.replace(arg).is_some() {
                    return Err("expected one rg output mode".into());
                }
            }
            "--sort=path" | "--hidden" | "--no-ignore" | "--ignore-case" | "--case-sensitive"
            | "--smart-case" | "--fixed-strings" => {}
            _ if arg.strip_prefix("--regexp=").is_some_and(|v| !v.is_empty()) => has_pattern = true,
            _ if arg.strip_prefix("--glob=!").is_some_and(|v| !v.is_empty()) => {}
            _ => return Err("unsupported phone rg option".into()),
        }
        result.push(arg);
    }
    if mode.is_none() || (mode == Some("--files")) == has_pattern {
        return Err("expected --files or a search output mode with --regexp=".into());
    }
    Ok(result)
}

async fn component(root: &Path) -> Result<Vec<u8>> {
    let path = root.join("helper").join(RG);
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("phone rg pack missing: {e}"))?;
    let mut bytes = Vec::new();
    file.take(PACK_LIMIT + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > PACK_LIMIT || digest(&bytes) != SHA256 {
        return Err("phone rg pack SHA256 mismatch".into());
    }
    Ok(bytes)
}

fn service(size: usize, query: Option<(&str, &[&str])>) -> Result<String> {
    let remote = format!("/data/local/tmp/maxa-{RG}");
    let size = size.to_string();
    let script = LAUNCH.replace("\r\n", "\n");
    let mut cmd = vec![
        "/system/bin/sh",
        "-c",
        &script,
        "maxa-phone-rg",
        &remote,
        SHA256,
        &size,
    ];
    if let Some((root, opts)) = query {
        cmd.push("run");
        cmd.extend_from_slice(opts);
        // The linked Android guard consumes precisely this final operand and
        // passes '.' or the pinned file's basename to the upstream rg main.
        cmd.extend(["--", root]);
    } else {
        cmd.push("probe");
    }
    let service = format!("shell,v2,raw:{}", transport::cmd(&cmd));
    if service.len() > u16::MAX as usize {
        return Err("oversized phone rg command".into());
    }
    Ok(service)
}

async fn invoke(
    dev: &AdbDevice,
    root: &Path,
    query: Option<(&str, &[&str])>,
) -> Result<(u8, String)> {
    let bytes = component(root).await?;
    let service = service(bytes.len(), query)?;
    let connect = async {
        let mut conn = dev
            .open_transport(None, Some(Duration::from_secs(15)))
            .await?;
        conn.send_command(&service).await?;
        conn.check_okay().await?;
        conn.into_stream()
    };
    let stream = connect.await.map_err(wire::lost)?;
    // Dropping this future closes the only shell. No retry, detached upload,
    // reconnect-by-serial or cleanup on a potentially different phone.
    wire::exchange(stream, query.map(|_| bytes.as_slice())).await
}

/// Probe only; do not push an executable while enumerating phone status.
pub async fn available(dev: &AdbDevice, root: &Path) -> bool {
    matches!(timeout(Duration::from_secs(2), invoke(dev, root, None)).await,
        Ok(Ok((0, output))) if output.is_empty())
}

pub async fn search(dev: &AdbDevice, root: &Path, args: &Value) -> Result<Value> {
    let path = normalize(args["root"].as_str().ok_or("root required")?)?;
    let opts = options(args)?;
    let (code, stdout) = timeout(
        Duration::from_secs(300),
        invoke(dev, root, Some((&path, &opts))),
    )
    .await
    .map_err(|_| wire::lost("phone rg timed out"))??;
    Ok(json!({"stdout":stdout,"code":code,"root":path}))
}

#[cfg(test)]
mod tests;
