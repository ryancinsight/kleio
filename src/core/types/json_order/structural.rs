//! Borrowed, exact structural traversal independent of recursion depth.
use super::json_number;
use serde_json::{map, Map, Value};
use std::cmp::Ordering;
use std::slice;
use std::sync::OnceLock;

// Most database JSON is shallow. Spill only active ancestor frames, never
// siblings or cloned subtrees.
pub(super) const INLINE_DEPTH: usize = 8;

enum Pairs<'a> {
    Ordered(map::Iter<'a>),
    Sorted(std::vec::IntoIter<(&'a String, &'a Value)>),
}

impl<'a> Pairs<'a> {
    fn new(value: &'a Map<String, Value>) -> Self {
        // Features can be unified by another consumer. Test the actual provider
        // once; the default ordered map needs neither sorting nor allocation.
        static INSERTION_ORDER: OnceLock<bool> = OnceLock::new();
        let insertion_order = *INSERTION_ORDER.get_or_init(|| {
            let mut probe = Map::new();
            probe.insert("z".into(), Value::Null);
            probe.insert("a".into(), Value::Null);
            !probe.keys().is_sorted()
        });
        if insertion_order && !value.keys().is_sorted() {
            let mut pairs: Vec<_> = value.iter().collect();
            pairs.sort_unstable_by_key(|(key, _)| *key);
            Self::Sorted(pairs.into_iter())
        } else {
            Self::Ordered(value.iter())
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Ordered(iter) => iter.len() == 0,
            Self::Sorted(iter) => iter.len() == 0,
        }
    }

    fn next(&mut self) -> Option<(&'a String, &'a Value)> {
        match self {
            Self::Ordered(iter) => iter.next(),
            Self::Sorted(iter) => iter.next(),
        }
    }
}

enum Frame<'a> {
    Array(slice::Iter<'a, Value>),
    Object { pairs: Pairs<'a>, pending: Option<&'a Value> },
}

#[derive(Clone, Copy)]
enum Token<'a> {
    Node(&'a Value),
    Key(&'a str),
}

impl<'a> Frame<'a> {
    fn next(&mut self) -> Option<(Token<'a>, bool)> {
        match self {
            Self::Array(iter) => {
                let value = iter.next()?;
                Some((Token::Node(value), iter.len() == 0))
            }
            Self::Object { pairs, pending } => {
                if let Some(value) = pending.take() {
                    Some((Token::Node(value), pairs.is_empty()))
                } else {
                    let (key, value) = pairs.next()?;
                    *pending = Some(value);
                    Some((Token::Key(key), false))
                }
            }
        }
    }
}

struct Cursor<'a> {
    root: Option<&'a Value>,
    inline: [Option<Frame<'a>>; INLINE_DEPTH],
    inline_len: usize,
    spill: Vec<Frame<'a>>,
}

impl<'a> Cursor<'a> {
    fn new(root: &'a Value) -> Self {
        Self {
            root: Some(root),
            inline: std::array::from_fn(|_| None),
            inline_len: 0,
            spill: Vec::new(),
        }
    }

    fn push(&mut self, frame: Frame<'a>) {
        if self.inline_len < INLINE_DEPTH {
            debug_assert!(self.spill.is_empty());
            self.inline[self.inline_len] = Some(frame);
            self.inline_len += 1;
        } else {
            self.spill.push(frame);
        }
    }

    fn children(&mut self, token: Token<'a>) {
        match token {
            Token::Node(Value::Array(values)) if !values.is_empty() => {
                self.push(Frame::Array(values.iter()));
            }
            Token::Node(Value::Object(values)) if !values.is_empty() => {
                self.push(Frame::Object { pairs: Pairs::new(values), pending: None });
            }
            _ => {}
        }
    }
}

impl<'a> Iterator for Cursor<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let token = if let Some(root) = self.root.take() {
            Token::Node(root)
        } else if let Some(frame) = self.spill.last_mut() {
            let (token, finished) = frame.next().expect("occupied spill frame");
            if finished {
                self.spill.pop();
            }
            token
        } else if self.inline_len != 0 {
            let last = self.inline_len - 1;
            let (token, finished) = self.inline[last]
                .as_mut()
                .expect("occupied inline frame")
                .next()
                .expect("nonempty frame");
            if finished {
                self.inline[last] = None;
                self.inline_len = last;
            }
            token
        } else {
            return None;
        };
        self.children(token);
        Some(token)
    }
}

fn tag(value: &Value) -> u8 {
    match value {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Number(_) => 2,
        Value::String(_) => 3,
        Value::Array(_) => 4,
        Value::Object(_) => 5,
    }
}

// Only compare this node's scalar payload/length. Descendants are visited
// separately, so an early difference never reads the remaining subtree.
#[inline]
fn node_cmp(left: &Value, right: &Value) -> Ordering {
    match (left, right) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Number(a), Value::Number(b)) => json_number::cmp(a, b),
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Array(a), Value::Array(b)) => a.len().cmp(&b.len()),
        (Value::Object(a), Value::Object(b)) => a.len().cmp(&b.len()),
        _ => tag(left).cmp(&tag(right)),
    }
}

fn node_eq(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Array(a), Value::Array(b)) => a.len() == b.len(),
        (Value::Object(a), Value::Object(b)) => a.len() == b.len(),
        _ => false,
    }
}

impl PartialEq for Token<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Key(a), Self::Key(b)) => a == b,
            (Self::Node(a), Self::Node(b)) => node_eq(a, b),
            _ => false,
        }
    }
}
impl Eq for Token<'_> {}
impl PartialOrd for Token<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Token<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (*self, *other) {
            (Self::Key(a), Self::Key(b)) => a.cmp(b),
            (Self::Node(a), Self::Node(b)) => node_cmp(a, b),
            (Self::Key(_), Self::Node(_)) => Ordering::Greater,
            (Self::Node(_), Self::Key(_)) => Ordering::Less,
        }
    }
}

#[inline]
fn has_children(value: &Value) -> bool {
    match value {
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
        _ => false,
    }
}

#[inline]
pub(super) fn compare(left: &Value, right: &Value, inline_limit: usize) -> Ordering {
    compare_shallow(left, right, inline_limit.min(INLINE_DEPTH))
}

#[inline]
fn compare_shallow(left: &Value, right: &Value, depth: usize) -> Ordering {
    match (left, right) {
        (Value::Array(a), Value::Array(b)) => {
            let order = a.len().cmp(&b.len());
            if !order.is_eq() || a.is_empty() {
                order
            } else if depth == 0 {
                compare_descendants(left, right)
            } else {
                compare_arrays(a, b, depth - 1)
            }
        }
        (Value::Object(a), Value::Object(b)) => {
            let order = a.len().cmp(&b.len());
            if !order.is_eq() || a.is_empty() {
                order
            } else if depth == 0 {
                compare_descendants(left, right)
            } else {
                compare_objects(a, b, depth - 1)
            }
        }
        _ => node_cmp(left, right),
    }
}

fn compare_arrays(left: &[Value], right: &[Value], depth: usize) -> Ordering {
    for (a, b) in left.iter().zip(right) {
        let order = compare_shallow(a, b, depth);
        if !order.is_eq() {
            return order;
        }
    }
    Ordering::Equal
}

fn compare_objects(
    left: &Map<String, Value>,
    right: &Map<String, Value>,
    depth: usize,
) -> Ordering {
    let (mut a, mut b) = (Pairs::new(left), Pairs::new(right));
    while let (Some((key_a, value_a)), Some((key_b, value_b))) = (a.next(), b.next()) {
        let order = key_a.cmp(key_b).then_with(|| compare_shallow(value_a, value_b, depth));
        if !order.is_eq() {
            return order;
        }
    }
    Ordering::Equal
}

#[inline(never)]
fn compare_descendants(left: &Value, right: &Value) -> Ordering {
    Cursor::new(left).skip(1).cmp(Cursor::new(right).skip(1))
}

pub(super) fn equal(left: &Value, right: &Value) -> bool {
    node_eq(left, right)
        && (!has_children(left) || Cursor::new(left).skip(1).eq(Cursor::new(right).skip(1)))
}

#[path = "structural_hash.rs"]
mod hashing;

pub(super) use hashing::hash;
