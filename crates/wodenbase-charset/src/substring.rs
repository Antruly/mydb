//! MySQL substring search uses equal encoded-byte-width windows, not complete
//! collation-key boundaries. This is independent of persisted sort/search keys.
use super::*;

pub struct SubstringSearch {
    info: &'static CollationInfo,
    charset: &'static CharsetInfo,
    needle: Vec<u8>,
    key: Vec<u8>,
}

impl SubstringSearch {
    pub fn new(collation: u16, needle: &str) -> Self {
        let info = execution_collation(collation);
        let charset = resolve_charset(info.charset).expect("registered charset");
        let mut key = Vec::new();
        write_collation_key_unicode_or_ascii(info, needle, &mut key);
        Self {
            info,
            charset,
            needle: encode_string_lossy_cow_info(Some(charset), needle).into_owned(),
            key,
        }
    }

    pub fn find(&self, haystack: &str, start: i64) -> usize {
        if start <= 0 {
            return 0;
        }
        let first = start as usize - 1;
        let Some(utf8_offset) = haystack
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(haystack.len()))
            .nth(first)
        else {
            return 0;
        };
        let bytes = encode_string_lossy_cow_info(Some(self.charset), haystack);
        let offset = if matches!(self.charset.name, "utf8mb4" | "binary") {
            utf8_offset
        } else {
            encode_string_lossy_cow_info(Some(self.charset), &haystack[..utf8_offset]).len()
        };
        if self.needle.is_empty() {
            return offset + 1;
        }
        let Some(limit) = bytes.len().checked_sub(self.needle.len()).map(|n| n + 1) else {
            return 0;
        };
        let ascii_comparison = matches!(self.charset.name, "utf8mb4" | "utf8mb3")
            && (self.info.binary
                || self.info.uca_0900
                || self.info.primary_stream
                || self.info.german_phonebook
                || matches!(self.info.name, "utf8mb4_general_ci" | "utf8mb3_general_ci"));
        if ascii_comparison
            && bytes.is_ascii()
            && self.needle.is_ascii()
            && !has_uca_ascii_ignorables(haystack)
            && !has_uca_ascii_ignorables(std::str::from_utf8(&self.needle).unwrap())
        {
            return bytes[offset..]
                .windows(self.needle.len())
                .position(|window| {
                    if self.info.case_sensitive || self.info.binary {
                        window == self.needle
                    } else {
                        window.eq_ignore_ascii_case(&self.needle)
                    }
                })
                .map_or(0, |at| first + at + 1);
        }
        let mut at = offset;
        let mut position = first + 1;
        while at < limit {
            let window = &bytes[at..at + self.needle.len()];
            let equal = if self.info.binary {
                window == self.needle
            } else if let Ok(text) = decode_window(self.info, self.charset, window) {
                if matches!(self.info.name, "utf8mb4_general_ci" | "utf8mb3_general_ci") {
                    text.chars()
                        .flat_map(|ch| legacy_general::primary(ch).to_be_bytes())
                        .eq(self.key.iter().copied())
                } else {
                    CollationWeights::new(self.info, &text).eq(self.key.iter().copied())
                }
            } else {
                false
            };
            if equal {
                return position;
            }
            // MySQL bounds the multibyte step by the last candidate start,
            // rather than by the end of the entire haystack.
            at += character_width(self.charset, &bytes[at..limit]);
            position += 1;
        }
        0
    }
}

fn decode_window<'a>(
    info: &CollationInfo,
    charset: &CharsetInfo,
    bytes: &'a [u8],
) -> Result<Cow<'a, str>, Error> {
    if matches!(charset.name, "utf8mb4" | "utf8mb3") {
        let end = match std::str::from_utf8(bytes) {
            Ok(text) => return Ok(Cow::Borrowed(text)),
            Err(error) => error.valid_up_to(),
        };
        if end != bytes.len() && !(info.uca_0900 || info.primary_stream || info.german_phonebook) {
            return decode_bytes(charset.name, bytes).map(Cow::Owned);
        }
        return Ok(Cow::Borrowed(std::str::from_utf8(&bytes[..end]).unwrap()));
    }
    if info.primary_stream || info.german_phonebook {
        decode_bytes_prefix(charset.name, bytes).map(Cow::Owned)
    } else {
        decode_bytes(charset.name, bytes).map(Cow::Owned)
    }
}

fn character_width(charset: &CharsetInfo, bytes: &[u8]) -> usize {
    if matches!(charset.name, "utf8mb4" | "utf8mb3") {
        let width = match bytes[0] {
            0..=0x7f => 1,
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 if charset.name == "utf8mb4" => 4,
            _ => return 1,
        };
        return if bytes.len() >= width && std::str::from_utf8(&bytes[..width]).is_ok() {
            width
        } else {
            1
        };
    }
    (1..=usize::from(charset.max_len).min(bytes.len()))
        .find(|width| decode_bytes(charset.name, &bytes[..*width]).is_ok())
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mysql80_byte_windows_preserve_asymmetry_and_ignorables() {
        // Native MySQL 8.0.46 oracle, not whole-string equality expectations.
        for (needle, text, start, expected) in [
            ("a", "á", 1, 0),
            ("á", "a\u{301}", 1, 1),
            ("a\u{301}", "á", 1, 0),
            ("Å", "Å", 1, 0),
            ("Å", "å", 1, 1),
            ("ss", "ß", 1, 1),
            ("ß", "ss", 1, 1),
            ("viii", "Ⅷ", 1, 0),
            ("s", "ß", 1, 0),
            ("\0", "á", 1, 1),
            ("\0", "\u{1}", 1, 1),
            ("a\0", "a", 1, 0),
            ("a", "\u{1}a", 1, 2),
            ("a ", "a", 1, 0),
            ("a", "😀a", 1, 2),
            ("a", "😀a", 2, 2),
            ("", "å", 2, 3),
            ("", "å", 3, 0),
            ("a", "a", 0, 0),
            ("a", "a", i64::MAX, 0),
        ] {
            assert_eq!(
                SubstringSearch::new(255, needle).find(text, start),
                expected,
                "{needle:?}/{text:?}/{start}"
            );
        }
        for (id, needle, text, expected) in [
            (278, "á", "a\u{301}", 0),
            (278, "\0", "á", 1),
            (278, "A", "a", 0),
            (45, "\0", "á", 0),
            (45, "😀", "🙂", 1),
            (45, "ssá", "ássaa😀", 0),
            (46, "A", "a", 0),
            (224, "ss", "ß", 1),
            (246, "ss", "ß", 1),
        ] {
            assert_eq!(SubstringSearch::new(id, needle).find(text, 1), expected);
        }
    }
}
