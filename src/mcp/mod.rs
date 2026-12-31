//! MCP tools client: configuration store, stdio/HTTP transports, protocol
//! profiles, per-session admission manager and the `nexi mcp` command surface.

#[cfg(test)]
#[path = "../../tests/support/private_temp.rs"]
mod private_temp;

pub(crate) mod auth;
pub(crate) mod childkey;
pub(crate) mod cli;
pub(crate) mod credentials;
pub(crate) mod http;
pub(crate) mod manager;
pub(crate) mod oauth;
pub(crate) mod protocol;
pub(crate) mod stdio;
pub(crate) mod store;
pub(crate) mod toolbox;
