//! What is installed, and the thread that reads, unpacks and removes it. `store_native.rs` does the work.

use std::any::Any;
use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SendError, Sender, channel};

use serde_json::Value;

use super::{clean_up, run};
use crate::app::Wake;

/// The texts are fit to be shown.
#[derive(Clone)]
pub struct Installed {
    /// `publisher.name` in small letters.
    pub id: String,
    pub name: String,
    pub version: String,
    pub publisher: String,
    pub about: String,
    pub folder: PathBuf,
    /// As the host gets it: translated, and without proposed API.
    pub manifest: Arc<Value>,
    pub has_code: bool,
    /// The ids of the extensions that it does not work without, in small letters.
    pub needs: Vec<String>,
    pub commands: Vec<Contributed>,
}

/// A command from a manifest.
#[derive(Clone)]
pub struct Contributed {
    pub id: String,
    /// With its category: "Category: Title".
    pub title: String,
    /// Kept out of the palette by the manifest.
    pub hidden: bool,
}

/// A file that was looked at and can be installed.
pub struct Package {
    pub id: String,
    pub name: String,
    pub version: String,
    pub publisher: String,
    /// It names others that belong to it.
    pub is_pack: bool,
    /// What was read, so that what the user agrees to is what is installed.
    pub(super) archive: Box<dyn Any + Send>,
}

pub enum Job {
    List,
    Check(PathBuf),
    Install(Box<Package>),
    /// By its id.
    Uninstall(String),
}

pub enum Done {
    /// And why others in the list are left out.
    Listed(Result<(Vec<Installed>, Vec<String>), String>),
    Checked(Result<Box<Package>, String>),
    Changed(Result<Vec<Installed>, String>),
}

impl Done {
    pub fn refused(job: &Job, why: &str) -> Done {
        match job {
            Job::List => Done::Listed(Err(why.into())),
            Job::Check(_) => Done::Checked(Err(why.into())),
            Job::Install(_) | Job::Uninstall(_) => Done::Changed(Err(why.into())),
        }
    }
}

/// One thread for all jobs, in order. The first one starts it.
pub struct Store {
    dir: PathBuf,
    wake: Wake,
    worker: OnceCell<(Sender<Job>, Sender<Done>, Receiver<Done>)>,
}

impl Store {
    pub fn new(config_dir: PathBuf, wake: Wake) -> Store {
        let dir = config_dir.join("extensions");
        Store {
            // The host gets another working directory than ours.
            dir: std::path::absolute(&dir).unwrap_or(dir),
            wake,
            worker: OnceCell::new(),
        }
    }

    pub fn send(&self, job: Job) {
        let (jobs, done, _) = self.worker.get_or_init(|| {
            let (tx, jobs) = channel();
            let (done, rx) = channel();
            let (dir, wake) = (self.dir.clone(), self.wake.clone());
            let thread = std::thread::Builder::new().name("ext-store".into());
            let answers = done.clone();
            let work = move || work(&dir, &jobs, &answers, &wake);
            // Without a thread `jobs` is gone, and sending fails.
            thread.spawn(work).ok();
            (tx, done, rx)
        });
        if let Err(SendError(job)) = jobs.send(job) {
            let why = "The thread for extensions is not running.";
            done.send(Done::refused(&job, why)).ok();
            (self.wake)();
        }
    }

    pub fn try_recv(&self) -> Option<Done> {
        self.worker.get()?.2.try_recv().ok()
    }
}

fn work(dir: &Path, jobs: &Receiver<Job>, done: &Sender<Done>, wake: &Wake) {
    // Before the first list: from then on a host may run what is there.
    clean_up(dir);
    while let Ok(job) = jobs.recv() {
        if done.send(run(dir, job)).is_err() {
            return;
        }
        wake();
    }
}

#[cfg(all(test, not(feature = "extensions")))]
mod tests {
    use super::*;

    #[test]
    fn without_the_feature_every_job_says_so() {
        let dir = Path::new("");
        let Done::Listed(Err(why)) = run(dir, Job::List) else {
            panic!()
        };
        assert!(why.contains("no extension support"));
        let Done::Checked(Err(why)) = run(dir, Job::Check("a.vsix".into())) else {
            panic!()
        };
        assert!(why.contains("no extension support"));
        let Done::Changed(Err(why)) = run(dir, Job::Uninstall("a.b".into())) else {
            panic!()
        };
        assert!(why.contains("no extension support"));
    }
}

#[cfg(all(test, feature = "extensions"))]
pub(super) mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::ext::store_native::hold_logs;
    use crate::testing::link_dir;

    /// A stored entry. `size` is what the zip says of it.
    struct Entry<'a> {
        name: &'a str,
        data: &'a [u8],
        size: usize,
        mode: u32,
    }

    fn entry<'a>(name: &'a str, data: &'a [u8]) -> Entry<'a> {
        let (size, mode) = (data.len(), 0o100_644);
        Entry {
            name,
            data,
            size,
            mode,
        }
    }

    fn crc(data: &[u8]) -> u32 {
        !data.iter().fold(!0, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0xedb8_8320 * (crc & 1))
            })
        })
    }

    /// The bytes, and where the central directory begins.
    fn zip(entries: &[Entry]) -> (Vec<u8>, usize) {
        let (mut out, mut central) = (Vec::new(), Vec::new());
        for e in entries {
            let mut about = vec![20, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            about.extend(crc(e.data).to_le_bytes());
            about.extend((e.data.len() as u32).to_le_bytes());
            about.extend((e.size as u32).to_le_bytes());
            about.extend((e.name.len() as u32).to_le_bytes()); // and no extra field
            let at = out.len() as u32;
            out.extend(b"PK\x03\x04");
            out.extend(&about);
            out.extend(e.name.as_bytes());
            out.extend(e.data);
            central.extend(b"PK\x01\x02\x14\x03");
            central.extend(&about);
            central.extend([0; 6]);
            central.extend((e.mode << 16).to_le_bytes());
            central.extend(at.to_le_bytes());
            central.extend(e.name.as_bytes());
        }
        let at = out.len();
        out.extend(&central);
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend([(entries.len() as u16).to_le_bytes(); 2].concat());
        out.extend((central.len() as u32).to_le_bytes());
        out.extend((at as u32).to_le_bytes());
        out.extend([0; 2]);
        (out, at)
    }

    fn manifest(more: Value) -> Value {
        let mut all = json!({"publisher": "Me", "name": "first", "version": "1.0.0", "main": "./main.js",
            "engines": {"vscode": "^1.80.0"}});
        let more = more.as_object().unwrap().clone();
        all.as_object_mut().unwrap().extend(more);
        all
    }

    pub fn package(more: Value) -> Vec<u8> {
        let text = manifest(more).to_string();
        let main = entry("extension/main.js", b"run");
        zip(&[entry("extension/package.json", text.as_bytes()), main]).0
    }

    struct Fixture(TempDir);

    impl Fixture {
        fn new() -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("cfg")).unwrap();
            Fixture(dir)
        }

        fn dir(&self) -> PathBuf {
            self.0.path().join("cfg").join("extensions")
        }

        fn check(&self, zip: &[u8]) -> Result<Box<Package>, String> {
            let file = self.0.path().join("a.vsix");
            fs::write(&file, zip).unwrap();
            match run(&self.dir(), Job::Check(file)) {
                Done::Checked(done) => done,
                _ => panic!(),
            }
        }

        fn change(&self, job: Job) -> Result<Vec<Installed>, String> {
            match run(&self.dir(), job) {
                Done::Changed(done) => done,
                _ => panic!(),
            }
        }

        fn install(&self, zip: &[u8]) -> Result<Vec<Installed>, String> {
            self.check(zip).and_then(|p| self.change(Job::Install(p)))
        }

        fn list(&self) -> (Vec<Installed>, Vec<String>) {
            match run(&self.dir(), Job::List) {
                Done::Listed(done) => done.unwrap_or_else(|why| (Vec::new(), vec![why])),
                _ => panic!(),
            }
        }

        /// Puts an extension there without installing it.
        fn put(&self, folder: &str, manifest: &Value) {
            let folder = self.dir().join(folder);
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("package.json"), manifest.to_string()).unwrap();
        }

        fn put_list(&self, list: Value) {
            fs::create_dir_all(self.dir()).unwrap();
            fs::write(self.dir().join("extensions.json"), list.to_string()).unwrap();
        }

        /// All there is, but the package itself.
        fn files(&self) -> Vec<PathBuf> {
            fn below(dir: &Path, all: &mut Vec<PathBuf>) {
                for e in fs::read_dir(dir).unwrap() {
                    let path = e.unwrap().path();
                    all.push(path.clone());
                    if path.is_dir() {
                        below(&path, all);
                    }
                }
            }
            let mut all = Vec::new();
            below(self.0.path(), &mut all);
            all.retain(|path| !path.ends_with("a.vsix"));
            all.sort();
            all
        }
    }

    fn named(id: &str, folder: &str) -> Value {
        json!({"identifier": {"id": id}, "version": "1.0.0", "relativeLocation": folder})
    }

    #[test]
    fn install_list_uninstall() {
        let f = Fixture::new();
        assert!(f.list().0.is_empty() && f.list().1.is_empty());
        let more = json!({"displayName": "First\u{202e}", "description": "Does\nit.",
            "extensionDependencies": ["Me.Other", ""], "extensionPack": ["me.third"],
            "contributes": {"commands": [
                {"command": "first.go", "title": "Go", "category": "First"},
                {"command": "first.stop", "title": {"value": "Stop", "original": "Stop"}},
                {"command": "first.none"}, {"title": "None"}, 7],
                "menus": {"commandPalette": [{"command": "first.go", "when": "false"}, 7,
                    {"command": "first.stop", "when": "false"}, {"command": "first.stop", "when": "a"}]}}});
        let package = f.check(&package(more)).unwrap();
        let about = (&*package.id, &*package.name, &*package.version);
        assert_eq!(about, ("me.first", "First<U+202E>", "1.0.0"));
        assert!(package.publisher == "Me" && package.is_pack);
        assert_eq!(f.files(), [f.0.path().join("cfg")]);

        // Whatever happens to the file meanwhile.
        fs::write(f.0.path().join("a.vsix"), "other").unwrap();
        let all = f.change(Job::Install(package)).unwrap();
        assert_eq!(all.len(), 1);
        let (listed, why) = f.list();
        assert!(why.is_empty(), "{why:?}");
        let one = &listed[0];
        assert_eq!((&*one.id, &*one.name), ("me.first", "First<U+202E>"));
        assert_eq!((&*one.about, &*one.version), ("Does it.", "1.0.0"));
        assert_eq!(one.publisher, "Me");
        assert_eq!(one.needs, ["me.other"]);
        assert!(one.has_code && one.manifest["main"] == "./main.js");
        assert_eq!(one.manifest["isBuiltin"], false);
        assert!(one.manifest.get("__metadata").is_none());
        assert_eq!(fs::read(one.folder.join("main.js")).unwrap(), b"run");
        let commands = one.commands.iter().map(|c| (&*c.id, &*c.title, c.hidden));
        let commands: Vec<_> = commands.collect();
        assert_eq!(
            commands,
            [
                ("first.go", "First: Go", true),
                ("first.stop", "Stop", false)
            ]
        );

        let folder = one.folder.clone();
        assert!(
            f.change(Job::Uninstall("me.first".into()))
                .unwrap()
                .is_empty()
        );
        assert!(f.change(Job::Uninstall("me.first".into())).is_err());
        assert!(f.list().0.is_empty() && folder.is_dir());
        // The next start.
        clean_up(&f.dir());
        assert!(!folder.exists());
    }

    #[test]
    fn a_store_answers_from_its_thread() {
        let f = Fixture::new();
        let woke = Arc::new(AtomicBool::new(false));
        let tell = woke.clone();
        let wake: Wake = Arc::new(move || tell.store(true, Ordering::Release));
        let store = Store::new(f.0.path().join("cfg"), wake);
        assert!(store.try_recv().is_none() && store.worker.get().is_none());
        store.send(Job::List);
        let start = Instant::now();
        while !woke.load(Ordering::Acquire) {
            assert!(start.elapsed().as_secs() < 10);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(store.try_recv(), Some(Done::Listed(Ok((all, _)))) if all.is_empty()));
    }

    #[test]
    fn installing_again_replaces_the_version() {
        let f = Fixture::new();
        f.install(&package(json!({}))).unwrap();
        let old = f.list().0[0].folder.clone();
        let new = json!({"version": "1.1.0", "publisher": "ME"});
        let all = f.install(&package(new)).unwrap();
        assert_eq!((all.len(), &*all[0].version), (1, "1.1.0"));
        // The same one again.
        fs::write(all[0].folder.join("main.js"), "changed").unwrap();
        let same = json!({"version": "1.1.0", "publisher": "ME"});
        let all = f.install(&package(same)).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(fs::read(all[0].folder.join("main.js")).unwrap(), b"run");
        clean_up(&f.dir());
        assert!(!old.exists() && f.list().0.len() == 1);
    }

    #[test]
    fn only_old_logs_that_nobody_writes_are_deleted() {
        let f = Fixture::new();
        // Nothing is made for an app without extensions.
        clean_up(&f.dir());
        assert_eq!(f.files(), [f.0.path().join("cfg")]);
        let logs = f.0.path().join("cfg/extensions-data/logs");
        let run = |i: usize| logs.join(format!("20261229T0047{i:02}"));
        for i in 0..14 {
            fs::create_dir_all(run(i).join("window1")).unwrap();
        }
        fs::create_dir(logs.join("mine")).unwrap();
        // The first is in use twice, the second was.
        let held = [(); 2].map(|()| hold_logs(&run(0)).unwrap());
        hold_logs(&run(1)).unwrap();
        clean_up(&f.dir());
        let left = |i: &usize| run(*i).exists();
        let kept: Vec<_> = (0..14).filter(left).collect();
        assert_eq!(kept, [&[0][..], &(4..14).collect::<Vec<_>>()].concat());
        assert!(logs.join("mine").exists());
        drop(held);
        clean_up(&f.dir());
        assert!(!run(0).exists() && run(4).exists());
    }

    #[test]
    fn cleaning_up_stays_in_the_folder() {
        let f = Fixture::new();
        f.install(&package(json!({}))).unwrap();
        let other = f.0.path().join("other");
        fs::create_dir(&other).unwrap();
        let about = manifest(json!({"__metadata": {"installedTimestamp": 1}}));
        fs::write(other.join("package.json"), about.to_string()).unwrap();
        for name in ["../../other", other.to_str().unwrap(), "."] {
            let marked = json!({ (name): true }).to_string();
            fs::write(f.dir().join(".obsolete"), marked).unwrap();
            clean_up(&f.dir());
            assert!(other.is_dir() && f.list().0.len() == 1, "{name}");
        }
    }

    #[test]
    fn a_zip_stays_in_its_folder() {
        let f = Fixture::new();
        let text = manifest(json!({})).to_string();
        for name in [
            "extension/../x",
            "extension/a/../../x",
            "extension/C:/x",
            "extension/a:b",
            #[cfg(windows)]
            "extension/NUL",
            #[cfg(windows)]
            "extension/a.",
            "extension\\..\\x",
            "extension/a//b",
            "extension/./a",
            "/x",
            "",
            "extension/extension.toml",
            "extension/Extension.TOML",
        ] {
            let bad = zip(&[
                entry("extension/package.json", text.as_bytes()),
                entry(name, b"x"),
            ]);
            assert!(f.install(&bad.0).is_err(), "{name}");
            assert_eq!(f.files(), [f.0.path().join("cfg")], "{name}");
        }
    }

    #[test]
    fn two_names_in_other_letters_are_refused() {
        let f = Fixture::new();
        let text = manifest(json!({})).to_string();
        for (a, b) in [
            ("extension/package.json", "extension/Package.JSON"),
            ("extension/a", "extension/A/"),
        ] {
            let bad = zip(&[entry(a, text.as_bytes()), entry(b, text.as_bytes())]);
            let error = f.install(&bad.0).err().unwrap();
            assert!(error.contains("twice"), "{error}");
        }
    }

    #[test]
    fn a_zip_that_is_too_much() {
        let f = Fixture::new();
        let text = manifest(json!({})).to_string();
        let good = || entry("extension/package.json", text.as_bytes());
        let names: Vec<_> = (0..50_000).map(|i| format!("extension/{i}")).collect();
        let many = names.iter().map(|name| entry(name, b""));
        let many: Vec<_> = many.chain([good()]).collect();
        let error = f.install(&zip(&many).0).err().unwrap();
        assert!(error.contains("50,000"), "{error}");

        let says = |name, size| Entry {
            size,
            ..entry(name, b"abc")
        };
        let half = (1 << 29) + 1;
        let sum = [good(), says("extension/a", half), says("extension/b", half)];
        let error = f.install(&zip(&sum).0).err().unwrap();
        assert!(error.contains("1 GB"), "{error}");
        assert_eq!(f.files(), [f.0.path().join("cfg")]);

        // Only unpacking it shows this one.
        assert!(
            f.install(&zip(&[good(), says("extension/a", 2)]).0)
                .is_err()
        );
        let left = fs::read_dir(f.dir()).unwrap().count();
        // The list and the lock.
        assert_eq!((left, f.list().0.len()), (2, 0));
    }

    /// What calls itself for each level can come to the end of the stack, which ends the app. The
    /// crate's `folder_size` did, in a debug build with the 62 levels here.
    #[test]
    fn a_name_that_is_too_deep_is_refused() {
        let f = Fixture::new();
        let text = manifest(json!({})).to_string();
        for (levels, good) in [(62, true), (63, false), (300, false)] {
            // With `extension` before them and `x` behind them.
            let name = format!("extension/{}x", "a/".repeat(levels));
            let package = entry("extension/package.json", text.as_bytes());
            let zip = zip(&[package, entry(&name, b"x")]).0;
            let error = f.install(&zip).err();
            assert_eq!(error.is_none(), good, "{levels}: {error:?}");
        }
    }

    #[test]
    fn folders_that_names_imply_count_too() {
        let f = Fixture::new();
        let text = manifest(json!({})).to_string();
        let names: Vec<_> = (0..1000)
            .map(|i| format!("extension/{i}/{}x", "a/".repeat(55)))
            .collect();
        let many = names.iter().map(|name| entry(name, b""));
        let package = entry("extension/package.json", text.as_bytes());
        let error = f.check(&zip(&many.chain([package]).collect::<Vec<_>>()).0);
        assert!(error.err().unwrap().contains("50,000"));
    }

    #[test]
    fn entries_that_share_their_data_are_refused() {
        let f = Fixture::new();
        let text = manifest(json!({})).to_string();
        let good = entry("extension/package.json", text.as_bytes());
        let (mut bad, at) = zip(&[good, entry("extension/a", b"")]);
        let second = at + 46 + "extension/package.json".len();
        bad[second + 20..second + 24].copy_from_slice(&(200u32 << 20).to_le_bytes());
        let error = f.check(&bad).err().unwrap();
        assert!(error.contains("200 MB"), "{error}");
    }

    #[test]
    fn a_link_in_a_zip_becomes_no_link() {
        let f = Fixture::new();
        let text = manifest(json!({})).to_string();
        let link = Entry {
            mode: 0o120_777,
            ..entry("extension/link", b"../../../other")
        };
        let good = entry("extension/package.json", text.as_bytes());
        let all = f.install(&zip(&[good, link]).0).unwrap();
        let link = all[0].folder.join("link");
        assert!(link.symlink_metadata().unwrap().is_file());
        assert_eq!(fs::read(link).unwrap(), b"../../../other");
    }

    #[test]
    fn a_damaged_zip_is_an_error() {
        let f = Fixture::new();
        let text = manifest(json!({})).to_string();
        let good = entry("extension/package.json", text.as_bytes());
        let (whole, at) = zip(&[good, entry("extension/main.js", b"run")]);
        for end in 0..200 {
            assert!(f.check(&whole[..end]).is_err(), "{end}");
        }
        for i in at..whole.len() {
            let mut bad = whole.clone();
            bad[i] = 255;
            // Some, as the time of a file, do not matter.
            let error = f.install(&bad).err().unwrap_or_default();
            assert!(!error.contains("damaged"), "a panic at {i}");
        }
    }

    #[test]
    fn a_name_that_leaves_the_folder() {
        let f = Fixture::new();
        for more in [
            json!({"name": "../x"}),
            json!({"name": ".."}),
            json!({"name": "a".repeat(129)}),
            json!({"name": "%name%"}),
            json!({"publisher": "a/b"}),
            json!({"publisher": null}),
            json!({"version": "1/../../x"}),
            json!({"version": "1.0.0 "}),
            json!({"version": format!("1.0.0-{}", "a".repeat(200))}),
            #[cfg(windows)]
            json!({"publisher": "nul"}),
        ] {
            assert!(f.install(&package(more.clone())).is_err(), "{more}");
            assert_eq!(f.files(), [f.0.path().join("cfg")], "{more}");
        }
    }

    #[test]
    fn a_folder_nobody_installed_is_not_listed() {
        let f = Fixture::new();
        f.put("me.first-1.0.0", &manifest(json!({})));
        assert!(f.list().0.is_empty());
        // Nor does installing or uninstalling something else take it in.
        assert!(f.change(Job::Uninstall("me.first".into())).is_err());
        let all = f.install(&package(json!({"name": "second"}))).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "me.second");
        f.put_list(json!([]));
        assert!(f.list().0.is_empty());
        // The control: this is what lists it.
        f.put_list(json!([named("me.first", "me.first-1.0.0")]));
        assert_eq!(f.list().0.len(), 1);
    }

    #[test]
    fn an_entry_that_points_elsewhere_is_not_listed() {
        let f = Fixture::new();
        f.put("../x", &manifest(json!({})));
        f.put("me.first-1.0.0", &manifest(json!({})));
        let x = f.0.path().join("cfg").join("x");
        let uri = format!("/{}", x.display()).replace('\\', "/");
        let location = json!({"$mid": 1, "scheme": "file", "path": uri});
        let mut bad = vec![
            json!({"identifier": {"id": "me.first"}, "version": "1.0.0", "location": location}),
            named("me.first", "..\\x"),
            named("me.first", "../x"),
            named("me.first", x.to_str().unwrap()),
            named("me.first", ""),
            named("me.first", "."),
            named("me.first", ".."),
            named("me.first", "missing"),
            named("me.other", "me.first-1.0.0"),
            json!(7),
        ];
        if link_dir(&x, &f.dir().join("link")) {
            bad.push(named("me.first", "link"));
        }
        for entry in bad {
            f.put_list(json!([entry]));
            let (all, why) = f.list();
            assert!(all.is_empty() && why.len() == 1, "{entry}");
        }
        assert!(x.join("package.json").is_file());
        // Such an entry is not followed either when it goes.
        f.put_list(json!([named("me.first", "..\\x")]));
        assert!(f.change(Job::Uninstall("me.first".into())).is_err());
        assert!(f.install(&package(json!({}))).is_err());
    }

    #[test]
    fn a_list_that_cannot_be_read_is_left_alone() {
        let f = Fixture::new();
        fs::create_dir_all(f.dir()).unwrap();
        let file = f.dir().join("extensions.json");
        // The empty one is what a crash left of it.
        for text in ["{half", "{}", ""] {
            fs::write(&file, text).unwrap();
            assert_eq!(f.list().1.len(), 1);
            assert!(f.install(&package(json!({}))).is_err());
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }
    }

    #[test]
    fn the_list_is_replaced_and_not_written_over() {
        let f = Fixture::new();
        f.install(&package(json!({}))).unwrap();
        let (file, before) = (f.dir().join("extensions.json"), f.0.path().join("before"));
        let text = fs::read_to_string(&file).unwrap();
        fs::hard_link(&file, &before).unwrap();
        f.install(&package(json!({"version": "2.0.0"}))).unwrap();
        assert_eq!(fs::read_to_string(&before).unwrap(), text);
        let (file, before) = (f.dir().join(".obsolete"), f.0.path().join("marks"));
        let text = fs::read_to_string(&file).unwrap();
        fs::hard_link(&file, &before).unwrap();
        f.install(&package(json!({"version": "3.0.0"}))).unwrap();
        assert_eq!(fs::read_to_string(&before).unwrap(), text);
        assert_ne!(fs::read_to_string(&file).unwrap(), text);
        // Nothing half done is left: the list, the marks, the lock and three versions.
        assert_eq!(fs::read_dir(f.dir()).unwrap().count(), 6);
    }

    /// Such as a virus scanner.
    #[cfg(windows)]
    #[test]
    fn a_list_that_another_program_holds_for_a_moment() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let f = Fixture::new();
        f.install(&package(json!({}))).unwrap();
        let mut open = fs::File::options();
        let open = open.read(true).share_mode(FILE_SHARE_READ);
        let held = open.open(f.dir().join("extensions.json")).unwrap();
        let other = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(held);
        });
        f.install(&package(json!({"version": "2.0.0"}))).unwrap();
        other.join().unwrap();
        assert_eq!(f.list().0[0].version, "2.0.0");
        // The list, the marks, the lock and two versions.
        assert_eq!(fs::read_dir(f.dir()).unwrap().count(), 5);
    }

    #[test]
    fn one_window_changes_the_list_at_a_time() {
        let f = Fixture::new();
        f.install(&package(json!({}))).unwrap();
        // As a window that ended while it unpacked leaves it.
        let half = f.dir().join(".1a2b18f0a1b2c3d4e5f6");
        fs::create_dir(&half).unwrap();
        fs::write(half.join("x"), "x").unwrap();
        fs::write(f.dir().join(".1a2b18f0a1b2c3d4e5f7"), "[]").unwrap();
        let lock = fs::File::open(f.dir().join(".lock")).unwrap();
        lock.try_lock().unwrap();
        let second = package(json!({"name": "second"}));
        let error = f.install(&second).err().unwrap();
        assert!(error.contains("Another window"), "{error}");
        let error = f.change(Job::Uninstall("me.first".into())).err().unwrap();
        assert!(error.contains("Another window"), "{error}");
        assert_eq!(f.list().0.len(), 1);
        clean_up(&f.dir());
        assert!(half.exists());

        drop(lock);
        for keep in [".cache", ".abc", ".git-1a2b18f0a1b2c3d4e5f6"] {
            fs::create_dir(f.dir().join(keep)).unwrap();
        }
        clean_up(&f.dir());
        assert!(!half.exists());
        // The list, the lock, the extension and the three.
        assert_eq!(fs::read_dir(f.dir()).unwrap().count(), 6);
        assert_eq!(f.install(&second).unwrap().len(), 2);
    }

    #[test]
    fn cleaning_up_keeps_what_is_listed() {
        let f = Fixture::new();
        for version in ["1.0.0-Beta", "1.0.0-beta"] {
            f.install(&package(json!({ "version": version }))).unwrap();
        }
        clean_up(&f.dir());
        let (all, why) = f.list();
        assert_eq!((all.len(), why.len()), (1, 0), "{why:?}");
        let folder = all[0].folder.clone();

        let marks = f.dir().join(".obsolete");
        let mark = json!({"ME.first-1.0.0-BETA": true, "gone": true, "extensions.json": true});
        fs::write(&marks, mark.to_string()).unwrap();
        // While nobody knows what is listed, nothing goes.
        let list = fs::read_to_string(f.dir().join("extensions.json")).unwrap();
        fs::create_dir(f.dir().join("a.vsctmp")).unwrap();
        fs::write(f.dir().join("extensions.json"), "").unwrap();
        clean_up(&f.dir());
        assert!(folder.is_dir() && f.dir().join("a.vsctmp").is_dir());
        fs::write(f.dir().join("extensions.json"), &list).unwrap();
        clean_up(&f.dir());
        assert!(folder.is_dir() && !f.dir().join("a.vsctmp").exists());
        assert_eq!(f.list().0.len(), 1);
        assert_eq!(fs::read_to_string(&marks).unwrap(), "{}");
    }

    #[test]
    fn a_thread_that_is_not_there_is_an_error() {
        let store = Store::new("cfg".into(), Arc::new(|| ()));
        let (tx, _) = channel();
        let (done, rx) = channel();
        store.worker.set((tx, done, rx)).ok().unwrap();
        store.send(Job::Uninstall("a.b".into()));
        assert!(matches!(store.try_recv(), Some(Done::Changed(Err(_)))));
    }

    #[test]
    fn two_hundred_are_the_most() {
        let f = Fixture::new();
        let id = |i| format!("me.e{i}");
        let entries = |n| (0..n).map(|i| named(&id(i), &id(i))).collect::<Vec<_>>();
        for i in 0..201 {
            f.put(&id(i), &manifest(json!({"name": format!("e{i}")})));
        }
        f.put_list(json!(entries(201)));
        let (all, why) = f.list();
        assert_eq!((all.len(), why.len()), (200, 1));
        f.put_list(json!(entries(200)));
        assert!(f.install(&package(json!({}))).is_err());
        let again = package(json!({"name": "e7", "version": "2.0.0"}));
        assert_eq!(f.install(&again).unwrap().len(), 200);
    }

    #[test]
    fn a_manifest_is_bounded() {
        let f = Fixture::new();
        let long = "a".repeat(4 << 20);
        let error = f.check(&package(json!({ "x": long }))).err().unwrap();
        assert!(error.contains("4 MB"), "{error}");
        f.put("me.first-1.0.0", &manifest(json!({ "x": long })));
        f.put_list(json!([named("me.first", "me.first-1.0.0")]));
        assert!(f.list().0.is_empty());

        for main in ["../../x.js", "a\\..\\..\\x.js", "/x.js", "C:x.js"] {
            assert!(f.check(&package(json!({ "main": main }))).is_err());
        }
        for more in [
            json!({"rscodeWasm": {"main": "a.wasm"}}),
            json!({"__metadata": "x"}),
        ] {
            assert!(f.check(&package(more)).is_err());
        }

        let title = "\u{1b}\u{202e}a\n".repeat(2500);
        let mut commands = vec![json!({"command": "a", "title": "A"}); 1001];
        commands[0]["command"] = "a".repeat(257).into();
        commands[1] = json!({"command": "a", "title": title, "category": title});
        let more = json!({"displayName": title, "description": title,
            "contributes": {"commands": commands}});
        let zip = package(more);
        assert!(f.check(&zip).unwrap().name.chars().count() <= 200);
        let one = f.install(&zip).unwrap().remove(0);
        assert_eq!(one.commands.len(), 999);
        let titles = one.commands.iter().map(|c| &c.title);
        for text in titles.chain([&one.name, &one.about]) {
            assert!(text.chars().count() <= 500);
            assert!(!text.contains(['\u{1b}', '\u{202e}', '\n']));
        }
        assert!(one.commands[0].title.chars().count() <= 200);
    }

    fn translated(more: Value, words: &str) -> Vec<u8> {
        let text = manifest(more).to_string();
        let words = entry("extension/package.nls.json", words.as_bytes());
        zip(&[entry("extension/package.json", text.as_bytes()), words]).0
    }

    #[test]
    fn translated_titles() {
        let f = Fixture::new();
        let more = json!({"displayName": "%name%", "contributes": {"commands":
            [{"command": "a", "title": "%go%", "category": "%name%"}]}});
        let words = r#"{"name": "First", "go": {"message": "Go", "comment": []}}"#;
        let zip = translated(more, words);
        assert_eq!(f.check(&zip).unwrap().name, "First");
        let one = f.install(&zip).unwrap().remove(0);
        assert_eq!(
            (&*one.name, &*one.commands[0].title),
            ("First", "First: Go")
        );
    }

    #[test]
    fn a_translation_is_checked_too() {
        let f = Fixture::new();
        let main = translated(json!({"main": "%m%"}), r#"{"m": "../../x.js"}"#);
        assert!(f.check(&main).is_err());
        // Small as files, but not once every word is put in.
        let more = json!({"x": vec!["%w%"; 100_000]});
        let words = json!({"w": "a".repeat(1 << 20)}).to_string();
        let error = f.check(&translated(more, &words)).err().unwrap();
        assert!(error.contains("translations"), "{error}");
    }

    #[test]
    fn proposed_api_is_taken_away() {
        let f = Fixture::new();
        for more in [
            json!({}),
            // RSCode lets this one use it all.
            json!({"publisher": "ms-vscode", "name": "vscode-team-tools"}),
        ] {
            let mut more = more;
            more["enabledApiProposals"] = json!(["chatProvider@4"]);
            let all = f.install(&package(more)).unwrap();
            let one = all.last().unwrap();
            assert_eq!(one.manifest["enabledApiProposals"], json!([]));
        }
    }

    #[test]
    fn another_vscode_is_needed() {
        let f = Fixture::new();
        for main in ["./main.js", ""] {
            let mut more = manifest(json!({"engines": {"vscode": "^1.200.0"}}));
            if main.is_empty() {
                more.as_object_mut().unwrap().remove("main");
            }
            let zip = zip(&[entry("extension/package.json", more.to_string().as_bytes())]).0;
            let error = f.check(&zip).err().unwrap();
            assert!(error.contains("^1.200.0"), "{error}");
            assert!(error.contains("1.151.0"), "{error}");
        }
    }
}
