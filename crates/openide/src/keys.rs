//! API keys: in the system's credential store, or in an environment variable the user names.
//! `set_key`, `delete_key` and `get_key` can block for long (the system may ask for a password):
//! never call them on the UI thread.

use std::sync::mpsc::{Sender, channel};

use openide_agent::config::Provider;
use rune::credentials::Credentials;

const SERVICE: &str = "openide";

pub type Job = Box<dyn FnOnce() + Send>;

/// A thread for jobs that use keys. It runs them in the order sent, so that a request sees the key
/// typed just before it. Ends when the sender is dropped.
pub fn queue() -> Sender<Job> {
    let (tx, rx) = channel::<Job>();
    std::thread::spawn(move || rx.into_iter().for_each(|job| job()));
    tx
}

#[cfg(not(test))]
fn store() -> Credentials {
    Credentials::system()
}

/// Rune cannot tell a test from the app, so tests must not ask it for the system's store.
#[cfg(test)]
fn store() -> Credentials {
    static STORE: std::sync::OnceLock<Credentials> = std::sync::OnceLock::new();
    STORE.get_or_init(Credentials::memory).clone()
}

/// Stores the provider's key in place of the old one. A blank key deletes it.
pub fn set_key(provider: &str, key: &str) -> Result<(), String> {
    match trim_key(key) {
        Some(key) => store()
            .write_account(SERVICE, provider, key.as_bytes())
            .map_err(|e| e.to_string()),
        None => delete_key(provider),
    }
}

/// No error if there was no key.
pub fn delete_key(provider: &str) -> Result<(), String> {
    store()
        .delete_account(SERVICE, provider)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// The key to send: from the provider's environment variable, else the stored one.
pub fn get_key(p: &Provider) -> Option<String> {
    let env = p.key_env.as_ref().and_then(|name| std::env::var(name).ok());
    // A store that cannot be read counts as empty; the server then says that the key is missing.
    let stored = store().read_account(SERVICE, &p.name).ok().flatten();
    pick_key(
        env,
        stored.and_then(|c| String::from_utf8(c.secret().to_vec()).ok()),
    )
}

fn pick_key(env: Option<String>, stored: Option<String>) -> Option<String> {
    [env, stored]
        .into_iter()
        .flatten()
        .find_map(|key| trim_key(&key).map(str::to_owned))
}

fn trim_key(key: &str) -> Option<&str> {
    Some(key.trim()).filter(|key| !key.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_wins_over_the_store() {
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(pick_key(some(" env "), some("stored")), some("env"));
        assert_eq!(pick_key(some(" "), some("\tstored\n")), some("stored"));
        assert_eq!(pick_key(None, some("stored")), some("stored"));
        assert_eq!(pick_key(None, some("  ")), None);
        assert_eq!(pick_key(None, None), None);
    }

    #[test]
    fn trim_key_drops_blank_keys() {
        assert_eq!(trim_key("  k \r\n"), Some("k"));
        assert_eq!(trim_key(" \n"), None);
    }

    #[test]
    fn stored_keys_are_per_provider_and_deletable() {
        let provider = |name: &str| Provider {
            name: name.into(),
            ..Provider::default()
        };
        let (a, b) = (provider("keys test A"), provider("keys test B"));
        set_key(&a.name, " one ").unwrap();
        set_key(&b.name, "two").unwrap();
        assert_eq!(get_key(&a).as_deref(), Some("one"));
        set_key(&a.name, " ").unwrap();
        assert_eq!(get_key(&a), None);
        delete_key(&a.name).unwrap(); // none there: not an error
        assert_eq!(get_key(&b).as_deref(), Some("two"));
        delete_key(&b.name).unwrap();
        assert_eq!(get_key(&b), None);
        assert!(set_key("", "x").is_err());
    }
}
