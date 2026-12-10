//! SimpleX sends browser SDP and candidate JSON in LZString Base64 form.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const MAX_ENCODED: usize = 48 * 1024;
const MAX_DECODED: usize = 96 * 1024;
const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

#[derive(Serialize, Deserialize)]
pub(super) struct Description {
    #[serde(rename = "type")]
    pub kind: String,
    pub sdp: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Candidate {
    pub candidate: String,
    pub sdp_mid: Option<String>,
    pub sdp_m_line_index: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username_fragment: Option<String>,
}

pub(super) fn encode(value: &impl Serialize) -> Result<String> {
    let json = serde_json::to_string(value)?;
    ensure!(json.len() <= MAX_DECODED, "simplex_signal_size_limit");
    let mut encoded = lz_str::compress_to_base64(json.as_str());
    // lz-str 0.2.1 adds one extra '=' when padding is needed.
    if encoded.len() % 4 == 1 && encoded.ends_with('=') {
        encoded.pop();
    }
    ensure!(encoded.len() <= MAX_ENCODED, "simplex_signal_size_limit");
    Ok(encoded)
}

pub(super) fn decode<T: DeserializeOwned>(encoded: &str) -> Result<T> {
    ensure!(encoded.len() <= MAX_ENCODED, "simplex_signal_size_limit");
    let data = encoded.trim_end_matches('=');
    ensure!(
        encoded.len() - data.len() <= 3,
        "simplex_signal_invalid_padding"
    );
    let symbols = data
        .bytes()
        .map(|byte| ALPHABET.iter().position(|&b| b == byte).map(|n| n as u8))
        .collect::<Option<Vec<_>>>()
        .context("simplex_signal_invalid_base64")?;
    let decoded = expand(&symbols).context("simplex_signal_invalid_compression")?;
    let json = String::from_utf16(&decoded).context("simplex_signal_invalid_utf16")?;
    serde_json::from_str(&json).context("simplex_signal_invalid_json")
}

struct Bits<'a> {
    symbols: &'a [u8],
    offset: usize,
}

impl Bits<'_> {
    fn read(&mut self, width: usize) -> Option<usize> {
        let mut code = 0;
        for i in 0..width {
            let symbol = *self.symbols.get(self.offset / 6)?;
            code |= usize::from((symbol >> (5 - self.offset % 6)) & 1) << i;
            self.offset += 1;
        }
        Some(code)
    }
}

fn expand(symbols: &[u8]) -> Option<Vec<u16>> {
    let mut bits = Bits { symbols, offset: 0 };
    // Dictionary entries refer to already emitted words by span. This keeps
    // memory proportional to the bounded output even for highly repetitive input.
    let mut words = vec![(0, 0); 3];
    let first = match bits.read(2)? {
        0 => bits.read(8)? as u16,
        1 => bits.read(16)? as u16,
        2 => return Some(Vec::new()),
        _ => return None,
    };
    let mut output = vec![first];
    words.push((0, 1));
    let mut previous = (0, 1);
    let mut width = 3;
    let mut remaining = 4;
    loop {
        let mut code = bits.read(width)?;
        if code == 2 {
            return Some(output);
        }
        // A literal can be written directly as the next output word.
        let literal = match code {
            0 | 1 => {
                let value = bits.read(if code == 0 { 8 } else { 16 })? as u16;
                code = words.len();
                words.push((output.len(), 1));
                remaining -= 1;
                Some(value)
            }
            _ => None,
        };
        if remaining == 0 {
            remaining = 1 << width;
            width += 1;
        }
        let next = output.len();
        let size = if let Some(value) = literal {
            if next == MAX_DECODED {
                return None;
            }
            output.push(value);
            1
        } else {
            if code < 3 || code > words.len() {
                return None;
            }
            let special = code == words.len();
            let (start, len) = if special { previous } else { words[code] };
            if next + len + usize::from(special) > MAX_DECODED {
                return None;
            }
            output.extend_from_within(start..start + len);
            if special {
                output.push(output[start]);
            }
            len + usize::from(special)
        };
        // Consecutive output spans form the old word plus the new first unit.
        words.push((previous.0, previous.1 + 1));
        previous = (next, size);
        remaining -= 1;
        if remaining == 0 {
            remaining = 1 << width;
            width += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn round_trips_browser_signaling_and_utf16() {
        for value in [
            json!({"type":"answer", "sdp":"v=0\r\na=group:BUNDLE 0\r\n"}),
            json!([{"candidate":"candidate:4 1 udp 99 192.0.2.10 5000 typ relay", "sdpMid":"0"}]),
            json!({"unicode":"\u{1f9ea}".repeat(5000)}),
        ] {
            let encoded = encode(&value).unwrap();
            assert_eq!(decode::<Value>(&encoded).unwrap(), value);
        }
    }

    #[test]
    fn refuses_excessive_expansion_and_malformed_signaling() {
        let encoded = lz_str::compress_to_base64("a".repeat(MAX_DECODED + 1).as_str());
        assert!(encoded.len() < MAX_ENCODED);
        assert!(decode::<Value>(&encoded).is_err());
        for data in ["!", "====", "x", "aaa==="] {
            assert!(decode::<Value>(data).is_err());
        }
    }

    #[test]
    fn expansion_matches_reference_for_varied_dictionary_growth() {
        for n in [1, 3, 15, 63, 255, 1023, 4095] {
            let units: String = (0..n)
                .map(|i| char::from_u32(32 + (i * 29 + i * i / 13) % 700).unwrap())
                .collect();
            let value = json!(units);
            let encoded = encode(&value).unwrap();
            assert_eq!(decode::<Value>(&encoded).unwrap(), value);
        }
    }
}
