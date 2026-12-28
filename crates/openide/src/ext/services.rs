//! Who answers what the extension host asks for.

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum By {
    /// The session, on its own thread.
    Session,
}

const CHAT: &str = "MainThreadChatAgents2";
const EXTENSIONS: &str = "MainThreadExtensionService";

/// The service, and its method or `*` for all of them.
pub const SERVICES: &[(&str, &str, By)] = &[
    ("MainThreadStorage", "*", By::Session),
    ("MainThreadConfiguration", "*", By::Session),
    ("MainThreadLocalization", "*", By::Session),
    ("MainThreadWindow", "$getInitialState", By::Session),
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
];

/// `None`: not in the table.
pub fn by(service: &str, method: &str) -> Option<By> {
    let fits = |(s, m, _): &&(&str, &str, By)| *s == service && (*m == "*" || *m == method);
    SERVICES.iter().find(fits).map(|row| row.2)
}
