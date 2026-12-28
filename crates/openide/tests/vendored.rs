//! What the crates in `vendor/rscode` call themselves, which is ours only through `openide.patch`.
#![cfg(feature = "extensions")]

#[test]
fn names_are_ours() {
    assert_eq!(exthost::product_name(), "OpenIDE");
    assert_eq!(exthost::session::URL_PROTOCOL, "openide");
    assert_eq!(config::service::FOLDER_CONFIG_DIRS, [".vscode"]);
}
