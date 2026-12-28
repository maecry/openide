//! In place of `native.rs` and `store_native.rs` in a build without the feature `extensions`.

use std::path::Path;

use super::host::{FromHost, Host, Launch};
use super::store::{Done, Job};
use crate::app::Wake;

const NONE: &str = "This build of OpenIDE has no extension support.";

#[cfg_attr(not(test), expect(dead_code, reason = "as `host`"))]
pub fn start(_launch: Launch, wake: Wake) -> Host {
    Host::new(
        || (),
        || (),
        |ends| {
            let closed = FromHost::Closed(NONE.trim_end_matches('.').into());
            ends.say.send(closed).ok();
            wake();
            std::thread::spawn(|| ())
        },
    )
}

pub fn run(_dir: &Path, job: Job) -> Done {
    match job {
        Job::List => Done::Listed(Vec::new(), vec![NONE.into()]),
        Job::Check(_) => Done::Checked(Err(NONE.into())),
        Job::Install(_) | Job::Uninstall(_) => Done::Changed(Err(NONE.into())),
    }
}

pub fn clean_up(_dir: &Path) {}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use openide_agent::config::EditorConfig;

    use super::*;
    use crate::ext::runtime::RuntimeDir;

    #[test]
    fn the_host_says_that_there_is_none() {
        let launch = Launch {
            runtime: RuntimeDir { root: "".into() },
            data: "".into(),
            folder: None,
            extensions: Vec::new(),
            editor: EditorConfig::default(),
            scrub_env: Vec::new(),
        };
        let host = start(launch, Arc::new(|| ()));
        let (said, _) = host.take(200);
        assert!(
            matches!(&said[..], [FromHost::Closed(why)] if why.contains("no extension support"))
        );
        host.stop().join().unwrap();
    }
}
