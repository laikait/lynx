//! Time-based one-time passwords, RFC 6238: the six digits an authenticator app
//! shows. HMAC-SHA1, six digits and thirty seconds, which is what every app does
//! without being told. A code from the step before or after counts too, for a
//! phone whose clock is a little out and a person who types slowly.

use hmac::{Hmac, KeyInit, Mac};
use lynx_core::{Error, Result};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use sha1::Sha1;
use subtle::ConstantTimeEq;

/// Seconds a code is shown for.
pub const PERIOD: u64 = 30;
const DIGITS: u32 = 6;
// Steps either side of now that still count.
const WINDOW: u64 = 1;
const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
// What a URI label needs left alone.
const LABEL: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

/// A new secret: 160 random bits as Base32, as RFC 4226 recommends.
pub fn generate_secret() -> Result<String> {
    let mut bytes = [0; 20];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(base32_encode(&bytes))
}

/// The code for a moment, in seconds since 1970. `None` if the secret is not
/// Base32.
pub fn code(secret: &str, time: u64) -> Option<String> {
    Some(code_at(&base32_decode(secret)?, time / PERIOD))
}

/// The time step a code belongs to, if it is right for `time` and the step is
/// later than `after`. The caller keeps the step and passes it back, so that a
/// code works once.
pub fn verify(secret: &str, code: &str, after: Option<u64>, time: u64) -> Option<u64> {
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    if code.len() != DIGITS as usize || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let key = base32_decode(secret)?;
    let now = time / PERIOD;
    let mut matched = None;
    // Every step is worked out, match or not, so that how long this takes says
    // nothing about which one matched.
    for step in now.saturating_sub(WINDOW)..=now + WINDOW {
        let right = bool::from(code_at(&key, step).as_bytes().ct_eq(code.as_bytes()));
        if right && after.is_none_or(|after| step > after) {
            matched.get_or_insert(step);
        }
    }
    matched
}

/// What an authenticator app scans: `account` is how it labels the entry, and
/// `issuer` is the application's name.
pub fn uri(secret: &str, account: &str, issuer: &str) -> String {
    let encode = |text| utf8_percent_encode(text, LABEL).to_string();
    format!(
        "otpauth://totp/{}:{}?secret={secret}&issuer={}&algorithm=SHA1&digits={DIGITS}&period={PERIOD}",
        encode(issuer),
        encode(account),
        encode(issuer)
    )
}

pub fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 8 / 5 + 1);
    let (mut buffer, mut bits) = (0u32, 0);
    for byte in bytes {
        buffer = buffer << 8 | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[(buffer >> bits & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[(buffer << (5 - bits) & 31) as usize] as char);
    }
    out
}

/// `None` for anything that is not Base32. Spaces, dashes and case are ignored,
/// as apps show a secret in groups.
pub fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    let (mut buffer, mut bits) = (0u32, 0);
    for char in text.trim_end_matches('=').chars() {
        if char.is_whitespace() || char == '-' {
            continue;
        }
        let value = ALPHABET.iter().position(|a| *a as char == char.to_ascii_uppercase())?;
        buffer = buffer << 5 | value as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits & 255) as u8);
        }
    }
    Some(out)
}

// RFC 4226's HOTP at a counter.
fn code_at(key: &[u8], counter: u64) -> String {
    // Any key length is allowed, so this cannot fail.
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(key).expect("HMAC takes keys of any length");
    mac.update(&counter.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let value = u32::from_be_bytes([
        hash[offset] & 0x7f,
        hash[offset + 1],
        hash[offset + 2],
        hash[offset + 3],
    ]);
    format!("{:0width$}", value % 10u32.pow(DIGITS), width = DIGITS as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 6238, appendix B: the ASCII key "12345678901234567890", shortened here
    // from eight digits to six.
    const SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    #[test]
    fn the_rfc_codes_come_out() {
        for (time, expected) in [
            (59, "287082"),
            (1_111_111_109, "081804"),
            (1_111_111_111, "050471"),
            (1_234_567_890, "005924"),
            (2_000_000_000, "279037"),
            (20_000_000_000, "353130"),
        ] {
            assert_eq!(code(SECRET, time).unwrap(), expected, "{time}");
        }
    }

    #[test]
    fn base32_goes_both_ways_and_takes_what_apps_show() {
        assert_eq!(base32_encode(b"12345678901234567890"), SECRET);
        assert_eq!(base32_decode(SECRET).unwrap(), b"12345678901234567890");
        assert_eq!(base32_decode("gezd gnbv-GY3T").unwrap(), b"1234567");
        assert_eq!(base32_encode(b"foobar"), "MZXW6YTBOI");
        assert!(base32_decode("GEZ1").is_none() && base32_decode("GEZ!").is_none());
        assert_eq!(base32_decode("").unwrap(), b"");
        let secret = generate_secret().unwrap();
        assert!(secret.len() == 32 && base32_decode(&secret).unwrap().len() == 20);
    }

    #[test]
    fn a_code_counts_a_step_either_side_of_now_and_only_once() {
        let at = 1_111_111_111; // the step of 050471
        let step = at / PERIOD;
        assert_eq!(verify(SECRET, "050471", None, at), Some(step));
        assert_eq!(verify(SECRET, " 050 471 ", None, at), Some(step));
        assert_eq!(verify(SECRET, "050471", None, at + PERIOD), Some(step));
        assert_eq!(verify(SECRET, "050471", None, at - PERIOD), Some(step));
        assert_eq!(verify(SECRET, "050471", None, at + 2 * PERIOD), None);
        assert_eq!(verify(SECRET, "050471", None, at - 2 * PERIOD), None);
        // Used: this step and earlier ones are over.
        assert_eq!(verify(SECRET, "050471", Some(step), at), None);
        assert_eq!(verify(SECRET, "050471", Some(step + 1), at), None);
        assert_eq!(verify(SECRET, "050471", Some(step - 1), at), Some(step));
    }

    #[test]
    fn what_is_not_a_code_is_refused() {
        for bad in ["", "05047", "0504711", "05047a", "０５０４７１", "050-471"] {
            assert_eq!(verify(SECRET, bad, None, 1_111_111_111), None, "{bad:?}");
        }
        assert_eq!(verify("not base32!", "050471", None, 1_111_111_111), None);
        assert_eq!(verify(SECRET, "050471", None, 0), None);
    }

    #[test]
    fn the_uri_is_what_apps_read() {
        assert_eq!(
            uri("ABC234", "ada@example.test", "My App"),
            "otpauth://totp/My%20App:ada%40example.test?secret=ABC234&issuer=My%20App&algorithm=SHA1&digits=6&period=30"
        );
    }
}
