//! Performs lexical analysis on string inputs
//!
//! The Lexer module transforms strings into tokens using Strum.
mod error;
mod token;

pub(crate) mod codes;
mod cursor;
mod lexer;

pub use error::LexerError;
pub use lexer::{LenientTokens, Lexer};
pub use token::{
    ArithmeticOperator, Bracket, ComparisonOperator, Identifier, LogicalOperator, Operator,
    QuotationMark, TemplateString, Token, TokenKind,
};
