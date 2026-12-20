//! The `.kite` language: lexer, parser, and compiler from source to published IR.
//!
//! The crate does no I/O and knows nothing about sessions, storage, or tool
//! execution. A caller compiles against a [`ToolCatalog`], and every tool
//! binding in the result carries the catalog's normalized descriptor JSON,
//! pinned by its digest. What a descriptor means is the caller's business.

mod ast;
mod catalog;
mod compiler;
mod diagnostic;
mod hash;
mod ir;
mod lexer;
pub mod names;
mod parser;

pub use ast::*;
pub use catalog::{CatalogEpochId, ResolvedTool, ToolCatalog};
pub use compiler::{Compilation, CompiledSource, compile, compile_report, compile_source};
pub use diagnostic::*;
pub use ir::*;
pub use parser::{ParseLimits, ParseReport, parse, parse_report};
