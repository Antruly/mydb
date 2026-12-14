//! Bounded grammar for Boolean expressions that need more than flat sets.
//! Leaf operands borrow the input and use the same index-specific tokenizer
//! as the flat evaluator. Grouping and weights only apply outside quotes.
use super::boolean::Occur;
use crate::types::QueryError;

pub(crate) struct Clause<'a> {
    pub occur: Occur,
    pub weight: f64,
    pub operand: Operand<'a>,
}

pub(crate) enum Operand<'a> {
    Leaf(&'a str),
    Near(&'a str, u32),
    Group(Vec<Clause<'a>>),
}

fn malformed() -> QueryError {
    crate::error::catalog::ER_PARSE_ERROR.error("Invalid grouped FULLTEXT boolean expression")
}

pub(crate) fn extended(text: &str) -> bool {
    let mut quoted = false;
    for ch in text.bytes() {
        if ch == b'"' {
            quoted = !quoted;
        }
        if !quoted && matches!(ch, b'(' | b')' | b'>' | b'<' | b'~' | b'@') {
            return true;
        }
    }
    false
}

pub(crate) fn parse(text: &str) -> Result<Vec<Clause<'_>>, QueryError> {
    let mut parser = Parser {
        rest: text,
        count: 0,
    };
    parser.group(0)
}

struct Parser<'a> {
    rest: &'a str,
    count: usize,
}

impl<'a> Parser<'a> {
    fn consume(&mut self, ch: char) -> bool {
        if let Some(after) = self.rest.strip_prefix(ch) {
            self.rest = after;
            true
        } else {
            false
        }
    }

    fn group(&mut self, depth: u32) -> Result<Vec<Clause<'a>>, QueryError> {
        if depth > 16 {
            return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
                .error("FULLTEXT boolean nesting exceeds 16 levels"));
        }
        let mut result = Vec::new();
        loop {
            self.rest = self.rest.trim_start();
            if self.rest.is_empty() {
                if depth > 0 {
                    return Err(malformed());
                }
                break;
            }
            if self.consume(')') {
                if depth == 0 || result.is_empty() {
                    return Err(malformed());
                }
                break;
            }
            self.count += 1;
            if self.count > 256 {
                return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
                    .error("Grouped FULLTEXT expressions support at most 256 clauses"));
            }
            let occur = if self.consume('+') {
                Occur::Must
            } else if self.consume('-') {
                Occur::MustNot
            } else {
                Occur::Should
            };
            self.rest = self.rest.trim_start();
            let weight = if self.consume('>') {
                1.5
            } else if self.consume('<') {
                0.5
            } else if self.consume('~') {
                -1.0
            } else {
                1.0
            };
            if occur == Occur::MustNot && weight != 1.0 {
                return Err(malformed());
            }
            self.rest = self.rest.trim_start();
            let operand = if self.consume('(') {
                Operand::Group(self.group(depth + 1)?)
            } else if self.rest.starts_with('"') {
                let before = self.rest;
                let close = before[1..].find('"').map(|p| p + 2);
                let end = close.unwrap_or(before.len());
                self.rest = before[end..].trim_start();
                if self.consume('@') {
                    self.rest = self.rest.trim_start();
                    let digits = self.rest.bytes().take_while(u8::is_ascii_digit).count();
                    let distance = self.rest[..digits]
                        .parse::<u32>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(malformed)?;
                    self.rest = &self.rest[digits..];
                    if self
                        .rest
                        .starts_with(|c: char| !c.is_whitespace() && c != ')')
                    {
                        return Err(malformed());
                    }
                    let words = &before[1..end - 1];
                    if words.trim().is_empty() {
                        return Err(malformed());
                    }
                    Operand::Near(words, distance)
                } else {
                    Operand::Leaf(&before[..end])
                }
            } else {
                let mut end = 0;
                for (pos, c) in self.rest.char_indices() {
                    if c.is_whitespace() || matches!(c, '"' | '+' | '-' | ')' | '(') {
                        break;
                    }
                    if matches!(c, '@' | '>' | '<' | '~') || (pos == 0 && c == '*') {
                        return Err(malformed());
                    }
                    end = pos + c.len_utf8();
                    if c == '*' {
                        break;
                    }
                }
                if end == 0 {
                    return Err(malformed());
                }
                let term = &self.rest[..end];
                self.rest = &self.rest[end..];
                Operand::Leaf(term)
            };
            result.push(Clause {
                occur,
                weight,
                operand,
            });
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fulltext_expression_bounds_and_quoted_operators() {
        assert!(!extended("\"alpha (+foo) @bar\""));
        assert!(parse("+((alpha beta) -gamma) ~noise <tiny +>big \"foo foo\"@3").is_ok());
        for q in [
            "()",
            "(alpha",
            "alpha)",
            "(+)",
            "(+>~alpha)",
            "\"alpha\"@0",
            "word@3",
            "a >(b -)",
            "\"alpha\"@2foo",
        ] {
            assert_eq!(parse(q).err().unwrap().code(), 1064, "{q}");
        }
        for n in [16, 17] {
            assert_eq!(
                parse(&format!("{}word{}", "(".repeat(n), ")".repeat(n))).is_ok(),
                n == 16
            );
        }
        assert_eq!(
            parse(&format!("({})", "word ".repeat(257)))
                .err()
                .unwrap()
                .code(),
            1235
        );
    }
}
