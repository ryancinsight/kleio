//! Pure-Rust bounded regex matcher (zero external dependencies).

use crate::core::common::OxidbError;

const MAX_REGEX_STEPS: usize = 50_000;

/// Pure-Rust bounded regex match (zero external dependencies).
/// Supports `.`, `^`, `$`, `*`, `+`, `?`, `[abc]`, `[a-z]`, `[^...]`, `\d`, `\w`, `\s`, `|`, `(...)`.
pub(super) fn regex_match(
    text: &str,
    pattern: &str,
    case_insensitive: bool,
) -> Result<bool, OxidbError> {
    let t: Vec<char> = if case_insensitive {
        text.to_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    let p_str = if case_insensitive { pattern.to_lowercase() } else { pattern.to_owned() };
    let pat: Vec<char> = p_str.chars().collect();
    let mut depth = 0usize;
    let mut escaped = false;
    let mut class = false;
    for &ch in &pat {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if class {
            class = ch != ']';
        } else if ch == '[' {
            class = true;
        } else if ch == '(' {
            depth += 1;
            if depth > 64 {
                return Err(OxidbError::SqlParsing("Regex nesting limit exceeded".into()));
            }
        } else if ch == ')' {
            depth = depth
                .checked_sub(1)
                .ok_or_else(|| OxidbError::SqlParsing("Unmatched regex delimiter".into()))?;
        }
    }
    let mut cursor = 0;
    let ast = parse_regex_alt(&pat, &mut cursor)?;
    if cursor != pat.len() {
        return Err(OxidbError::SqlParsing("Unmatched regex delimiter".into()));
    }
    let mut steps = 0usize;
    for start in 0..=t.len() {
        if match_seq(&ast, &t, start, &mut steps)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Clone)]
enum Rx {
    Lit(char),
    Any,
    Start,
    End,
    Class { negated: bool, ranges: Vec<(char, char)> },
    Seq(Vec<Rx>),
    Alt(Vec<Rx>),
    Repeat { node: Box<Rx>, min: usize, max: Option<usize> },
}

fn parse_regex_alt(p: &[char], i: &mut usize) -> Result<Rx, OxidbError> {
    let mut branches = vec![parse_regex_seq(p, i)?];
    while *i < p.len() && p[*i] == '|' {
        *i += 1;
        branches.push(parse_regex_seq(p, i)?);
    }
    Ok(if branches.len() == 1 { branches.remove(0) } else { Rx::Alt(branches) })
}

fn parse_regex_seq(p: &[char], i: &mut usize) -> Result<Rx, OxidbError> {
    let mut seq = Vec::new();
    while *i < p.len() && p[*i] != '|' && p[*i] != ')' {
        let mut atom = match p[*i] {
            '.' => {
                *i += 1;
                Rx::Any
            }
            '^' => {
                *i += 1;
                Rx::Start
            }
            '$' => {
                *i += 1;
                Rx::End
            }
            '(' => {
                *i += 1;
                let inner = parse_regex_alt(p, i)?;
                if p.get(*i) != Some(&')') {
                    return Err(OxidbError::SqlParsing("Unclosed '(' in regex".into()));
                }
                *i += 1;
                inner
            }
            '[' => parse_char_class(p, i)?,
            '\\' => {
                *i += 1;
                let ch = *p
                    .get(*i)
                    .ok_or_else(|| OxidbError::SqlParsing("Trailing '\\' in regex".into()))?;
                *i += 1;
                escape_node(ch)
            }
            ch => {
                *i += 1;
                Rx::Lit(ch)
            }
        };
        if let Some(&q) = p.get(*i) {
            atom = match q {
                '*' => {
                    *i += 1;
                    Rx::Repeat { node: Box::new(atom), min: 0, max: None }
                }
                '+' => {
                    *i += 1;
                    Rx::Repeat { node: Box::new(atom), min: 1, max: None }
                }
                '?' => {
                    *i += 1;
                    Rx::Repeat { node: Box::new(atom), min: 0, max: Some(1) }
                }
                _ => atom,
            };
        }
        seq.push(atom);
    }
    Ok(Rx::Seq(seq))
}

fn parse_char_class(p: &[char], i: &mut usize) -> Result<Rx, OxidbError> {
    *i += 1;
    let negated = p.get(*i) == Some(&'^');
    if negated {
        *i += 1;
    }
    let mut ranges = Vec::new();
    while *i < p.len() && p[*i] != ']' {
        let start = if p[*i] == '\\' && *i + 1 < p.len() {
            *i += 1;
            p[*i]
        } else {
            p[*i]
        };
        *i += 1;
        if p.get(*i) == Some(&'-') && p.get(*i + 1).is_some_and(|&c| c != ']') {
            *i += 1;
            let end = p[*i];
            *i += 1;
            ranges.push((start, end));
        } else {
            ranges.push((start, start));
        }
    }
    if p.get(*i) != Some(&']') {
        return Err(OxidbError::SqlParsing("Unclosed '[' in regex".into()));
    }
    *i += 1;
    Ok(Rx::Class { negated, ranges })
}

fn escape_node(ch: char) -> Rx {
    match ch {
        'd' => Rx::Class { negated: false, ranges: vec![('0', '9')] },
        'D' => Rx::Class { negated: true, ranges: vec![('0', '9')] },
        'w' => Rx::Class {
            negated: false,
            ranges: vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')],
        },
        'W' => Rx::Class {
            negated: true,
            ranges: vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')],
        },
        's' => Rx::Class {
            negated: false,
            ranges: vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')],
        },
        other => Rx::Lit(other),
    }
}

fn match_seq(node: &Rx, t: &[char], pos: usize, steps: &mut usize) -> Result<bool, OxidbError> {
    let mut ends = Vec::new();
    match_ends(node, t, pos, steps, &mut ends)?;
    Ok(!ends.is_empty())
}

fn match_ends(
    node: &Rx,
    t: &[char],
    pos: usize,
    steps: &mut usize,
    out: &mut Vec<usize>,
) -> Result<(), OxidbError> {
    *steps += 1;
    if *steps > MAX_REGEX_STEPS {
        return Err(OxidbError::Execution("Regex evaluation step limit exceeded".into()));
    }
    match node {
        Rx::Lit(c) => {
            if t.get(pos) == Some(c) {
                out.push(pos + 1);
            }
        }
        Rx::Any => {
            if pos < t.len() && t[pos] != '\n' {
                out.push(pos + 1);
            }
        }
        Rx::Start => {
            if pos == 0 {
                out.push(pos);
            }
        }
        Rx::End => {
            if pos == t.len() {
                out.push(pos);
            }
        }
        Rx::Class { negated, ranges } => {
            if let Some(&ch) = t.get(pos) {
                let hit = ranges.iter().any(|&(a, b)| ch >= a && ch <= b);
                if hit != *negated {
                    out.push(pos + 1);
                }
            }
        }
        Rx::Alt(branches) => {
            for b in branches {
                match_ends(b, t, pos, steps, out)?;
            }
        }
        Rx::Seq(items) => {
            let mut cur = vec![pos];
            for item in items {
                let mut next = Vec::new();
                for p in cur {
                    match_ends(item, t, p, steps, &mut next)?;
                }
                next.sort_unstable();
                next.dedup();
                if next.is_empty() {
                    return Ok(());
                }
                cur = next;
            }
            out.extend(cur);
        }
        Rx::Repeat { node, min, max } => {
            let mut cur = vec![pos];
            let mut count = 0usize;
            if *min == 0 {
                out.push(pos);
            }
            while max.is_none_or(|m| count < m) {
                count += 1;
                let mut next = Vec::new();
                for p in &cur {
                    match_ends(node, t, *p, steps, &mut next)?;
                }
                next.sort_unstable();
                next.dedup();
                if next.is_empty() || next == cur {
                    break;
                }
                if count >= *min {
                    out.extend(next.iter().copied());
                }
                cur = next;
            }
        }
    }
    Ok(())
}

/// SQL wildcards, literal dot and whole-string matching.
pub(super) fn similar(text: &str, pattern: &str) -> Result<bool, OxidbError> {
    let mut translated = String::from("^(");
    let mut class = false;
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                let literal = chars
                    .next()
                    .ok_or_else(|| OxidbError::SqlParsing("Trailing SIMILAR escape".into()))?;
                if !literal.is_alphanumeric() {
                    translated.push('\\');
                }
                translated.push(literal);
            }
            '[' => {
                class = true;
                translated.push(ch);
            }
            ']' => {
                class = false;
                translated.push(ch);
            }
            '%' if !class => translated.push_str(".*"),
            '_' if !class => translated.push('.'),
            '.' | '^' | '$' if !class => {
                translated.push('\\');
                translated.push(ch);
            }
            _ => translated.push(ch),
        }
    }
    translated.push_str(")$");
    regex_match(text, &translated, false)
}
