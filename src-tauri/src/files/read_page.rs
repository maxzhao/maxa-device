//! file.read_page: {path, start_line?, end_line?} or {path, byte_start,
//! range_end, version}. Wire byte positions are 1-based inclusive; offsets
//! within this module are zero-based, with exclusive upper bounds.
use super::{id, File, OpenOptions, Result, Value};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::{self, Read, Seek, Write};

#[cfg(test)]
mod tests;

const PAGE: usize = 20_000;

enum Request<'a> {
    Lines(i64, i64),
    Resume(u64, u64, &'a str),
}

fn request(args: &Value) -> Result<Request<'_>> {
    if !args.is_object() || args.get("cursor").is_some() || args.get("tail_lines").is_some() {
        return Err("invalid read_page arguments".into());
    }
    if ["version", "byte_start", "range_end"]
        .iter()
        .any(|k| args.get(k).is_some())
    {
        let start = args["byte_start"].as_u64().ok_or("missing byte_start")?;
        let end = args["range_end"].as_u64().ok_or("missing range_end")?;
        let version = super::text(args, "version")?;
        if args.get("start_line").is_some()
            || args.get("end_line").is_some()
            || start == 0
            || start > end
            || version.len() != 64
            || !version.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("invalid read_page continuation".into());
        }
        return Ok(Request::Resume(start - 1, end, version));
    }
    let line = |key, default| match args.get(key) {
        Some(value) => value.as_i64().ok_or("expected integer line number"),
        None => Ok(default),
    };
    let first = line("start_line", 1)?;
    let last = line("end_line", -1)?;
    if first == 0 || (last != -1 && (last < 1 || last < first)) {
        return Err("invalid start_line or end_line".into());
    }
    Ok(Request::Lines(first, last))
}

// Validate and fingerprint the *whole* stream, even outside the requested
// range. Never buffer a logical line: a single line may span the entire file.
fn scan(
    mut reader: impl Read,
    mut visit: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> Result<(u64, String)> {
    let mut buf = vec![0; 64 * 1024];
    let mut hash = Sha256::new();
    let (mut offset, mut carry) = (0u64, 0usize);
    loop {
        let n = match reader.read(&mut buf[carry..]) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result.map_err(|e| e.to_string())?,
        };
        if n == 0 {
            if carry != 0 {
                return Err("file is not UTF-8".into());
            }
            return Ok((offset, format!("{:x}", hash.finalize())));
        }
        let len = n + carry;
        let valid = match std::str::from_utf8(&buf[..len]) {
            Ok(_) => len,
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => return Err("file is not UTF-8".into()),
        };
        let chunk = &buf[..valid];
        if chunk.contains(&0) {
            return Err("NUL-containing text is unsupported".into());
        }
        hash.update(chunk);
        visit(offset, chunk).map_err(|e| e.to_string())?;
        offset += valid as u64;
        carry = len - valid;
        buf.copy_within(valid..len, 0);
    }
}

#[derive(Default)]
struct Lines {
    previous: u8,
    count: u64,
}
impl Lines {
    fn starts(&mut self, chunk: &[u8], mut visit: impl FnMut(u64, usize)) {
        for (i, &byte) in chunk.iter().enumerate() {
            if matches!(self.previous, 0 | b'\n') || (self.previous == b'\r' && byte != b'\n') {
                self.count += 1;
                visit(self.count, i);
            }
            self.previous = byte;
        }
    }
}

fn select(
    reader: impl Read,
    req: Request,
    temporary: bool,
    expected: Option<&str>,
) -> Result<Value> {
    let (mut start, mut end, version) = match req {
        Request::Resume(start, end, version) => (start, end, Some(version)),
        Request::Lines(..) => (u64::MAX, u64::MAX, expected),
    };
    let mut lines = Lines::default();
    let mut page = Vec::with_capacity(PAGE);
    let (total, actual) = scan(reader, |offset, chunk| {
        if let Request::Lines(first, last) = req {
            if end == u64::MAX && (start == u64::MAX || last > 0) {
                lines.starts(chunk, |line, i| {
                    if line == first as u64 {
                        start = offset + i as u64;
                    }
                    if last > 0 && line == last as u64 + 1 {
                        end = offset + i as u64;
                    }
                });
            }
        }
        let lo = start.max(offset);
        let hi = end.min(offset + chunk.len() as u64);
        if lo < hi {
            let from = (lo - offset) as usize;
            let to = (hi - offset) as usize;
            if chunk[from] & 0xc0 == 0x80 || (to < chunk.len() && chunk[to] & 0xc0 == 0x80) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a UTF-8 boundary",
                ));
            }
            page.extend_from_slice(&chunk[from..to.min(from + PAGE - page.len())]);
        }
        Ok(())
    })?;
    if version.is_some_and(|v| v != actual) {
        return Err("VERSION_CONFLICT: source changed; start a new read".into());
    }
    if matches!(req, Request::Resume(..)) && end > total {
        return Err("invalid read_page bound".into());
    }
    start = start.min(total);
    end = end.min(total);
    // Only the page limit can split a code point; the selected source is valid.
    if let Err(e) = std::str::from_utf8(&page) {
        page.truncate(e.valid_up_to());
    }
    let content = std::str::from_utf8(&page).map_err(|_| "file is not UTF-8")?;
    Ok(
        json!({"content":content, "version":actual, "temporary":temporary,
        "byte_start":start + 1, "range_end":end, "total_bytes":total}),
    )
}

fn tail(
    mut file: impl Read + Seek,
    count: u64,
    first: i64,
    last: i64,
    version: &str,
    temporary: bool,
) -> Result<Value> {
    let first = count.saturating_sub(first.unsigned_abs()) + 1;
    if last > 0 && (last as u64) < first {
        return Err("end_line must be greater than or equal to the resolved start_line".into());
    }
    file.rewind().map_err(|e| e.to_string())?;
    select(
        file,
        Request::Lines(first as i64, last),
        temporary,
        Some(version),
    )
}

pub(super) fn from_file(mut file: &File, args: &Value, temporary: bool) -> Result<Value> {
    match request(args)? {
        Request::Lines(first, last) if first < 0 => {
            let mut lines = Lines::default();
            let (_, version) = scan(&mut file, |_, chunk| {
                lines.starts(chunk, |_, _| {});
                Ok(())
            })?;
            tail(file, lines.count, first, last, &version, temporary)
        }
        req => select(file, req, temporary, None),
    }
}

// Never expose a caller-chosen path or leave a named copy on errors/cancellation.
fn scratch() -> io::Result<File> {
    let path = std::env::temp_dir().join(format!(".maxa-read-{}", id()));
    let mut opts = OpenOptions::new();
    opts.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
        opts.share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    }
    let file = opts.open(&path)?;
    #[cfg(unix)]
    std::fs::remove_file(path)?;
    Ok(file)
}

/// Single-pass input for non-seekable transports. Only an initial negative
/// range needs a rewindable private copy. Resumes go straight to byte selection.
pub fn read_page_from<R: Read>(reader: R, args: &Value, temporary: bool) -> Result<Value> {
    match request(args)? {
        Request::Lines(first, last) if first < 0 => {
            let mut file = scratch().map_err(|e| e.to_string())?;
            let mut lines = Lines::default();
            let (_, version) = scan(reader, |_, chunk| {
                lines.starts(chunk, |_, _| {});
                file.write_all(chunk)
            })?;
            tail(file, lines.count, first, last, &version, temporary)
        }
        req => select(reader, req, temporary, None),
    }
}
