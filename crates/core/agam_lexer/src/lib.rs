//! # agam_lexer
//!
//! Dual-mode tokenizer for the Agam programming language.
//!
//! Supports two syntax modes:
//! - `@lang.base` — Python-like, indentation-significant
//! - `@lang.advance` — C++/Java-like, brace-delimited
//!
//! Both modes produce the same `Token` stream, enabling a unified parser.

mod cursor;
mod lexer;
mod token;

pub use lexer::{Lexer, SyntaxMode};
pub use token::{Token, TokenKind};

use agam_errors::span::SourceId;

/// Convenience function: tokenize a source string into a Vec of tokens.
pub fn tokenize(source: &str, source_id: SourceId) -> Vec<Token> {
    tokenize_with_mode(source, source_id).0
}

/// Tokenize a source string and return both the token stream and the detected [`SyntaxMode`].
pub fn tokenize_with_mode(source: &str, source_id: SourceId) -> (Vec<Token>, SyntaxMode) {
    let mut lexer = Lexer::new(source, source_id);
    let mode = lexer.mode;
    let mut tokens = Vec::new();
    loop {
        let tok = lexer.next_token();
        let is_eof = tok.kind == TokenKind::Eof;
        tokens.push(tok);
        if is_eof {
            break;
        }
    }
    (tokens, mode)
}
