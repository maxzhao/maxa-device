//! POSIX phone manifests. Never interpret phone names as host PathBufs (Windows).
use super::bridge::Helper;
use crate::{
    mobile::fs::normalize,
    model::Result,
    transfer::{Entry, Manifest, MAX_FILE_BYTES},
};
use std::collections::HashSet;

const MAX_METADATA: usize = 64 * 1024 * 1024;
const BAD: &str = "INVALID_COPY_MANIFEST";
pub(super) const ABSENT: &str = "absent";
pub(super) fn path(root: &str, rel: &str) -> Result<String> {
    let p = if rel.is_empty() {
        root.to_owned()
    } else {
        format!("{root}/{rel}")
    };
    if p.len() >= 4096
        || p.split('/').any(|s| s.len() > 255)
        || p.contains('\\')
        || normalize(&p)? != p
    {
        return Err("INVALID_PHONE_PATH".into());
    }
    Ok(p)
}
pub(super) fn parent(p: &str) -> Result<&str> {
    p.rsplit_once('/')
        .map(|(parent, _)| parent)
        .ok_or_else(|| "COPY_PARENT_MISSING".into())
}
pub(super) fn overlap(src: &str, dst: &str, dir: bool) -> bool {
    let src = src.to_lowercase();
    let dst = dst.to_lowercase();
    src == dst || (dir && dst.starts_with(&(src + "/")))
}
fn validate(root: &str, m: &Manifest) -> Result<()> {
    let mut dirs = HashSet::new();
    let mut names = HashSet::new();
    let mut total = 0u64;
    if m.entries
        .first()
        .is_none_or(|e| !e.path.is_empty() || e.directory != m.directory)
        || (!m.directory && m.entries.len() != 1)
    {
        return Err(BAD.into());
    }
    for e in &m.entries {
        if e.link_target.is_some() {
            return Err("COPY_SYMLINK_DENIED".into());
        }
        if !names.insert(e.path.to_lowercase())
            || e.version.is_empty()
            || (e.directory && e.bytes != 0)
        {
            return Err(BAD.into());
        }
        if e.bytes > MAX_FILE_BYTES {
            return Err("FILE_TOO_LARGE".into());
        }
        if !e.path.is_empty() && !dirs.contains(e.path.rsplit_once('/').map(|x| x.0).unwrap_or(""))
        {
            return Err("INVALID_COPY_MANIFEST_PARENT".into());
        }
        let full = path(root, &e.path)?;
        if e.directory {
            dirs.insert(e.path.as_str());
        } else if parent(&full)?.len() + 52 >= 4096 {
            return Err("COPY_TEMP_PATH_TOO_LONG".into());
        }
        total = total.checked_add(e.bytes).ok_or("COPY_SIZE_OVERFLOW")?;
    }
    if total != m.bytes {
        return Err("INVALID_COPY_MANIFEST_SIZE".into());
    }
    Ok(())
}

fn utf8(data: &[u8]) -> Result<&str> {
    std::str::from_utf8(data).map_err(|_| "NON_UTF8_COPY_NAME".into())
}
fn parse(line: &str) -> Result<(&str, u64)> {
    let (version, free) = line.split_once(' ').ok_or(BAD)?;
    Ok((version, free.parse().map_err(|_| BAD)?))
}
pub(super) fn file_size(version: &str) -> Result<u64> {
    version
        .strip_prefix("f:")
        .and_then(|v| v.split_once(':'))
        .and_then(|(n, _)| n.parse().ok())
        .ok_or_else(|| "INVALID_COPY_FILE_VERSION".into())
}
fn entry(path: String, version: &str) -> Result<Entry> {
    let directory = version.starts_with("d:");
    let bytes = if directory { 0 } else { file_size(version)? };
    if bytes > MAX_FILE_BYTES {
        return Err(format!("FILE_TOO_LARGE: {path}; maxBytes={MAX_FILE_BYTES}"));
    }
    Ok(Entry {
        path,
        directory,
        bytes,
        version: version.into(),
        link_target: None,
    })
}
async fn scan(helper: &Helper, root: &str, recursive: bool) -> Result<Manifest> {
    let raw = helper
        .run(&["stat"], format!("{root}\n").as_bytes(), 256)
        .await?;
    let first = entry(String::new(), parse(utf8(&raw)?.trim_end())?.0)?;
    if first.directory && !recursive {
        return Err("RECURSIVE_REQUIRED".into());
    }
    let mut m = Manifest {
        directory: first.directory,
        bytes: first.bytes,
        entries: vec![first],
        link_windows: None,
    };
    let mut i = 0;
    let mut budget = MAX_METADATA;
    while i < m.entries.len() {
        let dir = &m.entries[i];
        i += 1;
        if !dir.directory {
            continue;
        }
        let full = path(root, &dir.path)?;
        let listing = helper.run(&["list", &full], &[], budget).await?;
        let mut rest = utf8(&listing)?;
        let mut children = Vec::new();
        while !rest.is_empty() {
            let (name, meta) = rest.split_once('\0').ok_or(BAD)?;
            let (line, next) = meta.split_once('\n').ok_or(BAD)?;
            rest = next;
            if name.is_empty() || name.contains('/') {
                return Err(BAD.into());
            }
            let rel = if dir.path.is_empty() {
                name.into()
            } else {
                format!("{}/{name}", dir.path)
            };
            path(root, &rel)?;
            budget = budget
                .checked_sub(rel.len() + line.len() + 96)
                .ok_or("PHONE_COPY_METADATA_TOO_LARGE")?;
            let child = entry(rel, parse(line)?.0)?;
            m.bytes = m
                .bytes
                .checked_add(child.bytes)
                .ok_or("COPY_SIZE_OVERFLOW")?;
            children.push(child);
        }
        children.sort_by(|a, b| a.path.cmp(&b.path));
        m.entries.extend(children);
    }
    Ok(m)
}

pub(super) struct Plan {
    pub root: String,
    pub manifest: Manifest,
    // Source entries carry their own version. Destination versions never come from the caller.
    pub versions: Vec<String>,
}
impl Plan {
    pub async fn prepare(
        helper: &Helper,
        root: String,
        input: Option<Manifest>,
        recursive: bool,
        overwrite: bool,
    ) -> Result<Self> {
        path(&root, "")?;
        let source = input.is_none();
        let manifest = match input {
            Some(m) => m,
            None => scan(helper, &root, recursive).await?,
        };
        validate(&root, &manifest)?;
        let mut plan = Self {
            root,
            manifest,
            versions: vec![],
        };
        if !source {
            plan.versions = plan.probe(helper, false).await?;
            for (e, v) in plan.manifest.entries.iter().zip(&plan.versions) {
                if v == ABSENT {
                    continue;
                }
                if e.directory != v.starts_with("d:") || (!e.directory && !v.starts_with("f:")) {
                    return Err(format!("COPY_TYPE_CONFLICT: {}", e.path));
                }
                if !e.directory && !overwrite {
                    return Err(format!("COPY_EXISTS: {}", e.path));
                }
            }
        }
        Ok(plan)
    }
    pub fn file(&self, i: usize) -> Result<String> {
        let e = self.manifest.entries.get(i).ok_or("COPY_FILE_INDEX")?;
        if e.directory {
            return Err("COPY_EXPECTED_FILE".into());
        }
        path(&self.root, &e.path)
    }
    async fn probe(&self, helper: &Helper, source: bool) -> Result<Vec<String>> {
        let mut versions = Vec::with_capacity(self.manifest.entries.len());
        for entries in self.manifest.entries.chunks(512) {
            let mut input = String::new();
            for e in entries {
                input.push_str(&path(&self.root, &e.path)?);
                input.push('\n');
            }
            let raw = helper
                .run(
                    &[if source { "stat" } else { "probe" }],
                    input.as_bytes(),
                    entries.len() * 256,
                )
                .await?;
            let mut lines = utf8(&raw)?.lines();
            for _ in entries {
                let (v, free) = parse(lines.next().ok_or(BAD)?)?;
                if !source && free < self.manifest.bytes {
                    return Err("INSUFFICIENT_COPY_SPACE".into());
                }
                versions.push(v.into());
            }
            if lines.next().is_some() {
                return Err(BAD.into());
            }
        }
        Ok(versions)
    }
    pub async fn recheck(&self, helper: &Helper, source: bool) -> Result<()> {
        let current = self.probe(helper, source).await?;
        if source {
            if self
                .manifest
                .entries
                .iter()
                .zip(&current)
                .any(|(e, v)| &e.version != v)
            {
                return Err("COPY_SOURCE_CHANGED".into());
            }
        } else if current != self.versions {
            return Err("COPY_DESTINATION_CHANGED".into());
        }
        Ok(())
    }
    pub async fn create_dirs(&self, helper: &Helper) -> Result<()> {
        // Parent-first, only after every target has passed the second probe.
        let mut batch = String::new();
        for e in &self.manifest.entries {
            if !e.directory && self.manifest.directory {
                continue;
            }
            let p = path(&self.root, &e.path)?;
            batch.push_str(if e.directory { &p } else { parent(&p)? });
            batch.push('\n');
            if batch.len() >= 65536 {
                helper.run(&["mkdir"], batch.as_bytes(), 0).await?;
                batch.clear();
            }
        }
        if !batch.is_empty() {
            helper.run(&["mkdir"], batch.as_bytes(), 0).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizes_and_tree_validation() {
        let root = "/storage/emulated/0/Download/test";
        let dir = entry("".into(), "d:0:1").unwrap();
        let file = entry("x".into(), "f:100000000000:1").unwrap();
        assert_eq!(file.bytes, MAX_FILE_BYTES);
        assert!(entry("x".into(), "f:100000000001:0").is_err());
        let mut m = Manifest {
            directory: true,
            bytes: file.bytes,
            entries: vec![dir, file.clone()],
            link_windows: None,
        };
        validate(root, &m).unwrap();
        for name in ["../x", "./x", "a//x", "/x", "a/x", "a\\x", "a\nx"] {
            m.entries[1].path = name.into();
            assert!(validate(root, &m).is_err(), "{name}");
        }
        m.entries[1] = file.clone();
        m.entries[1].link_target = Some(".".into());
        assert!(validate(root, &m).is_err());
        m.entries[1] = file.clone();
        m.entries.push(file);
        m.entries[2].path = "X".into();
        m.bytes *= 2;
        assert!(validate(root, &m).is_err());
        assert!(overlap(root, &format!("{root}/more"), true));
        assert!(!overlap(root, &format!("{root}2"), true));
    }
}
