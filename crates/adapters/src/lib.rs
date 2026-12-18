//! Format adapters: unpack dirty payloads, parse the four source-list
//! formats, tag adult status, de-duplicate into mirror groups, and render
//! subscription documents per client and scope.

pub mod aggregate;
pub mod parse;
pub mod render;
pub mod unpack;

pub use aggregate::{SeedInput, aggregate};
pub use parse::{Format, RawSource, parse};
pub use render::{Client, Scope, render, render_filtered, render_scored};
