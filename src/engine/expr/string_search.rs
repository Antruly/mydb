//! Reusable collation search buffers. Scalar weights are cached only within
//! one collation-bound batch; original character boundaries remain explicit.
#[derive(Clone)]
struct Key {
    ch: char,
    len: usize,
    bytes: [u8; 128],
}
impl Default for Key {
    fn default() -> Self {
        Self {
            ch: '\0',
            len: usize::MAX,
            bytes: [0; 128],
        }
    }
}
pub(crate) struct SearchBuffer {
    collation: u16,
    primary: bool,
    search: crate::charset::SubstringSearch,
    ascii: [Key; 128],
    unicode: [Key; 64],
    character: Vec<u8>,
    weights: Vec<u8>,
}
impl SearchBuffer {
    pub(crate) fn new(collation: u16, needle: &str) -> Self {
        Self {
            collation,
            primary: false,
            search: crate::charset::SubstringSearch::new(collation, needle),
            ascii: std::array::from_fn(|_| Key::default()),
            unicode: std::array::from_fn(|_| Key::default()),
            character: Vec::new(),
            weights: Vec::new(),
        }
    }
    pub(crate) fn for_primary_weights() -> Self {
        let mut buffer = Self::new(crate::charset::UTF8MB4_0900_AI_CI_ID, "");
        buffer.primary = true;
        buffer
    }
    #[inline]
    fn append_character(&mut self, ch: char) {
        let entry = if ch.is_ascii() {
            &mut self.ascii[ch as usize]
        } else {
            &mut self.unicode[ch as usize % 64]
        };
        if entry.ch == ch && entry.len != usize::MAX {
            // Fixed small widths let the compiler copy weights directly.
            match entry.len {
                0 => {}
                1 => self.weights.push(entry.bytes[0]),
                2 => self.weights.extend_from_slice(&entry.bytes[..2]),
                4 => self.weights.extend_from_slice(&entry.bytes[..4]),
                8 => self.weights.extend_from_slice(&entry.bytes[..8]),
                _ => self.weights.extend_from_slice(&entry.bytes[..entry.len]),
            }
        } else {
            let mut utf8 = [0; 4];
            if self.primary {
                crate::charset::uca9_primary_weights_into(
                    ch.encode_utf8(&mut utf8),
                    &mut self.character,
                );
            } else {
                crate::charset::collation_search_key_by_id_into(
                    self.collation,
                    ch.encode_utf8(&mut utf8),
                    &mut self.character,
                );
            }
            if self.character.len() <= entry.bytes.len() {
                entry.ch = ch;
                entry.len = self.character.len();
                entry.bytes[..entry.len].copy_from_slice(&self.character);
            } else {
                entry.len = usize::MAX;
            }
            self.weights.extend_from_slice(&self.character);
        }
    }
    /// UCA 9 primary weights are scalar-local and do not trim trailing spaces.
    /// This shares the bounded character cache with collation-aware searches.
    pub(crate) fn primary_weights(&mut self, value: &str) -> &[u8] {
        debug_assert!(self.primary);
        debug_assert_eq!(
            crate::charset::resolve_collation_id(self.collation)
                .unwrap()
                .name,
            "utf8mb4_0900_ai_ci"
        );
        self.weights.clear();
        for ch in value.chars() {
            self.append_character(ch);
        }
        &self.weights
    }
    pub(crate) fn find(&mut self, haystack: &str, _needle: &str, start: i64) -> usize {
        self.search.find(haystack, start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cached_primary_weights_match_weight_string_for_every_unicode_scalar() {
        let mut buffer = SearchBuffer::for_primary_weights();
        let mut text = String::new();
        for ch in (0..=0x10ffff).filter_map(char::from_u32) {
            text.push(ch);
            if text.len() >= 8192 {
                let actual = buffer.primary_weights(&text);
                assert_eq!(
                    actual,
                    crate::charset::weight_string(&text, Some("utf8mb4_0900_ai_ci"))
                );
                assert!(
                    actual.len()
                        <= crate::charset::uca9_primary_byte_bound(text.as_bytes()).unwrap()
                );
                text.clear();
            }
        }
        for text in [&text, "  aß\0\u{301}文🙂  ", "\u{fdfa}\u{fdfa}", ""] {
            assert_eq!(
                buffer.primary_weights(text),
                crate::charset::weight_string(text, Some("utf8mb4_0900_ai_ci"))
            );
        }
    }
    #[test]
    fn cached_search_agrees_with_scalar_search_on_boundaries_and_long_misses() {
        let texts = [
            "a".repeat(15) + "ß" + &"a".repeat(100),
            "\u{301}".repeat(40) + "aßaeⅧviii",
            "x".repeat(14) + "ßss🙂ss",
            "a".repeat(16) + "🙂" + &"a".repeat(100),
            "a".repeat(10000) + "🙂",
            "\0".repeat(40) + "abc",
        ];
        for name in [
            "utf8mb4_0900_ai_ci",
            "utf8mb4_unicode_ci",
            "utf8mb4_general_ci",
            "utf8mb4_bin",
            "utf8mb4_german2_ci",
        ] {
            let cid = crate::charset::resolve_collation(name).unwrap().id;
            for needle in [
                "".into(),
                "a".into(),
                "ss".into(),
                "s".into(),
                "ae".into(),
                "viii".into(),
                "🙂".into(),
                "a".repeat(32),
                "a".repeat(500) + "b",
                "\u{301}".into(),
            ] {
                let mut plan = SearchBuffer::new(cid, &needle);
                for text in &texts {
                    for start in [0, 1, 2, 15, 16, 17, 31, 41, 10001, i64::MAX] {
                        assert_eq!(
                            plan.find(text, &needle, start),
                            super::super::find_position_collated(text, &needle, start, cid),
                            "{name}/{needle:?}/{start}"
                        );
                    }
                }
            }
        }
    }
}
