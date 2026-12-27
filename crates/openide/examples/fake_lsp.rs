//! The scripted language server of `src/lsp/fake.rs` as a program, for tests and headless checks:
//! `fake_lsp <script.json>`. Besides what `serve` reads, the script may have `"log": "<file>"`, to
//! which the log is added, and `"child": true`: it then starts a program of its own that sleeps.

#[path = "../src/lsp/fake.rs"]
mod fake;

use std::io::Write;
use std::process::{Command, Stdio};

fn main() -> std::io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() > 1 {
        std::thread::sleep(std::time::Duration::from_secs(60));
        return Ok(());
    }
    let script: serde_json::Value = serde_json::from_slice(&std::fs::read(&args[0])?)?;
    if script["child"] == true {
        // With the script's name too, so that a test finds it by its command line.
        Command::new(std::env::current_exe()?)
            .args([args[0].as_os_str(), "sleep".as_ref()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    let mut log = match script["log"].as_str() {
        Some(path) => Some(
            std::fs::File::options()
                .append(true)
                .create(true)
                .open(path)?,
        ),
        None => None,
    };
    fake::serve(script, std::io::stdin(), std::io::stdout(), |line| {
        if let Some(log) = &mut log {
            writeln!(log, "{line}").expect("the log cannot be written");
        }
    })
}
