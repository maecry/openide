//! Who answers what the extension host asks for. A new service is a row in `SERVICES`, and for `By::App` an arm in
//! `Ide::take_call`. After a change write `docs/extension-services.md` again: see `the_list_is_current`.

use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(not(feature = "extensions"), allow(dead_code))]
pub enum By {
    /// The session, on its own thread.
    Session,
    /// The session, and the app gets a copy.
    Seen,
    /// `Ide::take_call`.
    App,
    /// Nobody, on purpose: the host gets `undefined`, and nothing is logged.
    Nothing,
}

const CHAT: &str = "MainThreadChatAgents2";
const EXTENSIONS: &str = "MainThreadExtensionService";
const TASK: &str = "MainThreadTask";

/// The service, and its method or `*` for all of them.
#[cfg_attr(not(feature = "extensions"), allow(dead_code))]
pub const SERVICES: &[(&str, &str, By)] = &[
    ("MainThreadStorage", "*", By::Session),
    ("MainThreadConfiguration", "*", By::Session),
    ("MainThreadLocalization", "*", By::Session),
    ("MainThreadWindow", "$getInitialState", By::Session),
    // `Link::handle` in `native.rs`.
    ("MainThreadWindow", "$asExternalUri", By::Session),
    ("MainThreadUrls", "$createAppUri", By::Session),
    (EXTENSIONS, "$getExtension", By::Session),
    (EXTENSIONS, "$asBrowserUri", By::Session),
    (EXTENSIONS, "$onWillActivateExtension", By::Session),
    // An empty list. With `undefined` the extension would fail.
    ("MainThreadLanguageModelTools", "$getTools", By::Session),
    ("MainThreadAuthentication", "$getAccounts", By::Session),
    ("MainThreadLanguageModels", "$selectChatModels", By::Session),
    (CHAT, "$provideCustomAgents", By::Session),
    (CHAT, "$provideInstructions", By::Session),
    (CHAT, "$provideSkills", By::Session),
    (CHAT, "$provideSlashCommands", By::Session),
    (CHAT, "$provideHooks", By::Session),
    (CHAT, "$providePlugins", By::Session),
    (EXTENSIONS, "$onDidActivateExtension", By::Seen),
    (EXTENSIONS, "$onExtensionActivationError", By::Seen),
    (EXTENSIONS, "$onExtensionRuntimeError", By::Seen),
    ("MainThreadConsole", "$logExtensionHostMessage", By::App),
    ("MainThreadErrors", "$onUnexpectedError", By::App),
    ("MainThreadLogger", "*", By::App),
    ("MainThreadOutputService", "*", By::App),
    ("MainThreadCommands", "*", By::App),
    ("MainThreadMessageService", "$showMessage", By::App),
    ("MainThreadStatusBar", "*", By::App),
    ("MainThreadTelemetry", "*", By::Nothing),
    // What the host says at each start, whatever is installed.
    (EXTENSIONS, "$setPerformanceMarks", By::Nothing),
    ("MainThreadFileSystem", "$ensureActivation", By::Nothing),
    (
        "MainThreadTerminalService",
        "$registerProcessSupport",
        By::Nothing,
    ),
    (
        "MainThreadSearch",
        "$registerTextSearchProvider",
        By::Nothing,
    ),
    (TASK, "$registerSupportedExecutions", By::Nothing),
    (TASK, "$registerTaskSystem", By::Nothing),
    ("MainThreadDebugService", "$registerDebugTypes", By::Nothing),
];

/// In the table, but without effect until their part is written. Those of the app are logged as missing until then.
#[cfg(all(test, feature = "extensions"))]
const NEXT: &[&str] = &["MainThreadConfiguration", "MainThreadStatusBar"];

/// `None`: not in the table.
#[cfg_attr(not(feature = "extensions"), allow(dead_code))]
pub fn by(service: &str, method: &str) -> Option<By> {
    let fits = |(s, m, _): &&(&str, &str, By)| *s == service && (*m == "*" || *m == method);
    SERVICES.iter().find(fits).map(|row| row.2)
}

/// The commands of the app that an extension may run, and only if the user has just pressed something of extensions.
/// None that opens a list, writes, answers a question, or starts something: Toggle Panel can start a shell.
pub const ALLOWED: &[&str] = &[
    "workbench.action.openSettings",
    "workbench.view.explorer",
    "workbench.view.scm",
    "workbench.view.extensions",
    "workbench.action.findInFiles",
    "workbench.actions.view.problems",
    "workbench.action.output.toggleOutput",
    "workbench.action.toggleSidebarVisibility",
];

/// How many names `Missing` keeps.
const MAX_NAMES: usize = 4096;

/// How often a host called what nobody answers.
#[derive(Default)]
pub struct Missing(BTreeMap<String, u32>);

impl Missing {
    /// A line for the log at the 1st, 10th, 100th .. time.
    pub fn note(&mut self, service: &str, method: &str) -> Option<String> {
        let name = format!("{service}.{method}");
        if self.0.len() >= MAX_NAMES && !self.0.contains_key(&name) {
            return None;
        }
        let said = format!("Not implemented in OpenIDE: {name}");
        let n = self.0.entry(name).or_default();
        *n = n.saturating_add(1);
        match *n {
            1 => Some(said),
            n if 10_u32.pow(n.ilog10()) == n => Some(format!("{said} ({n} times)")),
            _ => None,
        }
    }
}

/// The text of `docs/extension-services.md`. `all` are the names of all services.
#[cfg(all(test, feature = "extensions"))]
pub fn listing(all: &[&str]) -> String {
    let mut out = String::from(
        "# Services for extensions\n\n\
        What the extension host of VS Code can call, and what of it OpenIDE answers. Made from `SERVICES` in\n\
        `crates/openide/src/ext/services.rs` by the test `the_list_is_current`: do not edit it here.\n\n\
        Where there is nothing to give, such as accounts, the answer is an empty list. To all else the extension gets\n\
        `undefined`, and the channel Extension Host of the Output panel says so, but for what is ignored on purpose.\n\n\
        | Service | Answered | Ignored on purpose |\n| --- | --- | --- |\n",
    );
    for service in all.iter().filter(|name| name.starts_with("MainThread")) {
        let methods = |ignored: bool| {
            let own = SERVICES.iter().filter(|row| row.0 == *service);
            let own = own.filter(|row| (row.2 == By::Nothing) == ignored);
            let own = own.map(|row| match row.1 {
                "*" => "all".to_owned(),
                method => format!("`{method}`"),
            });
            own.collect::<Vec<_>>().join(", ")
        };
        let (mut works, ignored) = (methods(false), methods(true));
        if NEXT.contains(service) || works.is_empty() && ignored.is_empty() {
            works = "not yet".into();
        }
        out += &format!("| `{service}` | {works} | {ignored} |\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With `OPENIDE_WRITE_LIST=1` it writes the file instead.
    #[cfg(feature = "extensions")]
    #[test]
    fn the_list_is_current() {
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/extension-services.md");
        let now = listing(&exthost::proxy_ids::PROXY_NAMES);
        if std::env::var_os("OPENIDE_WRITE_LIST").is_some() {
            std::fs::write(&file, &now).unwrap();
        }
        let there = std::fs::read_to_string(&file).unwrap_or_default();
        assert!(
            there.replace("\r\n", "\n") == now,
            "docs/extension-services.md is old: run this test with OPENIDE_WRITE_LIST=1"
        );
        assert_eq!(now.matches("\n| `MainThread").count(), 90);
    }

    #[cfg(feature = "extensions")]
    #[test]
    fn every_name_in_the_table_exists() {
        for (i, (service, method, _)) in SERVICES.iter().enumerate() {
            assert!(
                exthost::proxy_ids::PROXY_NAMES.contains(service),
                "{service}"
            );
            assert!(*method == "*" || method.starts_with('$'), "{method}");
            // A row that an earlier one hides does nothing.
            let (first, _) = SERVICES
                .iter()
                .enumerate()
                .find(|(_, row)| row.0 == *service && (row.1 == "*" || row.1 == *method))
                .unwrap();
            assert_eq!(first, i, "{service}.{method}");
        }
        assert!(
            NEXT.iter()
                .all(|name| SERVICES.iter().any(|row| row.0 == *name))
        );
    }

    #[test]
    fn a_call_finds_its_row() {
        assert_eq!(by("MainThreadStorage", "$anything"), Some(By::Session));
        assert_eq!(by(EXTENSIONS, "$getExtension"), Some(By::Session));
        assert_eq!(by(EXTENSIONS, "$onDidActivateExtension"), Some(By::Seen));
        assert_eq!(by(EXTENSIONS, "$activateExtension"), None);
        assert_eq!(by("MainThreadTelemetry", "$publicLog2"), Some(By::Nothing));
        assert_eq!(by("MainThreadSecretState", "$getPassword"), None);
    }

    #[test]
    fn names_do_not_pile_up() {
        let mut missing = Missing::default();
        let lines = (0..10_000).filter_map(|i| missing.note("MainThreadX", &format!("$m{i}")));
        assert_eq!(lines.count(), MAX_NAMES);
        assert_eq!(missing.0.len(), MAX_NAMES);
        // Those that are known still count.
        let more: Vec<_> = (1..100)
            .filter_map(|_| missing.note("MainThreadX", "$m0"))
            .collect();
        let line = |n| format!("Not implemented in OpenIDE: MainThreadX.$m0 ({n} times)");
        assert_eq!(more, [line(10), line(100)]);
        missing.0.insert("MainThreadX.$m0".into(), u32::MAX);
        assert_eq!(missing.note("MainThreadX", "$m0"), None);
    }
}
