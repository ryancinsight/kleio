use crate::core::query::sql::tokenizer::{Token, Tokenizer};

/// Tokens of `input`, which must be valid.
pub fn tokenize_str(input: &str) -> Vec<Token> {
    let mut tokenizer = Tokenizer::new(input);
    tokenizer.tokenize().unwrap_or_else(|e| panic!("Test tokenizer error: {}", e))
}
