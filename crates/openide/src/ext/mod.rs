//! VS Code's extensions.

#[cfg(not(feature = "extensions"))]
mod off;
#[cfg_attr(not(test), expect(dead_code, reason = "nothing starts the host yet"))]
mod runtime;
#[cfg_attr(
    any(not(test), not(feature = "extensions")),
    expect(dead_code, reason = "nothing shows the list yet")
)]
mod store;
#[cfg(feature = "extensions")]
#[cfg_attr(not(test), expect(dead_code, reason = "as `store`"))]
mod store_native;

#[cfg(not(feature = "extensions"))]
use off::{clean_up, run};
#[cfg(feature = "extensions")]
use store_native::{clean_up, run};
