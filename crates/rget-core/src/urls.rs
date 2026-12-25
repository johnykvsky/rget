//! Finding URLs in free text: clipboard contents, text files, web page snippets.

use std::collections::HashSet;

/// All `http://` and `https://` URLs in `text`, in order of appearance, without duplicates.
///
/// Handles URLs inside quotes, angle brackets, Markdown links and sentences: trailing
/// punctuation is dropped, but balanced parentheses (`.../Foo_(bar)`) are kept.
/// Lines starting with `#` are comments and are skipped.
pub fn extract(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for line in text.lines().filter(|l| !l.trim_start().starts_with('#')) {
        let mut rest = line;
        while let Some(start) = find_scheme(rest) {
            let tail = &rest[start..];
            let end = tail
                .find(|c: char| c.is_whitespace() || "\"'<>`{}|\\^".contains(c))
                .unwrap_or(tail.len());
            let url = trim_end(&tail[..end]);
            if is_plausible(url) && seen.insert(url) {
                found.push(url.to_string());
            }
            rest = &tail[end.max(1)..];
        }
    }
    found
}

/// Keeps the URLs whose text contains `needle` (case-insensitive). An empty needle keeps all.
pub fn filter(urls: Vec<String>, needle: &str) -> Vec<String> {
    let needle = needle.to_lowercase();
    urls.into_iter()
        .filter(|u| u.to_lowercase().contains(&needle))
        .collect()
}

/// Is `s` exactly one http(s) URL? Unlike [`extract`], this accepts every valid URL, also
/// with characters that would end a link in running text (quotes, a final dot or bracket).
pub fn is_url(s: &str) -> bool {
    !s.contains(char::is_whitespace)
        && reqwest::Url::parse(s).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
        && is_plausible(s)
}

fn find_scheme(s: &str) -> Option<usize> {
    // Only looks as far as the next link: a whole web page can be one line.
    s.char_indices().map(|(i, _)| i).find(|&i| {
        let starts_with = |scheme: &str| {
            let start = s.as_bytes().get(i..i + scheme.len());
            start.is_some_and(|start| start.eq_ignore_ascii_case(scheme.as_bytes()))
        };
        starts_with("http://") || starts_with("https://")
    })
}

/// Drops sentence punctuation and unbalanced closing brackets from the end.
fn trim_end(url: &str) -> &str {
    let count = |c| url.matches(c).count();
    // More closing than opening ones.
    let mut round = count(')').saturating_sub(count('('));
    let mut square = count(']').saturating_sub(count('['));
    url.trim_end_matches(|c| {
        let unbalanced = match c {
            '.' | ',' | ';' | ':' | '!' | '?' | '*' => return true,
            ')' => &mut round,
            ']' => &mut square,
            _ => return false,
        };
        let drop = *unbalanced > 0;
        *unbalanced = unbalanced.saturating_sub(1);
        drop
    })
}

fn is_plausible(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| u.host_str().is_some_and(|h| !h.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_urls_in_text() {
        let text = r#"
            # mirrors for the release
            Get it from https://example.com/a.iso, or (see https://mirror.org/b.iso).
            <a href="https://site.net/c.zip">c</a> and 'http://x.y/d.tar.gz'
            [docs](https://wiki.org/Page_(disambiguation)) https://example.com/a.iso
            HTTPS://UPPER.CASE/E.BIN; ftp://not.this/f
            https:// http://
        "#;
        assert_eq!(
            extract(text),
            [
                "https://example.com/a.iso",
                "https://mirror.org/b.iso",
                "https://site.net/c.zip",
                "http://x.y/d.tar.gz",
                "https://wiki.org/Page_(disambiguation)",
                "HTTPS://UPPER.CASE/E.BIN",
            ]
        );
    }

    #[test]
    fn several_urls_glued_by_spaces_and_queries() {
        let text = "https://a.com/x?y=1&z=2 https://b.com/#frag\thttps://c.com/";
        assert_eq!(
            extract(text),
            [
                "https://a.com/x?y=1&z=2",
                "https://b.com/#frag",
                "https://c.com/"
            ]
        );
    }

    #[test]
    fn brackets_at_the_end() {
        for (text, url) in [
            ("https://a.com/x_(y)).", "https://a.com/x_(y)"),
            ("https://a.com/x_(y)", "https://a.com/x_(y)"),
            ("https://a.com/x]),", "https://a.com/x"),
            ("żółć https://a.com/ż)", "https://a.com/ż"),
        ] {
            assert_eq!(extract(text), [url]);
        }
    }

    #[test]
    fn a_web_page_in_one_line_is_fast() {
        let link = |i| format!("<a href=\"https://example.com/{i}.iso\">file number {i}</a> ");
        let page: String = (0..50_000).map(link).collect();
        let start = std::time::Instant::now();
        assert_eq!(extract(&page).len(), 50_000);
        // Takes a second or less; it was minutes when the time grew with the square.
        assert!(start.elapsed().as_secs() < 15, "{:?}", start.elapsed());
    }

    #[test]
    fn comments_and_empty() {
        assert!(extract("# https://commented.out/file\n\n").is_empty());
        assert!(extract("").is_empty());
    }

    #[test]
    fn single_urls() {
        for ok in [
            "https://a.com/it's.zip",
            "https://a.com/x(1)",
            "https://a.com/x)",
            "http://a.com/v1.",
        ] {
            assert!(is_url(ok), "{ok}");
        }
        for bad in [
            "",
            "a.com/x",
            "ftp://a.com/x",
            "https://",
            "https://a.com/x https://b.com/y",
        ] {
            assert!(!is_url(bad), "{bad}");
        }
    }

    #[test]
    fn filtering() {
        let urls = vec![
            "https://a.com/x.ISO".to_string(),
            "https://a.com/y.zip".to_string(),
        ];
        assert_eq!(filter(urls.clone(), ".iso"), ["https://a.com/x.ISO"]);
        assert_eq!(filter(urls, "").len(), 2);
    }
}
