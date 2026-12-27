//! API keys: in the system's credential store, or in an environment variable the user names.
//! All but `queue`, `server` and `is_stuck` can block for long (the system may ask for a password):
//! never call them on the UI thread.
//!
//! A stored key is kept together with the server it is for, in one entry of the store, and goes to
//! no other. The settings file cannot say so: whoever changes an address there could change that too.
//! So another address only holds the key back. Nothing deletes a key but the user, by name.

use std::collections::BTreeSet;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};

use openide_agent::config::Provider;
use rune::credentials::{Credential, Credentials};
use zeroize::Zeroizing;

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

/// The part of a base URL that says who gets the key: scheme, host and port. The settings file may
/// have blanks around it, which are no other server.
pub fn server(url: &str) -> String {
    let url = url.trim();
    let host = url.find("://").map_or(0, |i| i + 3);
    let end = url[host..].find('/').map_or(url.len(), |i| host + i);
    url[..end].to_ascii_lowercase()
}

/// Stores the provider's key in place of the old one, for the server the provider has now.
pub fn set_key(p: &Provider, key: &str) -> Result<(), String> {
    let Some(key) = trim_key(key) else {
        return Err("it is empty".into());
    };
    let server = server(&p.base_url);
    let parts = [MARK, &server, "\n", key];
    // With room for all of it: a buffer that grows leaves a copy behind.
    let mut entry = Zeroizing::new(String::with_capacity(parts.map(str::len).iter().sum()));
    parts.iter().for_each(|part| entry.push_str(part));
    write(&p.name, &entry)?;
    stuck().remove(&p.name);
    Ok(())
}

/// An entry of the store with a key in it. Wiped when dropped, so nothing copies the key out of it
/// but what sends it.
struct Stored(Credential);

impl Stored {
    /// The server, "" if that was not noted, and the key.
    fn parts(&self) -> (&str, &str) {
        let entry = str::from_utf8(self.0.secret()).unwrap_or_default();
        let noted = entry.strip_prefix(MARK).and_then(|e| e.split_once('\n'));
        let (server, key) = noted.unwrap_or(("", entry));
        (server, key.trim())
    }
}

/// `None` if there is no key. An error is not that: there may be one.
fn stored(provider: &str) -> Result<Option<Stored>, String> {
    #[cfg(test)]
    tests::fail("read", provider)?;
    let entry = store().read_account(SERVICE, provider);
    let Some(entry) = entry.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if str::from_utf8(entry.secret()).is_err() {
        return Err("it is not text".into());
    }
    Ok(Some(Stored(entry)).filter(|s| !s.parts().1.is_empty()))
}

/// The server that the stored key is for, "" if that was not noted. `None` without a key.
pub fn key_server(provider: &str) -> Result<Option<String>, String> {
    Ok(stored(provider)?.map(|s| s.parts().0.to_owned()))
}

/// Lets the stored key go to the server the provider has now. Only for a user who was shown it, and
/// that it is for `shown`: another window may have stored another since. Whether there is a key.
pub fn confirm(p: &Provider, shown: Option<&str>) -> Result<bool, String> {
    match stored(&p.name)? {
        Some(s) if Some(s.parts().0) == shown => set_key(p, s.parts().1).map(|()| true),
        Some(_) => Err("the saved key is now for another server than the one shown".into()),
        None => Ok(false),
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

/// The key to send, if there is one: from the provider's environment variable, else the stored one.
/// Or why nothing may be sent, until a key is saved, confirmed or deleted.
pub fn to_send(p: &Provider) -> Result<Option<String>, String> {
    if let Some(key) = env_key(p) {
        return Ok(Some(key));
    }
    let name = &p.name;
    if is_stuck(name) {
        return Err(format!(
            "Nothing sent. An old key for {name}, maybe for another server, could not be deleted. \
             Save the right key or delete the old one in Settings."
        ));
    }
    let stored = stored(name)
        .map_err(|_| format!("Could not read the saved key for {name}. Nothing sent."))?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    match stored.parts() {
        ("", _) => Err(format!(
            "Nothing sent. The key for {name} was saved by an earlier OpenIDE, which did not note \
             for which server. Confirm the server once in Settings to use the saved key."
        )),
        (at, key) if at == server(&p.base_url) => Ok(Some(key.to_owned())),
        _ => Err(format!(
            "Nothing sent. {name}'s server changed. Confirm it in Settings to use the saved key."
        )),
    }
}

fn env_key(p: &Provider) -> Option<String> {
    let key = std::env::var(p.key_env.as_ref()?).ok()?;
    trim_key(&key).map(str::to_owned)
}

fn trim_key(key: &str) -> Option<&str> {
    Some(key.trim()).filter(|key| !key.is_empty())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A key as an earlier version stored it.
    pub fn write_bare(provider: &str, key: &str) {
        write(provider, key).unwrap();
    }

    /// What the test store refuses: "read", "write" or "delete", and for which provider.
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
            base_url: "https://a.example".into(),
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
    fn a_store_that_cannot_be_read_sends_and_confirms_nothing() {
        let p = Provider {
            name: "unreadable".into(),
            base_url: "https://a.example".into(),
            ..Provider::default()
        };
        set_key(&p, "k").unwrap();
        let b = Provider {
            base_url: "https://b.example".into(),
            ..p.clone()
        };
        BROKEN.lock().unwrap().push(("read", "unreadable"));
        for p in [&p, &b] {
            let why = refusal(p).expect("refused");
            assert_eq!(
                why,
                "Could not read the saved key for unreadable. Nothing sent."
            );
            assert_eq!(get_key(p), None);
        }
        assert!(confirm(&b, Some("https://a.example")).is_err());
        BROKEN.lock().unwrap().retain(|b| b.1 != "unreadable");
        assert_eq!(get_key(&p).as_deref(), Some("k"));
        delete_key(&p.name).unwrap();
    }

    pub fn refusal(p: &Provider) -> Option<String> {
        to_send(p).err()
    }

    pub fn get_key(p: &Provider) -> Option<String> {
        to_send(p).ok().flatten()
    }

    #[test]
    fn environment_wins_over_the_store() {
        let p = Provider {
            name: "env wins".into(),
            key_env: Some("CARGO_PKG_NAME".into()),
            ..Provider::default()
        };
        write_bare(&p.name, "stored");
        assert_eq!(get_key(&p).as_deref(), Some("openide"));
        delete_key(&p.name).unwrap();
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
            base_url: "https://a.example".into(),
            ..Provider::default()
        };
        let (a, b) = (provider("keys test A"), provider("keys test B"));
        set_key(&a, " one ").unwrap();
        set_key(&b, "two").unwrap();
        assert_eq!(get_key(&a).as_deref(), Some("one"));
        assert!(set_key(&a, " ").is_err());
        assert_eq!(get_key(&a).as_deref(), Some("one"));
        delete_key(&a.name).unwrap();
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
            " https://a.example/v1",
            "https://a.example ",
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
            "https://a.example @evil.com/v1",
        ] {
            assert_eq!(get_key(&at(other)), None, "{other}");
            assert!(refusal(&at(other)).unwrap().contains("server changed"));
        }
        // It is still there for its own.
        assert_eq!(get_key(&a).as_deref(), Some("k"));
        let b = at("https://b.example/v1");
        // Not one for another server than the user was shown.
        for shown in [None, Some(""), Some("https://b.example")] {
            assert!(confirm(&b, shown).unwrap_err().contains("another server"));
            assert_eq!(key_server(&a.name), Ok(Some("https://a.example".into())));
        }
        confirm(&b, Some("https://a.example")).unwrap();
        assert_eq!((get_key(&b).as_deref(), get_key(&a)), (Some("k"), None));
        delete_key(&a.name).unwrap();
        assert_eq!((refusal(&a), key_server(&a.name)), (None, Ok(None)));
        assert_eq!(confirm(&b, None), Ok(false));
        assert_eq!(key_server(&b.name), Ok(None));
    }

    #[test]
    fn a_key_from_an_earlier_version_is_asked_about_once() {
        for url in ["https://a.example/v1", "https://b.example"] {
            let p = Provider {
                name: "early key".into(),
                base_url: url.into(),
                ..Provider::default()
            };
            write(&p.name, "sk-early").unwrap();
            assert_eq!(get_key(&p), None);
            let why = refusal(&p).unwrap();
            assert!(why.contains("earlier OpenIDE") && !why.contains("sk-early"));
            assert_eq!(key_server(&p.name), Ok(Some(String::new())));
            confirm(&p, Some("")).unwrap();
            assert_eq!(
                (get_key(&p).as_deref(), refusal(&p)),
                (Some("sk-early"), None)
            );
            delete_key(&p.name).unwrap();
        }
    }
}
