//! The folder the user opened, and the one place that decides whether a path is inside it.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

/// The start of the name of a file or folder that the app is about to put in another's place. No
/// part of the project.
pub const TEMP: &str = ".openide-tmp-";

pub fn is_temp(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    name.get(..TEMP.len())
        .is_some_and(|n| n.eq_ignore_ascii_case(TEMP))
}

#[derive(Clone)]
pub struct Workspace {
    root: PathBuf,
    /// See `keep_from_agent`.
    kept: Vec<PathBuf>,
}

impl Workspace {
    pub fn new(root: &Path) -> io::Result<Workspace> {
        let root = canonical(root)?;
        if !root.is_dir() {
            return Err(io::Error::from(io::ErrorKind::NotADirectory));
        }
        let kept = Vec::new();
        Ok(Workspace { root, kept })
    }

    /// The agent's tools never write these files, whatever the user allows: the app's own settings,
    /// which say where keys go and which programs start. They need not lie in the folder or exist.
    pub fn keep_from_agent(&mut self, files: impl IntoIterator<Item = PathBuf>) {
        self.kept.extend(files);
    }

    /// Whether `full`, from `confine`, is one of those files or would be below it.
    // shortcut: goes by the path, so the same file through a network share of this computer is not
    // seen; have `is_link_to_kept` look at files with one name too if that matters.
    pub(crate) fn is_kept(&self, full: &Path) -> bool {
        // Looked up each time: a link or a folder on the way may be new.
        let full = folded(full);
        self.kept.iter().any(|f| full.starts_with(folded(&real(f))))
    }

    /// Whether `file`, open as `full`, is one of those files under another name: a hard link, which may
    /// lead out of the open folder. Looks at them only if the file has more than one name.
    ///
    /// Where the system cannot tell, as on some network drives, it is a file like any other: a hard
    /// link is on the drive of the settings. But if it has other names and the settings cannot be
    /// looked at, it counts as one of them.
    // shortcut: a hard link to a file inside a kept folder is not seen; go through the folder's files
    // if an agent must not get at those.
    pub(crate) fn is_link_to_kept(&self, file: &File, full: &Path) -> bool {
        let Some((names, id)) = identity(file) else {
            return false;
        };
        let is = |kept: &PathBuf| match open_to_ask(kept) {
            Ok(kept) => identity(&kept).is_none_or(|kept| kept.1 == id),
            Err(e) => e.kind() != io::ErrorKind::NotFound,
        };
        names > 1 && !self.is_kept(full) && self.kept.iter().any(is)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// For a path that must exist. Canonicalises; Err if outside root.
    pub fn resolve(&self, rel: &str) -> Result<PathBuf, String> {
        let path = self.resolve_new(rel)?;
        match path.symlink_metadata() {
            Ok(_) => Ok(path),
            Err(e) => Err(format!("{rel}: {e}")),
        }
    }

    /// For a path that may not exist yet. Canonicalises the nearest existing ancestor; Err if outside root.
    pub fn resolve_new(&self, rel: &str) -> Result<PathBuf, String> {
        self.confine(Path::new(rel))
    }

    pub(crate) fn confine(&self, rel: &Path) -> Result<PathBuf, String> {
        let shown = rel.display();
        let outside = || format!("{shown}: outside the open folder");
        // Refused before touching the disk: opening \\server\share sends the user's credentials to it.
        if let Some(first @ Component::Prefix(p)) = rel.components().next()
            && !matches!(p.kind(), std::path::Prefix::Disk(_))
            && self.root.components().next() != Some(first)
        {
            return Err(outside());
        }

        let full = self.root.join(rel);
        let mut existing = PathBuf::new();
        let mut tail = Vec::new();
        for part in full.components() {
            if tail.is_empty() {
                let next = existing.join(part);
                // symlink_metadata, so a dangling link counts as existing and fails to canonicalise.
                match next.symlink_metadata() {
                    Ok(_) => {
                        existing = next;
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("{shown}: {e}")),
                }
            }
            match part {
                Component::Normal(name) => tail.push(name),
                _ => {
                    return Err(format!(
                        "{shown}: '..' is not allowed in a path that does not exist"
                    ));
                }
            }
        }
        let mut path = canonical(&existing).map_err(|e| format!("{shown}: {e}"))?;
        path.extend(tail);

        let inside = path.strip_prefix(&self.root).map_err(|_| outside())?;
        if inside.iter().any(|name| !valid_name(name)) {
            return Err(format!("{shown}: invalid file name"));
        }
        Ok(path)
    }
}

/// False for a name that would open something else than its file: Windows drops trailing dots and
/// spaces, reads ':' as a stream name and takes some names for devices.
pub fn valid_name(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    !cfg!(windows) || !(name.ends_with(['.', ' ']) || name.contains(':') || is_device(&name))
}

/// Whether Windows takes this for a device, whatever the folder: "NUL", and on some versions also
/// "nul.txt".
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let stem = stem.to_ascii_uppercase();
    let port = |rest: &str| {
        let mut digit = rest.chars();
        digit
            .next()
            .is_some_and(|c| matches!(c, '1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'))
            && digit.next().is_none()
    };
    matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ["COM", "LPT"]
            .iter()
            .any(|p| stem.strip_prefix(p).is_some_and(port))
}

/// The real path, also of a file that is not there (yet).
fn real(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let there = |above: &Path| Some(canonical(above).ok()?.join(path.strip_prefix(above).ok()?));
    path.ancestors().find_map(there).unwrap_or(path.clone())
}

/// Opens a file or folder only to ask what it is, so on Windows also one that another program has locked.
fn open_to_ask(path: &Path) -> io::Result<File> {
    let mut how = File::options();
    how.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // `FILE_FLAG_BACKUP_SEMANTICS`: folders do not open without it.
        how.access_mode(0).custom_flags(0x0200_0000);
    }
    how.open(path)
}

/// How many names an open file has, and its drive and number there, which are the same for all of
/// them. `None` if the system does not tell.
#[cfg(windows)]
fn identity(file: &File) -> Option<(u64, (u64, u64))> {
    use std::os::windows::io::AsRawHandle;
    // shortcut: std has these only as unstable (`windows_by_handle`); use that once it is stable.
    unsafe extern "system" {
        fn GetFileInformationByHandle(file: *mut std::ffi::c_void, info: *mut [u32; 13]) -> i32;
    }
    let mut info = [0; 13];
    // SAFETY: the handle is open during the call, and `BY_HANDLE_FILE_INFORMATION` is 13 `u32`.
    let known = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0;
    let [.., drive, _, _, names, high, low] = info.map(u64::from);
    known.then_some((names, (drive, high << 32 | low)))
}

#[cfg(unix)]
fn identity(file: &File) -> Option<(u64, (u64, u64))> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().ok()?;
    Some((meta.nlink(), (meta.dev(), meta.ino())))
}

/// The same for all names of one file.
fn folded(path: &Path) -> PathBuf {
    match cfg!(windows) {
        true => path.to_string_lossy().to_lowercase().into(),
        false => path.to_owned(),
    }
}

fn canonical(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    // \\?\C:\x -> C:\x, which cmd.exe accepts as a working directory. UNC forms are kept.
    #[cfg(windows)]
    if let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
        && rest.as_bytes().get(1) == Some(&b':')
    {
        return Ok(PathBuf::from(rest));
    }
    Ok(path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicBool;

    fn ws() -> (tempfile::TempDir, Workspace) {
        let d = tempfile::tempdir().unwrap();
        let w = Workspace::new(d.path()).unwrap();
        (d, w)
    }

    #[test]
    fn resolve_inside_ok() {
        let (_d, w) = ws();
        fs::write(w.root().join("a.txt"), "x").unwrap();
        assert_eq!(w.resolve("a.txt").unwrap(), w.root().join("a.txt"));
        assert_eq!(w.resolve(".").unwrap(), w.root());
        let abs = w.root().join("a.txt");
        assert_eq!(w.resolve(abs.to_str().unwrap()).unwrap(), abs);
        #[cfg(windows)]
        {
            assert!(!w.root().to_str().unwrap().starts_with(r"\\?\"));
            let upper = abs.to_str().unwrap().to_uppercase();
            assert_eq!(w.resolve(&upper).unwrap(), abs);
        }
    }

    #[test]
    fn resolve_dotdot_refused() {
        let (_d, w) = ws();
        assert!(w.resolve("../x").is_err());
        assert!(w.resolve("..").is_err());
        assert!(w.resolve_new("..").is_err());
        assert!(w.resolve_new("../x").is_err());
    }

    #[test]
    fn resolve_absolute_outside_refused() {
        let (_d, w) = ws();
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("s"), "x").unwrap();
        let p = other.path().join("s");
        assert!(w.resolve(p.to_str().unwrap()).is_err());
        assert!(w.resolve_new(p.to_str().unwrap()).is_err());
        assert!(
            w.resolve_new(other.path().join("n").to_str().unwrap())
                .is_err()
        );
    }

    #[test]
    fn prefix_sibling_refused() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("root")).unwrap();
        fs::create_dir(d.path().join("root2")).unwrap();
        fs::write(d.path().join("root2/s"), "x").unwrap();
        let w = Workspace::new(&d.path().join("root")).unwrap();
        assert!(w.resolve("../root2/s").is_err());
        assert!(w.resolve_new("../root2/n").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_tricks_refused() {
        let (_d, w) = ws();
        for p in [
            r"\\localhost\c$\x",
            "//localhost/c$/x",
            r"\\?\C:\x",
            r"\\.\NUL",
            r"\x",
            "C:x",
        ] {
            assert!(w.resolve_new(p).is_err(), "{p}");
        }
        for p in [
            ".git./config",
            ".git /config",
            ".git::$INDEX_ALLOCATION/config",
            "a./b",
        ] {
            assert!(w.resolve_new(p).is_err(), "{p}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn device_names_refused() {
        let (_d, w) = ws();
        fs::create_dir(w.root().join("sub")).unwrap();
        for p in [
            "NUL",
            "sub/NUL",
            "sub/nul.txt",
            "sub/nul .txt",
            "con",
            "Prn.tar.gz",
            "aux/x",
            "missing/COM1",
            "lpt9.log",
            "com\u{b9}",
            "CONIN$",
        ] {
            assert!(w.resolve_new(p).is_err(), "{p}");
        }
        for p in [
            "null",
            "console.txt",
            "com",
            "com0",
            "com10",
            "lpt",
            "x.nul",
        ] {
            assert!(w.resolve_new(p).is_ok(), "{p}");
        }
    }

    #[test]
    fn resolve_new_in_missing_subdir_ok() {
        let (_d, w) = ws();
        assert_eq!(
            w.resolve_new("a/b/new.txt").unwrap(),
            w.root().join("a").join("b").join("new.txt")
        );
    }

    #[test]
    fn resolve_new_dotdot_refused() {
        let (_d, w) = ws();
        assert!(w.resolve_new("a/../../x").is_err());
        assert!(w.resolve_new("a/../x").is_err());
    }

    /// Directory link `link` -> `target`. False if the OS would not make one.
    pub(crate) fn link_dir(target: &std::path::Path, link: &std::path::Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|o| o.status.success())
        }
    }

    #[test]
    fn link_escaping_root_refused() {
        let (_d, w) = ws();
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("secret.txt"), "needle").unwrap();
        if !link_dir(other.path(), &w.root().join("link")) {
            println!("skipped: could not create a directory link");
            return;
        }
        assert!(w.resolve("link/secret.txt").is_err());
        assert!(w.resolve("link").is_err());
        assert!(w.resolve_new("link/new.txt").is_err());
        assert!(w.resolve_new("link/a/new.txt").is_err());
        assert_eq!(
            crate::tools::search(&w, "needle", &AtomicBool::new(false)).unwrap(),
            "no matches"
        );
        assert!(crate::tools::read_file(&w, "link/secret.txt").is_err());
        assert!(crate::tools::plan_write(&w, "link/new.txt", "x").is_err());

        // A link whose target is gone must not be written through.
        drop(other);
        assert!(w.resolve_new("link").is_err());
        assert!(w.resolve_new("link/new.txt").is_err());
    }
}
