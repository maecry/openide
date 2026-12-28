//! Finds a coding agent among what runs below a terminal's shell.

use std::path::Path;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

struct Proc {
    pid: u32,
    parent: u32,
    /// Seconds since 1970, or 0 if the system does not tell.
    started: u64,
    name: String,
}

/// Whether a descendant of `root_pid` is one of `names`, by the stem of its program or, for a
/// script run by `node` or `bun`, by a part of the script's path. Reads the whole process table:
/// not for the UI thread.
pub fn agent_under(root_pid: u32, names: &[String]) -> bool {
    let Ok(mut system) = System::new() else {
        return false;
    };
    let basics = ProcessRefreshKind::nothing();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, basics);
    let table: Vec<_> = system
        .processes()
        .iter()
        .map(|(pid, p)| Proc {
            pid: pid.as_u32(),
            parent: p.parent().map_or(0, Pid::as_u32),
            started: p.start_time(),
            name: p.name().to_string_lossy().into_owned(),
        })
        .collect();
    descendant_matches(&table, root_pid, names, |pid| {
        let pid = Pid::from_u32(pid);
        let cmd = basics.with_cmd(UpdateKind::Always);
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), false, cmd);
        let args = system.process(pid).map(|p| p.cmd().iter());
        args.into_iter()
            .flatten()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    })
}

/// `cmd` gives a process's command line. It is asked only for script runners, as reading it is slow.
fn descendant_matches(
    table: &[Proc],
    root: u32,
    names: &[String],
    mut cmd: impl FnMut(u32) -> Vec<String>,
) -> bool {
    let started = |pid| table.iter().find(|p| p.pid == pid).map_or(0, |p| p.started);
    let mut found = vec![(root, started(root))];
    let mut at = 0;
    while let Some(&(parent, since)) = found.get(at) {
        at += 1;
        for p in table.iter().filter(|p| p.parent == parent) {
            // Older than its parent: that one is gone and its number was given out again.
            let stranger = p.started != 0 && p.started < since;
            if stranger || found.iter().any(|(pid, _)| *pid == p.pid) {
                continue;
            }
            found.push((p.pid, p.started));
            let is_name = |s: &str| names.iter().any(|n| n.eq_ignore_ascii_case(s));
            let program = p.name.strip_suffix(".exe").unwrap_or(&p.name);
            let program = program.strip_suffix(".EXE").unwrap_or(program);
            if is_name(program) {
                return true;
            }
            let runner = ["node", "bun"]
                .iter()
                .any(|r| r.eq_ignore_ascii_case(program));
            if runner && cmd(p.pid).iter().skip(1).any(|arg| in_path(arg, is_name)) {
                return true;
            }
        }
    }
    false
}

/// Whether a part of the path `arg` is a name. The packages of some agents add `-code` or `-cli`.
fn in_path(arg: &str, is_name: impl Fn(&str) -> bool) -> bool {
    arg.split(['/', '\\']).any(|part| {
        let stem = Path::new(part).file_stem().unwrap_or_default();
        let stem = stem.to_string_lossy();
        let bare = stem.strip_suffix("-code").or(stem.strip_suffix("-cli"));
        is_name(&stem) || bare.is_some_and(&is_name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, parent: u32, started: u64, name: &str) -> Proc {
        Proc {
            pid,
            parent,
            started,
            name: name.into(),
        }
    }

    fn names() -> Vec<String> {
        ["claude", "codex"].map(String::from).into()
    }

    #[test]
    fn only_descendants_count() {
        let table = [
            proc(1, 0, 1, "explorer.exe"),
            proc(10, 1, 2, "cmd.exe"),
            proc(11, 10, 3, "npm.exe"),
            proc(12, 11, 4, "Claude.EXE"),
            proc(20, 1, 2, "cmd.exe"),
            proc(21, 20, 3, "claude-helper.exe"),
        ];
        let under = |root| descendant_matches(&table, root, &names(), |_| Vec::new());
        assert!(under(10) && under(1));
        assert!(!under(20) && !under(12) && !under(99));
    }

    #[test]
    fn a_reused_pid_and_a_loop_do_not_fool_it() {
        // 12 was started before the shell that now has its dead parent's number.
        let table = [
            proc(10, 13, 50, "cmd.exe"),
            proc(12, 10, 4, "claude.exe"),
            proc(13, 10, 60, "a.exe"),
        ];
        assert!(!descendant_matches(&table, 10, &names(), |_| Vec::new()));
    }

    #[test]
    fn scripts_are_known_by_their_path() {
        let table = [proc(10, 1, 1, "sh"), proc(11, 10, 2, "node.exe")];
        for (args, hit) in [
            (
                &["node", r"C:\x\node_modules\@openai\codex\bin\codex.js"][..],
                true,
            ),
            (
                &[
                    "node",
                    "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
                ],
                true,
            ),
            (&["node", "/usr/bin/claude"], true),
            (&["node", "server.js", "--about=claude"], false),
            (&["node", "/home/me/claudette/server.js"], false),
            (&["claude", "server.js"], false),
        ] {
            let cmd = |_| args.iter().map(|a| a.to_string()).collect();
            assert_eq!(
                descendant_matches(&table, 10, &names(), cmd),
                hit,
                "{args:?}"
            );
        }
        // Only a script runner's command line says what it is.
        let table = [proc(10, 1, 1, "sh"), proc(11, 10, 2, "vim.exe")];
        let cmd = |_| vec!["vim".to_owned(), "/x/claude/a.md".to_owned()];
        assert!(!descendant_matches(&table, 10, &names(), cmd));
    }

    /// Not a test: what `finds_named_child` starts under another name.
    #[test]
    #[ignore]
    fn waits_for_its_input_to_end() {
        std::io::stdin().read_line(&mut String::new()).ok();
    }

    #[test]
    fn finds_named_child() {
        let exe = std::env::current_exe().unwrap();
        // Beside the original, as a hard link cannot lead to another drive.
        let dir = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
        let probe = dir
            .path()
            .join(format!("probe-agent{}", std::env::consts::EXE_SUFFIX));
        std::fs::hard_link(&exe, &probe).unwrap();
        let mut child = std::process::Command::new(&probe)
            .args([
                "--ignored",
                "--exact",
                "procs::tests::waits_for_its_input_to_end",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let names = ["Probe-Agent".to_owned()];
        // It is in the list of processes a little later.
        let start = std::time::Instant::now();
        let mut running = false;
        while !running && start.elapsed().as_secs() < 30 {
            running = agent_under(std::process::id(), &names);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(running);
        assert!(!agent_under(std::process::id(), &names));
    }
}
