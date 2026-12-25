//! Choosing a safe local filename for a download.

use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;

/// Suffix of the partially downloaded data file.
pub const PART_SUFFIX: &str = ".part";
/// Suffix of the resume control file (written next to the `.part` file).
pub const CONTROL_SUFFIX: &str = ".part.rget";

const MAX_NAME_BYTES: usize = 240;

/// The text of a header value. Headers should be ASCII, but many servers send names as plain
/// UTF-8, and older ones as Latin-1.
pub fn decode_header(value: &[u8]) -> String {
    match std::str::from_utf8(value) {
        Ok(s) => s.to_string(),
        Err(_) => value.iter().map(|&b| char::from(b)).collect(),
    }
}

/// Extracts the filename from a `Content-Disposition` header value.
/// `filename*` (RFC 5987, percent-encoded) wins over plain `filename`.
pub fn from_content_disposition(value: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;
    for param in split_params(value) {
        let Some((key, val)) = param.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let val = val.trim();
        if key == "filename*" {
            // charset'lang'percent-encoded
            let encoded = val.splitn(3, '\'').nth(2).unwrap_or(val);
            let decoded = percent_decode_str(unquote(encoded))
                .decode_utf8_lossy()
                .into_owned();
            extended = Some(decoded);
        } else if key == "filename" {
            plain = Some(unquote(val).replace("\\\"", "\""));
        }
    }
    extended
        .or(plain)
        .filter(|n| !n.trim().is_empty())
        .map(|n| sanitize(&n))
}

/// Last non-empty path segment of a URL, percent-decoded.
pub fn from_url(url: &reqwest::Url) -> Option<String> {
    let seg = url.path_segments()?.rev().find(|s| !s.is_empty())?;
    let decoded = percent_decode_str(seg).decode_utf8_lossy();
    let name = sanitize(&decoded);
    (name != "download").then_some(name)
}

/// Makes a string safe to use as a single path component.
pub fn sanitize(name: &str) -> String {
    // Some servers send full paths; keep only the last component.
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut out: String = name
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    out = out.trim().trim_end_matches('.').trim().to_string();
    // Hidden or relative names ("..", ".bashrc") are not what a download should create.
    while out.starts_with('.') {
        out.remove(0);
    }
    if out.len() > MAX_NAME_BYTES {
        out = shorten(&out, "");
    }
    if out.is_empty() {
        "download".to_string()
    } else {
        out
    }
}

/// Picks `name`, or `name (1).ext`, `name (2).ext`, ... so that neither the final file
/// nor its `.part`/control files exist in `dir`.
pub fn unique_name(dir: &Path, name: &str) -> String {
    let taken = |n: &str| {
        is_taken(&dir.join(n)) || is_taken(&part_path(dir, n)) || is_taken(&control_path(dir, n))
    };
    candidates(name)
        .find(|n| !taken(n))
        .expect("candidates are endless")
}

/// Is there anything at `path`, even a link that leads nowhere?
pub fn is_taken(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// `name`, then `name (1).ext`, `name (2).ext`, ...
pub fn candidates(name: &str) -> impl Iterator<Item = String> + '_ {
    let numbered = (1u32..).map(move |i| shorten(name, &format!(" ({i})")));
    std::iter::once(name.to_string()).chain(numbered)
}

/// `name` with `addition` before its extension, and as much of it as fits.
fn shorten(name: &str, addition: &str) -> String {
    let (stem, ext) = split_ext(name);
    let keep = MAX_NAME_BYTES.saturating_sub(ext.len() + addition.len());
    let stem = &stem[..stem.floor_char_boundary(keep)];
    format!("{stem}{addition}{ext}")
}

pub fn part_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}{PART_SUFFIX}"))
}

pub fn control_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}{CONTROL_SUFFIX}"))
}

/// Splits `archive.tar.gz` into (`archive`, `.tar.gz`) and `photo.jpg` into (`photo`, `.jpg`).
fn split_ext(name: &str) -> (&str, &str) {
    let lower = name.to_ascii_lowercase();
    for double in [
        ".tar.gz",
        ".tar.bz2",
        ".tar.xz",
        ".tar.zst",
        ".tar.lz",
        ".tar.lzma",
    ] {
        if lower.ends_with(double) && name.len() > double.len() {
            return name.split_at(name.len() - double.len());
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 10 => name.split_at(i),
        _ => (name, ""),
    }
}

fn unquote(s: &str) -> &str {
    let s = s.trim();
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s)
}

/// Splits header parameters on `;`, ignoring semicolons inside quotes.
fn split_params(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, c) in value.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&value[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&value[start..]);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition() {
        assert_eq!(
            from_content_disposition("attachment; filename=\"a b.zip\"").unwrap(),
            "a b.zip"
        );
        assert_eq!(
            from_content_disposition("attachment; filename=plain.txt").unwrap(),
            "plain.txt"
        );
        assert_eq!(
            from_content_disposition(
                "attachment; filename=\"fallback.txt\"; filename*=UTF-8''%E2%82%AC%20rates.txt"
            )
            .unwrap(),
            "€ rates.txt"
        );
        assert_eq!(
            from_content_disposition("attachment; filename=\"x;y.txt\"").unwrap(),
            "x;y.txt"
        );
        assert_eq!(
            from_content_disposition("attachment; filename=\"../../etc/passwd\"").unwrap(),
            "passwd"
        );
        assert_eq!(from_content_disposition("inline"), None);
    }

    #[test]
    fn header_text() {
        assert_eq!(decode_header("zażółć.txt".as_bytes()), "zażółć.txt");
        assert_eq!(decode_header(b"caf\xe9.txt"), "café.txt");
    }

    #[test]
    fn url_names() {
        let u = |s: &str| reqwest::Url::parse(s).unwrap();
        assert_eq!(
            from_url(&u("https://x.org/a/b/file%20name.iso?x=1")).unwrap(),
            "file name.iso"
        );
        assert_eq!(from_url(&u("https://x.org/dir/")).unwrap(), "dir");
        assert_eq!(from_url(&u("https://x.org/")), None);
        assert_eq!(from_url(&u("https://x.org/a/%2e%2e")), None);
    }

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize(".."), "download");
        assert_eq!(sanitize(" .hidden "), "hidden");
        assert_eq!(sanitize("a\nb"), "a_b");
        assert_eq!(sanitize("dir\\evil.exe"), "evil.exe");
        let long = format!("{}.iso", "x".repeat(300));
        let s = sanitize(&long);
        assert!(s.len() <= MAX_NAME_BYTES && s.ends_with(".iso"));
        for next in candidates(&sanitize(&"ż".repeat(300))).take(12) {
            assert!(next.len() <= MAX_NAME_BYTES, "{next}");
        }
    }

    #[test]
    fn unique() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert_eq!(unique_name(d, "a.tar.gz"), "a.tar.gz");
        std::fs::write(d.join("a.tar.gz"), "").unwrap();
        assert_eq!(unique_name(d, "a.tar.gz"), "a (1).tar.gz");
        std::fs::write(d.join("a (1).tar.gz.part"), "").unwrap();
        assert_eq!(unique_name(d, "a.tar.gz"), "a (2).tar.gz");
        std::fs::write(d.join("README"), "").unwrap();
        assert_eq!(unique_name(d, "README"), "README (1)");
    }
}
