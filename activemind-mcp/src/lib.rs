//! activemind-mcp — an MCP server for the activemind-* tools.
//!
//! [`protocol`] holds the JSON-RPC protocol and the dispatch chain of one tool
//! call (row cap, handler, CSV export). It is generic over the tool context and
//! over the [`protocol::Host`] that embeds the tools, so another application can
//! serve its own tools with the same code. [`config`] and [`context`] build the
//! stand-alone server of the `activemind-mcp` binary.

pub mod config;
pub mod context;
pub mod protocol;
