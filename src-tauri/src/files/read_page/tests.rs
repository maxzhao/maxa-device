use super::*;
use crate::files::{digest, Files, MAX_EDIT_BYTES};
use std::fs;

// No Seek; force a split inside every multibyte character and CRLF.
struct Slow<'a>(&'a [u8]);
impl Read for Slow<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(&mut buf[..1])
    }
}

#[test]
fn single_input_logical_ranges() {
    for (source, first, last, expected) in [
        ("", -1, -1, ""),
        ("a\r\n\r\n", -1, -1, "\r\n"),
        ("a\r\n中\rb\n", -2, 2, "中\r"),
        ("a\r\n中\rb\n", 2, 2, "中\r"),
        ("a\r\n中\rb", -1, -1, "b"),
        ("\n\r\r\n", -20, 2, "\n\r"),
        ("a\n", 2, 20, ""),
        ("abc", i64::MIN, -1, "abc"),
    ] {
        let args = json!({"start_line": first, "end_line": last});
        let result = read_page_from(Slow(source.as_bytes()), &args, false).unwrap();
        assert_eq!(result["content"], expected);
        assert_eq!(result["total_bytes"], source.len());
        assert_eq!(result["version"], digest(source.as_bytes()));
        assert_eq!(result["temporary"], false);
    }
    for args in [
        json!({"start_line":0}),
        json!({"start_line":1.5}),
        json!({"end_line":-2}),
        json!({"start_line":-1,"end_line":1}),
        json!({"byte_start":1}),
        json!({"start_line":1,"byte_start":1,"range_end":2,"version":"a".repeat(64)}),
    ] {
        assert!(read_page_from("a\nb".as_bytes(), &args, false).is_err());
    }
}

#[test]
fn bounded_continuation_and_version() {
    let line = format!("{}🌏{}\r\n", "x".repeat(PAGE - 1), "中".repeat(24000));
    let source = format!("head\r\n{line}tail\r");
    let mut args = json!({"start_line":-2,"end_line":2});
    let mut joined = String::new();
    while joined.len() < line.len() {
        let page = read_page_from(source.as_bytes(), &args, true).unwrap();
        let content = page["content"].as_str().unwrap();
        assert!((1..=PAGE).contains(&content.len()));
        assert_eq!(page["byte_start"], 7 + joined.len());
        assert_eq!(page["range_end"], 6 + line.len());
        assert_eq!(page["temporary"], true);
        joined.push_str(content);
        args = json!({"byte_start":7+joined.len(),"range_end":page["range_end"],"version":page["version"]});
        if joined.len() < line.len() {
            let changed = source.replace("tail", "TAIL");
            let error = read_page_from(changed.as_bytes(), &args, true).unwrap_err();
            assert!(error.starts_with("VERSION_CONFLICT"));
        }
    }
    assert_eq!(joined, line);
}

#[test]
fn invalid_bytes_outside_window_and_bad_offsets_fail() {
    for suffix in [vec![0], vec![0xf0, 0x9f], vec![0xff]] {
        let mut input = vec![b'x'; PAGE * 2];
        input.extend(suffix);
        assert!(read_page_from(input.as_slice(), &json!({}), false).is_err());
    }
    let input = "中x".as_bytes();
    for (start, end) in [(2, 4), (1, 2), (1, 5), (0, 4), (4, 3)] {
        assert!(read_page_from(
            input,
            &json!({"byte_start":start,"range_end":end,"version":digest(input)}),
            false
        )
        .is_err());
    }
}

#[test]
fn system_edit_limit_does_not_limit_read_page() {
    let path = std::env::temp_dir().join(id());
    fs::write(&path, vec![b'x'; MAX_EDIT_BYTES as usize]).unwrap();
    let args = json!({"path":path,"start_line":-1});
    let files = Files::default();
    assert_eq!(
        files.read(&args).unwrap()["content"]
            .as_str()
            .unwrap()
            .len(),
        MAX_EDIT_BYTES as usize
    );
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"\r\nend")
        .unwrap();
    assert!(files.read(&args).unwrap_err().contains("16 MiB"));
    let page = files.read_page(&args).unwrap();
    assert_eq!(page["content"], "end");
    assert_eq!(page["byte_start"], MAX_EDIT_BYTES + 3);
    assert_eq!(page["temporary"], true);
    assert_eq!(
        Files::new(vec![path.clone()]).read_page(&args).unwrap_err(),
        "INTERNAL_PATH_PROTECTED"
    );
    fs::remove_file(&path).unwrap();
    assert!(files.read_page(&args).is_err());
    assert_eq!(
        files
            .read(&json!({"path":path,"allowAbsent":true}))
            .unwrap()["version"],
        "absent"
    );
}
