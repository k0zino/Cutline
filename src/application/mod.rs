//! Application-layer operations independent of Pi turns and transport tokens.
//!
//! T06-A starts with the read-only `inspect_project` operation. The old Pi tool
//! entry point remains as a thin adapter while CLI/MCP entry points can later
//! call the same functions with an explicit project context.

pub mod edit;
pub mod inspect;
pub mod locate;
pub mod speech;

use std::fmt;

/// Structured application error shared by non-Pi entry points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicationError {
    pub code: &'static str,
    pub message: String,
}

impl ApplicationError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

impl fmt::Display for ApplicationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ApplicationError {}
