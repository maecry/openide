//! API keys: in the system's credential store, or in an environment variable the user names.
//! `set_key`, `delete_key` and `get_key` can block for long (the system may ask for a password):
//! never call them on the UI thread.

use std::collections::BTreeSet;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};

use openide_agent::config::Provider;
use rune::credentials::Credentials;

const SERVICE: &str = "openide";

/// Providers whose stored key should be gone but could not be deleted. It may be for another server,
/// so it must not be sent.
// shortcut: forgotten when the app ends, and the key is then used again; keep it in the settings
// file if a store that refuses both deleting and writing turns up.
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

/// Stores the provider's key in place of the old one. A blank key deletes it.
pub fn set_key(provider: &str, key: &str) -> Result<(), String> {
    match trim_key(key) {
        Some(key) => {
            write(provider, key)?;
            stuck().remove(provider);
            Ok(())
        }
        None => delete_key(provider),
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

/// Why nothing may be sent for this provider, until a key is saved or the old one deleted.
pub fn refusal(p: &Provider) -> Option<String> {
    let blocked = stuck().contains(&p.name) && pick_key(env_key(p), None).is_none();
    blocked.then(|| {
        format!(
            "Nothing sent. An old key for {}, maybe for another server, could not be deleted. Save \
             the right key or delete the old one in Settings.",
            p.name
        )
    })
}

fn env_key(p: &Provider) -> Option<String> {
    p.key_env.as_ref().and_then(|name| std::env::var(name).ok())
}

/// The key to send: from the provider's environment variable, else the stored one. Ask `refusal`
/// first.
pub fn get_key(p: &Provider) -> Option<String> {
    // A store that cannot be read counts as empty; the server then says that the key is missing.
    let stored = store().read_account(SERVICE, &p.name).ok().flatten();
    pick_key(
        env_key(p),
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
        set_key(&p.name, "old").unwrap();
        BROKEN.lock().unwrap().push(("delete", "stuck key"));
        delete_key(&p.name).unwrap();
        assert_eq!((get_key(&p), refusal(&p)), (None, None));

        set_key(&p.name, "old").unwrap();
        BROKEN.lock().unwrap().push(("write", "stuck key"));
        assert!(delete_key(&p.name).is_err() && set_key(&p.name, "new").is_err());
        assert!(refusal(&p).is_some());
        // A key from the environment is not the stored one.
        let env = Provider {
            key_env: Some("CARGO_PKG_NAME".into()),
            ..p.clone()
        };
        assert_eq!(refusal(&env), None);
        BROKEN.lock().unwrap().retain(|b| b.1 != "stuck key");
        set_key(&p.name, "new").unwrap();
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
