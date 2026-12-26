//! The part of the search language of MusicBrainz that clients use: fields,
//! phrases, words, ranges, and groups with AND or OR. What is not understood is
//! an error, never an empty result.

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Term {
    /// Words in this order, next to each other.
    Phrase(String),
    /// All of these words, in any order.
    Words(String),
    Range(String, String),
}

/// One condition. Any of its terms meets it.
#[derive(Debug, PartialEq)]
pub(super) struct Clause {
    /// Empty for words without a field.
    pub field: String,
    pub any: Vec<Term>,
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Open,
    Close,
    And,
    Or,
    Field(String),
    Term(Term),
}

type Parsed<T> = Result<T, String>;

/// The most conditions and alternatives of one search.
const MAX_TERMS: usize = 400;
const MAX_DEPTH: usize = 8;

fn tokens(text: &str) -> Parsed<Vec<Token>> {
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    let mut found: Vec<Token> = Vec::new();
    while let Some(&c) = chars.get(at) {
        let fielded = matches!(found.last(), Some(Token::Field(_)));
        match c {
            c if c.is_whitespace() => at += 1,
            '(' => {
                found.push(Token::Open);
                at += 1;
            }
            ')' => {
                found.push(Token::Close);
                at += 1;
            }
            '"' => {
                let mut value = String::new();
                at += 1;
                loop {
                    match chars.get(at) {
                        None => return Err("a quotation mark is not closed".into()),
                        Some('"') => break,
                        Some('\\') if at + 1 < chars.len() => {
                            value.push(chars[at + 1]);
                            at += 2;
                        }
                        Some(&c) => {
                            value.push(c);
                            at += 1;
                        }
                    }
                }
                at += 1;
                found.push(Token::Term(Term::Phrase(value)));
            }
            '[' | '{' if fielded => {
                let end = chars[at..]
                    .iter()
                    .position(|c| matches!(c, ']' | '}'))
                    .ok_or("a range is not closed")?;
                let inside: String = chars[at + 1..at + end].iter().collect();
                let (from, to) = inside
                    .split_once(" TO ")
                    .ok_or("a range needs the form [a TO b]")?;
                found.push(Token::Term(Term::Range(
                    from.trim().into(),
                    to.trim().into(),
                )));
                at += end + 1;
            }
            _ => {
                let mut word = String::new();
                let mut wild = false;
                let mut field = false;
                while let Some(&c) = chars.get(at) {
                    match c {
                        '\\' if at + 1 < chars.len() => {
                            word.push(chars[at + 1]);
                            at += 1;
                        }
                        '(' | ')' | '"' => break,
                        c if c.is_whitespace() => break,
                        // A colon after a name and before a value. The one in
                        // "Title: Subtitle" belongs to the words.
                        ':' if !fielded
                            && word.len() > 1
                            && word.chars().all(|c| c.is_ascii_lowercase())
                            && chars.get(at + 1).is_none_or(|c| !c.is_whitespace()) =>
                        {
                            field = true;
                            at += 1;
                            break;
                        }
                        c => {
                            wild |= matches!(c, '*' | '?');
                            word.push(c);
                        }
                    }
                    at += 1;
                }
                found.push(if field {
                    Token::Field(word)
                } else {
                    match word.as_str() {
                        "AND" | "&&" => Token::And,
                        "OR" | "||" => Token::Or,
                        "NOT" => return Err("NOT is not supported".into()),
                        _ if wild && fielded => return Err("wildcards are not supported".into()),
                        _ => Token::Term(Term::Words(word)),
                    }
                });
            }
        }
    }
    Ok(found)
}

struct Parser {
    tokens: std::iter::Peekable<std::vec::IntoIter<Token>>,
    depth: usize,
}

impl Parser {
    /// Conditions joined by AND, or alternatives of one field joined by OR.
    fn any(&mut self) -> Parsed<Vec<Clause>> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("too many groups".into());
        }
        let mut first = self.all()?;
        while self.tokens.next_if_eq(&Token::Or).is_some() {
            let mut next = self.all()?;
            match (first.as_mut_slice(), next.as_mut_slice()) {
                ([a], [b]) if a.field == b.field => a.any.append(&mut b.any),
                _ => return Err("OR is only supported between values of one field".into()),
            }
        }
        self.depth -= 1;
        Ok(first)
    }

    fn all(&mut self) -> Parsed<Vec<Clause>> {
        let mut found: Vec<Clause> = Vec::new();
        let mut joined = false;
        loop {
            match self.tokens.peek() {
                None | Some(Token::Close | Token::Or) => break,
                Some(Token::And) => {
                    if joined || found.is_empty() {
                        return Err("AND needs a condition on both sides".into());
                    }
                    joined = true;
                    self.tokens.next();
                    continue;
                }
                _ => {}
            }
            let mut next = match self.tokens.next() {
                Some(Token::Open) => self.group()?,
                Some(Token::Term(term)) => vec![Clause {
                    field: String::new(),
                    any: vec![term],
                }],
                Some(Token::Field(field)) => vec![Clause {
                    any: self.values()?,
                    field,
                }],
                _ => return Err("a condition is missing".into()),
            };
            // Words that follow each other are one text.
            if let ([.., last], [only]) = (found.as_mut_slice(), next.as_slice())
                && last.field.is_empty()
                && only.field.is_empty()
                && let ([Term::Words(text)], [Term::Words(more)]) =
                    (last.any.as_mut_slice(), only.any.as_slice())
            {
                text.push(' ');
                text.push_str(more);
            } else {
                found.append(&mut next);
            }
            joined = false;
        }
        if joined || found.is_empty() {
            return Err("a condition is missing".into());
        }
        Ok(found)
    }

    fn group(&mut self) -> Parsed<Vec<Clause>> {
        let inside = self.any()?;
        match self.tokens.next() {
            Some(Token::Close) => Ok(inside),
            _ => Err("a bracket is not closed".into()),
        }
    }

    /// What follows a field: one term, or a group of alternatives.
    fn values(&mut self) -> Parsed<Vec<Term>> {
        match self.tokens.next() {
            Some(Token::Term(term)) => Ok(vec![term]),
            Some(Token::Open) => match <[Clause; 1]>::try_from(self.group()?) {
                Ok([Clause { field, any }]) if field.is_empty() => Ok(any),
                _ => Err("a field takes one value, or values joined by OR".into()),
            },
            _ => Err("a field has no value".into()),
        }
    }
}

pub(super) fn parse(text: &str) -> Parsed<Vec<Clause>> {
    let mut parser = Parser {
        tokens: tokens(text)?.into_iter().peekable(),
        depth: 0,
    };
    let found = parser.any()?;
    if parser.tokens.next().is_some() {
        return Err("a bracket is closed that was not opened".into());
    }
    if found.iter().map(|clause| clause.any.len()).sum::<usize>() > MAX_TERMS {
        return Err("too many values".into());
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clause(field: &str, any: &[Term]) -> Clause {
        Clause {
            field: field.into(),
            any: any.to_vec(),
        }
    }
    fn phrase(text: &str) -> Term {
        Term::Phrase(text.into())
    }
    fn words(text: &str) -> Term {
        Term::Words(text.into())
    }

    #[test]
    fn the_forms_that_clients_send() {
        for (text, expected) in [
            (
                r#"artist:"The \"X\"""#,
                vec![clause("artist", &[phrase("The \"X\"")])],
            ),
            (
                r#"release:"One" AND artist:"Two Three""#,
                vec![
                    clause("release", &[phrase("One")]),
                    clause("artist", &[phrase("Two Three")]),
                ],
            ),
            ("barcode:0123", vec![clause("barcode", &[words("0123")])]),
            (
                "rid:a OR rid:b",
                vec![clause("rid", &[words("a"), words("b")])],
            ),
            (
                "arid:(a OR b) AND firstreleasedate:[2026-12-01 TO 2026-12-31] AND (primarytype:album OR primarytype:ep)",
                vec![
                    clause("arid", &[words("a"), words("b")]),
                    clause(
                        "firstreleasedate",
                        &[Term::Range("2026-12-01".into(), "2026-12-31".into())],
                    ),
                    clause("primarytype", &[words("album"), words("ep")]),
                ],
            ),
            (
                r"Some Song (Live) AND artist:(AC\/DC \- Band)",
                vec![
                    clause("", &[words("Some Song Live")]),
                    clause("artist", &[words("AC/DC - Band")]),
                ],
            ),
            (
                "Title: Subtitle, why?",
                vec![clause("", &[words("Title: Subtitle, why?")])],
            ),
        ] {
            assert_eq!(parse(text).unwrap(), expected, "{text}");
        }
    }

    #[test]
    fn a_wrong_or_unknown_form_is_an_error() {
        for text in [
            "",
            "  ",
            "artist:",
            "artist:\"x",
            "(a",
            "a)",
            "AND a",
            "a AND",
            "a OR",
            "()",
            "artist:x OR release:y",
            "a NOT b",
            "artist:bea*",
            "date:[2020]",
            "artist:(a AND release:b)",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
        assert!(parse(&"(".repeat(5000)).is_err());
        assert!(parse(&vec!["rid:a"; 500].join(" OR ")).is_err());
    }
}
