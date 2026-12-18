//! Parsers for the four source-list formats. Input is unpacked text;
//! output is unclassified [`RawSource`]s — adult tagging happens in
//! [`crate::aggregate`], where seed-level context is available.

use serde_json::Value;

/// A source as parsed, before adult classification and de-duplication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSource {
    /// Display name as published upstream.
    pub name: String,
    /// CMS API base URL.
    pub api_url: String,
    /// Upstream explicitly marks this source adult (`isAdult: true` or a
    /// 🔞 name prefix). Absence means nothing — upstream flags are
    /// systematically false.
    pub explicit_adult: bool,
    /// Upstream detail-page URL, passed through only when present.
    pub detail_url: Option<String>,
    /// `TVBox` site type (0 = XML CMS, 1 = JSON CMS), when known.
    pub site_type: Option<i64>,
}

/// Supported seed formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `LibreTV` `SourceList` JSON (`sources[]`).
    LibreTv,
    /// `LunaTV` `api_site` JSON, optionally Base58-wrapped.
    LunaTv,
    /// `TVBox` config JSON (`sites[]`).
    TvBox,
    /// Plain text lines / Markdown tables.
    Plain,
}

impl Format {
    /// Parse the config-file spelling.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "libretv" => Some(Self::LibreTv),
            "lunatv" => Some(Self::LunaTv),
            "tvbox" => Some(Self::TvBox),
            "plain" => Some(Self::Plain),
            _ => None,
        }
    }
}

/// Parse unpacked text in the given format.
///
/// # Errors
/// Returns a message when the document does not match the format.
pub fn parse(format: Format, text: &str) -> Result<Vec<RawSource>, String> {
    parse_detailed(format, text).map(|(sources, _)| sources)
}

/// Like [`parse`], plus human-readable notes about skipped entries
/// (e.g. type-3 spider sites) for the operator log.
///
/// # Errors
/// Returns a message when the document does not match the format.
pub fn parse_detailed(format: Format, text: &str) -> Result<(Vec<RawSource>, Vec<String>), String> {
    let (sources, mut notes) = match format {
        Format::LibreTv => parse_libretv(text).map(|s| (s, Vec::new()))?,
        Format::LunaTv => parse_lunatv(text).map(|s| (s, Vec::new()))?,
        Format::TvBox => parse_tvbox(text)?,
        Format::Plain => (parse_plain(text), Vec::new()),
    };
    if sources.is_empty() {
        // A seed silently yielding nothing usually means a format
        // drift upstream; surface it in the refresh log.
        notes.push("parsed 0 sources".to_owned());
    }
    Ok((sources, notes))
}

/// Upstream adult flag, spelled `isAdult` (`LibreTV`) or `is_adult`
/// (`LunaTV` forks); accept both everywhere.
fn explicit_adult(value: &Value) -> bool {
    value
        .get("isAdult")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || value
            .get("is_adult")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

fn json_value(text: &str) -> Result<Value, String> {
    serde_json::from_str(text)
        .or_else(|_| json5::from_str(text))
        .map_err(|e| format!("invalid JSON/JSON5: {e}"))
}

fn raw(name: &str, api: &str, explicit_adult: bool) -> Option<RawSource> {
    let api = api.trim();
    let relative = api.starts_with("./") || api.starts_with("../") || api.starts_with('/');
    if !(api.starts_with("http://") || api.starts_with("https://") || relative) {
        return None;
    }
    let name = name.trim();
    Some(RawSource {
        name: if name.is_empty() {
            api.to_owned()
        } else {
            name.to_owned()
        },
        api_url: api.to_owned(),
        explicit_adult: explicit_adult || name.contains('🔞'),
        detail_url: None,
        site_type: None,
    })
}

fn parse_libretv(text: &str) -> Result<Vec<RawSource>, String> {
    let value = json_value(text)?;
    let sources = value
        .get("sources")
        .and_then(Value::as_array)
        .ok_or("libretv: missing sources[]")?;
    Ok(sources
        .iter()
        .filter_map(|s| {
            // Official LibreTV SourceList uses `url`; some forks use
            // `api`. Accept both, `url` first.
            let api = s
                .get("url")
                .and_then(Value::as_str)
                .or_else(|| s.get("api").and_then(Value::as_str))?;
            let mut source = raw(s.get("name")?.as_str()?, api, explicit_adult(s))?;
            source.detail_url = s
                .get("detail")
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .map(str::to_owned);
            Some(source)
        })
        .collect())
}

fn parse_lunatv(text: &str) -> Result<Vec<RawSource>, String> {
    let trimmed = text.trim();
    // Base58 decode is O(n^2); a LunaTV document is small by nature.
    if trimmed.len() > 256 * 1024 {
        return Err("lunatv: payload over 256 KiB cap".to_owned());
    }
    let json = if trimmed.starts_with('{') {
        trimmed.to_owned()
    } else {
        // Base58-wrapped UTF-8 JSON: {cache_time, api_site:{key:{name,api,detail}}}
        let bytes = base58_decode(trimmed).ok_or("lunatv: invalid base58")?;
        String::from_utf8(bytes).map_err(|_| "lunatv: base58 payload is not UTF-8".to_owned())?
    };
    let value = json_value(&json)?;
    let api_site = value
        .get("api_site")
        .and_then(Value::as_object)
        .ok_or("lunatv: missing api_site{}")?;
    Ok(api_site
        .values()
        .filter_map(|s| {
            let mut source = raw(
                s.get("name")?.as_str()?,
                s.get("api")?.as_str()?,
                explicit_adult(s),
            )?;
            source.detail_url = s
                .get("detail")
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .map(str::to_owned);
            Some(source)
        })
        .collect())
}

fn parse_tvbox(text: &str) -> Result<(Vec<RawSource>, Vec<String>), String> {
    let value = json_value(text)?;
    let sites = value
        .get("sites")
        .and_then(Value::as_array)
        .ok_or("tvbox: missing sites[]")?;
    let mut notes = Vec::new();
    let mut out = Vec::new();
    for site in sites {
        let site_type = site.get("type").and_then(Value::as_i64);
        if site_type == Some(3) {
            // Spider-jar site: never downloaded or executed.
            notes.push(format!(
                "skipped type-3 spider site {}",
                site.get("name").and_then(Value::as_str).unwrap_or("?")
            ));
            continue;
        }
        if let (Some(name), Some(api)) = (
            site.get("name").and_then(Value::as_str),
            site.get("api").and_then(Value::as_str),
        ) && let Some(mut source) = raw(name, api, explicit_adult(site))
        {
            source.site_type = site_type;
            out.push(source);
        }
    }
    Ok((out, notes))
}

fn parse_plain(text: &str) -> Vec<RawSource> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(start) = line.find("http") else {
            continue;
        };
        let url: String = line[start..]
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, '|' | ')' | ']' | '"' | '\''))
            .collect();
        // Name: first table cell, or text before a comma/space separator.
        let before = line[..start].trim_matches(['|', ' ', '-', '*']);
        let name = before
            .split(['|', ',', '，'])
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches(['[', ']']);
        if let Some(source) = raw(name, &url, false) {
            out.push(source);
        }
    }
    out
}

const BASE58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Decode standard Base58 (Bitcoin alphabet).
#[must_use]
pub fn base58_decode(input: &str) -> Option<Vec<u8>> {
    let mut bytes: Vec<u8> = Vec::new();
    for ch in input.trim().bytes() {
        let mut carry = u32::try_from(BASE58_ALPHABET.iter().position(|&c| c == ch)?).ok()?;
        for byte in &mut bytes {
            carry += 58 * u32::from(*byte);
            *byte = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let leading = input.trim().bytes().take_while(|&c| c == b'1').count();
    bytes.reverse();
    let mut out = vec![0u8; leading];
    out.extend(bytes);
    Some(out)
}

/// Encode standard Base58 (Bitcoin alphabet).
#[must_use]
pub fn base58_encode(input: &[u8]) -> String {
    let mut digits: Vec<u8> = Vec::new();
    for &byte in input {
        let mut carry = u32::from(byte);
        for digit in &mut digits {
            carry += 256 * u32::from(*digit);
            *digit = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let leading = input.iter().take_while(|&&b| b == 0).count();
    let mut out = "1".repeat(leading);
    out.extend(
        digits
            .iter()
            .rev()
            .map(|&d| BASE58_ALPHABET[d as usize] as char),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libretv_sources() {
        let text = r#"{"sources":[
            {"name":"甲","api":"https://a.invalid/api","isAdult":false},
            {"name":"🔞乙","api":"https://b.invalid/api"},
            {"name":"bad","api":"ftp://c.invalid"}
        ],"liveSources":[]}"#;
        let sources = parse(Format::LibreTv, text).unwrap();
        assert_eq!(sources.len(), 2);
        assert!(!sources[0].explicit_adult);
        assert!(sources[1].explicit_adult);
    }

    #[test]
    fn libretv_official_url_field_and_is_adult() {
        let text = r#"{"sources":[
            {"name":"甲","url":"https://a.invalid/api"},
            {"name":"乙","url":"https://b.invalid/api","is_adult":true},
            {"name":"丙","api":"https://c.invalid/api","isAdult":true}
        ]}"#;
        let sources = parse(Format::LibreTv, text).unwrap();
        assert_eq!(sources.len(), 3);
        assert!(!sources[0].explicit_adult);
        assert!(sources[1].explicit_adult);
        assert!(sources[2].explicit_adult);
    }

    #[test]
    fn lunatv_is_adult_flag() {
        let text = r#"{"api_site":{
            "k1":{"name":"甲","api":"https://a.invalid/api"},
            "k2":{"name":"乙","api":"https://b.invalid/api","is_adult":true}
        }}"#;
        let sources = parse(Format::LunaTv, text).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources.iter().filter(|s| s.explicit_adult).count(), 1);
    }

    #[test]
    fn zero_sources_produce_a_note() {
        let (sources, notes) = parse_detailed(Format::LibreTv, r#"{"sources":[]}"#).unwrap();
        assert_eq!(sources.len(), 0);
        assert!(notes.iter().any(|n| n.contains("parsed 0 sources")));
    }

    #[test]
    fn lunatv_base58_roundtrip() {
        let json = r#"{"cache_time":7200,"api_site":{"k1":{"name":"甲","api":"https://a.invalid/api","detail":"https://a.invalid"}}}"#;
        let encoded = base58_encode(json.as_bytes());
        let sources = parse(Format::LunaTv, &encoded).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].api_url, "https://a.invalid/api");
        assert_eq!(base58_decode(&encoded).unwrap(), json.as_bytes());
    }

    #[test]
    fn tvbox_skips_spider_sites_and_reads_json5() {
        // JSON5: unquoted keys, trailing comma, comment.
        let text = r"{sites:[
            {name:'甲',api:'https://a.invalid/api',type:1},
            {name:'spider',api:'csp_X',type:3}, // jar site
        ]}";
        let sources = parse(Format::TvBox, text).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].name, "甲");
    }

    proptest::proptest! {
        #[test]
        fn parse_never_panics(text in ".*") {
            for format in [Format::LibreTv, Format::LunaTv, Format::TvBox, Format::Plain] {
                let _ = parse(format, &text);
            }
        }
    }

    #[test]
    fn plain_and_markdown_table() {
        let text = "| 甲 | https://a.invalid/api |\n乙,https://b.invalid/api\nhttps://c.invalid/api\nno url here";
        let sources = parse(Format::Plain, text).unwrap();
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0].name, "甲");
        assert_eq!(sources[1].name, "乙");
    }
}
