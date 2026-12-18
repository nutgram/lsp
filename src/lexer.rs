//! A tiny, error tolerant PHP tokenizer.
//!
//! It is used to understand the code right before the cursor, where the
//! source is usually incomplete and a full parse tree is unreliable.

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    /// `$name` (without the dollar sign). A lone `$` has an empty name.
    Var(String),
    /// Identifiers, keywords and qualified names (`Foo\Bar`, `\Foo`).
    Ident(String),
    /// String literal. `value` is the raw content between the quotes,
    /// `closed` tells if the closing quote was found.
    Str { value: String, quote: char, closed: bool },
    Num,
    /// Punctuation / operators.
    Punct(&'static str),
    /// Doc comment (`/** ... */`).
    DocComment(String),
}

#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    pub start: usize,
    pub end: usize,
}

impl Token {
    pub fn is_punct(&self, p: &str) -> bool {
        matches!(&self.tok, Tok::Punct(x) if *x == p)
    }

    pub fn ident(&self) -> Option<&str> {
        match &self.tok {
            Tok::Ident(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn is_ident(&self, name: &str) -> bool {
        matches!(&self.tok, Tok::Ident(s) if s.eq_ignore_ascii_case(name))
    }

    pub fn var(&self) -> Option<&str> {
        match &self.tok {
            Tok::Var(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn str_value(&self) -> Option<&str> {
        match &self.tok {
            Tok::Str { value, .. } => Some(value.as_str()),
            _ => None,
        }
    }

    /// Returns true for "arrow like" member access operators (`->`, `?->`).
    pub fn is_arrow(&self) -> bool {
        self.is_punct("->") || self.is_punct("?->")
    }
}

const PUNCTS: &[&str] = &[
    "<<=", ">>=", "**=", "...", "<=>", "===", "!==", "??=", "?->", "->", "=>", "::", "==", "!=",
    "<>", "<=", ">=", "&&", "||", "??", "++", "--", "+=", "-=", "*=", "/=", ".=", "%=", "&=",
    "|=", "^=", "<<", ">>", "**", "(", ")", "[", "]", "{", "}", ",", ";", "=", ":", "?", "!",
    ".", "+", "-", "*", "/", "%", "&", "|", "^", "~", "<", ">", "@", "#", "\\", "$", "`",
];

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic() || (c as u32) >= 0x80
}

fn is_ident_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric() || (c as u32) >= 0x80
}

/// Tokenizes `src`. Text outside of `<?php ... ?>` is skipped.
pub fn tokenize(src: &str) -> Vec<Token> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let len = src.len();

    // Skip leading inline HTML.
    let skip_html = |from: usize| -> usize {
        match src[from..].find("<?") {
            Some(p) => {
                let at = from + p;
                if src[at..].len() >= 5 && src[at..at + 5].eq_ignore_ascii_case("<?php") {
                    at + 5
                } else if src[at..].starts_with("<?=") {
                    at + 3
                } else {
                    at + 2
                }
            }
            None => len,
        }
    };
    i = skip_html(i);

    while i < len {
        let c = match src[i..].chars().next() {
            Some(c) => c,
            None => break,
        };

        if c.is_whitespace() {
            i += c.len_utf8();
            continue;
        }

        // Closing tag.
        if src[i..].starts_with("?>") {
            out.push(Token { tok: Tok::Punct(";"), start: i, end: i + 2 });
            i = skip_html(i + 2);
            continue;
        }

        // Comments.
        if src[i..].starts_with("//") || (c == '#' && !src[i..].starts_with("#[")) {
            while i < len && bytes[i] != b'\n' {
                if src[i..].starts_with("?>") {
                    break;
                }
                i += 1;
            }
            continue;
        }
        if src[i..].starts_with("/*") {
            let start = i;
            let end = match src[i + 2..].find("*/") {
                Some(p) => i + 2 + p + 2,
                None => len,
            };
            if src[start..].starts_with("/**") {
                out.push(Token {
                    tok: Tok::DocComment(src[start..end].to_string()),
                    start,
                    end,
                });
            }
            i = end;
            continue;
        }

        // Variables.
        if c == '$' {
            let start = i;
            let mut j = i + 1;
            while j < len {
                let ch = src[j..].chars().next().unwrap();
                if (j == i + 1 && is_ident_start(ch)) || (j > i + 1 && is_ident_char(ch)) {
                    j += ch.len_utf8();
                } else {
                    break;
                }
            }
            if j == i + 1 {
                out.push(Token { tok: Tok::Var(String::new()), start, end: j });
            } else {
                out.push(Token { tok: Tok::Var(src[i + 1..j].to_string()), start, end: j });
            }
            i = j;
            continue;
        }

        // Heredoc / nowdoc.
        if src[i..].starts_with("<<<") {
            let start = i;
            let mut j = i + 3;
            while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            let quoted = j < len && (bytes[j] == b'\'' || bytes[j] == b'"');
            if quoted {
                j += 1;
            }
            let id_start = j;
            while j < len && (bytes[j] as char).is_ascii_alphanumeric() || (j < len && bytes[j] == b'_') {
                j += 1;
            }
            let id = src[id_start..j].to_string();
            if quoted && j < len {
                j += 1;
            }
            if id.is_empty() {
                out.push(Token { tok: Tok::Punct("<<"), start, end: start + 2 });
                i = start + 2;
                continue;
            }
            // Find a line whose trimmed start begins with the identifier.
            let mut k = j;
            let mut end = len;
            let mut closed = false;
            while let Some(nl) = src[k..].find('\n') {
                let line_start = k + nl + 1;
                let trimmed = src[line_start..].trim_start_matches([' ', '\t']);
                if trimmed.starts_with(&id) {
                    let after = &trimmed[id.len()..];
                    if !after.starts_with(|c: char| is_ident_char(c)) {
                        end = len - after.len();
                        closed = true;
                        break;
                    }
                }
                k = line_start;
            }
            out.push(Token {
                tok: Tok::Str { value: String::new(), quote: '<', closed },
                start,
                end,
            });
            i = end;
            continue;
        }

        // Strings.
        if c == '\'' || c == '"' || c == '`' {
            let start = i;
            let mut j = i + 1;
            let mut closed = false;
            while j < len {
                let b = bytes[j];
                if b == b'\\' {
                    j += 2;
                    continue;
                }
                if b == c as u8 {
                    closed = true;
                    break;
                }
                j += 1;
            }
            let j = j.min(len);
            let value = src[start + 1..j].to_string();
            let end = if closed { j + 1 } else { len };
            out.push(Token { tok: Tok::Str { value, quote: c, closed }, start, end });
            i = end;
            continue;
        }

        // Numbers.
        if c.is_ascii_digit() {
            let start = i;
            let mut j = i;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'.') {
                j += 1;
            }
            out.push(Token { tok: Tok::Num, start, end: j });
            i = j;
            continue;
        }

        // Identifiers / qualified names.
        if is_ident_start(c) || (c == '\\' && src[i + 1..].starts_with(is_ident_start)) {
            let start = i;
            let mut j = i;
            loop {
                if j < len && bytes[j] == b'\\' {
                    j += 1;
                    continue;
                }
                match src[j..].chars().next() {
                    Some(ch) if is_ident_char(ch) => j += ch.len_utf8(),
                    _ => break,
                }
            }
            out.push(Token { tok: Tok::Ident(src[start..j].to_string()), start, end: j });
            i = j;
            continue;
        }

        // Punctuation.
        let mut matched = false;
        for p in PUNCTS {
            if src[i..].starts_with(p) {
                out.push(Token { tok: Tok::Punct(p), start: i, end: i + p.len() });
                i += p.len();
                matched = true;
                break;
            }
        }
        if !matched {
            i += c.len_utf8();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_tokens() {
        let toks = tokenize("<?php $bot->onCommand('start {x}', fn(Nutgram $bot, $");
        let kinds: Vec<_> = toks.iter().map(|t| t.tok.clone()).collect();
        assert_eq!(kinds[0], Tok::Var("bot".into()));
        assert_eq!(kinds[1], Tok::Punct("->"));
        assert_eq!(kinds[2], Tok::Ident("onCommand".into()));
        assert_eq!(kinds[3], Tok::Punct("("));
        assert!(matches!(&kinds[4], Tok::Str { value, closed: true, .. } if value == "start {x}"));
        assert_eq!(kinds.last().unwrap(), &Tok::Var(String::new()));
    }

    #[test]
    fn unclosed_string() {
        let toks = tokenize("<?php $bot->getTag('ad");
        assert!(matches!(&toks.last().unwrap().tok, Tok::Str { value, closed: false, .. } if value == "ad"));
    }

    #[test]
    fn comments_and_html() {
        let toks = tokenize("<html><?php // hi\n/** @var Foo $x */ # c\n Foo\\Bar::x(); ?> text <?php $y");
        assert!(matches!(&toks[0].tok, Tok::DocComment(_)));
        assert_eq!(toks[1].tok, Tok::Ident("Foo\\Bar".into()));
        assert_eq!(toks.last().unwrap().tok, Tok::Var("y".into()));
    }
}
