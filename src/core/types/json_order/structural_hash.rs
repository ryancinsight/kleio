//! Canonical structural hashing without full JSON serialization.
use super::{has_children, json_number, tag, Cursor, Pairs, Token, INLINE_DEPTH};
use serde_json::Value;
use std::hash::{Hash, Hasher};

fn hash_token<H: Hasher>(token: Token<'_>, state: &mut H) {
    match token {
        Token::Key(key) => {
            6_u8.hash(state);
            key.hash(state);
        }
        Token::Node(value) => {
            tag(value).hash(state);
            match value {
                Value::Null => {}
                Value::Bool(value) => value.hash(state),
                // The provider Hash canonicalizes binary64 signed zeros and
                // preserves arbitrary-precision token equality.
                Value::Number(value) => value.hash(state),
                Value::String(value) => value.hash(state),
                Value::Array(values) => values.len().hash(state),
                Value::Object(values) => values.len().hash(state),
            }
        }
    }
}

// Feed canonical structural bytes in bounded chunks. The stream includes
// element counts, key/string lengths and numeric representation tags, so
// it never serializes or allocates proportional to the full JSON value.
struct HashBuffer<'a, H> {
    state: &'a mut H,
    bytes: [u8; 256],
    used: usize,
    arbitrary_precision: bool,
}

impl<'a, H: Hasher> HashBuffer<'a, H> {
    fn new(state: &'a mut H) -> Self {
        Self {
            state,
            bytes: [0; 256],
            used: 0,
            arbitrary_precision: json_number::arbitrary_precision(),
        }
    }

    fn flush(&mut self) {
        if self.used != 0 {
            self.state.write(&self.bytes[..self.used]);
            self.used = 0;
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.len() > self.bytes.len() - self.used {
            self.flush();
            if bytes.len() >= self.bytes.len() {
                self.state.write(bytes);
                return;
            }
        }
        let end = self.used + bytes.len();
        self.bytes[self.used..end].copy_from_slice(bytes);
        self.used = end;
    }

    fn byte(&mut self, value: u8) {
        if self.used == self.bytes.len() {
            self.flush();
        }
        self.bytes[self.used] = value;
        self.used += 1;
    }

    fn length(&mut self, len: usize) {
        self.push(&(len as u64).to_le_bytes());
    }

    fn string(&mut self, value: &str) {
        self.length(value.len());
        self.push(value.as_bytes());
    }

    #[inline]
    fn fixed(&mut self, tag: u8, subtype: u8, bits: u64) {
        if self.used > self.bytes.len() - 10 {
            self.flush();
        }
        self.bytes[self.used] = tag;
        self.bytes[self.used + 1] = subtype;
        self.bytes[self.used + 2..self.used + 10].copy_from_slice(&bits.to_le_bytes());
        self.used += 10;
    }

    #[inline]
    fn number(&mut self, value: &serde_json::Number) {
        if self.arbitrary_precision {
            // Use the provider's exact borrowed token Hash without formatting.
            self.byte(2);
            self.byte(0);
            self.flush();
            value.hash(self.state);
        } else if let Some(unsigned) = value.as_u64() {
            self.fixed(2, 1, unsigned);
        } else if let Some(signed) = value.as_i64() {
            self.fixed(2, 2, signed as u64);
        } else {
            let float = value.as_f64().expect("finite JSON float");
            self.fixed(2, 3, (float + 0.0).to_bits());
        }
    }

    #[inline]
    fn token(&mut self, token: Token<'_>) {
        match token {
            Token::Key(key) => {
                self.byte(6);
                self.string(key);
            }
            Token::Node(Value::Number(value)) => self.number(value),
            Token::Node(value) => {
                self.byte(tag(value));
                match value {
                    Value::Null => {}
                    Value::Bool(value) => self.byte(u8::from(*value)),
                    Value::Number(_) => unreachable!("number token handled above"),
                    Value::String(value) => self.string(value),
                    Value::Array(values) => self.length(values.len()),
                    Value::Object(values) => self.length(values.len()),
                }
            }
        }
    }
}

// Direct bounded recursion for shallow hashing avoids an iterator dispatch
// for every child. At the fixed bound, use the same borrowed cursor.
fn hash_shallow<H: Hasher>(mut value: &Value, out: &mut HashBuffer<'_, H>, depth: usize) {
    loop {
        out.token(Token::Node(value));
        match value {
            Value::Array(values) if values.len() == 1 => {
                value = &values[0];
            }
            Value::Object(values) if values.len() == 1 => {
                let (key, child) = values.iter().next().expect("one object member");
                out.token(Token::Key(key));
                value = child;
            }
            Value::Array(values) if depth < INLINE_DEPTH => {
                for child in values {
                    if has_children(child) {
                        hash_shallow(child, out, depth + 1);
                    } else {
                        out.token(Token::Node(child));
                    }
                }
                return;
            }
            Value::Object(values) if depth < INLINE_DEPTH => {
                let mut pairs = Pairs::new(values);
                while let Some((key, child)) = pairs.next() {
                    out.token(Token::Key(key));
                    if has_children(child) {
                        hash_shallow(child, out, depth + 1);
                    } else {
                        out.token(Token::Node(child));
                    }
                }
                return;
            }
            _ => {
                if has_children(value) {
                    for token in Cursor::new(value).skip(1) {
                        out.token(token);
                    }
                }
                return;
            }
        }
    }
}

pub(in crate::core::types) fn hash<H: Hasher>(value: &Value, state: &mut H) {
    if !has_children(value) {
        hash_token(Token::Node(value), state);
        return;
    }
    let mut out = HashBuffer::new(state);
    hash_shallow(value, &mut out, 0);
    out.flush();
}
