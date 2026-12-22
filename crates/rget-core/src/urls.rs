//! Finding URLs in free text: clipboard contents, text files, web page snippets.

/// All `http://` and `https://` URLs in `text`, in order of appearance, without duplicates.
///
/// Handles URLs inside quotes, angle brackets, Markdown links and sentences: trailing
/// punctuation is dropped, but balanced parentheses (`.../Foo_(bar)`) are kept.
/// Lines starting with `#` are comments and are skipped.
pub fn extract(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for line in text.lines().filter(|l| !l.trim_start().starts_with('#')) {
        let mut rest = line;
        while let Some(start) = find_scheme(rest) {
            let tail = &rest[start..];
            let end = tail
                .find(|c: char| c.is_whitespace() || "\"'<>`{}|\\^".contains(c))
                .unwrap_or(tail.len());
            let url = trim_end(&tail[..end]);
            if is_plausible(url) && !found.iter().any(|f| f == url) {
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
    let lower = s.to_ascii_lowercase();
    [lower.find("https://"), lower.find("http://")]
        .into_iter()
        .flatten()
        .min()
}

/// Drops sentence punctuation and unbalanced closing brackets from the end.
fn trim_end(mut url: &str) -> &str {
    loop {
        let Some(last) = url.chars().last() else {
            return url;
        };
        let drop = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '*' => true,
            ')' => url.matches(')').count() > url.matches('(').count(),
            ']' => url.matches(']').count() > url.matches('[').count(),
            _ => false,
        };
        if !drop {
            return url;
        }
        url = &url[..url.len() - last.len_utf8()];
    }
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
