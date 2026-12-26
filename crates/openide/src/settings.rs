//! The settings screen, and its first page: LLM providers, their keys and models, and which model
//! is active.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, OnceLock};

use openide_agent::agent::ScriptedLlm;
use openide_agent::config::{ActiveModel, Config, PRESETS, Provider};
use openide_agent::llm::{HttpLlm, Llm, LlmError, Message, Request};
use rune::{El, ScrollSpec, SecretInput, TextEdit, Tx, col, row, text};
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, Dialog, Field, IconButton, IconButtonVariant, Kit,
    ListRow, SegmentedControl, Select, SelectAppearance, SelectOption, SelectState, TextInput,
};
use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{Effect, Ide, Overlay, run_command};
use crate::editor_page::{self, Numbers};
use crate::keys::{self, server};

const CUSTOM: &str = "Custom";

const KEY_DROPPED: &str = "Key not saved: correct the base URL first, then paste the key again.";

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Page {
    #[default]
    Models,
    Editor,
}

/// What the settings screen holds between frames. The settings themselves are in `Ide::cfg`.
pub struct Settings {
    pub page: Page,
    /// Of the Editor page.
    pub numbers: Numbers,
    /// Index of the provider shown.
    selected: Option<usize>,
    /// The form for a new provider is shown instead.
    adding: bool,
    preset: String,
    presets: SelectState,
    name: TextEdit,
    url: TextEdit,
    /// Only what is typed now: a stored key is never read back into the field.
    key: SecretInput,
    key_env: TextEdit,
    model: TextEdit,
    /// Why the name or URL was not saved. The field shows the saved URL again.
    error: Option<String>,
    /// Why the variable name was not saved. There is none now, and the field is empty.
    env_error: Option<String>,
    /// By provider name. Absent until the credential store has answered.
    has_key: HashMap<String, bool>,
    /// The server each stored key is for, "" if that is not known.
    key_server: HashMap<String, String>,
    /// The last fetch or test, and the provider it was for.
    status: Option<(String, Status)>,
    /// Stops that request, whose answer is then dropped.
    cancel: Arc<AtomicBool>,
    jobs: Sender<keys::Job>,
    events: (Sender<Event>, Receiver<Event>),
}

enum Status {
    Working,
    Done(String),
    Failed(String),
}

enum Event {
    /// Whether the named provider has a stored key now, or a message on what did not work, and the
    /// server that its key is for.
    Key(String, Result<bool, String>, Option<String>),
    /// The request to the named provider with this `cancel` flag ended.
    Answer(String, Arc<AtomicBool>, Result<Answer, String>),
}

enum Answer {
    Models(Vec<String>),
    /// The model asked and its whole reply.
    Reply(String, String),
}

impl Settings {
    pub fn new() -> Settings {
        Settings {
            page: Page::default(),
            numbers: Numbers::default(),
            selected: None,
            adding: false,
            preset: CUSTOM.into(),
            presets: SelectState::new(),
            name: TextEdit::default(),
            url: TextEdit::default(),
            key: SecretInput::default(),
            key_env: TextEdit::default(),
            model: TextEdit::default(),
            error: None,
            env_error: None,
            has_key: HashMap::new(),
            key_server: HashMap::new(),
            status: None,
            cancel: Arc::default(),
            jobs: keys::queue(),
            events: channel(),
        }
    }
}

impl Ide {
    pub fn open_settings(&mut self) {
        self.overlay = Overlay::Settings;
        self.settings.page = Page::Models;
        let active = self.cfg.active.as_ref().map(|a| a.provider.as_str());
        let i = self
            .cfg
            .providers
            .iter()
            .position(|p| Some(p.name.as_str()) == active);
        self.select_provider(i.unwrap_or(0));
        if self.cfg.providers.is_empty() {
            self.start_add();
        } else {
            self.effects.push(Effect::Focus("settings/add"));
        }
    }

    /// What is typed on the page that goes is saved, as when another provider is chosen.
    pub fn show_settings_page(&mut self, page: Page) {
        self.save_typed();
        self.save_numbers();
        self.settings.page = page;
        self.settings.numbers = Numbers::new(&self.cfg.editor);
    }

    pub fn close_settings(&mut self) {
        self.save_typed();
        self.save_numbers();
        self.overlay = Overlay::None;
        // What is left in the fields may be a key in the wrong place.
        let s = &mut self.settings;
        s.adding = false;
        s.selected = None;
        for field in [&mut s.name, &mut s.url, &mut s.key_env, &mut s.model] {
            field.clear();
        }
        self.effects.push(Effect::Focus("editor/code"));
    }

    fn selected(&self) -> Option<&Provider> {
        self.cfg.providers.get(self.settings.selected?)
    }

    /// Shows provider `i`, or none if there is no such provider.
    fn select_provider(&mut self, i: usize) {
        self.save_typed();
        let p = self.cfg.providers.get(i).cloned();
        let s = &mut self.settings;
        s.adding = false;
        s.error = None;
        s.env_error = None;
        s.model = TextEdit::default();
        s.selected = p.is_some().then_some(i);
        let Some(p) = p else { return };
        s.url = TextEdit::new(p.base_url);
        s.key_env = TextEdit::new(p.key_env.unwrap_or_default());
        // One that could not be deleted shows too, so that it can be tried again.
        self.key_job(p.name, |name| {
            Ok(keys::key_server(name).is_some() || keys::is_stuck(name))
        });
    }

    pub fn start_add(&mut self) {
        if !matches!(self.overlay, Overlay::Settings) {
            self.open_settings();
        }
        self.save_typed();
        self.settings.adding = true;
        let unused = PRESETS
            .iter()
            .find(|(name, _)| self.cfg.provider(name).is_none());
        self.pick_preset(unused.map_or(CUSTOM, |p| p.0));
        self.effects.push(Effect::Focus("settings/preset-trigger"));
    }

    fn pick_preset(&mut self, preset: &str) {
        let (name, url) = PRESETS
            .iter()
            .find(|p| p.0 == preset)
            .copied()
            .unwrap_or_default();
        let s = &mut self.settings;
        s.preset = preset.to_owned();
        s.name = TextEdit::new(name);
        s.url = TextEdit::new(url);
        s.error = None;
    }

    pub fn cancel_add(&mut self) {
        self.select_provider(self.settings.selected.unwrap_or(0));
    }

    pub fn confirm_add(&mut self) {
        if !self.settings.adding {
            return;
        }
        if self.cfg_error.is_some() {
            // It could not be kept, and below, the key of a provider in the unread file would go.
            self.save_cfg();
            return;
        }
        let p = Provider {
            name: self.settings.name.text.trim().to_owned(),
            base_url: clean_base_url(&self.settings.url.text),
            ..Provider::default()
        };
        if let Err(e) = validate_provider(&self.cfg, &p, None) {
            self.settings.error = Some(e);
            if check_url(&p.base_url).is_err() {
                self.settings.url.replace_text("");
            }
            return;
        }
        // One left from an earlier provider of this name must not go to this one's server.
        self.delete_key_of(p.name.clone());
        self.cfg.providers.push(p);
        self.save_cfg();
        self.select_provider(self.cfg.providers.len() - 1);
        self.effects.push(Effect::Focus("settings/key"));
    }

    /// Removes the provider shown, and its stored key.
    pub fn remove_provider(&mut self) {
        let Some(i) = self.settings.selected.filter(|_| !self.settings.adding) else {
            return;
        };
        self.settings.key.clear();
        self.forget_key();
        let gone = self.cfg.providers.remove(i);
        self.stop_request(&gone.name);
        // The fields are the removed provider's: they must not be saved into the next one.
        self.settings.selected = None;
        self.cfg.active.take_if(|a| a.provider == gone.name);
        self.save_cfg();
        self.select_provider(i.min(self.cfg.providers.len().saturating_sub(1)));
    }

    /// Saves the URL and the variable name, once they are typed: on Enter, on leaving the field, and
    /// before anything that uses them or replaces the fields. Never while typing, as the start of a
    /// name or URL can be valid and lead a key to the wrong server. Afterwards the fields show what
    /// is saved: what is refused goes, as it may be a key.
    fn commit_fields(&mut self) {
        let Some(i) = self.settings.selected.filter(|_| !self.settings.adding) else {
            return;
        };
        let old = self.cfg.providers[i].clone();
        let mut new = old.clone();
        // An unchanged field keeps the error that is shown for it.
        let url = clean_base_url(&self.settings.url.text);
        if url != old.base_url {
            new.base_url = url;
            self.settings.error = validate_provider(&self.cfg, &new, Some(i))
                .err()
                .map(|e| format!("Not saved: {e}"));
            if self.settings.error.is_some() {
                new.base_url.clone_from(&old.base_url);
            }
        }
        let typed = self.settings.key_env.text.trim();
        if typed != old.key_env.as_deref().unwrap_or_default() {
            let is_set = |name: &str| std::env::var_os(name).is_some();
            self.settings.env_error = None;
            new.key_env = check_key_env(typed, is_set).unwrap_or_else(|e| {
                self.settings.env_error = Some(e);
                None
            });
        }
        let env = new.key_env.clone().unwrap_or_default();
        for (field, saved) in [
            (&mut self.settings.url, &new.base_url),
            (&mut self.settings.key_env, &env),
        ] {
            if field.text != *saved {
                field.replace_text(saved.clone());
            }
        }
        if new != old {
            self.stop_request(&old.name);
            let at = server(&new.base_url);
            let moved = server(&old.base_url) != at;
            self.cfg.providers[i] = new;
            let saved = self.save_cfg();
            if moved && !saved {
                // After a restart the old server would be back, so it stays and keeps its key.
                self.settings.url.replace_text(old.base_url.clone());
                self.cfg.providers[i].base_url = old.base_url;
                self.settings.error.clone_from(&self.notice);
            } else if moved {
                self.agent.forget_allows = true;
                // The address may have been changed in the file, and this gives the key its own back.
                let back = self.settings.key_server.get(&old.name) == Some(&at);
                if self.settings.has_key.get(&old.name) == Some(&true) && !back {
                    self.notice = Some(format!(
                        "The saved key for {} was for the old server, so it was removed. Paste the \
                         key for the new one.",
                        old.name
                    ));
                }
                self.key_job(old.name, move |name| {
                    match keys::key_server(name) == Some(at) && !keys::is_stuck(name) {
                        true => Ok(true),
                        false => delete_key(name),
                    }
                });
            }
        }
    }

    /// For the button beside the address that is shown: the stored key may go to that server.
    pub fn confirm_server(&mut self) {
        let shown = self.selected().cloned();
        self.commit_fields();
        // An address typed just now is another one than was asked about.
        let Some(p) = self.selected().filter(|p| Some(*p) == shown.as_ref()) else {
            return;
        };
        let p = p.clone();
        if let Err(e) = check_url(&p.base_url) {
            self.settings.error = Some(e);
            return;
        }
        self.key_job(p.name.clone(), move |name| {
            keys::confirm(&p)
                .map(|()| keys::key_server(name).is_some())
                .map_err(|e| format!("The server for {name} was not confirmed: {e}"))
        });
    }

    /// Saves what is typed before the fields go. What is refused is said in the notice, as the
    /// field that would show it is gone.
    fn save_typed(&mut self) {
        self.save_key();
        if self.settings.adding || self.notice.as_deref() == Some(KEY_DROPPED) {
            return;
        }
        if let Some(e) = self.field_error() {
            self.notice = Some(e);
        }
    }

    fn field_error(&self) -> Option<String> {
        let s = &self.settings;
        s.error.clone().or_else(|| s.env_error.clone())
    }

    /// Takes settings that were edited as a text. What was allowed for the session does not go on to
    /// another server, and `keys` holds back a stored key. No key is deleted here: a slip in a text
    /// must not cost one.
    pub fn take_cfg(&mut self, mut cfg: Config) {
        let asked = |c: &Config| {
            let active = c.active.clone()?;
            let at = c.provider(&active.provider).map(|p| server(&p.base_url));
            Some((active, at))
        };
        self.agent.forget_allows |= asked(&self.cfg) != asked(&cfg);
        // Only a closed window has a list, which is of files that opened well.
        cfg.open_files.clear();
        cfg.active_file = None;
        self.cfg = cfg;
        self.following.set_wrap(self.cfg.editor.word_wrap);
    }

    /// Drops the request to this provider, if one is out, and what the last one said.
    fn stop_request(&mut self, provider: &str) {
        let s = &mut self.settings;
        if s.status.take_if(|s| s.0 == provider).is_some() {
            s.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Moves a typed key into the credential store. Nothing typed leaves the stored key alone.
    /// While the URL is refused the key is dropped: it was meant for a server other than the saved one.
    pub fn save_key(&mut self) {
        self.commit_fields();
        let Some(p) = self.selected().cloned() else {
            return;
        };
        let key = self.settings.key.take_secret();
        if key.expose_secret(|k| k.trim().is_empty()) {
            return;
        }
        // One from the settings file was not checked as it was typed.
        if let Err(e) = check_url(&p.base_url) {
            self.settings.error = Some(e);
        }
        if self.settings.error.is_some() {
            self.notice = Some(KEY_DROPPED.into());
            return;
        }
        self.notice.take_if(|n| n == KEY_DROPPED);
        self.key_job(p.name.clone(), move |name| {
            key.expose_secret(|k| keys::set_key(&p, k))
                .map(|()| true)
                .map_err(|e| format!("The key for {name} was not saved: {e}"))
        });
    }

    pub fn forget_key(&mut self) {
        if let Some(name) = self.selected().map(|p| p.name.clone()) {
            self.delete_key_of(name);
        }
    }

    fn delete_key_of(&self, provider: String) {
        self.key_job(provider, delete_key);
    }

    /// Runs `job` for a provider on the key thread; it tells whether there is a stored key now.
    fn key_job(
        &self,
        provider: String,
        job: impl FnOnce(&str) -> Result<bool, String> + Send + 'static,
    ) {
        let (events, wake) = (self.settings.events.0.clone(), self.wake_handle());
        let job = Box::new(move || {
            let result = job(&provider);
            let server = keys::key_server(&provider);
            if events.send(Event::Key(provider, result, server)).is_ok() {
                wake();
            }
        });
        self.settings.jobs.send(job).ok();
    }

    pub fn fetch_models(&mut self) {
        self.request(|llm, _| llm.list_models().map(Answer::Models));
    }

    /// Asks the active model if it is this provider's, else the first one.
    pub fn test_provider(&mut self) {
        let Some(p) = self.selected() else { return };
        let active = self.cfg.active.as_ref().filter(|a| a.provider == p.name);
        let Some(model) = active.map(|a| &a.model).or(p.models.first()).cloned() else {
            let why = "Add a model or fetch the models first.".to_owned();
            // Its answer would find another provider's status.
            self.settings.cancel.store(true, Ordering::Relaxed);
            self.settings.status = Some((p.name.clone(), Status::Failed(why)));
            return;
        };
        self.request(move |llm, cancel| {
            let request = Request {
                model: &model,
                messages: &[Message::user("Say OK.")],
                tools: None,
            };
            let reply = llm.stream(&request, &mut |_| (), cancel)?;
            Ok(Answer::Reply(model, reply.content))
        });
    }

    /// Sends something to the provider shown, on a thread. Takes the place of a request still out.
    fn request(
        &mut self,
        ask: impl FnOnce(&HttpLlm, &AtomicBool) -> Result<Answer, LlmError> + Send + 'static,
    ) {
        if self.settings.adding {
            return;
        }
        self.save_key();
        let Some(p) = self.selected().cloned() else {
            return;
        };
        if let Some(e) = self.field_error() {
            // Until the field is edited or confirmed, the user may believe the refused value is used.
            self.settings.cancel.store(true, Ordering::Relaxed);
            let why = format!(
                "Nothing sent. {e} Edit the field, or press Enter in it to keep what it shows."
            );
            self.settings.status = Some((p.name, Status::Failed(why)));
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        std::mem::replace(&mut self.settings.cancel, cancel.clone()).store(true, Ordering::Relaxed);
        self.settings.status = Some((p.name.clone(), Status::Working));
        let (events, wake) = (self.settings.events.0.clone(), self.wake_handle());
        let job = Box::new(move || {
            if let Some(why) = keys::refusal(&p) {
                if events.send(Event::Answer(p.name, cancel, Err(why))).is_ok() {
                    wake();
                }
                return;
            }
            let key = keys::get_key(&p);
            // On its own thread, so that a slow server does not hold up the next key.
            std::thread::spawn(move || {
                let llm = HttpLlm::new(p.base_url, key);
                // A server could send the key back; `LlmError` is clean already.
                let key = llm.key.as_deref();
                let result = match ask(&llm, &cancel) {
                    Ok(Answer::Models(mut ids)) => {
                        ids.retain(|id| !key.is_some_and(|key| id.contains(key)));
                        Ok(Answer::Models(ids))
                    }
                    Ok(Answer::Reply(model, t)) => Ok(Answer::Reply(model, clean_reply(&t, key))),
                    Err(e) => Err(error_text(&e)),
                };
                if events.send(Event::Answer(p.name, cancel, result)).is_ok() {
                    wake();
                }
            });
        });
        self.settings.jobs.send(job).ok();
    }

    pub fn pump_settings(&mut self) -> bool {
        let mut hit = false;
        while let Ok(event) = self.settings.events.1.try_recv() {
            hit = true;
            match event {
                Event::Key(name, result, server) => {
                    let s = &mut self.settings;
                    match server {
                        Some(server) => s.key_server.insert(name.clone(), server),
                        None => s.key_server.remove(&name),
                    };
                    match result {
                        Ok(has) => _ = s.has_key.insert(name, has),
                        Err(e) => self.notice = Some(e),
                    }
                }
                Event::Answer(name, cancel, result) if !cancel.load(Ordering::Relaxed) => {
                    self.take_answer(name, result);
                }
                Event::Answer(..) => {}
            }
        }
        hit
    }

    fn take_answer(&mut self, name: String, result: Result<Answer, String>) {
        let status = match result {
            Err(why) => Status::Failed(why),
            Ok(Answer::Reply(model, reply)) => Status::Done(format!("{model} replied: {reply}")),
            Ok(Answer::Models(ids)) => {
                let Some(p) = self.cfg.providers.iter_mut().find(|p| p.name == name) else {
                    return;
                };
                let (found, before) = (ids.len(), p.models.len());
                // Names typed by hand stay.
                for id in ids {
                    if !p.models.contains(&id) {
                        p.models.push(id);
                    }
                }
                let new = p.models.len() - before;
                self.save_cfg();
                Status::Done(format!(
                    "The server lists {found} models, {new} of them new."
                ))
            }
        };
        self.settings.status = Some((name, status));
    }

    pub fn add_model(&mut self) {
        let Some(i) = self.settings.selected else {
            return;
        };
        let model = std::mem::take(&mut self.settings.model.text);
        self.settings.model = TextEdit::default();
        let (model, models) = (model.trim(), &mut self.cfg.providers[i].models);
        if !model.is_empty() && !models.iter().any(|m| m == model) {
            models.push(model.to_owned());
            self.save_cfg();
        }
        self.effects.push(Effect::Focus("settings/model-name"));
    }

    fn remove_model(&mut self, model: &str) {
        if let Some(i) = self.settings.selected {
            let p = &mut self.cfg.providers[i];
            p.models.retain(|m| m != model);
            self.cfg
                .active
                .take_if(|a| a.provider == p.name && a.model == model);
            self.save_cfg();
        }
    }

    pub fn use_model(&mut self, provider: &str, model: &str) {
        let chosen = Some(ActiveModel {
            provider: provider.to_owned(),
            model: model.to_owned(),
        });
        self.agent.forget_allows |= self.cfg.active != chosen;
        self.cfg.active = chosen;
        self.save_cfg();
    }

    /// The active provider's client and the model's name, or `None` if no model is chosen. Cheap:
    /// the key is read from the credential store by the first request, on the caller's thread, so
    /// call `stream` off the UI thread. The client keeps that key and server for its life, so ask
    /// for a new one for each run.
    pub fn active_llm(&self) -> Option<(Arc<dyn Llm>, String)> {
        if cfg!(debug_assertions)
            && let Some(llm) = fake_llm(std::env::var("OPENIDE_FAKE_LLM").ok())
        {
            return Some((llm, "fake".into()));
        }
        let active = self.cfg.active.as_ref()?;
        let provider = self.cfg.provider(&active.provider)?.clone();
        Some((
            Arc::new(KeyedLlm::new(provider, self.settings.jobs.clone())),
            active.model.clone(),
        ))
    }
}

/// `keys::delete_key`, as a job.
fn delete_key(name: &str) -> Result<bool, String> {
    keys::delete_key(name).map(|()| false).map_err(|e| {
        format!(
            "An old key is still stored for {name}, it could not be deleted: {e}. Nothing is sent \
             with it. Save the right key, or try to delete it again."
        )
    })
}

/// Reads the key at the first request and then keeps it: the provider may get another server and
/// that server's key during a run, and that key must not go to the server used here.
struct KeyedLlm {
    provider: Provider,
    jobs: Sender<keys::Job>,
    http: OnceLock<Result<HttpLlm, LlmError>>,
}

impl KeyedLlm {
    fn new(provider: Provider, jobs: Sender<keys::Job>) -> KeyedLlm {
        KeyedLlm {
            provider,
            jobs,
            http: OnceLock::new(),
        }
    }

    fn http(&self) -> Result<&HttpLlm, LlmError> {
        let http = self.http.get_or_init(|| {
            let (tx, key) = channel();
            let provider = self.provider.clone();
            // On the key thread, behind a key that was typed just before and is still being saved.
            let job = Box::new(move || {
                let key = match keys::refusal(&provider) {
                    Some(why) => Err(LlmError::Other(why)),
                    None => Ok(keys::get_key(&provider)),
                };
                tx.send(key).ok();
            });
            self.jobs.send(job).ok();
            let key = key.recv().unwrap_or(Ok(None))?;
            Ok(HttpLlm::new(self.provider.base_url.clone(), key))
        });
        http.as_ref().map_err(LlmError::clone)
    }
}

impl Llm for KeyedLlm {
    fn stream(
        &self,
        req: &Request,
        on_text: &mut dyn FnMut(&str),
        cancel: &AtomicBool,
    ) -> Result<Message, LlmError> {
        self.http()?.stream(req, on_text, cancel)
    }
}

/// Replies from the file named by `OPENIDE_FAKE_LLM`, from its start on each call.
fn fake_llm(file: Option<String>) -> Option<Arc<dyn Llm>> {
    let file = file.filter(|f| !f.is_empty())?;
    let llm = ScriptedLlm::from_json_file(Path::new(&file)).unwrap_or_else(|e| {
        ScriptedLlm::new(vec![Err(LlmError::Other(format!("OPENIDE_FAKE_LLM: {e}")))])
    });
    Some(Arc::new(llm))
}

/// The start of a reply, without the key: a server could send it back.
fn clean_reply(reply: &str, key: Option<&str>) -> String {
    // Cut last, as half a key would not be found.
    let clean = match key {
        Some(key) => reply.replace(key, "[key]"),
        None => reply.to_owned(),
    };
    clean.trim().chars().take(200).collect()
}

/// What went wrong, with the provider's own message.
pub fn error_text(e: &LlmError) -> String {
    match e {
        LlmError::Auth(m) => format!("The provider refused the key: {m}"),
        LlmError::Unreachable(m) => format!("Could not reach the server: {m}"),
        LlmError::RateLimit(m) => format!("Too many requests: {m}"),
        LlmError::NoTools(m) => format!("This model cannot use tools: {m}"),
        LlmError::Stream(m) => format!("The reply broke off: {m}"),
        LlmError::Cancelled => "Stopped".to_owned(),
        LlmError::Other(m) => m.clone(),
    }
}

fn validate_provider(cfg: &Config, p: &Provider, editing: Option<usize>) -> Result<(), String> {
    if p.name.trim().is_empty() {
        return Err("Give the provider a name.".into());
    }
    // Names that differ only in case are too easy to take for each other.
    let taken = |(i, other): (usize, &Provider)| {
        Some(i) != editing && other.name.to_lowercase() == p.name.to_lowercase()
    };
    if cfg.providers.iter().enumerate().any(taken) {
        return Err(format!("There is already a provider named {}.", p.name));
    }
    check_url(&p.base_url)
}

fn check_url(url: &str) -> Result<(), String> {
    if may_hold_secret(url) {
        // Without the URL: the settings file and the screen must not show a key.
        return Err(
            "The base URL cannot hold a user name, spaces, ? or #. The key has its own field."
                .into(),
        );
    }
    let rest = url.strip_prefix("https://");
    match rest.or_else(|| url.strip_prefix("http://")) {
        None => Err("The base URL must start with http:// or https://.".into()),
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            Err("The base URL needs a server name.".into())
        }
        Some(_) => Ok(()),
    }
}

fn clean_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_owned()
}

/// Whether there is a part in which people put keys. None of them works in a base URL.
fn may_hold_secret(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or("");
    authority.contains('@') || url.contains(|c: char| "?#\\".contains(c) || c.is_whitespace())
}

/// Whether a key sent to `url` could be read on the way.
fn is_cleartext_remote(url: &str) -> bool {
    let url = url.trim().to_ascii_lowercase();
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("");
    !matches!(host, "localhost" | "127.0.0.1")
}

/// The variable name to save. One that is not set is refused: it could not work, and it may be the
/// key itself, pasted into the wrong field, which must not get into the settings file.
fn check_key_env(typed: &str, is_set: impl Fn(&str) -> bool) -> Result<Option<String>, String> {
    let name = typed.trim();
    if name.is_empty() {
        return Ok(None);
    }
    let looks_right = !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if looks_right && is_set(name) {
        Ok(Some(name.to_owned()))
    } else {
        Err("Not saved: no environment variable with that name is set.".into())
    }
}

/// Every provider's models, in the order of `picker_entries`.
pub fn models(cfg: &Config) -> impl Iterator<Item = (&Provider, &String)> {
    cfg.providers
        .iter()
        .flat_map(|p| p.models.iter().map(move |m| (p, m)))
}

pub fn picker_entries(cfg: &Config) -> Vec<String> {
    models(cfg)
        .map(|(p, m)| format!("{} / {m}", p.name))
        .collect()
}

/// A button that shows the active model and opens the picker.
pub fn model_picker(s: &Ide, key: &str, k: &Kit) -> El {
    let id = "openide.model.pick";
    let label = match &s.cfg.active {
        Some(a) => format!("{} / {}", a.provider, a.model),
        None => s.commands.title(id).to_owned(),
    };
    Button::new(label)
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
        .build(k)
        .key(key)
}

fn action(label: &str, key: &str, id: &'static str, variant: ButtonVariant, k: &Kit) -> El {
    Button::new(label)
        .variant(variant)
        .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
        .build(k)
        .key(key)
}

fn muted(t: &'static str, k: &Kit) -> El {
    text(t).font(k.ty.ui).color(k.c.text_muted).wrap().w_full()
}

pub fn view(s: &Ide, k: &Kit, layer: &mut Vec<El>) {
    if !matches!(s.overlay, Overlay::Settings) {
        return;
    }
    let pages = [
        (Page::Models, "openide.settings.models"),
        (Page::Editor, "openide.settings.editor"),
    ];
    let page = s.settings.page;
    let switch = SegmentedControl::new(
        &["Models", "Editor"],
        pages.iter().position(|(p, _)| *p == page),
    )
    .label("Page")
    .on_pick(move |s: &mut Ide, i, tx| run_command(s, pages[i].1, tx))
    .width(Some(200.0))
    .key("settings/page")
    .build(k);
    let body = match page {
        Page::Models => models_page(s, k, layer),
        Page::Editor => col()
            .key("settings/editor")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .gap(16.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .children(notice(s, k))
            .child(editor_page::view(s, k)),
    };
    Dialog::new("settings/dialog", "Settings")
        .width(780.0)
        .height(600.0)
        .body_padded(true)
        .body_scrollable(false)
        .open(true)
        .on_close_tx(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.settings.close", tx))
        .child(col().w_full().h_full().gap(16.0).child(switch).child(body))
        .build(k, layer);
}

/// What could not be saved: the bar above the editor is behind the dialog.
fn notice(s: &Ide, k: &Kit) -> Option<El> {
    let notice = s.notice.as_ref()?;
    let callout = Callout::danger()
        .title(notice.clone())
        .wrap_anywhere()
        .on_close_tx(|s: &mut Ide, tx: &mut Tx| run_command(s, "notifications.clearAll", tx));
    Some(callout.build(k).key("settings/notice"))
}

fn models_page(s: &Ide, k: &Kit, layer: &mut Vec<El>) -> El {
    let right = col()
        .key("settings/details")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .gap(16.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .children(notice(s, k));
    // Keyed by what it is about, so that one form's fields are not taken for another's.
    let form = |key: String| col().key(key).w_full().gap(16.0);
    let right = right.child(if s.settings.adding {
        add_form(s, form("settings/new".into()), k, layer)
    } else if let Some(p) = s.selected() {
        details(s, p, form(format!("settings/details/{}", p.name)), k)
    } else {
        muted("Add a provider to connect a model.", k)
    });
    row()
        .key("settings/models")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(24.0)
        .child(sidebar(s, k))
        .child(right)
}

fn sidebar(s: &Ide, k: &Kit) -> El {
    let shown = s.settings.selected.filter(|_| !s.settings.adding);
    let rows = s.cfg.providers.iter().enumerate().map(|(i, p)| {
        ListRow::new(&p.name)
            .key(format!("settings/provider/{}", p.name))
            .control_size(ControlSize::Small)
            .selected(shown == Some(i))
            .on_press(move |s: &mut Ide| s.select_provider(i))
            .build(k)
    });
    let themes = [None, Some(false), Some(true)];
    let theme = SegmentedControl::new(
        &["Auto", "Light", "Dark"],
        themes.iter().position(|t| *t == s.cfg.dark),
    )
    .label("Theme")
    .on_pick(move |s: &mut Ide, i, _| {
        s.cfg.dark = themes[i];
        s.save_cfg();
    })
    .width(Some(200.0))
    .key("settings/theme")
    .build(k);
    col()
        .w(200.0)
        .h_full()
        .gap(8.0)
        .child(
            col()
                .key("settings/providers")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(2.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .children(rows),
        )
        .child(action(
            "Add Provider",
            "settings/add",
            "openide.provider.add",
            ButtonVariant::Neutral,
            k,
        ))
        .child(theme)
}

fn url_field(s: &Ide, k: &Kit) -> El {
    let url = &s.settings.url;
    let input = TextInput::new(url)
        .label("Base URL")
        .placeholder("https://api.example.com/v1")
        .width(None)
        .invalid(s.settings.error.is_some())
        .on_edit(|s: &mut Ide| &mut s.settings.url)
        .on_change(|s: &mut Ide, _: &mut Tx| s.settings.error = None)
        .on_focus_change(|s: &mut Ide, focused: bool, _: &mut Tx| {
            if !focused {
                s.commit_fields();
            }
        });
    let input = if s.settings.adding {
        input
            .on_submit(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.provider.confirmAdd", tx))
    } else {
        input.on_submit(|s: &mut Ide, _: &mut Tx| {
            // Enter on the saved URL, shown again after a refusal, accepts it.
            s.settings.error = None;
            s.commit_fields();
        })
    };
    let field = Field::new()
        .label("Base URL")
        .control(input.build(k).key("settings/url"))
        .error_opt(s.settings.error.as_deref())
        .build(k);
    let mut out = col().w_full().gap(8.0).child(field);
    if is_cleartext_remote(&url.text) {
        out = out.child(
            Callout::warning()
                .title("This address is not encrypted. Your API key can be read on the way.")
                .build(k)
                .key("settings/cleartext"),
        );
    }
    out
}

fn add_form(s: &Ide, form: El, k: &Kit, layer: &mut Vec<El>) -> El {
    let names = PRESETS.iter().map(|p| p.0).chain([CUSTOM]);
    let preset = Select::options("settings/preset", names.map(|n| SelectOption::new(n, n)))
        .label("Provider")
        .appearance(SelectAppearance::Field)
        .fill()
        .current(Some(&s.settings.preset))
        .open_state(&s.settings.presets, |s: &mut Ide| &mut s.settings.presets)
        .on_choose(|s: &mut Ide, id: &str, _: &mut Tx| s.pick_preset(id))
        .build(k, layer);
    let name = TextInput::new(&s.settings.name)
        .label("Name")
        .placeholder("My provider")
        .width(None)
        .on_edit(|s: &mut Ide| &mut s.settings.name)
        .on_change(|s: &mut Ide, _: &mut Tx| s.settings.error = None)
        .on_submit(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.provider.confirmAdd", tx))
        .build(k)
        .key("settings/name");
    form.child(Field::new().label("Provider").control(preset).build(k))
        .child(
            Field::new()
                .label("Name")
                .control(name)
                .suffix("Cannot be changed later: the key is stored under it.")
                .build(k),
        )
        .child(url_field(s, k))
        .child(
            row()
                .gap(8.0)
                .child(action(
                    "Add",
                    "settings/add-confirm",
                    "openide.provider.confirmAdd",
                    ButtonVariant::Contrast,
                    k,
                ))
                .child(action(
                    "Cancel",
                    "settings/add-cancel",
                    "openide.provider.cancelAdd",
                    ButtonVariant::Neutral,
                    k,
                )),
        )
}

fn details(s: &Ide, p: &Provider, pane: El, k: &Kit) -> El {
    let head = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(
            text(p.name.clone())
                .key("settings/provider-name")
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(action(
            "Remove Provider and Key",
            "settings/remove",
            "openide.provider.remove",
            ButtonVariant::Ghost,
            k,
        ));
    pane.child(head)
        .child(url_field(s, k))
        .children(held_back(s, p, k))
        .child(key_field(s, p, k))
        .child(env_field(s, k))
        .child(requests(s, p, k))
        .child(model_list(s, p, k))
}

/// The question whether the stored key is for the server of this provider, if that is not known.
fn held_back(s: &Ide, p: &Provider, k: &Kit) -> Option<El> {
    let of = s.settings.key_server.get(&p.name)?;
    let now = server(&p.base_url);
    if *of == now {
        return None;
    }
    let of = match of.as_str() {
        "" => "an unknown server (an earlier OpenIDE did not note it)".to_owned(),
        of => of.to_owned(),
    };
    let why = format!(
        "The saved key is for {}. This provider now has {}. That key is not sent \
         until you confirm the server.",
        of,
        visible(&now)
    );
    let ask = Callout::warning().title(why).wrap_anywhere().build(k);
    let button = action(
        "Use the Saved Key for This Server",
        "settings/confirm-server",
        "openide.provider.confirmServer",
        ButtonVariant::Neutral,
        k,
    );
    let ask = ask.key("settings/held-back");
    Some(
        col()
            .w_full()
            .gap(8.0)
            .items_start()
            .child(ask)
            .child(button),
    )
}

fn key_field(s: &Ide, p: &Provider, k: &Kit) -> El {
    let saved = s.settings.has_key.get(&p.name) == Some(&true);
    let input = TextInput::new(s.settings.key.as_secure_edit())
        .secure()
        .label("API key")
        .placeholder(if saved { "Saved" } else { "Paste the key" })
        .width(None)
        .on_edit(|s: &mut Ide| s.settings.key.as_secure_edit_mut())
        .on_submit(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.provider.saveKey", tx))
        .on_focus_change(|s: &mut Ide, focused: bool, tx: &mut Tx| {
            if !focused {
                run_command(s, "openide.provider.saveKey", tx);
            }
        })
        .build(k)
        .key("settings/key");
    let mut line = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(col().grow(1.0).min_w(0.0).child(input));
    if saved {
        line = line.child(action(
            "Delete Key",
            "settings/key-delete",
            "openide.provider.deleteKey",
            ButtonVariant::Neutral,
            k,
        ));
    }
    Field::new()
        .label("API key (local servers need none)")
        .control(line)
        .suffix(if saved {
            "A key is saved in the system's credential store. Type a new one to replace it."
        } else {
            "Goes to the system's credential store, never into a file."
        })
        .build(k)
}

fn env_field(s: &Ide, k: &Kit) -> El {
    let input = TextInput::new(&s.settings.key_env)
        .label("Environment variable")
        .placeholder("OPENAI_API_KEY")
        .width(None)
        .invalid(s.settings.env_error.is_some())
        .on_edit(|s: &mut Ide| &mut s.settings.key_env)
        .on_change(|s: &mut Ide, _: &mut Tx| s.settings.env_error = None)
        .on_submit(|s: &mut Ide, _: &mut Tx| {
            s.settings.env_error = None;
            s.commit_fields();
        })
        .on_focus_change(|s: &mut Ide, focused: bool, _: &mut Tx| {
            if !focused {
                s.commit_fields();
            }
        })
        .build(k)
        .key("settings/key-env");
    Field::new()
        .label("Environment variable (optional)")
        .control(input)
        .suffix("The name of a variable that holds the key. It is used before a saved key.")
        .error_opt(s.settings.env_error.as_deref())
        .build(k)
}

fn requests(s: &Ide, p: &Provider, k: &Kit) -> El {
    let mut line = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(action(
            "Fetch Models",
            "settings/fetch",
            "openide.provider.fetchModels",
            ButtonVariant::Neutral,
            k,
        ))
        .child(action(
            "Test",
            "settings/test",
            "openide.provider.test",
            ButtonVariant::Neutral,
            k,
        ));
    if let Some((_, status)) = s.settings.status.as_ref().filter(|x| x.0 == p.name) {
        let (said, color) = match status {
            Status::Working => ("Working", k.c.text_muted),
            Status::Done(t) => (t.as_str(), k.c.text_base),
            Status::Failed(t) => (t.as_str(), k.c.danger.fg),
        };
        line = line.child(
            text(said.to_owned())
                .key("settings/status")
                .role("status")
                .font(k.ty.ui)
                .color(color)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        );
    }
    line
}

fn model_list(s: &Ide, p: &Provider, k: &Kit) -> El {
    let active = |m: &str| {
        s.cfg
            .active
            .as_ref()
            .is_some_and(|a| a.provider == p.name && a.model == m)
    };
    let rows = p.models.iter().map(|m| {
        let (provider, model, gone) = (p.name.clone(), m.clone(), m.clone());
        let remove = IconButton::new(&icons::XMARK_SMALL)
            .variant(IconButtonVariant::GhostMuted)
            .label(format!("Remove {m}"))
            .on_press(move |s: &mut Ide| s.remove_model(&gone))
            .build(k)
            .key(format!("settings/model-remove/{m}"));
        let row = ListRow::new(m)
            .key(format!("settings/model/{m}"))
            .control_size(ControlSize::Small)
            .selected(active(m))
            .on_press(move |s: &mut Ide| s.use_model(&provider, &model))
            .trailing(remove);
        if active(m) {
            row.trailing_accessory(text("Active").font(k.ty.small).color(k.c.text_muted))
                .build(k)
        } else {
            row.build(k)
        }
    });
    let input = TextInput::new(&s.settings.model)
        .label("Model name")
        .placeholder("Add a model by name")
        .width(None)
        .on_edit(|s: &mut Ide| &mut s.settings.model)
        .on_submit(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.provider.addModel", tx))
        .build(k)
        .key("settings/model-name");
    col()
        .w_full()
        .gap(8.0)
        .child(text("Models").font(k.ty.small_medium).color(k.c.text_base))
        .child(muted("Click a model to make it the active one.", k))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(col().grow(1.0).min_w(0.0).child(input))
                .child(action(
                    "Add Model",
                    "settings/model-add",
                    "openide.provider.addModel",
                    ButtonVariant::Neutral,
                    k,
                )),
        )
        .child(col().w_full().gap(2.0).children(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::poll;
    use crate::commands::Commands;
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn provider(name: &str, base_url: &str, models: &[&str]) -> Provider {
        Provider {
            name: name.into(),
            base_url: base_url.into(),
            key_env: None,
            models: models.iter().map(|m| (*m).to_owned()).collect(),
        }
    }

    fn two() -> Config {
        Config {
            providers: vec![
                provider("A", "https://a/v1", &["m1", "m2"]),
                provider("B", "https://b/v1", &["m3"]),
            ],
            ..Config::default()
        }
    }

    fn ide(dir: &Path, cfg: &Config) -> Ide {
        let path = dir.join("config.json");
        cfg.save(&path).unwrap();
        Ide::new(path)
    }

    fn saved(dir: &Path) -> Config {
        Config::load(&dir.join("config.json")).unwrap()
    }

    fn run(ide: &mut Ide, id: &str) {
        assert!(Commands::run(ide, id), "{id}");
    }

    fn poll_until(ide: &mut Ide, done: impl Fn(&Ide) -> bool) {
        let start = Instant::now();
        while !done(ide) {
            assert!(start.elapsed() < Duration::from_secs(20), "nothing arrived");
            poll(ide);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn providers_are_validated() {
        let cfg = two();
        let check =
            |name, url, editing| validate_provider(&cfg, &provider(name, url, &[]), editing);
        assert!(check("C", "https://c/v1", None).is_ok());
        assert!(check("C", "http://localhost:1/v1", None).is_ok());
        assert!(check(" ", "https://c/v1", None).is_err());
        assert!(check("A", "https://c/v1", None).is_err());
        // Too easy to take for the other.
        assert!(check("a", "https://c/v1", None).is_err());
        assert!(check("A", "https://c/v1", Some(0)).is_ok());
        assert!(check("A", "https://c/v1", Some(1)).is_err());
        for bad in ["ftp://x", "", "c.com/v1", "https://", "http:///v1"] {
            assert!(check("C", bad, None).is_err(), "{bad}");
        }
    }

    #[test]
    fn base_url_loses_its_slash() {
        assert_eq!(clean_base_url("https://a/v1/"), "https://a/v1");
        assert_eq!(clean_base_url(" https://a/v1 "), "https://a/v1");
    }

    #[test]
    fn only_unencrypted_remote_hosts_are_cleartext() {
        for url in [
            "http://a.com/v1",
            "HTTP://a.com",
            "http://192.168.0.2:11434/v1",
            "http://localhost.a.com/v1",
            "http://localhost@a.com/v1",
            "http://localhost:x@a.com/v1",
        ] {
            assert!(is_cleartext_remote(url), "{url}");
        }
        for url in [
            "https://a.com/v1",
            "http://localhost:11434/v1",
            "http://LOCALHOST",
            "http://127.0.0.1:1234/v1",
            "",
        ] {
            assert!(!is_cleartext_remote(url), "{url}");
        }
    }

    #[test]
    fn a_key_is_no_variable_name() {
        let set = |name: &str| name == "OPENAI_API_KEY";
        assert_eq!(check_key_env("  ", set), Ok(None));
        assert_eq!(
            check_key_env(" OPENAI_API_KEY ", set),
            Ok(Some("OPENAI_API_KEY".into()))
        );
        // Someone pastes the key here: it must not reach config.json, nor the message.
        for odd in ["sk-1", "1A", "A B", "A="] {
            assert!(check_key_env(odd, |_| true).is_err(), "{odd}");
        }
        let error = check_key_env("gsk_secret", set).unwrap_err();
        assert!(!error.contains("gsk_secret"));
    }

    #[test]
    fn picker_lists_every_model() {
        assert_eq!(picker_entries(&two()), ["A / m1", "A / m2", "B / m3"]);
    }

    #[test]
    fn picking_a_model_saves_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &two());
        assert!(ide.active_llm().is_none());
        run(&mut ide, "openide.model.pick");
        let Overlay::Models(p) = &mut ide.overlay else {
            panic!("no picker")
        };
        p.input = TextEdit::new("m3");
        ide.fill_picker();
        let Overlay::Models(p) = &ide.overlay else {
            panic!("no picker")
        };
        let id = p.rows[0].id.clone();
        crate::quick_open::choose(&mut ide, &id);
        assert!(matches!(ide.overlay, Overlay::None));
        let active = saved(dir.path()).active.unwrap();
        assert_eq!(
            (active.provider.as_str(), active.model.as_str()),
            ("B", "m3")
        );
        assert_eq!(ide.active_llm().unwrap().1, "m3");
    }

    #[test]
    fn picker_leads_to_the_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &Config::default());
        run(&mut ide, "openide.model.pick");
        let Overlay::Models(p) = &ide.overlay else {
            panic!("no picker")
        };
        let id = p.rows[0].id.clone();
        crate::quick_open::choose(&mut ide, &id);
        assert!(matches!(ide.overlay, Overlay::Settings));
    }

    #[test]
    fn active_llm_needs_a_known_provider() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &two());
        ide.cfg.active = Some(ActiveModel {
            provider: "gone".into(),
            model: "m".into(),
        });
        assert!(ide.active_llm().is_none());
    }

    #[test]
    fn fake_llm_replays_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("replies.json");
        let replies = [Message::assistant("scripted")];
        fs::write(&file, serde_json::to_vec(&replies).unwrap()).unwrap();
        let ask = |path: &Path| {
            let llm = fake_llm(Some(path.to_str().unwrap().into())).unwrap();
            let request = Request {
                model: "fake",
                messages: &[],
                tools: None,
            };
            llm.stream(&request, &mut |_| (), &AtomicBool::new(false))
        };
        assert_eq!(ask(&file).unwrap().content, "scripted");
        // Never the real provider when the file cannot be read.
        assert!(ask(&dir.path().join("missing")).is_err());
        assert!(fake_llm(None).is_none() && fake_llm(Some(String::new())).is_none());
    }

    #[test]
    fn adding_a_preset_saves_the_provider_and_no_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &Config::default());
        run(&mut ide, "workbench.action.openSettings");
        ide.pick_preset("Groq");
        run(&mut ide, "openide.provider.confirmAdd");
        assert_eq!(
            ide.cfg.providers[0].base_url,
            "https://api.groq.com/openai/v1"
        );
        ide.settings.key.replace("sk-secret");
        run(&mut ide, "openide.provider.saveKey");
        assert!(ide.settings.key.is_empty());
        poll_until(&mut ide, |s| s.settings.has_key.get("Groq") == Some(&true));
        assert_eq!(keys::get_key(&ide.cfg.providers[0]).unwrap(), "sk-secret");
        assert_eq!(saved(dir.path()), ide.cfg);
        for entry in fs::read_dir(dir.path()).unwrap() {
            let text = fs::read_to_string(entry.unwrap().path()).unwrap();
            assert!(!text.contains("sk-secret"));
        }

        // The same preset again is a duplicate.
        run(&mut ide, "openide.provider.add");
        ide.pick_preset("Groq");
        run(&mut ide, "openide.provider.confirmAdd");
        assert!(ide.settings.error.is_some() && ide.cfg.providers.len() == 1);
        run(&mut ide, "openide.provider.cancelAdd");

        ide.use_model("Groq", "m");
        run(&mut ide, "openide.provider.remove");
        assert_eq!(saved(dir.path()).providers, []);
        assert_eq!(saved(dir.path()).active, None);
        poll_until(&mut ide, |s| s.settings.has_key.get("Groq") == Some(&false));
        assert_eq!(keys::get_key(&provider("Groq", "", &[])), None);
    }

    #[test]
    fn a_typed_key_is_saved_before_moving_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[0].name = "move A".into();
        cfg.providers[1].name = "move B".into();
        let mut ide = ide(dir.path(), &cfg);
        run(&mut ide, "workbench.action.openSettings");
        ide.settings.key.replace("for A");
        ide.select_provider(1);
        ide.settings.key.replace("for B");
        run(&mut ide, "openide.settings.close");
        poll_until(&mut ide, |s| {
            s.settings.has_key.values().filter(|has| **has).count() == 2
        });
        assert_eq!(keys::get_key(&cfg.providers[0]).unwrap(), "for A");
        assert_eq!(keys::get_key(&cfg.providers[1]).unwrap(), "for B");
        // An untouched field does not delete what is stored.
        run(&mut ide, "workbench.action.openSettings");
        run(&mut ide, "openide.provider.saveKey");
        assert_eq!(keys::get_key(&cfg.providers[0]).unwrap(), "for A");
    }

    fn page(s: &Ide, _: &mut rune::Cx<Ide>) -> El {
        let mut layer = Vec::new();
        view(s, rune_theme_opencode::kit(true), &mut layer);
        rune_kit::root(col().w_full().h_full(), layer)
    }

    /// The real screen, showing the first provider.
    fn screen(dir: &Path, cfg: &Config) -> rune::Runtime<Ide> {
        let mut ide = ide(dir, cfg);
        run(&mut ide, "workbench.action.openSettings");
        let mut rt = rune::Runtime::new(ide, page, (1200.0, 760.0), rune::Env::new(true, 1.0));
        settle(&mut rt);
        rt
    }

    fn settle(rt: &mut rune::Runtime<Ide>) {
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
    }

    fn click(rt: &mut rune::Runtime<Ide>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle(rt);
    }

    fn press(rt: &mut rune::Runtime<Ide>, key: rune::Key) {
        rt.key(rune::KeyEvent {
            key,
            mods: rune::Mods::default(),
        });
        rt.frame(0.0);
    }

    fn type_text(rt: &mut rune::Runtime<Ide>, text: &str) {
        for c in text.chars() {
            press(rt, rune::Key::Text(c.to_string()));
        }
    }

    fn shown(rt: &rune::Runtime<Ide>) -> String {
        format!(
            "{:?}",
            rt.elements().iter().map(|e| &e.text).collect::<Vec<_>>()
        )
    }

    #[test]
    fn the_editor_page_leaves_nothing_typed_behind() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[0].name = "page key".into();
        let mut rt = screen(dir.path(), &cfg);
        click(&mut rt, "settings/key-env");
        type_text(&mut rt, "sk-wrong-place");
        rt.state.settings.key.replace("sk-typed");
        rt.update(|s, _| run(s, "openide.settings.editor"));
        settle(&mut rt);
        assert!(rt.find("settings/font-size").is_some() && rt.find("settings/key").is_none());
        poll_until(&mut rt.state, |s| {
            s.settings.has_key.get("page key") == Some(&true)
        });
        assert_eq!(keys::get_key(&cfg.providers[0]).unwrap(), "sk-typed");
        assert!(rt.state.notice.as_ref().unwrap().contains("Not saved"));
        rt.frame(0.1);
        click(&mut rt, "settings/wrap");
        assert!(!shown(&rt).contains("sk-"));
        let file = fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(file.contains("\"word_wrap\": true") && !file.contains("sk-"));
        // Back again, a form half filled in is still there.
        run(&mut rt.state, "openide.settings.models");
        run(&mut rt.state, "openide.provider.add");
        rt.state.settings.name.replace_text("half");
        run(&mut rt.state, "openide.settings.editor");
        run(&mut rt.state, "openide.settings.models");
        assert!(rt.state.settings.adding && rt.state.settings.name.text == "half");
    }

    #[test]
    fn a_variable_name_counts_only_when_finished() {
        // PATH is set everywhere, PATH_OPENIDE_NOT_SET is not.
        let dir = tempfile::tempdir().unwrap();
        let mut rt = screen(dir.path(), &two());
        click(&mut rt, "settings/key-env");
        for c in "PATH_OPENIDE_NOT_SET".chars() {
            type_text(&mut rt, &c.to_string());
            assert_eq!(rt.state.cfg.providers[0].key_env, None);
        }
        assert_eq!(rt.state.settings.key_env.text, "PATH_OPENIDE_NOT_SET");
        // Leaving the field refuses it, and neither the same click nor a second one sends.
        click(&mut rt, "settings/test");
        click(&mut rt, "settings/test");
        assert_eq!(saved(dir.path()), two());
        assert_eq!(rt.state.settings.key_env.text, "");
        assert!(!shown(&rt).contains("PATH_OPENIDE_NOT_SET"));
        assert!(matches!(
            &rt.state.settings.status,
            Some((_, Status::Failed(why))) if why.contains("environment variable")
        ));

        click(&mut rt, "settings/key-env");
        type_text(&mut rt, "PATH");
        press(&mut rt, rune::Key::Enter);
        assert_eq!(
            saved(dir.path()).providers[0].key_env.as_deref(),
            Some("PATH")
        );
        // A name that is refused does not leave the one before in use.
        type_text(&mut rt, "_OPENIDE_NOT_SET");
        press(&mut rt, rune::Key::Enter);
        assert_eq!(saved(dir.path()).providers[0].key_env, None);
        assert_eq!(rt.state.settings.key_env.text, "");
    }

    #[test]
    fn erasing_the_url_leaves_no_part_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = screen(dir.path(), &two());
        click(&mut rt, "settings/url");
        press(&mut rt, rune::Key::End);
        for _ in "https://a/v1".chars() {
            press(&mut rt, rune::Key::Backspace);
            assert_eq!(rt.state.cfg, two());
        }
        assert_eq!(rt.state.settings.url.text, "");
        click(&mut rt, "settings/key-env");
        assert_eq!(saved(dir.path()), two());
        assert_eq!(rt.state.settings.url.text, "https://a/v1");
        assert!(rt.state.settings.error.is_some());
    }

    #[test]
    fn typed_fields_are_saved_before_moving_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &two());
        run(&mut ide, "workbench.action.openSettings");
        ide.settings.url = TextEdit::new("https://new-a");
        ide.select_provider(1);
        ide.settings.url = TextEdit::new("https://new-b");
        run(&mut ide, "openide.settings.close");
        let urls =
            |c: &Config| -> Vec<_> { c.providers.iter().map(|p| p.base_url.clone()).collect() };
        assert_eq!(urls(&saved(dir.path())), ["https://new-a", "https://new-b"]);
        // Removing one must not write its fields into the next.
        run(&mut ide, "workbench.action.openSettings");
        run(&mut ide, "openide.provider.remove");
        assert_eq!(urls(&saved(dir.path())), ["https://new-b"]);
        // What was refused is said, although its field is gone.
        ide.settings.url = TextEdit::new("nonsense");
        run(&mut ide, "openide.settings.close");
        assert_eq!(urls(&ide.cfg), ["https://new-b"]);
        assert!(ide.notice.unwrap().contains("Not saved"));
    }

    /// Everything sent to the key thread so far is done, and its events are in.
    fn drain_keys(ide: &mut Ide) {
        let (tx, rx) = channel();
        let job = Box::new(move || tx.send(()).unwrap());
        ide.settings.jobs.send(job).unwrap();
        rx.recv().unwrap();
        poll(ide);
    }

    #[test]
    fn a_key_typed_after_a_refused_url_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[0].name = "refused".into();
        let p = cfg.providers[0].clone();
        keys::set_key(&p, "for a").unwrap();
        let mut rt = screen(dir.path(), &cfg);
        for close in [false, true] {
            click(&mut rt, "settings/url");
            press(&mut rt, rune::Key::End);
            for _ in p.base_url.chars() {
                press(&mut rt, rune::Key::Backspace);
            }
            type_text(&mut rt, "api.b.com/v1");
            click(&mut rt, "settings/key");
            type_text(&mut rt, "for b");
            if close {
                rt.update(|s, _| run(s, "openide.settings.close"));
            } else {
                click(&mut rt, "settings/key-env");
            }
            assert!(rt.state.settings.key.is_empty());
            assert_eq!(rt.state.notice.as_deref(), Some(KEY_DROPPED));
            drain_keys(&mut rt.state);
            assert_eq!(keys::get_key(&p).as_deref(), Some("for a"));
            assert_eq!(rt.state.cfg, cfg);
        }
    }

    #[test]
    fn a_refused_url_blocks_requests_until_it_is_settled() {
        let dir = tempfile::tempdir().unwrap();
        // A closed port, for the press that does send.
        let mut cfg = two();
        cfg.providers[0].base_url = "http://127.0.0.1:9/v1".into();
        let mut rt = screen(dir.path(), &cfg);
        click(&mut rt, "settings/url");
        type_text(&mut rt, "?");
        for id in ["settings/test", "settings/test", "settings/fetch"] {
            click(&mut rt, id);
            assert!(matches!(
                &rt.state.settings.status,
                Some((_, Status::Failed(why))) if why.starts_with("Nothing sent")
            ));
        }
        // Enter accepts the saved URL, which the field shows again.
        click(&mut rt, "settings/url");
        press(&mut rt, rune::Key::Enter);
        assert!(rt.state.settings.error.is_none());
        rt.update(|s, _| run(s, "openide.provider.test"));
        assert!(matches!(
            rt.state.settings.status,
            Some((_, Status::Working))
        ));
        assert_eq!(rt.state.cfg, cfg);
    }

    #[test]
    fn another_server_does_not_get_the_saved_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[0].name = "moves".into();
        let p = cfg.providers[0].clone();
        keys::set_key(&p, "for a").unwrap();
        let mut ide = ide(dir.path(), &cfg);
        run(&mut ide, "workbench.action.openSettings");
        drain_keys(&mut ide);
        for same_server in ["https://a/v2", "https://A/v2"] {
            ide.settings.url = TextEdit::new(same_server);
            ide.commit_fields();
            drain_keys(&mut ide);
            assert_eq!(ide.cfg.providers[0].base_url, same_server);
            assert_eq!(keys::get_key(&p).as_deref(), Some("for a"));
            assert_eq!(ide.notice, None);
        }
        let mut key = Some("for a");
        for other in ["https://b/v1", "http://b/v1", "http://b:81/v1"] {
            keys::set_key(&ide.cfg.providers[0], key.unwrap()).unwrap();
            ide.settings.has_key.insert(p.name.clone(), true);
            ide.settings.url = TextEdit::new(other);
            ide.commit_fields();
            let notice = ide.notice.take().unwrap();
            assert!(notice.contains("removed"), "{notice}");
            assert!(!notice.contains(key.unwrap()));
            drain_keys(&mut ide);
            assert_eq!(keys::key_server(&p.name), None, "{other}");
            assert!(!ide.settings.has_key[&p.name]);
            key = Some("again");
        }
        // Without a saved key there is nothing to say, and a key typed along with it is saved.
        ide.settings.url = TextEdit::new("https://c/v1");
        ide.settings.key.replace("for c");
        run(&mut ide, "openide.provider.saveKey");
        drain_keys(&mut ide);
        assert_eq!(ide.notice, None);
        let c = &ide.cfg.providers[0];
        assert_eq!(keys::get_key(c).as_deref(), Some("for c"));
    }

    #[test]
    fn a_key_held_back_is_released_by_the_button_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[0].name = "held back".into();
        cfg.providers[0].base_url = "https://old.example/v1".into();
        let old = cfg.providers[0].clone();
        keys::set_key(&old, "s3cret").unwrap();
        // As changed in the file.
        cfg.providers[0].base_url = "https://new.example/v1".into();
        let new = cfg.providers[0].clone();
        let mut rt = screen(dir.path(), &cfg);
        rt.update(|s, _| drain_keys(s));
        rt.frame(0.1);
        assert!(rt.find("settings/confirm-server").is_some());
        let page = shown(&rt);
        assert!(page.contains("https://old.example") && page.contains("https://new.example"));
        assert!(!page.contains("s3cret"));
        // Looking, and Enter in the field, are no answer. Nothing is sent.
        click(&mut rt, "settings/url");
        press(&mut rt, rune::Key::Enter);
        click(&mut rt, "settings/test");
        rt.update(|s, _| run(s, "openide.provider.fetchModels"));
        rt.update(|s, _| drain_keys(s));
        assert!(matches!(
            &rt.state.settings.status,
            Some((_, Status::Failed(why))) if why.contains("server changed")
        ));
        let agent = KeyedLlm::new(new.clone(), rt.state.settings.jobs.clone());
        assert!(
            matches!(agent.http(), Err(LlmError::Other(why)) if why.contains("server changed"))
        );

        rt.frame(0.1);
        click(&mut rt, "settings/confirm-server");
        rt.update(|s, _| drain_keys(s));
        rt.frame(0.1);
        assert_eq!(keys::get_key(&new).as_deref(), Some("s3cret"));
        assert!(rt.find("settings/confirm-server").is_none());
        assert!(!shown(&rt).contains("s3cret") && rt.state.notice.is_none());
        let file = fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(!file.contains("s3cret"));
        keys::delete_key(&old.name).unwrap();
    }

    #[test]
    fn a_held_back_key_and_an_address_that_is_typed() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[0].name = "typed back".into();
        let old = cfg.providers[0].clone();
        let confirm = "openide.provider.confirmServer";
        for (now, typed) in [("https://slip/v1", "https://a/v1"), ("", "")] {
            keys::set_key(&old, "for a").unwrap();
            cfg.providers[0].base_url = now.into();
            let mut ide = ide(dir.path(), &cfg);
            run(&mut ide, "workbench.action.openSettings");
            drain_keys(&mut ide);
            // The button is about the address that was shown, and that must be one.
            ide.settings.url = TextEdit::new(typed);
            run(&mut ide, confirm);
            drain_keys(&mut ide);
            assert_eq!(keys::key_server(&old.name).as_deref(), Some("https://a"));
            assert_eq!(ide.settings.error.is_some(), now.is_empty());
            assert_eq!(ide.notice, None);
        }
        keys::delete_key(&old.name).unwrap();
    }

    #[test]
    fn a_new_server_that_cannot_be_saved_keeps_the_old_one_and_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[0].name = "unsaved".into();
        let p = cfg.providers[0].clone();
        keys::set_key(&p, "for a").unwrap();
        let mut ide = ide(dir.path(), &cfg);
        run(&mut ide, "workbench.action.openSettings");
        drain_keys(&mut ide);
        // A folder where the file should be.
        let path = dir.path().join("config.json");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        ide.settings.url = TextEdit::new("https://b/v1");
        ide.commit_fields();
        assert!(ide.notice.as_ref().unwrap().contains("Could not save"));
        assert_eq!(ide.settings.url.text, p.base_url);
        // The user means the other server: nothing goes to the old one before that is settled.
        run(&mut ide, "openide.provider.fetchModels");
        assert!(matches!(
            &ide.settings.status,
            Some((_, Status::Failed(why))) if why.starts_with("Nothing sent")
        ));
        drain_keys(&mut ide);
        assert_eq!(ide.cfg, cfg);
        assert_eq!(keys::get_key(&p).as_deref(), Some("for a"));
    }

    #[test]
    fn a_key_that_stays_is_not_sent_to_the_new_server() {
        use keys::tests::BROKEN;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[0].name = "stays".into();
        keys::set_key(&cfg.providers[0], "for a").unwrap();
        let mut ide = ide(dir.path(), &cfg);
        run(&mut ide, "workbench.action.openSettings");
        drain_keys(&mut ide);
        for what in ["delete", "write"] {
            BROKEN.lock().unwrap().push((what, "stays"));
        }
        // A closed port, for the request that is sent in the end.
        ide.settings.url = TextEdit::new("http://127.0.0.1:9/v1");
        ide.commit_fields();
        // Pressed before the failure is known.
        for id in ["openide.provider.fetchModels", "openide.provider.test"] {
            run(&mut ide, id);
            drain_keys(&mut ide);
            assert!(matches!(
                &ide.settings.status,
                Some((_, Status::Failed(why))) if why.starts_with("Nothing sent")
            ));
        }
        assert!(ide.notice.as_ref().unwrap().contains("still stored"));
        let agent = KeyedLlm::new(ide.cfg.providers[0].clone(), ide.settings.jobs.clone());
        assert!(agent.http().is_err());
        // The button to try again is there also after a look at another provider.
        ide.select_provider(1);
        ide.select_provider(0);
        drain_keys(&mut ide);
        assert!(ide.settings.has_key["stays"]);
        BROKEN.lock().unwrap().retain(|b| b.1 != "stays");
        run(&mut ide, "openide.provider.deleteKey");
        drain_keys(&mut ide);
        assert!(!ide.settings.has_key["stays"]);
        let agent = KeyedLlm::new(ide.cfg.providers[0].clone(), ide.settings.jobs.clone());
        assert_eq!(agent.http().unwrap().key, None);
    }

    #[test]
    fn a_client_waits_for_the_key_being_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[0].name = "waits".into();
        let p = cfg.providers[0].clone();
        keys::set_key(&p, "old").unwrap();
        let mut ide = ide(dir.path(), &cfg);
        run(&mut ide, "workbench.action.openSettings");
        // The store is slow.
        let slow = Box::new(|| std::thread::sleep(Duration::from_millis(100)));
        ide.settings.jobs.send(slow).unwrap();
        ide.settings.key.replace("new");
        run(&mut ide, "openide.settings.close");
        let llm = KeyedLlm::new(p, ide.settings.jobs.clone());
        assert_eq!(llm.http().unwrap().key.as_deref(), Some("new"));
    }

    #[test]
    fn closing_forgets_what_is_left_in_the_fields() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[0].key_env = Some("PATH".into());
        let mut ide = ide(dir.path(), &cfg);
        for adding in [false, true] {
            run(&mut ide, "workbench.action.openSettings");
            if adding {
                run(&mut ide, "openide.provider.add");
                ide.settings.url = TextEdit::new("https://h/v1?key=s3cret");
                ide.settings.name = TextEdit::new("s3cret");
            }
            ide.settings.model = TextEdit::new("s3cret");
            run(&mut ide, "openide.settings.close");
            let s = &ide.settings;
            for field in [&s.name, &s.url, &s.key_env, &s.model] {
                assert_eq!(field.text, "");
            }
            // The empty fields are not taken for edits.
            run(&mut ide, "workbench.action.openSettings");
            assert_eq!((&ide.cfg, &ide.notice), (&cfg, &None));
            assert_eq!(ide.settings.key_env.text, "PATH");
        }
    }

    #[test]
    fn an_old_key_that_stays_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &Config::default());
        run(&mut ide, "workbench.action.openSettings");
        // The credential store takes no NUL in a name.
        ide.settings.name = TextEdit::new("a\0b");
        ide.settings.url = TextEdit::new("https://h/v1");
        run(&mut ide, "openide.provider.confirmAdd");
        drain_keys(&mut ide);
        assert!(ide.notice.unwrap().contains("old key is still stored"));
    }

    #[test]
    fn a_client_keeps_the_key_it_began_with() {
        let p = provider("frozen", "https://a/v1", &[]);
        keys::set_key(&p, "for a").unwrap();
        let llm = KeyedLlm::new(p.clone(), keys::queue());
        assert_eq!(llm.http().unwrap().key.as_deref(), Some("for a"));
        // The user moves the provider to another host, with that host's key.
        keys::set_key(&p, "for b").unwrap();
        assert_eq!(llm.http().unwrap().key.as_deref(), Some("for a"));
        assert_eq!(llm.http().unwrap().base_url, "https://a/v1");
    }

    #[test]
    fn a_new_provider_does_not_inherit_a_key() {
        keys::set_key(
            &provider("Mistral", "https://old.host/v1", &[]),
            "left over",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &Config::default());
        run(&mut ide, "workbench.action.openSettings");
        ide.settings.name = TextEdit::new("Mistral");
        ide.settings.url = TextEdit::new("https://other.host/v1");
        run(&mut ide, "openide.provider.confirmAdd");
        poll_until(&mut ide, |s| s.settings.has_key.contains_key("Mistral"));
        assert!(!ide.settings.has_key["Mistral"]);
        assert_eq!(keys::get_key(&ide.cfg.providers[0]), None);
    }

    #[test]
    fn no_provider_is_added_and_no_key_deleted_while_the_settings_are_unread() {
        keys::set_key(&provider("unread", "", &[]), "stored").unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.json"), "{").unwrap();
        let mut ide = Ide::new(dir.path().join("config.json"));
        run(&mut ide, "workbench.action.openSettings");
        ide.notice = None;
        ide.settings.name = TextEdit::new("unread");
        ide.settings.url = TextEdit::new("https://h/v1");
        run(&mut ide, "openide.provider.confirmAdd");
        drain_keys(&mut ide);
        assert!(ide.cfg.providers.is_empty() && ide.notice == ide.cfg_error);
        assert_eq!(
            keys::get_key(&provider("unread", "", &[])).as_deref(),
            Some("stored")
        );
    }

    #[test]
    fn a_url_with_a_secret_is_refused_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &Config::default());
        for url in [
            "https://h/v1?key=s3cret",
            "https://user:s3cret@h/v1",
            "https://h/v1#s3cret",
            r"https://h\s3cret@x/v1",
            "sk-s3cret",
        ] {
            run(&mut ide, "openide.provider.add");
            ide.settings.url = TextEdit::new(url);
            run(&mut ide, "openide.provider.confirmAdd");
            assert!(!ide.settings.error.as_ref().unwrap().contains("s3cret"));
            assert_eq!(ide.settings.url.text, "", "{url}");
            assert!(ide.cfg.providers.is_empty());
        }
        let ok = provider("C", "https://h/@scope/v1", &[]);
        assert!(validate_provider(&two(), &ok, None).is_ok());
    }

    #[test]
    fn a_reply_is_cleaned_before_it_is_cut() {
        let reply = format!("{}sk-secret", "x".repeat(195));
        let said = clean_reply(&reply, Some("sk-secret"));
        assert!(!said.contains("sk-"), "{said}");
        assert_eq!(said.chars().count(), 200);
    }

    #[test]
    fn an_answer_goes_to_the_provider_that_was_asked() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two();
        cfg.providers[1].models.clear();
        let mut ide = ide(dir.path(), &cfg);
        run(&mut ide, "workbench.action.openSettings");
        // A fetch for A is out.
        let asked = ide.settings.cancel.clone();
        ide.settings.status = Some(("A".into(), Status::Working));
        ide.select_provider(1);
        run(&mut ide, "openide.provider.test"); // no model: nothing is sent
        assert!(asked.load(Ordering::Relaxed));
        let send = |ide: &Ide, cancel: Arc<AtomicBool>, id: &str| {
            let answer = Ok(Answer::Models(vec![id.into()]));
            let event = Event::Answer("A".into(), cancel, answer);
            ide.settings.events.0.send(event).unwrap();
        };
        send(&ide, asked, "late");
        poll(&mut ide);
        assert_eq!(ide.cfg, cfg);
        // Even one that was not stopped is filed under its own provider.
        send(&ide, Arc::default(), "mine");
        poll(&mut ide);
        assert_eq!(ide.cfg.providers[0].models, ["m1", "m2", "mine"]);
        assert!(ide.cfg.providers[1].models.is_empty());
    }

    #[test]
    fn editing_the_url_or_removing_stops_the_request() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &two());
        run(&mut ide, "workbench.action.openSettings");
        ide.settings.status = Some(("A".into(), Status::Working));
        let first = std::mem::take(&mut ide.settings.cancel);
        ide.settings.cancel = first.clone();
        ide.settings.url = TextEdit::new("https://new/v1");
        ide.commit_fields();
        assert!(first.load(Ordering::Relaxed) && ide.settings.status.is_none());

        let second = Arc::new(AtomicBool::new(false));
        ide.settings.cancel = second.clone();
        ide.settings.status = Some(("A".into(), Status::Working));
        run(&mut ide, "openide.provider.remove");
        assert!(second.load(Ordering::Relaxed) && ide.settings.status.is_none());
    }

    #[test]
    fn only_valid_urls_are_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &two());
        run(&mut ide, "workbench.action.openSettings");
        ide.settings.url = TextEdit::new("ftp://x");
        ide.commit_fields();
        assert!(ide.settings.error.is_some());
        assert_eq!(saved(dir.path()), two());
        assert_eq!(ide.settings.url.text, "https://a/v1");
        ide.settings.url = TextEdit::new("https://new/v1/");
        ide.commit_fields();
        assert!(ide.settings.error.is_none());
        assert_eq!(saved(dir.path()).providers[0].base_url, "https://new/v1");
    }

    #[test]
    fn models_are_added_once_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(dir.path(), &two());
        run(&mut ide, "workbench.action.openSettings");
        for typed in [" new ", "new", " "] {
            ide.settings.model = TextEdit::new(typed);
            run(&mut ide, "openide.provider.addModel");
        }
        assert_eq!(saved(dir.path()).providers[0].models, ["m1", "m2", "new"]);
        ide.use_model("A", "m1");
        ide.remove_model("m1");
        assert_eq!(saved(dir.path()).providers[0].models, ["m2", "new"]);
        assert_eq!(saved(dir.path()).active, None);
    }

    /// Answers one request with `body` and hands back what was asked.
    fn serve(body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let asked = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            let mut chunk = [0; 4096];
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = peer.read(&mut chunk).unwrap();
                assert!(n > 0);
                got.extend_from_slice(&chunk[..n]);
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            peer.write_all(head.as_bytes()).unwrap();
            String::from_utf8_lossy(&got).into_owned()
        });
        (url, asked)
    }

    #[test]
    fn fetch_uses_the_key_just_typed_and_keeps_it_out_of_the_models() {
        let (url, asked) =
            serve(r#"{"data":[{"id":"m1"},{"id":"m9"},{"id":"sk-fetch"},{"id":"m9"}]}"#);
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            providers: vec![provider("fetch", &url, &["m1"])],
            ..Config::default()
        };
        let mut ide = ide(dir.path(), &cfg);
        run(&mut ide, "workbench.action.openSettings");
        ide.settings.key.replace("sk-fetch");
        run(&mut ide, "openide.provider.fetchModels");
        assert!(matches!(ide.settings.status, Some((_, Status::Working))));
        poll_until(&mut ide, |s| {
            !matches!(s.settings.status, Some((_, Status::Working)))
        });
        assert!(asked.join().unwrap().contains("Bearer sk-fetch"));
        assert_eq!(saved(dir.path()).providers[0].models, ["m1", "m9"]);
    }

    #[test]
    fn a_failed_test_says_why() {
        let dir = tempfile::tempdir().unwrap();
        // Bound and dropped: nothing listens there.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();
        let url = format!("http://127.0.0.1:{port}/v1");
        let cfg = Config {
            providers: vec![
                provider("closed", &url, &["m"]),
                provider("none", &url, &[]),
            ],
            ..Config::default()
        };
        let mut ide = ide(dir.path(), &cfg);
        run(&mut ide, "workbench.action.openSettings");
        run(&mut ide, "openide.provider.test");
        poll_until(&mut ide, |s| {
            matches!(&s.settings.status, Some((_, Status::Failed(_))))
        });
        let Some((_, Status::Failed(why))) = &ide.settings.status else {
            unreachable!()
        };
        assert!(why.contains("reach"), "{why}");

        // Without a model there is nothing to ask.
        ide.select_provider(1);
        run(&mut ide, "openide.provider.test");
        assert!(matches!(&ide.settings.status, Some((_, Status::Failed(_)))));
    }
}
