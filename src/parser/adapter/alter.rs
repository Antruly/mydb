//! MySQL ALTER TABLE spellings absent from the upstream grammar.
use sqlparser::{
    keywords::Keyword,
    tokenizer::{Span, Token, TokenWithSpan},
};

pub(super) fn normalize_rename(tokens: &mut Vec<TokenWithSpan>) {
    let mut head = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)));
    if !matches!(head.next().map(|t| &t.token), Some(Token::Word(w)) if w.quote_style.is_none() && w.keyword == Keyword::ALTER)
        || !matches!(head.next().map(|t| &t.token), Some(Token::Word(w)) if w.quote_style.is_none() && w.keyword == Keyword::TABLE)
    {
        return;
    }
    let significant = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| !matches!(t.token, Token::Whitespace(_)))
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    let keyword = |pos: usize, expected| {
        significant.get(pos).is_some_and(|&i|
        matches!(&tokens[i].token, Token::Word(w) if w.quote_style.is_none() && w.keyword == expected))
    };
    let mut pos = 2;
    if keyword(pos, Keyword::IF) && keyword(pos + 1, Keyword::EXISTS) {
        pos += 2;
    }
    if !significant
        .get(pos)
        .is_some_and(|&i| matches!(tokens[i].token, Token::Word(_)))
    {
        return;
    }
    pos += 1;
    while significant
        .get(pos)
        .is_some_and(|&i| tokens[i].token == Token::Period)
    {
        pos += 2;
    }
    let mut depth = 0usize;
    let mut action_start = true;
    let mut insertions = Vec::new();
    for at in pos..significant.len() {
        let index = significant[at];
        if depth == 0 && action_start && keyword(at, Keyword::RENAME) {
            if let Some(&next) = significant.get(at + 1) {
                if matches!(&tokens[next].token, Token::Word(w) if w.quote_style.is_some()
                    || !matches!(w.keyword, Keyword::TO | Keyword::AS | Keyword::COLUMN | Keyword::INDEX | Keyword::KEY | Keyword::CONSTRAINT))
                    && !keyword(at + 2, Keyword::TO)
                {
                    insertions.push(next);
                }
            }
        }
        match tokens[index].token {
            Token::LParen => {
                depth += 1;
                action_start = false;
            }
            Token::RParen => {
                depth = depth.saturating_sub(1);
                action_start = false;
            }
            Token::Comma if depth == 0 => action_start = true,
            _ => action_start = false,
        }
    }
    for index in insertions.into_iter().rev() {
        let start = tokens[index].span.start;
        tokens.insert(
            index,
            TokenWithSpan::new(Token::make_word("TO", None), Span::new(start, start)),
        );
    }
}
