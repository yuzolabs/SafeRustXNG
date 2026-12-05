//! Shared helpers for API/feed snippets, text cleanup and URL unwrapping.

use super::EngineItem;
use crate::results::{Priority, SearchResult, Template};

/// Collapse whitespace and trim.
pub fn clean(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Resolve a (possibly relative) URL against a base, unwrapping the redirect
/// wrappers used by DuckDuckGo and Bing.
pub fn absolute_url(raw: &str, base: &str) -> Option<String> {
    let raw = decode_entities(raw).trim().to_string();
    if raw.is_empty() || raw.starts_with("javascript:") {
        return None;
    }
    if let Some(index) = raw.find("uddg=") {
        let encoded = raw[index + 5..].split('&').next().unwrap_or_default();
        if let Ok(decoded) = percent_encoding::percent_decode_str(encoded).decode_utf8() {
            return Some(decoded.to_string());
        }
    }
    if raw.contains("/ck/a") {
        if let Some(index) = raw.find("u=a1") {
            let encoded = raw[index + 4..].split('&').next().unwrap_or_default();
            if let Some(decoded) = decode_base64_url(encoded) {
                return Some(decoded);
            }
        }
    }
    let base_url = url::Url::parse(base).ok()?;
    url::Url::parse(&raw)
        .or_else(|_| base_url.join(&raw))
        .ok()
        .map(|url| url.to_string())
}

fn decode_base64_url(encoded: &str) -> Option<String> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut lookup = [0xffu8; 256];
    for (index, byte) in TABLE.iter().enumerate() {
        lookup[*byte as usize] = index as u8;
    }
    let bytes: Vec<u8> = encoded
        .bytes()
        .map(|byte| match byte {
            b'-' => b'+',
            b'_' => b'/',
            other => other,
        })
        .filter(|byte| *byte != b'=')
        .collect();
    let mut output = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut buffer = 0u32;
        let mut bits = 0u32;
        for byte in chunk {
            let value = lookup[*byte as usize];
            if value == 0xff {
                return None;
            }
            buffer = (buffer << 6) | u32::from(value);
            bits += 6;
        }
        // 4 characters carry 3 bytes, 3 characters 2 bytes, 2 characters 1 byte.
        // A byte starts at bit `bits - 8 * (position + 1)`, counted from the top.
        let emitted = bits / 8;
        for position in 0..emitted {
            let shift = bits - 8 * (position + 1);
            output.push((buffer >> shift) as u8);
        }
    }
    String::from_utf8(output).ok()
}

/// Decode the entities that show up in URLs, titles and feeds: the XML set,
/// the common HTML ones and numeric character references.
pub fn decode_entities(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        let tail = &rest[index..];
        if let Some(semicolon) = tail.find(';').filter(|end| *end <= 10) {
            let body = &tail[1..semicolon];
            let numeric =
                if let Some(hex) = body.strip_prefix("#x").or_else(|| body.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(decimal) = body.strip_prefix('#') {
                    decimal.parse().ok()
                } else {
                    None
                };
            if let Some(character) = numeric.and_then(char::from_u32) {
                output.push(character);
                rest = &tail[semicolon + 1..];
                continue;
            }
        }
        let (decoded, length) = if tail.starts_with("&amp;") {
            ("&", 5)
        } else if tail.starts_with("&lt;") {
            ("<", 4)
        } else if tail.starts_with("&gt;") {
            (">", 4)
        } else if tail.starts_with("&quot;") {
            ("\"", 6)
        } else if tail.starts_with("&#39;") || tail.starts_with("&apos;") {
            ("'", 5)
        } else if tail.starts_with("&nbsp;") {
            (" ", 6)
        } else {
            ("&", 1)
        };
        output.push_str(decoded);
        rest = &tail[length..];
    }
    output.push_str(rest);
    output
}

/// A convenience builder for engine results.
pub struct ResultBuilder {
    result: SearchResult,
}

impl ResultBuilder {
    pub fn new(url: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            result: SearchResult::new(url, clean(&title.into())),
        }
    }

    pub fn content(mut self, content: impl Into<String>) -> Self {
        self.result.content = clean(&content.into());
        self
    }

    pub fn published_date(mut self, date: impl Into<String>) -> Self {
        let date = date.into();
        if !date.trim().is_empty() {
            self.result.published_date = Some(date);
        }
        self
    }

    pub fn author(mut self, author: impl Into<String>) -> Self {
        let author = author.into();
        if !author.trim().is_empty() {
            self.result.author = Some(author);
        }
        self
    }

    pub fn thumbnail(mut self, url: impl Into<String>) -> Self {
        self.result.thumbnail = Some(url.into());
        self
    }

    pub fn image(mut self, url: impl Into<String>) -> Self {
        self.result.img_src = Some(url.into());
        self
    }

    pub fn template(mut self, template: Template) -> Self {
        self.result.template = template;
        self
    }

    pub fn priority(mut self, priority: Priority) -> Self {
        self.result.priority = priority;
        self
    }

    pub fn metadata(mut self, key: &str, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.trim().is_empty() {
            self.result.metadata.insert(key.to_string(), value);
        }
        self
    }

    pub fn build(self) -> EngineItem {
        EngineItem::Result(self.result)
    }
}

/// Build a result item in one expression.
pub fn result(
    url: impl Into<String>,
    title: impl Into<String>,
    content: impl Into<String>,
) -> EngineItem {
    ResultBuilder::new(url, title).content(content).build()
}

/// Value at a JSON pointer-ish path, e.g. `json_path(&value, "data.0.title")`.
pub fn json_path<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut current = value;
    for part in path.split('.') {
        current = match current {
            serde_json::Value::Object(map) => map.get(part)?,
            serde_json::Value::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// The string at `path`, or an empty string.
pub fn json_str(value: &serde_json::Value, path: &str) -> String {
    json_path(value, path)
        .map(|value| match value {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Number(number) => number.to_string(),
            serde_json::Value::Bool(flag) => flag.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default()
}

/// Characters that are percent-encoded in query strings: everything except the
/// RFC 3986 unreserved characters (so `max_results` stays readable).
pub const QUERY_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Percent-encode a query string value.
pub fn encode(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, QUERY_ENCODE_SET).to_string()
}

/// Words that make a question a question but do not name its topic.
const QUESTION_WORDS: &[&str] = &[
    "a", "about", "after", "all", "also", "am", "an", "and", "any", "are", "as", "at", "be",
    "been", "before", "by", "can", "could", "did", "do", "does", "for", "from", "give", "had",
    "has", "have", "how", "i", "if", "in", "into", "is", "it", "its", "me", "much", "of", "on",
    "or", "please", "should", "so", "tell", "that", "the", "their", "there", "these", "this",
    "those", "to", "was", "were", "what", "when", "where", "which", "who", "whom", "whose", "why",
    "will", "with", "would", "you", "your",
];

/// The topic words of a long English question, for search APIs that require
/// every word to match (the MediaWiki family).
///
/// Short queries, quoted phrases, operators and non-English text are returned
/// as typed: dropping words there would change what the user asked for.
pub fn search_keywords(text: &str) -> String {
    let text = text.trim();
    let words: Vec<&str> = text.split_whitespace().collect();
    let plain = text.is_ascii() && !text.contains(['"', ':', '+', '(', ')']);
    if words.len() < 6 || !plain || words.iter().any(|word| word.starts_with('-')) {
        return text.to_string();
    }
    let kept: Vec<&str> = words
        .iter()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .filter(|word| {
            let numeric = word.chars().any(|c| c.is_ascii_digit());
            let capitalised = word.chars().next().is_some_and(char::is_uppercase)
                && !QUESTION_WORDS.contains(&word.to_lowercase().as_str());
            numeric || capitalised || !QUESTION_WORDS.contains(&word.to_lowercase().as_str())
        })
        .collect();
    if kept.len() < 2 {
        return text.to_string();
    }
    kept.join(" ")
}

/// At most `max` topic words of a long English question, for engines that
/// require every word to match and hold a small index.
pub fn search_few_words(text: &str, max: usize) -> String {
    let keywords = search_keywords(text);
    if keywords == text.trim() {
        return keywords;
    }
    let words: Vec<&str> = keywords.split_whitespace().collect();
    if words.len() <= max {
        return keywords;
    }
    let rank = |word: &str| -> usize {
        let named = word.chars().any(|c| c.is_ascii_digit())
            || word.chars().next().is_some_and(char::is_uppercase);
        // Lower is better: named words first, then by length.
        (usize::from(!named) << 8) | (255 - word.chars().count().min(255))
    };
    let mut order: Vec<usize> = (0..words.len()).collect();
    order.sort_by_key(|&index| (rank(words[index]), index));
    order.truncate(max);
    order.sort_unstable();
    order
        .into_iter()
        .map(|index| words[index])
        .collect::<Vec<_>>()
        .join(" ")
}

/// The topic words of a long English question joined with `OR`.
pub fn search_any_words(text: &str) -> Option<String> {
    let keywords = search_keywords(text);
    if keywords == text.trim() {
        return None;
    }
    let words: Vec<&str> = keywords
        .split_whitespace()
        .filter(|word| word.chars().count() > 2)
        .collect();
    if words.len() < 2 {
        return None;
    }
    Some(words.join(" OR "))
}

/// The named things in a long English question, as a MediaWiki query of
/// quoted phrases ("Grammy Award" OR "Album of the Year").
pub fn search_entities(text: &str) -> Option<String> {
    let text = text.trim();
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() < 6 || !text.is_ascii() || text.contains(['"', ':', '+', '(', ')']) {
        return None;
    }
    let mut runs: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for (index, word) in words.iter().enumerate() {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric());
        let named = word
            .chars()
            .next()
            .is_some_and(|c| c.is_uppercase() || c.is_ascii_digit())
            && index > 0
            && !QUESTION_WORDS.contains(&word.to_lowercase().as_str());
        if named {
            current.push(word);
        } else if !current.is_empty() {
            runs.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    let phrases: Vec<String> = runs
        .into_iter()
        .filter(|run| run.iter().any(|word| word.chars().any(char::is_alphabetic)))
        .map(|run| run.join(" "))
        .filter(|phrase| phrase.len() > 2)
        .take(3)
        .map(|phrase| format!("\"{phrase}\""))
        .collect();
    if phrases.is_empty() {
        None
    } else {
        Some(phrases.join(" OR "))
    }
}

/// Parse the language pair and payload used by SearXNG's online-dictionary
/// processors (for example `en-de hello` or `english-german hallo`).
/// Unknown language identifiers and queries without a payload are rejected.
pub fn online_dictionary_direction(text: &str) -> Option<(String, String, String)> {
    static PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^.*?([a-z]+)-([a-z]+) (.+)$").expect("dictionary pattern")
    });
    let captures = PATTERN.captures(text)?;
    let payload = captures[3].trim();
    if payload.is_empty() {
        return None;
    }
    let from = resolve_locale_id(&captures[1])?;
    let to = resolve_locale_id(&captures[2])?;
    Some((from, to, payload.to_string()))
}

fn resolve_locale_id(value: &str) -> Option<String> {
    crate::locales::LOCALES
        .iter()
        .find(|locale| {
            if value.len() == 2 {
                locale
                    .id
                    .get(..2)
                    .is_some_and(|id| id.eq_ignore_ascii_case(value))
            } else {
                locale.english.eq_ignore_ascii_case(value)
                    || locale.native.eq_ignore_ascii_case(value)
            }
        })
        .and_then(|locale| locale.id.get(..2))
        .map(str::to_lowercase)
}

/// Encode key/value pairs as a query string.
pub fn query_string(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Strip the HTML tags of a snippet (engines returning HTML inside JSON).
pub fn strip_tags(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut inside = false;
    for character in value.chars() {
        match character {
            '<' => inside = true,
            '>' => inside = false,
            _ if !inside => output.push(character),
            _ => {}
        }
    }
    clean(&decode_entities(&output))
}

/// The language part of a SearXNG locale ("ja-JP" -> "ja"), "all" when unset.
pub fn locale_language(locale: &str) -> String {
    let locale = locale.trim();
    if locale.is_empty() || locale == "all" || locale == "auto" {
        return "all".to_string();
    }
    locale
        .split(['-', '_'])
        .next()
        .unwrap_or("all")
        .to_lowercase()
}

/// The region part of a SearXNG locale ("ja-JP" -> "jp"), "all" when unset.
pub fn locale_region(locale: &str) -> String {
    let locale = locale.trim();
    if locale.is_empty() || locale == "all" || locale == "auto" {
        return "all".to_string();
    }
    match locale.split(['-', '_']).nth(1) {
        Some(region) => region.to_lowercase(),
        None => "all".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entities_are_decoded() {
        assert_eq!(decode_entities("a &amp; b &lt;c&gt;"), "a & b <c>");
        assert_eq!(decode_entities("a&nbsp;b"), "a b");
        assert_eq!(decode_entities("it&#8217;s &#x2764;"), "it’s ❤");
    }

    #[test]
    fn relative_urls_are_resolved() {
        assert_eq!(
            absolute_url("/path/page", "https://example.com/base/").as_deref(),
            Some("https://example.com/path/page")
        );
    }

    #[test]
    fn duckduckgo_redirects_are_unwrapped() {
        let wrapped = "//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fhello&rut=abc";
        assert_eq!(
            absolute_url(wrapped, "https://duckduckgo.com/").as_deref(),
            Some("https://example.com/hello")
        );
    }

    #[test]
    fn bing_redirects_are_unwrapped() {
        // The base64 payload of \`u=a1...\` is the target URL.
        let payload = "aHR0cHM6Ly9ydXN0LWxhbmcub3JnLw";
        assert_eq!(
            decode_base64_url(payload).as_deref(),
            Some("https://rust-lang.org/")
        );
        let href = format!("https://www.bing.com/ck/a?!&&p=abc&u=a1{payload}&ntb=1");
        assert_eq!(
            absolute_url(&href, "https://www.bing.com/").as_deref(),
            Some("https://rust-lang.org/")
        );
    }

    #[test]
    fn javascript_urls_are_rejected() {
        assert!(absolute_url("javascript:alert(1)", "https://example.com").is_none());
    }

    #[test]
    fn tags_are_stripped_from_snippets() {
        assert_eq!(strip_tags("<b>bold</b> text"), "bold text");
    }

    #[test]
    fn json_path_walks_arrays() {
        let value: serde_json::Value = serde_json::json!({"a": {"b": [{"c": "d"}]}});
        assert_eq!(json_str(&value, "a.b.0.c"), "d");
    }

    #[test]
    fn query_strings_are_encoded() {
        assert_eq!(query_string(&[("q", "a b".to_string())]), "q=a%20b");
    }
}
