//! SQL lexer tailored to extended relational SELECT queries.

use crate::core::common::OxidbError;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    Word(String),
    QuotedIdent(String),
    Str(String),
    Int(i64),
    Num(String),
    QuestionParam,
    DollarParam(usize),
    LParen,
    RParen,
    Comma,
    Dot,
    Semicolon,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    NotEq,
    NullSafeEq,
    Lt,
    Le,
    Gt,
    Ge,
    Concat,
    DoubleColon,
    Arrow,
    ArrowText,
    JsonContains,
    RegexMatch,
    RegexNotMatch,
    RegexIMatch,
    RegexNotIMatch,
}

#[derive(Debug, Clone)]
pub(crate) struct Lexeme {
    pub(crate) tok: Tok,
    pub(crate) upper: String,
}

impl Lexeme {
    pub(crate) fn is_kw(&self, kw: &str) -> bool {
        matches!(self.tok, Tok::Word(_)) && self.upper == kw
    }
}

/// Tokenize SQL input into lexemes, supporting `--` and `/* */` comments,
/// standard SQL `''` string escapes, double-quoted identifiers, `?` and `$n`
/// placeholders, `||`, `::`, `<>`, `!=`, and `<=>`.
pub(crate) fn tokenize(sql: &str) -> Result<Vec<Lexeme>, OxidbError> {
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0usize;
    let mut out = Vec::new();
    let push = |out: &mut Vec<Lexeme>, tok: Tok| {
        let upper = match &tok {
            Tok::Word(s) => s.to_ascii_uppercase(),
            _ => String::new(),
        };
        out.push(Lexeme { tok, upper });
    };

    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `--`
        if ch == '-' && chars.get(i + 1) == Some(&'-') {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if ch == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            let mut closed = false;
            while i + 1 < chars.len() {
                if chars[i] == '*' && chars[i + 1] == '/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(OxidbError::SqlParsing("Unterminated block comment".into()));
            }
            continue;
        }
        // Single-quoted string literal (`''` escapes quote; backslash stays literal)
        if ch == '\'' {
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        s.push('\'');
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    s.push(chars[i]);
                    i += 1;
                }
            }
            if !closed {
                return Err(OxidbError::SqlParsing("Unterminated string literal".into()));
            }
            push(&mut out, Tok::Str(s));
            continue;
        }
        // Double-quoted identifier
        if ch == '"' {
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == '"' {
                    if chars.get(i + 1) == Some(&'"') {
                        s.push('"');
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    s.push(chars[i]);
                    i += 1;
                }
            }
            if !closed {
                return Err(OxidbError::SqlParsing("Unterminated quoted identifier".into()));
            }
            push(&mut out, Tok::QuotedIdent(s));
            continue;
        }
        // `$n` positional parameter
        if ch == '$' {
            let start = i + 1;
            let mut end = start;
            while end < chars.len() && chars[end].is_ascii_digit() {
                end += 1;
            }
            if end == start {
                return Err(OxidbError::SqlParsing("Expected parameter index after '$'".into()));
            }
            let raw: String = chars[start..end].iter().collect();
            let idx: usize = raw
                .parse()
                .map_err(|_| OxidbError::SqlParsing(format!("Invalid parameter '${raw}'")))?;
            if idx == 0 {
                return Err(OxidbError::SqlParsing(
                    "Positional parameter index starts at $1".into(),
                ));
            }
            push(&mut out, Tok::DollarParam(idx));
            i = end;
            continue;
        }
        // Numeric literal (including leading-dot decimals like `.5` / `.5e2`)
        if ch.is_ascii_digit() || (ch == '.' && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        {
            let start = i;
            let mut has_dot = false;
            let mut has_exp = false;
            if ch == '.' {
                has_dot = true;
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            } else {
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                if chars.get(i) == Some(&'.') && chars.get(i + 1).is_some_and(char::is_ascii_digit)
                {
                    has_dot = true;
                    i += 1;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            if matches!(chars.get(i), Some('e' | 'E')) {
                has_exp = true;
                i += 1;
                if matches!(chars.get(i), Some('+' | '-')) {
                    i += 1;
                }
                let exp_start = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                if i == exp_start {
                    return Err(OxidbError::SqlParsing("Invalid exponent in number".into()));
                }
            }
            let raw: String = chars[start..i].iter().collect();
            if !has_dot && !has_exp {
                if let Ok(val) = raw.parse::<i64>() {
                    push(&mut out, Tok::Int(val));
                } else {
                    push(&mut out, Tok::Num(raw));
                }
            } else {
                push(&mut out, Tok::Num(raw));
            }
            continue;
        }
        // Identifier or keyword
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            push(&mut out, Tok::Word(word));
            continue;
        }
        // Two/three-char operators
        let next = chars.get(i + 1).copied();
        let third = chars.get(i + 2).copied();
        let tok = match (ch, next, third) {
            ('<', Some('='), Some('>')) => {
                i += 3;
                Tok::NullSafeEq
            }
            ('-', Some('>'), Some('>')) => {
                i += 3;
                Tok::ArrowText
            }
            ('!', Some('~'), Some('*')) => {
                i += 3;
                Tok::RegexNotIMatch
            }
            ('-', Some('>'), _) => {
                i += 2;
                Tok::Arrow
            }
            ('@', Some('>'), _) => {
                i += 2;
                Tok::JsonContains
            }
            ('~', Some('*'), _) => {
                i += 2;
                Tok::RegexIMatch
            }
            ('!', Some('~'), _) => {
                i += 2;
                Tok::RegexNotMatch
            }
            ('<', Some('>'), _) | ('!', Some('='), _) => {
                i += 2;
                Tok::NotEq
            }
            ('<', Some('='), _) => {
                i += 2;
                Tok::Le
            }
            ('>', Some('='), _) => {
                i += 2;
                Tok::Ge
            }
            ('|', Some('|'), _) => {
                i += 2;
                Tok::Concat
            }
            (':', Some(':'), _) => {
                i += 2;
                Tok::DoubleColon
            }
            ('?', _, _) => {
                i += 1;
                Tok::QuestionParam
            }
            ('(', _, _) => {
                i += 1;
                Tok::LParen
            }
            (')', _, _) => {
                i += 1;
                Tok::RParen
            }
            (',', _, _) => {
                i += 1;
                Tok::Comma
            }
            ('.', _, _) => {
                i += 1;
                Tok::Dot
            }
            (';', _, _) => {
                i += 1;
                Tok::Semicolon
            }
            ('*', _, _) => {
                i += 1;
                Tok::Star
            }
            ('+', _, _) => {
                i += 1;
                Tok::Plus
            }
            ('-', _, _) => {
                i += 1;
                Tok::Minus
            }
            ('/', _, _) => {
                i += 1;
                Tok::Slash
            }
            ('%', _, _) => {
                i += 1;
                Tok::Percent
            }
            ('=', _, _) => {
                i += 1;
                Tok::Eq
            }
            ('<', _, _) => {
                i += 1;
                Tok::Lt
            }
            ('>', _, _) => {
                i += 1;
                Tok::Gt
            }
            ('~', _, _) => {
                i += 1;
                Tok::RegexMatch
            }
            other => {
                return Err(OxidbError::SqlParsing(format!(
                    "Unexpected character '{}' in query",
                    other.0
                )));
            }
        };
        push(&mut out, tok);
    }
    Ok(out)
}
