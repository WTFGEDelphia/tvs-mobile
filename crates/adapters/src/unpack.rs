//! Unpack preprocessing for dirty TVBox-style payloads.
//!
//! Dispatch order follows the `FongMi` decoder and the order itself is the
//! logic: strict JSON first, then `**` base64 (image steganography — a
//! real JPEG with `**` + base64 config appended, so image magic must not
//! short-circuit before the base64 check), then `2423`/`2324` AES-CBC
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
    let text = String::from_utf8_lossy(&raw).into_owned();
    let trimmed = text.trim();

    // Strict JSON (or JSON5, checked by the parser) passes through.
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Ok(text);
    }
    // Base64 wrapper, including image steganography: take everything
    // after the last `**` marker.
    if let Some(idx) = text.rfind("**") {
        let encoded: String = text[idx + 2..]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if let Ok(decoded) = STANDARD.decode(&encoded) {
            return finish(decoded);
        }
    }
    // AES-CBC wrapper: hex payload starting with 2423 ("$#") or 2324.
    if trimmed.starts_with("2423") || trimmed.starts_with("2324") {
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

fn finish(decoded: Vec<u8>) -> Result<String, String> {
    if decoded.len() > MAX_PAYLOAD {
        return Err("unpacked payload too large".to_owned());
    }
    String::from_utf8(decoded).map_err(|_| "unpacked payload is not UTF-8".to_owned())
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

/// `FongMi` AES format: the payload is hex; decoded it reads
/// `$#<key>#$<base64 ciphertext>` (or the mirrored marker order), and the
/// cipher is AES-128-CBC with PKCS7 padding and the key as IV. This is
/// format compatibility, not security — the key travels with the payload.
fn aes_unpack(hex: &str) -> Result<String, String> {
    use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};

    let bytes = hex_decode(hex).ok_or("aes payload is not hex")?;
    let text = String::from_utf8(bytes).map_err(|_| "aes payload is not UTF-8".to_owned())?;
    let (key, encoded) = extract_key(&text).ok_or("aes payload has no embedded key")?;
    if key.len() != 16 {
        return Err("aes key is not 16 bytes".to_owned());
    }
    let mut buf = STANDARD
        .decode(encoded.trim())
        .map_err(|_| "aes ciphertext is not base64".to_owned())?;
    let plain = cbc::Decryptor::<aes::Aes128>::new(key.as_bytes().into(), key.as_bytes().into())
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| "aes decryption failed".to_owned())?;
    String::from_utf8(plain.to_vec()).map_err(|_| "aes plaintext is not UTF-8".to_owned())
}

fn extract_key(text: &str) -> Option<(&str, &str)> {
    // $#key#$ciphertext  or  #$key$#ciphertext
    for (open, close) in [("$#", "#$"), ("#$", "$#")] {
        if let Some(rest) = text.strip_prefix(open)
            && let Some(end) = rest.find(close)
        {
            return Some((&rest[..end], &rest[end + close.len()..]));
        }
    }
    None
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    let hex: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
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

    #[test]
    fn aes_embedded_key() {
        use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
        let key = "0123456789abcdef";
        let mut buf = vec![0u8; CONFIG.len() + 16];
        buf[..CONFIG.len()].copy_from_slice(CONFIG.as_bytes());
        let cipher =
            cbc::Encryptor::<aes::Aes128>::new(key.as_bytes().into(), key.as_bytes().into())
                .encrypt_padded_mut::<Pkcs7>(&mut buf, CONFIG.len())
                .unwrap();
        let inner = format!("$#{key}#${}", STANDARD.encode(cipher));
        let hex: String = inner.bytes().fold(String::new(), |mut acc, b| {
            use std::fmt::Write as _;
            let _ = write!(acc, "{b:02x}");
            acc
        });
        assert!(hex.starts_with("2423"));
        assert_eq!(unpack(hex.as_bytes()).unwrap(), CONFIG);
    }
}
