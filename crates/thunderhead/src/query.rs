//! Reading URL query strings.

/// The value of `key` in a query string, percent-decoded.
pub fn param(query: &str, key: &str) -> Option<String> {
    let raw = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == key)?
        .1;
    let mut out = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let mut digit = || (bytes.next()? as char).to_digit(16);
                (digit()? * 16 + digit()?) as u8
            }
            b'+' => b' ',
            _ => b,
        });
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_parameters_are_decoded() {
        let q = "due_at=2026-12-24%2010%3A00&q=caf%C3%A9+%26";
        assert_eq!(param(q, "due_at").as_deref(), Some("2026-12-24 10:00"));
        assert_eq!(param(q, "q").as_deref(), Some("café &"));
        assert_eq!(param("q=%zz", "q"), None);
        assert_eq!(param(q, "x"), None);
    }
}
