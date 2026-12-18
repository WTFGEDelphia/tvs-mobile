//! Unpack preprocessing for dirty TVBox-style payloads.
//!
//! Dispatch order follows the `FongMi` decoder and the order itself is the
//! logic: strict JSON first, then `**` base64 (image steganography — a
//! real JPEG with `**` + base64 config appended, so image magic must not
//! short-circuit before the base64 check), then `2423` AES-CBC
//! with the key embedded in the payload. BOM and gzip are handled before
//! dispatch. Spider jars are never downloaded or executed anywhere in
//! this crate.

use std::io::Read;

use base64::{Engine as _, engine::general_purpose::STANDARD};

/// Maximum accepted payload size after each unpack step.
pub const MAX_PAYLOAD: usize = 8 * 1024 * 1024;

/// Unpack a raw payload into config text.
///
/// # Errors
/// Returns a message for oversized or undecodable payloads.
pub fn unpack(raw: &[u8]) -> Result<String, String> {
    if raw.len() > MAX_PAYLOAD {
        return Err("payload too large".to_owned());
    }
    let raw = strip_bom(raw);
    let raw = gunzip_maybe(raw)?;
    let text = decode_text(&raw);
    let trimmed = text.trim();

    // Strict JSON (or JSON5, checked by the parser) passes through.
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Ok(text);
    }
    // Base64 wrapper, including image steganography: take everything
    // after the last `**` marker. The decoded text must look like a
    // config (JSON or a 2423 AES payload); otherwise this was probably
    // Markdown bold text and the original payload stands. FongMi chains
    // the steps: base64 first, then the 2423 check on the result.
    if let Some(idx) = text.rfind("**") {
        let encoded: String = text[idx + 2..]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if let Ok(decoded) = STANDARD.decode(&encoded)
            && let Ok(decoded) = finish(&decoded)
        {
            let inner = decoded.trim();
            if inner.starts_with('{') {
                return Ok(decoded);
            }
            if inner.starts_with("2423") {
                return aes_unpack(inner);
            }
        }
        return Ok(text);
    }
    // AES-CBC wrapper: hex payload starting with 2423 ("$#").
    if trimmed.starts_with("2423") {
        return aes_unpack(trimmed);
    }
    // Plain base64 of the whole document.
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() > 64
        && let Ok(decoded) = STANDARD.decode(&compact)
        && let Ok(s) = String::from_utf8(decoded)
        && s.trim_start().starts_with('{')
    {
        return Ok(s);
    }
    Ok(text)
}

fn finish(decoded: &[u8]) -> Result<String, String> {
    if decoded.len() > MAX_PAYLOAD {
        return Err("unpacked payload too large".to_owned());
    }
    Ok(decode_text(decoded))
}

/// UTF-8 when valid, GBK otherwise (plenty of CMS configs are GBK).
fn decode_text(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(text) => text.to_owned(),
        Err(_) => encoding_rs::GBK.decode(raw).0.into_owned(),
    }
}

fn strip_bom(raw: &[u8]) -> &[u8] {
    raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw)
}

fn gunzip_maybe(raw: &[u8]) -> Result<Vec<u8>, String> {
    if raw.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(raw)
            .take(MAX_PAYLOAD as u64 + 1)
            .read_to_end(&mut out)
            .map_err(|e| format!("gzip payload: {e}"))?;
        if out.len() > MAX_PAYLOAD {
            return Err("gzip payload too large".to_owned());
        }
        Ok(out)
    } else {
        Ok(raw.to_vec())
    }
}

/// `FongMi` AES format (Decoder.cbc): the whole payload is hex. Decoded
/// and lowercased, the key sits between `$#` and `#$`, padded with `0`
/// to 16 chars; the IV is the last 13 chars of the decoded string,
/// padded the same way. The ciphertext is hex, located after the `2324`
/// marker and before the last 26 hex chars. AES-128-CBC, PKCS5 padding.
/// Format compatibility, not security — the key travels with the payload.
fn aes_unpack(hex: &str) -> Result<String, String> {
    use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};

    let hex: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
    if !hex.is_ascii() {
        return Err("aes payload is not ascii hex".to_owned());
    }
    // Byte-wise (latin-1 style): malformed payloads must error, not
    // panic on a char boundary.
    let mut decoded = hex_decode(&hex).ok_or("aes payload is not hex")?;
    decoded.make_ascii_lowercase();
    let find = |needle: &[u8], from: usize| {
        decoded[from..]
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|i| from + i)
    };
    let key_start = find(b"$#", 0).ok_or("aes payload has no key")? + 2;
    let key_end = find(b"#$", key_start).ok_or("aes payload has no key terminator")?;
    let key = pad_end(&decoded[key_start..key_end]);
    if decoded.len() < 13 {
        return Err("aes payload too short for IV".to_owned());
    }
    let iv = pad_end(&decoded[decoded.len() - 13..]);
    let cipher_start = hex
        .find("2324")
        .map(|i| i + 4)
        .ok_or("aes payload has no ciphertext marker")?;
    let cipher_end = hex.len().checked_sub(26).ok_or("aes payload too short")?;
    if cipher_start >= cipher_end {
        return Err("aes ciphertext is empty".to_owned());
    }
    let mut buf = hex_decode(&hex[cipher_start..cipher_end]).ok_or("aes ciphertext is not hex")?;
    let plain = cbc::Decryptor::<aes::Aes128>::new((&key).into(), (&iv).into())
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| "aes decryption failed".to_owned())?;
    Ok(decode_text(plain))
}

fn pad_end(value: &[u8]) -> [u8; 16] {
    let mut out = [b'0'; 16];
    let n = value.len().min(16);
    out[..n].copy_from_slice(&value[..n]);
    out
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    // Byte-wise: slicing a &str at byte offsets panics inside multibyte
    // chars, and from_str_radix would accept "+f" as hex.
    let digits: Vec<u8> = hex.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !digits.len().is_multiple_of(2) {
        return None;
    }
    let value = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Some(value(pair[0])? * 16 + value(pair[1])?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const CONFIG: &str = r#"{"sites":[{"name":"a","api":"https://example.invalid/api"}]}"#;

    #[test]
    fn strict_json_passes_through() {
        assert_eq!(unpack(CONFIG.as_bytes()).unwrap(), CONFIG);
    }

    #[test]
    fn bom_and_gzip() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(CONFIG.as_bytes()).unwrap();
        let gz = gz.finish().unwrap();
        assert_eq!(unpack(&gz).unwrap(), CONFIG);
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(CONFIG.as_bytes());
        assert_eq!(unpack(&bom).unwrap(), CONFIG);
    }

    #[test]
    fn image_steganography_base64() {
        // Fake JPEG header bytes, then ** + base64 config.
        let mut payload = vec![0xFF, 0xD8, 0xFF, 0xE0];
        payload.extend_from_slice(b"not really a jpeg **");
        payload.extend_from_slice(STANDARD.encode(CONFIG).as_bytes());
        assert_eq!(unpack(&payload).unwrap(), CONFIG);
    }

    /// Build a payload in the real `FongMi` format: hex of
    /// `$#<key>#$` + hex ciphertext + hex of the 13-char IV tail.
    fn fongmi_aes_payload() -> String {
        use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
        let key = pad_end(b"mykey");
        let iv_tail = "ivstring12345"; // 13 chars
        let iv = pad_end(iv_tail.as_bytes());
        let mut buf = vec![0u8; CONFIG.len() + 16];
        buf[..CONFIG.len()].copy_from_slice(CONFIG.as_bytes());
        let cipher = cbc::Encryptor::<aes::Aes128>::new((&key).into(), (&iv).into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, CONFIG.len())
            .unwrap();
        let hex = |bytes: &[u8]| {
            bytes.iter().fold(String::new(), |mut acc, b| {
                use std::fmt::Write as _;
                let _ = write!(acc, "{b:02x}");
                acc
            })
        };
        format!(
            "{}{}{}",
            hex(b"$#mykey#$"),
            hex(cipher),
            hex(iv_tail.as_bytes())
        )
    }

    #[test]
    fn aes_fongmi_format() {
        let payload = fongmi_aes_payload();
        assert!(payload.starts_with("2423"));
        assert_eq!(unpack(payload.as_bytes()).unwrap(), CONFIG);
    }

    #[test]
    fn base64_chains_into_aes() {
        let payload = format!("**{}", STANDARD.encode(fongmi_aes_payload()));
        assert_eq!(unpack(payload.as_bytes()).unwrap(), CONFIG);
    }

    proptest::proptest! {
        #[test]
        fn unpack_never_panics(data in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..4096)) {
            let _ = unpack(&data);
        }

        #[test]
        fn aes_shaped_garbage_never_panics(tail in "[0-9a-f]{0,200}") {
            let _ = unpack(format!("2423{tail}").as_bytes());
        }

        #[test]
        fn aes_prefix_arbitrary_text_never_panics(tail in ".*") {
            let _ = unpack(format!("2423{tail}").as_bytes());
        }
    }

    #[test]
    fn markdown_bold_is_not_unpacked() {
        let text = "| 甲 | https://a.invalid/api | **bold**";
        assert_eq!(unpack(text.as_bytes()).unwrap(), text);
        let trailing = "name,https://a.invalid/api **";
        assert_eq!(unpack(trailing.as_bytes()).unwrap(), trailing);
    }
}
