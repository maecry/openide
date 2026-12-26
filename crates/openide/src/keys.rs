//! API keys: in the system's credential store, or in an environment variable the user names.
//! `set_key`, `delete_key` and `get_key` can block for long (the system may ask for a password):
//! never call them, nor `refusal`, `confirm` and `key_server`, on the UI thread.
//!
//! A stored key is kept together with the server it is for, in one entry of the store, and goes to
//! no other. The settings file cannot say so: whoever changes an address there could change that too.

use std::collections::BTreeSet;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};

use openide_agent::config::Provider;
use rune::credentials::Credentials;

const SERVICE: &str = "openide";

/// An entry is this, the server, a line end, and the key. One without this is from before, when the
/// server was not noted.
const MARK: &str = "openide-key-for ";

/// Providers whose stored key should be gone but could not be deleted. It may be for another server,
/// so it must not be sent.
// shortcut: forgotten when the app ends, and the key then goes to its own server again; note it in
// the entry if a store that refuses both deleting and writing turns up.
static STUCK: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn stuck() -> MutexGuard<'static, BTreeSet<String>> {
    STUCK.lock().unwrap_or_else(PoisonError::into_inner)
}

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

/// The part of a base URL that says who gets the key: scheme, host and port.
pub fn server(url: &str) -> String {
    let host = url.find("://").map_or(0, |i| i + 3);
    let end = url[host..].find('/').map_or(url.len(), |i| host + i);
    url[..end].to_ascii_lowercase()
}

/// Stores the provider's key in place of the old one, for the server the provider has now. A blank
/// key deletes it.
pub fn set_key(p: &Provider, key: &str) -> Result<(), String> {
    let Some(key) = trim_key(key) else {
        return delete_key(&p.name);
    };
    write(&p.name, &format!("{MARK}{}\n{key}", server(&p.base_url)))?;
    stuck().remove(&p.name);
    Ok(())
}

/// The stored key, and the server it is for if that was noted. A store that cannot be read counts as
/// empty; the server then says that the key is missing.
fn stored(provider: &str) -> Option<(Option<String>, String)> {
    let entry = store().read_account(SERVICE, provider).ok().flatten()?;
    let entry = String::from_utf8(entry.secret().to_vec()).ok()?;
    let (server, key) = match entry.strip_prefix(MARK).and_then(|e| e.split_once('\n')) {
        Some((server, key)) => (Some(server.to_owned()), key),
        None => (None, entry.as_str()),
    };
    Some((server, trim_key(key)?.to_owned()))
}

/// The server that the stored key is for, "" if that was not noted. `None` without a key.
pub fn key_server(provider: &str) -> Option<String> {
    stored(provider).map(|(server, _)| server.unwrap_or_default())
}

/// Lets the stored key go to the server the provider has now. Only for a user who was shown it.
pub fn confirm(p: &Provider) -> Result<(), String> {
    match stored(&p.name) {
        Some((_, key)) => set_key(p, &key),
        None => Ok(()),
    }
}

fn write(provider: &str, key: &str) -> Result<(), String> {
    #[cfg(test)]
    tests::fail("write", provider)?;
    store()
        .write_account(SERVICE, provider, key.as_bytes())
        .map_err(|e| e.to_string())
}

fn delete(provider: &str) -> Result<(), String> {
    #[cfg(test)]
    tests::fail("delete", provider)?;
    store()
        .delete_account(SERVICE, provider)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// No error if there was no key. One that cannot be deleted is overwritten with a blank, which counts
/// as none; if that fails too, `refusal` tells.
pub fn delete_key(provider: &str) -> Result<(), String> {
    let gone = delete(provider).or_else(|e| write(provider, " ").map_err(|_| e));
    match gone {
        Ok(()) => stuck().remove(provider),
        Err(_) => stuck().insert(provider.to_owned()),
    };
    gone
}

/// Whether a key is stored that should be gone.
pub fn is_stuck(provider: &str) -> bool {
    stuck().contains(provider)
}

/// Why nothing may be sent for this provider, until a key is saved, confirmed or deleted.
pub fn refusal(p: &Provider) -> Option<String> {
    if pick_key(env_key(p), None).is_some() {
        return None;
    }
    if is_stuck(&p.name) {
        return Some(format!(
            "Nothing sent. An old key for {}, maybe for another server, could not be deleted. Save \
             the right key or delete the old one in Settings.",
            p.name
        ));
    }
    match stored(&p.name)?.0 {
        Some(at) if at == server(&p.base_url) => None,
        Some(_) => Some(
            "This provider's server changed. Confirm it in Settings to use the saved key.".into(),
        ),
        None => Some(format!(
            "Nothing sent. The key for {} was saved by an earlier OpenIDE, which did not note for \
             which server. Confirm the server once in Settings to use the saved key.",
            p.name
        )),
    }
}

fn env_key(p: &Provider) -> Option<String> {
    p.key_env.as_ref().and_then(|name| std::env::var(name).ok())
}

/// The key to send: from the provider's environment variable, else the stored one if it is for the
/// server the provider has now. Ask `refusal` first.
pub fn get_key(p: &Provider) -> Option<String> {
    let here = Some(server(&p.base_url));
    let stored = stored(&p.name).filter(|(at, _)| *at == here);
    pick_key(env_key(p), stored.map(|(_, key)| key))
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
pub mod tests {
    use super::*;

    /// What the test store refuses: "write" or "delete", and for which provider.
    pub static BROKEN: Mutex<Vec<(&str, &str)>> = Mutex::new(Vec::new());

    pub fn fail(what: &str, provider: &str) -> Result<(), String> {
        match BROKEN.lock().unwrap().contains(&(what, provider)) {
            true => Err("the store is broken on purpose".into()),
            false => Ok(()),
        }
    }

    #[test]
    fn a_key_that_cannot_be_deleted_is_made_blank_or_blocked() {
        let p = Provider {
            name: "stuck key".into(),
            ..Provider::default()
        };
        set_key(&p, "old").unwrap();
        BROKEN.lock().unwrap().push(("delete", "stuck key"));
        delete_key(&p.name).unwrap();
        assert_eq!((get_key(&p), refusal(&p)), (None, None));

        set_key(&p, "old").unwrap();
        BROKEN.lock().unwrap().push(("write", "stuck key"));
        assert!(delete_key(&p.name).is_err() && set_key(&p, "new").is_err());
        assert!(refusal(&p).is_some());
        // A key from the environment is not the stored one.
        let env = Provider {
            key_env: Some("CARGO_PKG_NAME".into()),
            ..p.clone()
        };
        assert_eq!(refusal(&env), None);
        BROKEN.lock().unwrap().retain(|b| b.1 != "stuck key");
        set_key(&p, "new").unwrap();
        assert_eq!((get_key(&p).as_deref(), refusal(&p)), (Some("new"), None));
        delete_key(&p.name).unwrap();
    }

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
        set_key(&a, " one ").unwrap();
        set_key(&b, "two").unwrap();
        assert_eq!(get_key(&a).as_deref(), Some("one"));
        set_key(&a, " ").unwrap();
        assert_eq!(get_key(&a), None);
        delete_key(&a.name).unwrap(); // none there: not an error
        assert_eq!(get_key(&b).as_deref(), Some("two"));
        delete_key(&b.name).unwrap();
        assert_eq!(get_key(&b), None);
        assert!(set_key(&provider(""), "x").is_err());
    }

    #[test]
    fn a_key_goes_only_to_the_server_it_was_saved_for() {
        let at = |url: &str| Provider {
            name: "bound key".into(),
            base_url: url.into(),
            ..Provider::default()
        };
        let a = at("https://a.example/v1");
        set_key(&a, "k").unwrap();
        for same in [
            "https://a.example/v1",
            "HTTPS://A.example/v2",
            "https://a.example",
        ] {
            assert_eq!(get_key(&at(same)).as_deref(), Some("k"), "{same}");
            assert_eq!(refusal(&at(same)), None);
        }
        for other in [
            "",
            "https://",
            "http://a.example/v1",
            "https://a.example:8443/v1",
            "https://a.example.evil.com/v1",
            "https://a.example@evil.com/v1",
            r"https://a.example\@evil.com/v1",
            "https://evil.com/https://a.example",
            " https://a.example/v1",
        ] {
            assert_eq!(get_key(&at(other)), None, "{other}");
            assert!(refusal(&at(other)).unwrap().contains("server changed"));
        }
        // It is still there for its own.
        assert_eq!(get_key(&a).as_deref(), Some("k"));
        let b = at("https://b.example/v1");
        confirm(&b).unwrap();
        assert_eq!((get_key(&b).as_deref(), get_key(&a)), (Some("k"), None));
        delete_key(&a.name).unwrap();
        assert_eq!((refusal(&a), key_server(&a.name)), (None, None));
        confirm(&b).unwrap();
        assert_eq!(key_server(&b.name), None);
    }

    #[test]
    fn a_key_from_an_earlier_version_is_asked_about_once() {
        for url in ["https://a.example/v1", ""] {
            let p = Provider {
                name: "early key".into(),
                base_url: url.into(),
                ..Provider::default()
            };
            write(&p.name, "sk-early").unwrap();
            assert_eq!(get_key(&p), None);
            let why = refusal(&p).unwrap();
            assert!(why.contains("earlier OpenIDE") && !why.contains("sk-early"));
            assert_eq!(key_server(&p.name).as_deref(), Some(""));
            confirm(&p).unwrap();
            assert_eq!(
                (get_key(&p).as_deref(), refusal(&p)),
                (Some("sk-early"), None)
            );
            delete_key(&p.name).unwrap();
        }
    }
}
