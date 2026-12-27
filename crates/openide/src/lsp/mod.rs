//! Language servers. So far only the protocol: nothing here knows the app's state.

pub mod client;
#[cfg(test)]
mod fake;
pub mod transport;
pub mod uri;
