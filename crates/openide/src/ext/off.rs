//! In place of `store_native.rs` in a build without the feature `extensions`.

use std::path::Path;

use super::store::{Done, Job};

const NONE: &str = "This build of OpenIDE has no extension support.";

pub fn run(_dir: &Path, job: Job) -> Done {
    Done::refused(&job, NONE)
}

pub fn clean_up(_dir: &Path) {}
