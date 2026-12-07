use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use idevice::remote_pairing::RpPairingFile;
use serde::Deserialize;

/// Loads an [`RpPairingFile`] from raw bytes.
///
/// Supports:
/// 1. Standard Apple XML or binary plist (`public_key`, `private_key`, `identifier`, optional `alt_irk`).
/// 2. JSON object with the same keys (base64 or hex strings, or byte arrays for key material).
/// 3. Base64-encoded plist text (e.g. pasted from a secure form).
pub fn parse_pairing_bytes(raw: &[u8]) -> Result<RpPairingFile, String> {
    let trimmed = trim_ascii_whitespace(raw);
    if trimmed.is_empty() {
        return Err("pairing file is empty".into());
    }

    // 1. Direct plist (XML or binary bplist00)
    if let Ok(pf) = RpPairingFile::from_bytes(trimmed) {
        return Ok(pf);
    }

    // 2. JSON representation
    if trimmed.starts_with(b"{") {
        return parse_pairing_json(trimmed);
    }

    // 3. Base64-encoded plist (strip embedded whitespace/newlines)
    let compact: Vec<u8> = trimmed
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if let Ok(decoded) = B64.decode(&compact) {
        if let Ok(pf) = RpPairingFile::from_bytes(&decoded) {
            return Ok(pf);
        }
        if decoded.starts_with(b"{") {
            return parse_pairing_json(&decoded);
        }
    }

    Err("unrecognized RpPairingFile format (expected XML/binary plist or JSON with public_key, private_key, identifier)".into())
}

#[derive(Deserialize)]
#[serde(untagged)]
enum KeyMaterial {
    Text(String),
    Bytes(Vec<u8>),
}

impl KeyMaterial {
    fn decode(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::Bytes(b) => Ok(b.clone()),
            Self::Text(s) => {
                let s = s.trim();
                // Try hex first if length is even and all hex digits (e.g. 64 hex chars = 32 bytes)
                if s.len() >= 32 && s.len() % 2 == 0 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                    let mut out = Vec::with_capacity(s.len() / 2);
                    for pair in s.as_bytes().chunks_exact(2) {
                        let hex = std::str::from_utf8(pair).map_err(|e| e.to_string())?;
                        let v = u8::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                        out.push(v);
                    }
                    return Ok(out);
                }
                B64.decode(s).map_err(|e| format!("invalid base64 key: {e}"))
            }
        }
    }
}

#[derive(Deserialize)]
struct JsonPairing {
    public_key: KeyMaterial,
    private_key: KeyMaterial,
    identifier: String,
    #[serde(default)]
    alt_irk: Option<KeyMaterial>,
}

fn parse_pairing_json(raw: &[u8]) -> Result<RpPairingFile, String> {
    let jp: JsonPairing =
        serde_json::from_slice(raw).map_err(|e| format!("invalid JSON pairing record: {e}"))?;
    let pub_bytes = jp.public_key.decode()?;
    let priv_bytes = jp.private_key.decode()?;
    let mut dict = plist::Dictionary::new();
    dict.insert("public_key".into(), plist::Value::Data(pub_bytes));
    dict.insert("private_key".into(), plist::Value::Data(priv_bytes));
    dict.insert(
        "identifier".into(),
        plist::Value::String(jp.identifier.trim().to_string()),
    );
    if let Some(irk) = jp.alt_irk {
        dict.insert("alt_irk".into(), plist::Value::Data(irk.decode()?));
    }
    let mut xml = Vec::new();
    plist::to_writer_xml(&mut xml, &plist::Value::Dictionary(dict))
        .map_err(|e| format!("serialize plist: {e}"))?;
    RpPairingFile::from_bytes(&xml).map_err(|e| format!("invalid pairing keys: {e}"))
}

fn trim_ascii_whitespace(mut s: &[u8]) -> &[u8] {
    while let Some((first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = s.split_last() {
        if last.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

/// Parses comma-separated endpoints (`host:port`, `[ipv6]:port`, or bare `host` defaulting to `49152`).
pub fn parse_endpoints(raw: &str) -> Vec<(String, u16)> {
    const DEFAULT_PORT: u16 = 49152;
    let mut out = Vec::new();
    for item in raw.split(',') {
        let s = item.trim();
        if s.is_empty() {
            continue;
        }
        if let Some(rest) = s.strip_prefix('[') {
            if let Some((host, after)) = rest.split_once(']') {
                let port = after
                    .strip_prefix(':')
                    .and_then(|p| p.parse::<u16>().ok())
                    .unwrap_or(DEFAULT_PORT);
                if !host.is_empty() {
                    out.push((host.to_string(), port));
                }
            }
            continue;
        }
        // Raw IPv6 without brackets (more than one colon)
        if s.matches(':').count() > 1 {
            out.push((s.to_string(), DEFAULT_PORT));
            continue;
        }
        if let Some((host, port_s)) = s.rsplit_once(':')
            && let Ok(port) = port_s.parse::<u16>()
            && !host.is_empty()
        {
            out.push((host.to_string(), port));
            continue;
        }
        out.push((s.to_string(), DEFAULT_PORT));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_xml_json_and_b64() {
        let generated = RpPairingFile::generate("test-host");
        let xml = generated.to_bytes();
        let p1 = parse_pairing_bytes(&xml).expect("xml plist");
        assert_eq!(p1.identifier(), generated.identifier());
        assert_eq!(p1.public_key_bytes(), generated.public_key_bytes());

        let b64 = B64.encode(&xml);
        let p2 = parse_pairing_bytes(b64.as_bytes()).expect("base64 plist");
        assert_eq!(p2.identifier(), generated.identifier());

        let json_str = serde_json::json!({
            "public_key": B64.encode(generated.public_key_bytes()),
            "private_key": B64.encode(generated.private_key_bytes()),
            "identifier": generated.identifier(),
        })
        .to_string();
        let p3 = parse_pairing_bytes(json_str.as_bytes()).expect("json pairing");
        assert_eq!(p3.identifier(), generated.identifier());
        assert_eq!(p3.private_key_bytes(), generated.private_key_bytes());
    }

    #[test]
    fn parses_mixed_endpoints() {
        let eps = parse_endpoints("100.64.0.9:49152, [fd7a::1]:49153, 192.168.1.50, fd7a::2");
        assert_eq!(
            eps,
            vec![
                ("100.64.0.9".into(), 49152),
                ("fd7a::1".into(), 49153),
                ("192.168.1.50".into(), 49152),
                ("fd7a::2".into(), 49152),
            ]
        );
    }
}
