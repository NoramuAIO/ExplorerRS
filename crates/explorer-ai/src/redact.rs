//! PII and secret redaction before sending bounded summaries to cloud AI providers.

use std::borrow::Cow;

const REDACTED: &str = "[REDACTED]";

const CREDENTIAL_KEYS: &[&str] = &[
    "password",
    "passwd",
    "sifre",
    "parola",
    "token",
    "secret",
    "api_key",
    "apikey",
    "api-key",
    "access_key",
    "private_key",
];

/// Redacts API keys, PEM private key headers, credential assignments, IBANs, card numbers, and
/// Turkish ID numbers (TCKN) from `input`, returning `Cow::Borrowed` when nothing matches.
#[must_use]
pub fn redact_for_cloud(input: &str) -> Cow<'_, str> {
    let mut out: Option<String> = None;
    let mut last_copied = 0usize;
    let mut i = 0usize;
    let bytes = input.as_bytes();

    while i < bytes.len() {
        if let Some((start, end)) = match_sensitive_span(input, i) {
            let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
            buf.push_str(&input[last_copied..start]);
            buf.push_str(REDACTED);
            last_copied = end;
            i = end;
        } else {
            let ch_len = input[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&input[last_copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

fn match_sensitive_span(input: &str, pos: usize) -> Option<(usize, usize)> {
    let rest = &input[pos..];

    if rest.starts_with("-----BEGIN ")
        && let Some(end) = match_pem_block(rest)
    {
        return Some((pos, pos + end));
    }

    if let Some(end) = match_api_token(rest) {
        return Some((pos, pos + end));
    }

    if is_word_boundary_before(input, pos) {
        if let Some(end) = match_tr_iban(rest) {
            return Some((pos, pos + end));
        }
        if let Some(end) = match_card_number(rest) {
            return Some((pos, pos + end));
        }
        if let Some(end) = match_tckn(rest) {
            return Some((pos, pos + end));
        }
        if let Some((val_start, val_end)) = match_credential_assignment(rest) {
            return Some((pos + val_start, pos + val_end));
        }
    }

    None
}

fn match_pem_block(rest: &str) -> Option<usize> {
    let marker = "PRIVATE KEY-----";
    let idx = rest.find(marker)?;
    // Ensure single-line header
    if rest[..idx].contains('\n') {
        return None;
    }
    let after_header = idx + marker.len();
    if let Some(end_rel) = rest[after_header..].find("-----END ") {
        let end_start = after_header + end_rel;
        if let Some(end_marker_rel) = rest[end_start..].find(marker) {
            return Some(end_start + end_marker_rel + marker.len());
        }
    }
    // Truncated PEM snippet without closing marker: redact remainder of snippet.
    Some(rest.len())
}

fn match_api_token(rest: &str) -> Option<usize> {
    let prefixes = [
        "sk-proj-",
        "sk-ant-",
        "sk-live-",
        "sk-test-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
    ];
    for prefix in prefixes {
        if let Some(after) = rest.strip_prefix(prefix) {
            let tok_len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if tok_len >= 8 {
                return Some(prefix.len() + tok_len);
            }
        }
    }

    if let Some(after) = rest.strip_prefix("sk-") {
        let tok_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .count();
        if tok_len >= 16 {
            return Some(3 + tok_len);
        }
    }

    if let Some(after) = rest.strip_prefix("AIza") {
        let tok_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .count();
        if tok_len >= 20 {
            return Some(4 + tok_len);
        }
    }

    if let Some(after) = rest.strip_prefix("Bearer ") {
        let tok_len = after
            .bytes()
            .take_while(|b| !b.is_ascii_whitespace())
            .count();
        if tok_len >= 8 {
            return Some("Bearer ".len() + tok_len);
        }
    }

    if (rest.starts_with("AKIA") || rest.starts_with("ASIA")) && rest.len() >= 20 {
        let aws_part = &rest[4..20];
        if aws_part
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && !rest
                .as_bytes()
                .get(20)
                .is_some_and(u8::is_ascii_alphanumeric)
        {
            return Some(20);
        }
    }

    None
}

fn match_tr_iban(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.len() < 26 || bytes[0] != b'T' || bytes[1] != b'R' {
        return None;
    }
    let mut digits = 0usize;
    let mut idx = 2usize;
    while idx < bytes.len() && digits < 24 {
        let b = bytes[idx];
        if b.is_ascii_digit() {
            digits += 1;
            idx += 1;
        } else if b == b' ' && digits > 0 {
            idx += 1;
        } else {
            return None;
        }
    }
    if digits == 24 && !bytes.get(idx).is_some_and(u8::is_ascii_alphanumeric) {
        Some(idx)
    } else {
        None
    }
}

fn match_card_number(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_digit) {
        return None;
    }

    // 16 digits with optional '-' or ' ' every 4 digits
    let mut digits = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() && digits < 16 {
        let b = bytes[idx];
        if b.is_ascii_digit() {
            digits += 1;
            idx += 1;
        } else if (b == b'-' || b == b' ') && digits > 0 && digits.is_multiple_of(4) {
            idx += 1;
        } else {
            return None;
        }
    }

    if digits == 16 && !bytes.get(idx).is_some_and(u8::is_ascii_digit) {
        Some(idx)
    } else {
        None
    }
}

fn match_tckn(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.len() < 11 || !matches!(bytes[0], b'1'..=b'9') {
        return None;
    }
    if bytes[..11].iter().all(u8::is_ascii_digit) && !bytes.get(11).is_some_and(u8::is_ascii_digit)
    {
        Some(11)
    } else {
        None
    }
}

fn match_credential_assignment(rest: &str) -> Option<(usize, usize)> {
    let key_len = CREDENTIAL_KEYS
        .iter()
        .find_map(|key| strip_turkish_ci_prefix(rest, key))?;

    let mut idx = key_len;
    let bytes = rest.as_bytes();
    while idx < bytes.len() && bytes[idx] == b' ' {
        idx += 1;
    }
    if !matches!(bytes.get(idx), Some(b'=' | b':')) {
        return None;
    }
    idx += 1;
    while idx < bytes.len() && bytes[idx] == b' ' {
        idx += 1;
    }
    if idx >= bytes.len() {
        return None;
    }

    let val_start = idx;
    if matches!(bytes[idx], b'"' | b'\'') {
        let quote = bytes[idx];
        idx += 1;
        while idx < bytes.len() && bytes[idx] != quote && bytes[idx] != b'\n' {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == quote {
            idx += 1;
        }
    } else {
        while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
    }

    if idx > val_start {
        Some((val_start, idx))
    } else {
        None
    }
}

fn strip_turkish_ci_prefix(input: &str, ascii_lower_key: &str) -> Option<usize> {
    let mut input_chars = input.char_indices();
    let mut matched_end = 0usize;

    for expected in ascii_lower_key.bytes() {
        let (idx, ch) = input_chars.next()?;
        let folded = fold_turkish_char(ch)?;
        if folded != expected {
            return None;
        }
        matched_end = idx + ch.len_utf8();
    }

    Some(matched_end)
}

const fn fold_turkish_char(ch: char) -> Option<u8> {
    match ch {
        'Ş' | 'ş' => Some(b's'),
        'Ğ' | 'ğ' => Some(b'g'),
        'İ' | 'I' | 'ı' => Some(b'i'),
        'Ö' | 'ö' => Some(b'o'),
        'Ü' | 'ü' => Some(b'u'),
        'Ç' | 'ç' => Some(b'c'),
        c if c.is_ascii() => Some((c as u8).to_ascii_lowercase()),
        _ => None,
    }
}

fn is_word_boundary_before(input: &str, pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    input[..pos]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric() && c != '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_api_keys_pem_headers_iban_tckn_and_passwords() {
        let clean = "2026 Mart kira faturasi ozeti";
        assert!(matches!(redact_for_cloud(clean), Cow::Borrowed(_)));

        let sample = concat!(
            "openai=sk-proj-1234567890abcdef123456\n",
            "anthropic=sk-ant-api03-abcdef1234567890\n",
            "github=ghp_1234567890abcdefghijklmnop\n",
            "aws=AKIAIOSFODNN7EXAMPLE\n",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\n",
            "password=SuperSecret123\n",
            "şifre=1234\n",
            "token: my-bearer-token\n",
            "secret = \"top-secret\"\n",
            "IBAN: TR330006100519786457841326\n",
            "Kart: 4532-1234-5678-9012\n",
            "TCKN: 12345678901\n",
        );

        let redacted = redact_for_cloud(sample);
        assert!(matches!(redacted, Cow::Owned(_)));
        insta::assert_yaml_snapshot!(redacted.as_ref());
    }

    #[test]
    fn masks_generic_sk_aiza_bearer_spaced_iban_and_truncated_pem() {
        let input = concat!(
            "generic=sk-abcdefghijklmnopqrstuvwxyz1234\n",
            "google=AIzaSyDaGmWKa4JsXZ-HjGw7ISLn_3namWE\n",
            "auth=Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig\n",
            "iban=TR33 0006 1005 1978 6457 8413 26\n",
            "pem=-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQE",
        );
        let redacted = redact_for_cloud(input);
        assert_eq!(
            redacted.as_ref(),
            "generic=[REDACTED]\ngoogle=[REDACTED]\nauth=[REDACTED]\niban=[REDACTED]\npem=[REDACTED]"
        );
    }
}
