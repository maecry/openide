//! Where the folder is that the extension host runs from. `tools/exthost.py` makes it.

use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The versions that belong together. `tools/exthost.py` reads them here.
pub const VSCODE: &str = "1.151.0";
pub const RSCODE: &str = "408c9e284dbfa3ce12127391db5fb3cbb55e3b5d";
pub const BUN: &str = "1.4.5";

/// The most of `exthost.json` that is read, in bytes.
const MAX_ABOUT: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeDir {
    pub root: PathBuf,
}

impl RuntimeDir {
    pub fn bun(&self) -> PathBuf {
        self.root.join("bun.exe")
    }

    pub fn entry(&self) -> PathBuf {
        self.root.join("out-exthost").join("bootstrap-exthost.js")
    }

    /// What Bun runs before it. A folder that was made before there was this file has none.
    #[cfg_attr(not(feature = "extensions"), allow(dead_code))]
    pub fn preload(&self) -> Option<PathBuf> {
        Some(self.root.join("bun-gaps.js")).filter(|file| file.is_file())
    }
}

/// `set` is OPENIDE_EXTHOST_DIR; empty is as if not set. The error is one line for the user, with the folder that was looked in.
pub fn find(set: Option<OsString>, exe: &Path) -> Result<RuntimeDir, String> {
    let places = match set.filter(|set| !set.is_empty()) {
        Some(set) => vec![PathBuf::from(set)],
        None => {
            let beside = exe.with_file_name("exthost");
            let above = exe.parent().and_then(Path::parent);
            let above = above.filter(|_| cfg!(debug_assertions));
            // Last the folder that the script makes, so that an error names it.
            let above = above.map(|dir| dir.join("exthost"));
            std::iter::once(beside).chain(above).collect()
        }
    };
    let there = places.iter().find(|dir| dir.is_dir());
    let place = there.or(places.last()).cloned().unwrap_or_default();
    // The host gets another working directory than ours.
    let root = std::path::absolute(&place).unwrap_or(place);
    check(&root).map_err(|wrong| {
        let root = root.display();
        format!("No extension host: {root} {wrong}. Run tools/exthost.py to make it.")
    })?;
    Ok(RuntimeDir { root })
}

/// What is wrong with the folder, as the end of a sentence.
fn check(root: &Path) -> Result<(), String> {
    let dir = RuntimeDir { root: root.into() };
    if !root.is_dir() {
        return Err("is not there".into());
    }
    if !dir.bun().is_file() || !dir.entry().is_file() || !root.join("node_modules").is_dir() {
        return Err("is not complete".into());
    }
    let mut text = String::new();
    let read = File::open(root.join("exthost.json"))
        .and_then(|file| file.take(MAX_ABOUT + 1).read_to_string(&mut text));
    let whole = read.is_ok() && text.len() as u64 <= MAX_ABOUT;
    let about = whole.then(|| serde_json::from_str::<Value>(&text).ok());
    let Some(about) = about.flatten() else {
        return Err("has no exthost.json that can be read".into());
    };
    let ours = [("vscode", VSCODE), ("rscode", RSCODE), ("bun", BUN)];
    if ours.iter().any(|(name, version)| about[*name] != *version) {
        return Err("is of another version".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    fn make(root: &Path, rscode: &str) {
        fs::create_dir_all(root.join("out-exthost")).unwrap();
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::write(root.join("bun.exe"), "").unwrap();
        fs::write(root.join("out-exthost/bootstrap-exthost.js"), "").unwrap();
        let about = json!({"source": "built", "vscode": VSCODE, "rscode": rscode, "bun": BUN});
        fs::write(root.join("exthost.json"), about.to_string()).unwrap();
    }

    #[test]
    fn the_variable_wins_and_is_alone() {
        let dir = TempDir::new().unwrap();
        let exe = dir.path().join("openide.exe");
        make(&dir.path().join("exthost"), RSCODE);
        let set = dir.path().join("mine");
        fs::create_dir(&set).unwrap();
        let error = find(Some(set.clone().into()), &exe).unwrap_err();
        assert!(error.contains(set.to_str().unwrap()), "{error}");
        make(&set, RSCODE);
        assert_eq!(
            find(Some(set.clone().into()), &exe),
            Ok(RuntimeDir { root: set })
        );
    }

    #[test]
    fn an_empty_variable_is_not_set() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("exthost");
        make(&root, RSCODE);
        let found = find(Some(OsString::new()), &dir.path().join("openide.exe"));
        assert_eq!(found, Ok(RuntimeDir { root }));
    }

    #[test]
    fn a_broken_exthost_json_is_named() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("exthost");
        make(&root, RSCODE);
        fs::write(root.join("exthost.json"), "{\"vscode\": ").unwrap();
        let error = find(None, &dir.path().join("openide.exe")).unwrap_err();
        assert!(error.contains("exthost.json that can be read"), "{error}");
    }

    #[test]
    fn beside_the_exe() {
        let dir = TempDir::new().unwrap();
        let exe = dir.path().join("debug").join("openide.exe");
        let beside = dir.path().join("debug").join("exthost");
        let error = find(None, &exe).unwrap_err();
        assert!(
            error.contains("tools/exthost.py") && !error.contains('\n'),
            "{error}"
        );
        // Where the script puts it, for debug builds.
        let above = dir.path().join("exthost");
        make(&above, RSCODE);
        let found = find(None, &exe).ok();
        assert_eq!(
            found.map(|r| r.root),
            cfg!(debug_assertions).then_some(above)
        );
        make(&beside, RSCODE);
        let found = find(None, &exe).unwrap();
        assert_eq!(found.bun(), beside.join("bun.exe"));
        assert!(found.entry().is_file());
        assert_eq!(found.root, beside);
    }

    #[test]
    fn an_unfinished_folder_is_none() {
        for missing in [
            "bun.exe",
            "out-exthost/bootstrap-exthost.js",
            "node_modules",
            "exthost.json",
        ] {
            let dir = TempDir::new().unwrap();
            let root = dir.path().join("exthost");
            make(&root, RSCODE);
            let path = root.join(missing);
            if path.is_dir() {
                fs::remove_dir(path)
            } else {
                fs::remove_file(path)
            }
            .unwrap();
            let error = find(None, &dir.path().join("openide.exe")).unwrap_err();
            assert!(error.contains(root.to_str().unwrap()), "{missing}: {error}");
        }
    }

    #[test]
    fn another_version_is_none() {
        let dir = TempDir::new().unwrap();
        make(&dir.path().join("exthost"), "0123");
        let error = find(None, &dir.path().join("openide.exe")).unwrap_err();
        assert!(
            error.contains("another version") && error.contains("tools/exthost.py"),
            "{error}"
        );
    }

    #[test]
    fn a_big_exthost_json_is_not_read() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("exthost");
        make(&root, RSCODE);
        let about = root.join("exthost.json");
        let text = fs::read_to_string(&about).unwrap();
        fs::write(&about, format!("{text}{}", " ".repeat(64 * 1024))).unwrap();
        assert!(find(None, &dir.path().join("openide.exe")).is_err());
    }
}
