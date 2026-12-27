//! Paths to file URIs and back.

use std::path::{Component, Path, PathBuf, Prefix};

use lsp_types::Uri;
use openide_agent::workspace::valid_name;

/// `None` for a path that is not absolute or not Unicode.
pub fn uri_of(path: &Path) -> Option<Uri> {
    if !path.is_absolute() {
        return None;
    }
    let mut uri = "file://".to_owned();
    for part in path.components() {
        match part {
            Component::Prefix(p) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                    uri.extend(['/', d.to_ascii_uppercase() as char, ':']);
                }
                Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) => {
                    encode(host.to_str()?, &mut uri);
                    uri.push('/');
                    encode(share.to_str()?, &mut uri);
                }
                _ => return None,
            },
            Component::RootDir => {}
            other => {
                uri.push('/');
                encode(other.as_os_str().to_str()?, &mut uri);
            }
        }
    }
    // The root itself, of a drive or of the system.
    if path.parent().is_none() {
        uri.push('/');
    }
    uri.parse().ok()
}

pub(super) fn encode(part: &str, uri: &mut String) {
    for b in part.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                uri.push(b as char);
            }
            _ => uri.push_str(&format!("%{b:02X}")),
        }
    }
}

fn decode(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let mut digit = || char::from(bytes.next()?).to_digit(16);
                (digit()? * 16 + digit()?) as u8
            }
            _ => b,
        });
    }
    String::from_utf8(out).ok().filter(|t| !t.contains('\0'))
}

/// The absolute path a `file` URI names. A server chose it: `None` for one with `..`, which would
/// only look as if it were inside the folder, for the names of devices, also those of another
/// computer, and for a name that Windows reads as another file's.
pub fn path_of(uri: &Uri) -> Option<PathBuf> {
    let (scheme, rest) = uri.as_str().split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let rest = rest.split(['?', '#']).next()?.strip_prefix("//")?;
    let (host, path) = rest.split_at(rest.find('/')?);
    let host = decode(host)?;
    let host = Some(host).filter(|h| !h.eq_ignore_ascii_case("localhost"));
    let host = host.unwrap_or_default();
    let path = decode(path)?;
    #[cfg(windows)]
    let path = if host.is_empty() {
        let mut path = path[1..].replace('/', r"\");
        path.get_mut(..1)?.make_ascii_uppercase();
        path
    } else {
        format!(r"\\{host}{}", path.replace('/', r"\"))
    };
    #[cfg(not(windows))]
    if !host.is_empty() {
        return None;
    }
    let path = PathBuf::from(path);
    let plain = path.components().all(|c| match c {
        Component::Prefix(p) => match p.kind() {
            Prefix::Disk(_) => true,
            Prefix::UNC(_, share) => {
                let pipes = ["pipe", "mailslot", "ipc$"];
                valid_name(share) && !pipes.iter().any(|p| share.eq_ignore_ascii_case(p))
            }
            _ => false,
        },
        Component::Normal(name) => valid_name(name),
        c => c != Component::ParentDir,
    });
    (plain && path.is_absolute()).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(uri: &str) -> Option<PathBuf> {
        path_of(&uri.parse().ok()?)
    }

    #[test]
    #[cfg(windows)]
    fn paths_and_uris() {
        for (p, uri) in [
            (
                r"G:\New folder\ü#.rs",
                "file:///G:/New%20folder/%C3%BC%23.rs",
            ),
            (r"\\server\share\a", "file://server/share/a"),
            (r"\\server\pipes\a", "file://server/pipes/a"),
            (r"G:\", "file:///G:/"),
        ] {
            assert_eq!(uri_of(Path::new(p)).unwrap().as_str(), uri);
            assert_eq!(path(uri).unwrap(), Path::new(p));
        }
        let verbatim = uri_of(Path::new(r"\\?\UNC\server\share\a")).unwrap();
        assert_eq!(verbatim.as_str(), "file://server/share/a");
        let a = Some(PathBuf::from(r"G:\a.rs"));
        assert_eq!(path("file:///g%3A/a.rs"), a);
        // Compared as text too: `Path` takes the letters of a drive for the same.
        assert_eq!(path("file:///g:/a.rs").unwrap().to_str(), Some(r"G:\a.rs"));
        assert_eq!(path("FILE://localhost/G:/a.rs#L1"), a);
        for none in [
            "untitled:x",
            "file:///G:/%zz",
            "file:///G:/%00",
            "file:///G:/%FF",
            "file:///G:/work/../secret",
            "file:///G:/work/..%5Csecret",
            "file:///G:a.rs",
            "file:///a.rs",
            "file:///%C3%BC:/a.rs",
            "file://./pipe/x",
            "file://server/pipe/x",
            "file://server/PIPE/x",
            "file://127.0.0.1/%70ipe/x",
            "file://server/pipe./x",
            "file://server/mailslot/x",
            "file://server/IPC$/x",
            "file://%3F/G:/a.rs",
            "file:///G:/work/NUL",
            "file:///G:/a.rs::$DATA",
            "file:///G:/a.rs:stream",
            "file:///G:/work/a.",
            "file:///G:/work./a",
        ] {
            assert_eq!(path(none), None, "{none}");
        }
        assert!(uri_of(Path::new(r"a\b.rs")).is_none());
        assert!(uri_of(Path::new(r"\\.\NUL")).is_none());
    }

    #[test]
    #[cfg(not(windows))]
    fn paths_and_uris() {
        let uri = uri_of(Path::new("/New folder/ü#.rs")).unwrap();
        assert_eq!(uri.as_str(), "file:///New%20folder/%C3%BC%23.rs");
        assert_eq!(path_of(&uri).unwrap(), Path::new("/New folder/ü#.rs"));
        for none in [
            "untitled:x",
            "file:///%zz",
            "file:///a/../b",
            "file://server/a",
        ] {
            assert_eq!(path(none), None, "{none}");
        }
    }
}
