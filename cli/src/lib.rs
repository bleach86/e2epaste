//! e2ep: a client for e2ePaste. Pastes are encrypted and decrypted on this
//! machine, in the same format the site's pages use; the server only ever
//! gets ciphertext, and the key stays in the link's #fragment.

pub mod api;
mod backend;
pub mod crypto;
pub mod error;
pub mod link;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod ops;
pub mod report;

pub use backend::install_tls_provider;
