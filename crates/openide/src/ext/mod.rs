//! VS Code's extensions.

#[expect(dead_code, reason = "nothing starts it yet")]
mod host;
#[cfg(feature = "extensions")]
#[cfg_attr(not(test), expect(dead_code, reason = "as `host`"))]
mod native;
#[cfg(not(feature = "extensions"))]
mod off;
#[cfg_attr(not(test), expect(dead_code, reason = "as `host`"))]
mod runtime;
#[cfg(feature = "extensions")]
mod services;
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

#[cfg(all(test, feature = "extensions"))]
pub(crate) use {
    runtime::{RuntimeDir, find},
    store::Installed,
};

/// What is in the folder `extensions`.
#[cfg(all(test, feature = "extensions"))]
pub(crate) fn installed(dir: &std::path::Path) -> Vec<Installed> {
    match run(dir, store::Job::List) {
        store::Done::Listed(all, why) if why.is_empty() => all,
        store::Done::Listed(_, why) => panic!("{why:?}"),
        _ => unreachable!(),
    }
}
