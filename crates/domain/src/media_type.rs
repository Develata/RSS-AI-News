//! Media-type parameter parsing shared by the HTML and feed decoders.

/// `charset` parameter of a `Content-Type` value (RFC 9110 §5.6.6: name
/// case-insensitive, value a token or a quoted-string with `\` escapes).
/// Parameters are split respecting quoted strings, so a `;charset=` inside
/// another parameter's quoted value is not a charset (R2-S8).
pub fn charset_param(content_type: &str) -> Option<String> {
    let bytes = content_type.as_bytes();
    // Skip the media type.
    let mut pos = bytes.iter().position(|&b| b == b';')? + 1;
    while pos < bytes.len() {
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b';') {
            pos += 1;
        }
        let name_start = pos;
        while pos < bytes.len() && !matches!(bytes[pos], b'=' | b';') {
            pos += 1;
        }
        let name = content_type[name_start..pos].trim();
        if bytes.get(pos) != Some(&b'=') {
            continue;
        }
        pos += 1;
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        let mut value = String::new();
        if bytes.get(pos) == Some(&b'"') {
            pos += 1;
            let mut chars = content_type[pos..].char_indices();
            let mut closed = false;
            while let Some((offset, ch)) = chars.next() {
                match ch {
                    '"' => {
                        pos += offset + 1;
                        closed = true;
                        break;
                    }
                    '\\' => {
                        if let Some((_, escaped)) = chars.next() {
                            value.push(escaped);
                        }
                    }
                    other => value.push(other),
                }
            }
            if !closed {
                pos = bytes.len();
            }
            // Anything up to the next `;` after a quoted string is ignored.
            while pos < bytes.len() && bytes[pos] != b';' {
                pos += 1;
            }
        } else {
            let start = pos;
            while pos < bytes.len() && bytes[pos] != b';' {
                pos += 1;
            }
            value.push_str(content_type[start..pos].trim());
        }
        if name.eq_ignore_ascii_case("charset") {
            let value = value.trim().to_string();
            return (!value.is_empty()).then_some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charset_is_read_case_insensitively_from_token_or_quoted_values() {
        assert_eq!(
            charset_param("application/xml; Charset=\"GBK\"").as_deref(),
            Some("GBK")
        );
        assert_eq!(
            charset_param("application/rss+xml;charset=utf-8").as_deref(),
            Some("utf-8")
        );
        assert_eq!(charset_param("application/xml"), None);
        assert_eq!(charset_param("application/xml; charset="), None);
        assert_eq!(
            charset_param("text/xml; foo=\"a;charset=x\"; charset=gb2312").as_deref(),
            Some("gb2312")
        );
    }
}
