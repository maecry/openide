//! In place of `store_native.rs` in a build without the feature `extensions`.

use std::path::Path;

use super::store::{Done, Job};

const NONE: &str = "This build of OpenIDE has no extension support.";

pub fn run(_dir: &Path, job: Job) -> Done {
    match job {
        Job::List => Done::Listed(Vec::new(), vec![NONE.into()]),
        Job::Check(_) => Done::Checked(Err(NONE.into())),
        Job::Install(_) | Job::Uninstall(_) => Done::Changed(Err(NONE.into())),
    }
}

pub fn clean_up(_dir: &Path) {}
