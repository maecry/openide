//! Messages of extensions: up to three at the lower right, or one in a dialog. An extension can say in them what it
//! likes, so each names the extension, and none looks like a question of the app or the agent.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use rune::{El, LiveRegion, ScrollSpec, Tx, col, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, IconButton, IconButtonVariant, Kit, ScrollBar,
    ScrollBarStyle,
};
use rune_theme_opencode::icons;
use serde_json::Value;

use super::CALM;
use super::host::ToHost;
use crate::agent_panel::visible;
use crate::app::{Effect, Ide, Overlay, run_command};
use crate::problems::{Severity, color, sign};

const SHOWN: usize = 3;
const WAITING: usize = 20;
/// How long one without buttons shows.
const STAYS: Duration = Duration::from_secs(12);
/// After so many dialogs within `FLOOD_TIME` the next ones go to the corner: the user has to get at the app.
const MAX_MODALS: usize = 3;
const FLOOD_TIME: Duration = Duration::from_secs(10);
/// Nor so many in a row, however slowly they come, while the user presses nothing of an extension.
const MAX_UNASKED: usize = 3;
/// From the end of another overlay until a dialog opens: the keyboard has to be back where it stays, or the dialog
/// would give it to the wrong place.
const SETTLED: Duration = Duration::from_millis(100);
/// Characters.
const MAX_TEXT: usize = 2000;
const MAX_LABEL: usize = 80;
const MAX_BUTTONS: usize = 8;

pub const COLUMN: &str = "ext/messages";
/// The button above the column. In `Messages::seen` it has the number 0.
const STOP_ALL: &str = "ext/messages/stop";
const STOP: &str = "openide.extensions.stop";

/// Its texts are fit to be shown.
pub struct Message {
    /// Never used again, also not by the next host.
    pub n: u64,
    req: u32,
    /// Who says it: "Extension: Name".
    pub from: String,
    pub severity: Severity,
    pub text: String,
    pub detail: String,
    /// With what the host calls each.
    pub buttons: Vec<(String, Value)>,
    /// What the cross and Escape answer.
    pub close: Value,
    /// It gets a dialog.
    pub modal: bool,
    /// When it goes, once it shows.
    until: Option<Instant>,
}

#[derive(Default)]
pub struct Messages {
    /// The oldest first.
    all: Vec<Message>,
    made: u64,
    /// When the last dialogs opened. Another host does not start anew.
    modals: Vec<Instant>,
    /// How many opened since the user pressed something of an extension.
    pub unasked: usize,
    /// The last one that opened.
    opened: u64,
    /// Since when no overlay is open.
    free: Option<Instant>,
    /// Since when one is, and the time of what shows stands still.
    busy: Option<Instant>,
    /// Whether the keyboard is in the column. The time stands still then too.
    pub(super) has_keyboard: bool,
    /// What the corner shows from the bottom up, and since when each is in its place.
    seen: RefCell<Vec<(u64, Instant)>>,
}

impl Messages {
    fn corner(&self) -> impl Iterator<Item = &Message> {
        self.all.iter().filter(|m| !m.modal)
    }

    /// More wait than show.
    fn is_crowded(&self) -> bool {
        self.corner().count() > 2 * SHOWN
    }

    /// Whether the column has the element with this key.
    pub fn has(&self, key: &str) -> bool {
        let shown = self.corner().take(SHOWN);
        let mut shown = shown.map(|m| format!("ext/message/{}/", m.n));
        shown.any(|part| key.starts_with(&part)) || key == STOP_ALL && self.is_crowded()
    }

    /// Its place on the screen changed, whatever moved it.
    fn note_moved(&mut self, n: u64) {
        let mut seen = self.seen.get_mut().iter_mut();
        if let Some((_, at)) = seen.find(|(seen, _)| *seen == n) {
            *at = Instant::now();
        }
    }

    /// Each frame. As one goes, those above it move, maybe under the pointer. A new one comes on top.
    fn note_seen(&self, now: &[u64], at: Instant) {
        let mut seen = self.seen.borrow_mut();
        let same = seen.iter().zip(now).take_while(|((a, _), b)| a == *b);
        let same = same.count();
        seen.truncate(same);
        seen.extend(now[same..].iter().map(|n| (*n, at)));
    }

    /// Whether a press on it was meant for it.
    fn takes(&self, n: u64, now: Instant) -> bool {
        let seen = self.seen.borrow();
        let at = seen.iter().find(|(seen, _)| *seen == n);
        at.is_some_and(|(_, at)| now.saturating_duration_since(*at) >= CALM)
    }
}

/// The first `max` characters without line breaks, fit to be shown.
pub fn one_line(text: &str, max: usize) -> String {
    let words: Vec<_> = text.split_whitespace().collect();
    visible(&words.join(" ").chars().take(max).collect::<String>())
}

fn lines(text: &Value) -> String {
    let text = text.as_str().unwrap_or_default().replace("\r\n", "\n");
    visible(&text.trim().chars().take(MAX_TEXT).collect::<String>())
}

impl Ide {
    /// `$showMessage(severity, text, options, buttons)`. The answer comes with the user's.
    pub fn take_message(&mut self, req: u32, args: &[Value]) {
        let arg = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let options = arg(2);
        // Not the label beside it, which may say anything.
        let source = &options["source"]["identifier"];
        let id = source["value"].as_str().or(source.as_str());
        let id = id.unwrap_or_default().to_lowercase();
        let known = self.ext.installed.iter().find(|e| e.id == id);
        let from = known.map_or("An extension".to_owned(), |e| {
            format!("Extension: {}", e.name)
        });
        let modal = options["modal"] == true;

        let open = matches!(self.overlay, Overlay::ExtensionMessage { .. });
        let messages = &mut self.ext.messages;
        let corner = messages.corner().count();
        let modals = messages.all.len() - corner - usize::from(open);
        let waiting = corner.saturating_sub(SHOWN) + modals;
        if (modal || corner >= SHOWN) && waiting >= WAITING {
            let said = format!(": a message was left out, as {WAITING} others wait");
            self.log_host(&from, &said, false);
            let result = Ok(Value::Null);
            self.send_host(ToHost::Answer { req, result });
            return;
        }

        let all = arg(3).as_array().map_or(&[][..], Vec::as_slice);
        let handle = |b: &Value| b["handle"].as_i64().map(Value::from);
        let buttons = all.iter().take(MAX_BUTTONS).filter_map(|b| {
            let label = one_line(b["title"].as_str()?, MAX_LABEL);
            Some((label, handle(b)?)).filter(|(label, _)| !label.is_empty())
        });
        let buttons = buttons.collect();
        // In the corner the cross only takes it away, as in VS Code.
        let mut closes = all
            .iter()
            .filter(|b| modal && b["isCloseAffordance"] == true);
        messages.made += 1;
        messages.all.push(Message {
            n: messages.made,
            req,
            from,
            severity: match arg(0).as_u64() {
                Some(3) => Severity::Error,
                Some(2) => Severity::Warning,
                _ => Severity::Info,
            },
            text: lines(arg(1)),
            detail: match modal {
                true => lines(&options["detail"]),
                false => String::new(),
            },
            buttons,
            close: closes.next().and_then(handle).unwrap_or_default(),
            modal,
            until: None,
        });
    }

    /// `None`: without a choice.
    pub fn answer_message(&mut self, n: u64, button: Option<usize>) {
        let all = &mut self.ext.messages.all;
        let Some(i) = all.iter().position(|m| m.n == n) else {
            return;
        };
        let mut m = all.remove(i);
        if matches!(self.overlay, Overlay::ExtensionMessage { n: open, .. } if open == n) {
            self.close_message();
        }
        let result = match button.filter(|b| *b < m.buttons.len()) {
            Some(b) => {
                self.ext.note_press();
                m.buttons.swap_remove(b).1
            }
            None => m.close,
        };
        self.effects.push(Effect::LeaveMessages);
        let (req, result) = (m.req, Ok(result));
        self.send_host(ToHost::Answer { req, result });
    }

    fn close_message(&mut self) {
        if let Overlay::ExtensionMessage { focus, .. } = self.overlay {
            self.overlay = Overlay::None;
            self.keyboard = focus;
            self.effects.push(Effect::Focus(focus));
        }
    }

    /// The host that waits for the answers is gone.
    pub fn forget_messages(&mut self) {
        if !self.ext.messages.all.is_empty() {
            self.ext.messages.all.clear();
            self.effects.push(Effect::LeaveMessages);
        }
        self.close_message();
    }

    /// Opens the next dialog, and takes away what has shown long enough. Whether something changed, and when to call
    /// it again.
    pub fn tick_messages(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let (mut hit, mut next) = (false, None);
        let busy = self.has_overlay();
        let messages = &mut self.ext.messages;
        if busy {
            messages.free = None;
            // A press in there is not seen as one on something else.
            self.ext.pressed = None;
        }
        let stands_still = busy || messages.has_keyboard;
        if stands_still {
            messages.busy.get_or_insert(now);
        } else if let Some(since) = messages.busy.take() {
            let all = messages.all.iter_mut();
            all.filter_map(|m| m.until.as_mut())
                .for_each(|until| *until += now.saturating_duration_since(since));
        }
        let ready = *messages.free.get_or_insert(now) + SETTLED;
        while !busy && let Some(i) = messages.all.iter().position(|m| m.modal) {
            let recent = |at: &Instant| now.saturating_duration_since(*at) < FLOOD_TIME;
            messages.modals.retain(recent);
            let n = messages.all[i].n;
            // Not one that comes again after a question that took its place.
            let new = messages.opened != n;
            if messages.modals.len() >= MAX_MODALS || new && messages.unasked >= MAX_UNASKED {
                // On top, as a new one.
                let mut m = messages.all.remove(i);
                m.modal = false;
                messages.all.push(m);
                hit = true;
                continue;
            }
            if now < ready {
                next = Some(ready);
                break;
            }
            messages.modals.push(now);
            messages.unasked += usize::from(new);
            messages.opened = n;
            self.ext.care.start();
            self.overlay = Overlay::ExtensionMessage {
                n,
                // It comes by itself, wherever the user is.
                focus: self.back,
            };
            hit = true;
            break;
        }
        if stands_still {
            return (hit, next);
        }
        loop {
            let all = self.ext.messages.all.iter_mut().filter(|m| !m.modal);
            let plain = all.take(SHOWN).filter(|m| m.buttons.is_empty());
            let times = plain.map(|m| (*m.until.get_or_insert(now + STAYS), m.n));
            match times.min() {
                Some((until, n)) if until <= now => {
                    self.answer_message(n, None);
                    hit = true;
                }
                first => {
                    let first = first.map(|(until, _)| until);
                    return (hit, [next, first].into_iter().flatten().min());
                }
            }
        }
    }
}

/// `room` is what there is for the column in the corner, which this gives. The dialog goes into `layer`.
pub fn view(s: &Ide, room: [f32; 2], k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    let messages = &s.ext.messages;
    if let Overlay::ExtensionMessage { n, .. } = s.overlay
        && let Some(m) = messages.all.iter().find(|m| m.n == n)
    {
        s.ext.care.note_shown(Instant::now());
        dialog(m, k, layer);
    }
    let shown: Vec<_> = messages.corner().take(SHOWN).collect();
    let crowded = messages.is_crowded();
    // Under an overlay nobody can press them: a click that closes it may be followed by another.
    let ids: Vec<_> = match s.has_overlay() {
        true => Vec::new(),
        false => {
            let ids = shown.iter().map(|m| m.n);
            ids.chain(crowded.then_some(0)).collect()
        }
    };
    messages.note_seen(&ids, Instant::now());
    if shown.is_empty() {
        return None;
    }
    let list = col()
        .key("ext/messages/list")
        .w_full()
        .shrink()
        .min_h(0.0)
        .gap(8.0)
        .scroll(ScrollSpec::stick_bottom())
        .children(shown.into_iter().rev().map(|m| card(m, room[0], k)));
    let column = col()
        .key(COLUMN)
        .w(room[0])
        .max_h(room[1])
        .gap(8.0)
        // Long messages do not push it out of sight.
        .children(crowded.then(|| stop_all(messages.corner().count() - SHOWN, k)))
        .child(list);
    Some(column)
}

/// A press on it neither takes the keyboard nor needs it.
fn quiet(el: El) -> El {
    el.keyboard_focus_only().preserve_focus_on_press(true)
}

/// Closing them one by one would be a lot of work.
fn stop_all(waiting: usize, k: &Kit) -> El {
    let stop = Button::new("Stop Extensions")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .on_press(|s: &mut Ide, tx: &mut Tx| {
            if s.ext.messages.takes(0, Instant::now()) {
                run_command(s, STOP, tx);
            }
        })
        .build(k)
        .key(STOP_ALL);
    let more = text(format!("{waiting} more messages wait"))
        .font(k.ty.small)
        .color(k.c.text_muted)
        .truncate()
        .grow(1.0)
        .min_w(0.0);
    row()
        .key("ext/messages/more")
        .w_full()
        .padding(8.0)
        .gap(8.0)
        .center_y()
        .fill(k.c.layer_01)
        .radius(k.radius.lg)
        .border(1.0, k.c.border_base)
        .on_layout(|s: &mut Ide, _| s.ext.messages.note_moved(0))
        .child(more)
        .child(quiet(stop))
}

fn head(m: &Message, k: &Kit) -> El {
    row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(icon(sign(m.severity), 16.0).color(color(m.severity, k)))
        .child(
            text(m.from.clone())
                .font(k.ty.small_medium)
                .color(k.c.text_muted)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
}

/// At most `max` points high: not a whole number of lines, or a text that is cut looks as if it ended there.
fn words(m: &Message, max: f32, k: &Kit) -> El {
    let line = |t: &str, color| {
        text(t.to_owned())
            .font(k.ty.ui)
            .color(color)
            .wrap_anywhere()
            .w_full()
    };
    let detail = (!m.detail.is_empty()).then(|| line(&m.detail, k.c.text_muted));
    let all = col()
        .key(format!("ext/message/{}/text", m.n))
        .w_full()
        .max_h(max)
        .gap(8.0)
        .scroll(ScrollSpec::default())
        .child(line(&m.text, k.c.text_base).live_region(LiveRegion::Polite))
        .children(detail);
    ScrollBar::scroll_bar_styled(all, ScrollBarStyle::from_kit(k))
}

fn cross(n: u64, press: impl Fn(&mut Ide, &mut Tx) + 'static, k: &Kit) -> El {
    IconButton::new(&icons::CLOSE)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Close")
        .on_press(press)
        .build(k)
        .key(format!("ext/message/{n}/close"))
}

fn buttons<F: Fn(&mut Ide, &mut Tx) + 'static>(
    m: &Message,
    size: ControlSize,
    max: f32,
    press: impl Fn(usize) -> F,
    k: &Kit,
) -> Vec<El> {
    let all = m.buttons.iter().enumerate().map(|(i, (label, _))| {
        let shown = label.clone();
        let button = Button::new(label.as_str())
            .label_with(|font, color| text(shown).font(font).color(color).truncate().shrink())
            .variant(ButtonVariant::Neutral)
            .control_size(size)
            .on_press(press(i))
            .build(k)
            .key(format!("ext/message/{}/{i}", m.n))
            // A long one ends in dots instead of outside.
            .max_w(max);
        match label.chars().count() > 30 {
            true => button.help(label.as_str()),
            false => button,
        }
    });
    all.collect()
}

/// One in the corner. It never has the keyboard unless the user goes there with Tab.
fn card(m: &Message, wide: f32, k: &Kit) -> El {
    let n = m.n;
    let press = move |button: Option<usize>| {
        move |s: &mut Ide, tx: &mut Tx| {
            if !s.ext.messages.takes(n, Instant::now()) {
                return;
            }
            s.answer_message(n, button);
            s.run_effects(tx);
        }
    };
    let head = head(m, k).child(quiet(cross(n, press(None), k)));
    let all = buttons(m, ControlSize::Small, wide - 24.0, |i| press(Some(i)), k);
    let all = (!all.is_empty()).then(|| {
        let row = row().w_full().gap(8.0).flex_wrap().justify_end();
        row.children(all.into_iter().map(quiet))
    });
    col()
        .key(format!("ext/message/{n}"))
        .w_full()
        .padding(12.0)
        .gap(8.0)
        .fill(k.c.layer_01)
        .radius(k.radius.lg)
        .border(1.0, k.c.border_base)
        .on_layout(move |s: &mut Ide, _| s.ext.messages.note_moved(n))
        // A press beside a button is not for what is below it, and leaves the keyboard alone.
        .on_press(|_: &mut Ide| ())
        .focusable(false)
        .preserve_focus_on_press(true)
        .child(head)
        .child(words(m, 110.0, k))
        .children(all)
}

fn dialog(m: &Message, k: &Kit, layer: &mut Vec<El>) {
    let n = m.n;
    // This comes at a moment that the user cannot foresee.
    let takes = move |s: &Ide, closes: bool, tx: &mut Tx| {
        !super::too_soon(s, closes, &format!("ext/message/{n}/close"), tx)
    };
    let press = move |button: Option<usize>| {
        move |s: &mut Ide, tx: &mut Tx| {
            if takes(s, button.is_none(), tx) {
                s.answer_message(n, button);
                s.run_effects(tx);
            }
        }
    };
    let stop = Button::new("Stop Extensions")
        .variant(ButtonVariant::Ghost)
        .on_press(move |s: &mut Ide, tx: &mut Tx| {
            if takes(s, false, tx) {
                run_command(s, STOP, tx);
            }
        })
        .build(k)
        .key("ext/stop");
    let all = buttons(m, ControlSize::Regular, 280.0, |i| press(Some(i)), k);
    let all = row().gap(8.0).flex_wrap().justify_end().children(all);
    let body = row()
        .w_full()
        .gap(8.0)
        .items_start()
        .child(icon(sign(m.severity), 16.0).color(color(m.severity, k)))
        .child(words(m, 310.0, k).grow(1.0).min_w(0.0));
    let footer = row()
        .w_full()
        .gap(8.0)
        .items_start()
        .child(stop)
        .child(all.grow(1.0).min_w(0.0));
    Dialog::new(format!("ext/message/{n}"), m.from.clone())
        .fit()
        .open(true)
        .body_padded(true)
        // Ours, so that a script and `too_soon` find it by its key.
        .close_button(false)
        .header_action(cross(n, press(None), k))
        .on_close_tx(press(None))
        .child(body)
        .footer(footer)
        .build(k, layer);
}

#[cfg(test)]
mod tests {
    use rune::{Key, KeyEvent, Mods, Runtime};
    use serde_json::json;

    use super::*;
    use crate::app::EDITOR;
    use crate::ext::State;
    use crate::ext::commands::tests::{Talk, extension, running};
    use crate::ext::host::FromHost;
    use crate::testing::{Fixture, click, live_window};

    impl Messages {
        #[cfg(feature = "extensions")]
        pub fn is_empty(&self) -> bool {
            self.all.is_empty()
        }

        pub fn first(&self) -> &Message {
            &self.all[0]
        }
    }

    #[cfg(feature = "extensions")]
    impl Ide {
        /// As with the cross of each.
        pub fn dismiss_messages(&mut self) {
            for n in all(self) {
                self.answer_message(n, None);
            }
        }
    }

    fn host(ide: &mut Ide) -> Talk {
        running(ide, vec![extension("me.first", "First", &[], Value::Null)])
    }

    fn options(modal: bool) -> Value {
        json!({"modal": modal, "source": {"identifier": {"value": "Me.First", "_lower": "me.first"},
            "label": "OpenIDE"}})
    }

    fn show(host: &Talk, ide: &mut Ide, modal: bool, labels: &[&str]) -> u32 {
        let all = labels.iter().enumerate();
        // Its own numbers, not places in the list.
        let all =
            all.map(|(i, l)| json!({"title": l, "handle": i + 7, "isCloseAffordance": *l == "No"}));
        let args = json!([1, "text", options(modal), all.collect::<Vec<_>>()]);
        host.call(ide, "MainThreadMessageService", "$showMessage", args)
    }

    /// The numbers of what waits or shows, the oldest first.
    fn all(ide: &Ide) -> Vec<u64> {
        ide.ext.messages.all.iter().map(|m| m.n).collect()
    }

    fn open(ide: &Ide) -> Option<u64> {
        match ide.overlay {
            Overlay::ExtensionMessage { n, .. } => Some(n),
            _ => None,
        }
    }

    fn within(rt: &mut Runtime<Ide>, key: &str) -> bool {
        let at = std::cell::Cell::new(false);
        rt.update(|_, tx| at.set(tx.focus_within(key)));
        at.get()
    }

    fn key(rt: &mut Runtime<Ide>, key: Key) {
        let mods = Mods::NONE;
        rt.key(KeyEvent { key, mods });
        rt.frame(0.3);
    }

    fn long_ago() -> Instant {
        Instant::now().checked_sub(CALM).unwrap()
    }

    /// Here no window says that the frame was shown.
    fn presented(rt: &mut Runtime<Ide>) {
        for id in rt.core_mut().take_after_presented() {
            let shown = rune::PresentedOutcome::Presented(None);
            rt.core_mut().answer_after_presented(id, shown);
        }
        rt.frame(0.3);
    }

    /// As if the user had looked at it for a while.
    fn calm(rt: &mut Runtime<Ide>) {
        rt.state.ext.care.shown.set(Some(long_ago()));
        rt.state.ext.care.key = None;
        let mut seen = rt.state.ext.messages.seen.borrow_mut();
        seen.iter_mut().for_each(|(_, at)| *at = long_ago());
    }

    /// In the window, once an overlay before it has been gone for long enough.
    fn wait_open(rt: &mut Runtime<Ide>) -> u64 {
        std::thread::sleep(SETTLED);
        rt.update(|_, _| ());
        rt.frame(0.3);
        open(&rt.state).expect("a dialog")
    }

    #[test]
    fn an_answer_goes_back_once() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let req = show(&host, &mut f.ide, false, &["Yes", "No"]);
        assert!(host.answers().is_empty() && f.ide.ext.pressed.is_none());
        let n = all(&f.ide)[0];
        f.ide.answer_message(n, Some(1));
        f.ide.answer_message(n, Some(0));
        assert_eq!(host.answers(), [(req, Ok(json!(8)))]);
        assert!(f.ide.ext.pressed.is_some());
    }

    #[test]
    fn the_cross_says_undefined() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let req = show(&host, &mut f.ide, false, &["Yes", "No"]);
        let mut rt = live_window(f.ide);
        let at = format!("ext/message/{}/close", all(&rt.state)[0]);
        click(&mut rt, &at);
        assert_eq!(all(&rt.state).len(), 1, "nobody can have read it yet");
        calm(&mut rt);
        click(&mut rt, &at);
        assert_eq!(host.answers(), [(req, Ok(Value::Null))]);
        // That is no wish for more.
        assert!(rt.state.ext.pressed.is_none());
    }

    #[test]
    fn a_message_without_buttons_goes() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let req = show(&host, &mut f.ide, false, &[]);
        show(&host, &mut f.ide, false, &["Yes"]);
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        assert_eq!(f.ide.tick_messages(now), (false, Some(at(12_000))));
        assert!(!f.ide.tick_messages(at(11_900)).0 && host.answers().is_empty());
        assert_eq!(f.ide.tick_messages(at(12_000)), (true, None));
        assert_eq!(host.answers(), [(req, Ok(Value::Null))]);
        assert_eq!(all(&f.ide).len(), 1);
    }

    #[test]
    fn a_message_leaves_the_keyboard() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let host = host(&mut f.ide);
        let mut rt = live_window(f.ide);
        key(&mut rt, Key::Text("a".into()));
        rt.update(|s, _| _ = show(&host, s, false, &["Yes", "No"]));
        rt.frame(0.3);
        key(&mut rt, Key::Text(" ".into()));
        calm(&mut rt);
        let yes = format!("ext/message/{}/0", all(&rt.state)[0]);
        click(&mut rt, &yes);
        assert!(all(&rt.state).is_empty());
        key(&mut rt, Key::Text("b".into()));
        assert!(within(&mut rt, EDITOR));
        assert!(rt.state.docs[0].text.text.contains("a b"));
    }

    #[test]
    fn a_click_does_not_hit_what_moved_under_it() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        for _ in 0..3 {
            show(&host, &mut f.ide, false, &["Yes"]);
        }
        let mut rt = live_window(f.ide);
        calm(&mut rt);
        let ns = all(&rt.state);
        let at = |n: u64| format!("ext/message/{n}/0");
        let y = |rt: &Runtime<Ide>, n| rt.find(&at(n)).unwrap().1;
        assert!(y(&rt, ns[0]) > y(&rt, ns[1]) && y(&rt, ns[1]) > y(&rt, ns[2]));
        // Those above fall down, those below stay.
        click(&mut rt, &at(ns[1]));
        rt.frame(0.3);
        click(&mut rt, &at(ns[2]));
        assert_eq!(all(&rt.state), [ns[0], ns[2]]);
        click(&mut rt, &at(ns[0]));
        assert_eq!(all(&rt.state), [ns[2]]);
        // Nor what was under an overlay.
        calm(&mut rt);
        rt.update(|s, _| s.open_settings());
        rt.frame(0.3);
        rt.update(|s, _| s.close_settings());
        rt.frame(0.3);
        click(&mut rt, &at(ns[2]));
        assert_eq!(all(&rt.state), [ns[2]]);
        calm(&mut rt);
        click(&mut rt, &at(ns[2]));
        assert!(all(&rt.state).is_empty());
    }

    #[test]
    fn a_click_does_not_hit_what_the_panel_moved_under_it() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.ide.panel = crate::app::Panel::Output;
        f.ide.panel_open = true;
        let host = host(&mut f.ide);
        show(&host, &mut f.ide, false, &["Yes"]);
        let mut rt = live_window(f.ide);
        let yes = format!("ext/message/{}/0", all(&rt.state)[0]);
        calm(&mut rt);
        rt.frame(0.3);
        let before = rt.find(&yes).unwrap().1;
        rt.update(|s, _| s.close_panel());
        rt.frame(0.3);
        assert!(rt.find(&yes).unwrap().1 > before + 100.0);
        click(&mut rt, &yes);
        assert!(host.answers().is_empty());
        calm(&mut rt);
        rt.frame(0.3);
        click(&mut rt, &yes);
        assert_eq!(host.answers().len(), 1);
    }

    /// A message goes while the keyboard is on its cross.
    #[test]
    fn the_keyboard_goes_back_with_a_message() {
        for (open, from, closes) in [
            (true, "explorer/tree", false),
            (true, "explorer/tree", true),
            (true, EDITOR, false),
            // It was nowhere.
            (true, "", false),
            (true, "", true),
            (false, "", false),
            (false, "", true),
        ] {
            let mut f = Fixture::new(&["a.txt"]);
            if open {
                f.open("a.txt");
            }
            f.ide.right.set_open(true);
            let host = host(&mut f.ide);
            show(&host, &mut f.ide, false, &[]);
            let mut rt = live_window(f.ide);
            rt.update(|_, tx| match from {
                "" => tx.blur(),
                _ => tx.focus(from, false),
            });
            rt.frame(0.3);
            let cross = format!("ext/message/{}/close", all(&rt.state)[0]);
            rt.update(|_, tx| tx.focus(cross.clone(), true));
            rt.frame(0.3);
            assert!(within(&mut rt, COLUMN));
            // It does not go under the user's hands.
            rt.state.ext.messages.all[0].until = Some(long_ago());
            rt.update(|_, _| ());
            rt.frame(0.3);
            assert_eq!(all(&rt.state).len(), 1);
            if closes {
                calm(&mut rt);
                key(&mut rt, Key::Text(" ".into()));
            } else {
                let closed = FromHost::Closed("x".into());
                host.fake.say.send(closed).unwrap();
            }
            rt.frame(0.3);
            presented(&mut rt);
            assert!(all(&rt.state).is_empty());
            let at = rt.elements().into_iter().find(|e| e.focused);
            let at = at.map(|e| e.path);
            match from {
                "" => assert_eq!(at, None, "{closes}"),
                _ => assert!(within(&mut rt, from), "{from} {closes}: {at:?}"),
            }
        }
    }

    #[test]
    fn the_keyboard_does_not_leave_an_overlay_for_a_message_that_went() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let host = host(&mut f.ide);
        show(&host, &mut f.ide, false, &[]);
        let mut rt = live_window(f.ide);
        let cross = format!("ext/message/{}/close", all(&rt.state)[0]);
        rt.update(|_, tx| tx.focus(cross.clone(), true));
        rt.frame(0.3);
        calm(&mut rt);
        key(&mut rt, Key::Text(" ".into()));
        rt.update(|s, _| s.show_picker(Overlay::Palette));
        rt.frame(0.3);
        presented(&mut rt);
        assert!(all(&rt.state).is_empty() && within(&mut rt, "quick-open/input"));
    }

    #[test]
    fn the_time_stands_still_under_an_overlay() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        show(&host, &mut f.ide, false, &[]);
        let now = Instant::now();
        let at = |s| now + Duration::from_secs(s);
        f.ide.tick_messages(now);
        f.ide.open_settings();
        f.ide.ext.pressed = Some(now);
        assert_eq!(f.ide.tick_messages(at(5)), (false, None));
        // What is pressed in there is something else.
        assert!(f.ide.ext.pressed.is_none());
        assert!(!f.ide.tick_messages(at(60)).0);
        f.ide.close_settings();
        assert_eq!(f.ide.tick_messages(at(100)), (false, Some(at(107))));
        assert!(f.ide.tick_messages(at(107)).0 && all(&f.ide).is_empty());
    }

    #[test]
    fn dialogs_nobody_asked_for_end() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let mut now = Instant::now();
        let mut next = |ide: &mut Ide| {
            show(&host, ide, true, &["Yes"]);
            now += Duration::from_secs(20);
            ide.tick_messages(now);
            ide.tick_messages(now + SETTLED);
            open(ide)
        };
        for _ in 0..3 {
            let n = next(&mut f.ide).expect("a dialog");
            f.ide.answer_message(n, None);
        }
        assert_eq!(next(&mut f.ide), None);
        // A press on that one in the corner.
        let n = all(&f.ide)[0];
        f.ide.answer_message(n, Some(0));
        assert!(next(&mut f.ide).is_some());
    }

    #[test]
    fn many_messages_can_be_stopped_at_once() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let long = |ide: &mut Ide| {
            let buttons = json!([{"title": "x".repeat(80), "handle": 0}, {"title": "y".repeat(80), "handle": 1},
                {"title": "z".repeat(80), "handle": 2}]);
            let args = json!([1, "long ".repeat(400), options(false), buttons]);
            host.call(ide, "MainThreadMessageService", "$showMessage", args);
        };
        for _ in 0..6 {
            long(&mut f.ide);
        }
        let mut rt = live_window(f.ide);
        assert!(rt.find("ext/messages/stop").is_none());
        rt.update(|s, _| long(s));
        rt.frame(0.3);
        // More than there is room for, and it is still in sight.
        assert!(rt.find("ext/messages/stop").unwrap().1 > 0.0);
        click(&mut rt, "ext/messages/stop");
        assert_eq!(all(&rt.state).len(), 7);
        calm(&mut rt);
        click(&mut rt, "ext/messages/stop");
        assert!(all(&rt.state).is_empty() && rt.state.ext.host.is_none());
    }

    #[test]
    fn a_modal_waits_its_turn() {
        let mut f = Fixture::new(&["a.txt"]);
        let host = host(&mut f.ide);
        let mut rt = live_window(f.ide);
        rt.update(|_, tx| tx.focus("explorer/tree", false));
        rt.frame(0.3);
        let shown = std::cell::Cell::new([0; 2]);
        rt.update(|s, _| {
            s.open_settings();
            shown.set([&["Yes", "No"][..], &["Yes"]].map(|l| show(&host, s, true, l)));
        });
        let reqs = shown.get();
        rt.frame(0.3);
        assert!(open(&rt.state).is_none());
        rt.update(|s, _| s.close_settings());
        rt.update(|_, tx| tx.focus("explorer/tree", false));
        rt.frame(0.3);

        // The first one, with the keyboard on the cross.
        let n = wait_open(&mut rt);
        assert!(within(&mut rt, &format!("ext/message/{n}/close")));
        // Neither the space that was meant for the file nor a click on what was there before.
        key(&mut rt, Key::Text(" ".into()));
        click(&mut rt, &format!("ext/message/{n}/0"));
        click(&mut rt, "ext/stop");
        assert!(host.answers().is_empty() && open(&rt.state) == Some(n));
        rt.frame(0.1);
        assert!(within(&mut rt, &format!("ext/message/{n}/close")));
        // Escape at once, with what the extension calls its close button.
        key(&mut rt, Key::Escape);
        assert_eq!(host.answers(), [(reqs[0], Ok(json!(8)))]);
        assert!(rt.state.ext.pressed.is_none());

        let next = wait_open(&mut rt);
        assert!(next > n);
        calm(&mut rt);
        click(&mut rt, &format!("ext/message/{next}/0"));
        assert_eq!(host.answers(), [(reqs[1], Ok(json!(7)))]);
        rt.frame(0.3);
        assert!(!rt.state.has_overlay() && within(&mut rt, "explorer/tree"));
    }

    #[test]
    fn a_modal_that_a_question_replaced_comes_again() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.edit();
        let host = host(&mut f.ide);
        show(&host, &mut f.ide, true, &[]);
        let now = Instant::now();
        f.ide.tick_messages(now);
        f.ide.tick_messages(now + SETTLED);
        let n = open(&f.ide).unwrap();
        f.run("workbench.action.closeWindow");
        assert!(f.asks());
        f.ide.tick_messages(now + SETTLED);
        f.answer("openide.confirm.cancel");
        f.ide.tick_messages(now + 2 * SETTLED);
        f.ide.tick_messages(now + 3 * SETTLED);
        assert_eq!(open(&f.ide), Some(n));
    }

    #[test]
    fn a_fourth_modal_goes_to_the_corner() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        for _ in 0..5 {
            show(&host, &mut f.ide, true, &["Yes"]);
        }
        let mut now = Instant::now();
        f.ide.tick_messages(now);
        for _ in 0..3 {
            now += SETTLED;
            f.ide.tick_messages(now);
            let n = open(&f.ide).unwrap();
            f.ide.answer_message(n, None);
            f.ide.tick_messages(now);
        }
        assert!(open(&f.ide).is_none());
        assert_eq!(f.ide.ext.messages.corner().count(), 2);
        // Another host is no new start, but ten seconds are.
        let host = self::host(&mut f.ide);
        f.ide.ext.messages.unasked = 0;
        let late = now + FLOOD_TIME - SETTLED;
        show(&host, &mut f.ide, true, &[]);
        f.ide.tick_messages(now + SETTLED);
        assert_eq!(f.ide.ext.messages.corner().count(), 1);
        show(&host, &mut f.ide, true, &[]);
        f.ide.tick_messages(late);
        assert!(open(&f.ide).is_some());
    }

    #[test]
    fn a_modal_can_stop_extensions() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        for modal in [true, true, false] {
            show(&host, &mut f.ide, modal, &["Yes"]);
        }
        let mut rt = live_window(f.ide);
        wait_open(&mut rt);
        calm(&mut rt);
        click(&mut rt, "ext/stop");
        let s = &mut rt.state;
        assert!(all(s).is_empty() && !s.has_overlay() && s.ext.host.is_none());
        assert!(host.fake.stopped.load(std::sync::atomic::Ordering::Relaxed));
        s.check_extensions();
        s.tick(Instant::now() + Duration::from_secs(200));
        assert!(matches!(s.ext.state, State::Stopped(_)));
        assert!(
            s.notice
                .as_ref()
                .unwrap()
                .contains("Restart Extension Host")
        );
    }

    #[test]
    fn a_message_names_who_is_installed() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let say = |ide: &mut Ide, source: Value| {
            let buttons = json!([{"title": "a\u{202e}\n b", "handle": 0}, {"title": " ", "handle": 1},
                {"title": "x".repeat(100), "handle": 2}, {"title": "none"}]);
            let text = format!("<b>\u{202e}{}", "x".repeat(3000));
            let args = json!([3, text, {"source": source, "detail": "more"}, buttons]);
            host.call(ide, "MainThreadMessageService", "$showMessage", args);
        };
        say(&mut f.ide, options(false)["source"].take());
        let other = json!({"identifier": {"value": "open.ide"}, "label": "OpenIDE"});
        say(&mut f.ide, other);
        say(&mut f.ide, json!("OpenIDE"));
        let from: Vec<_> = f.ide.ext.messages.all.iter().map(|m| &*m.from).collect();
        assert_eq!(from, ["Extension: First", "An extension", "An extension"]);
        let m = f.ide.ext.messages.first();
        assert!(m.text.starts_with("<b><U+202E>xxx") && m.text.ends_with('x'));
        assert!(m.text.chars().count() < 2010 && m.detail.is_empty());
        assert_eq!(m.severity, Severity::Error);
        let labels: Vec<_> = m.buttons.iter().map(|b| &*b.0).collect();
        assert_eq!(labels, ["a<U+202E> b", &"x".repeat(80)]);
    }

    #[test]
    fn a_flood_of_messages_ends() {
        for modal in [false, true] {
            let mut f = Fixture::new(&[]);
            let host = host(&mut f.ide);
            let mut answered = 0;
            for _ in 0..1000 {
                show(&host, &mut f.ide, modal, &["Yes"]);
                answered += host.answers().len();
            }
            // The first dialog opens only with the next tick.
            let kept = if modal { 20 } else { 23 };
            assert_eq!((all(&f.ide).len(), answered), (kept, 1000 - kept));
            let log = f.ide.output.log(crate::output::EXTENSIONS).text();
            assert!(log.contains("Extension: First: a message was left out"));
        }
    }

    #[test]
    fn a_message_dies_with_its_host() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        show(&host, &mut f.ide, false, &["Yes"]);
        show(&host, &mut f.ide, true, &["Yes"]);
        let now = Instant::now();
        f.ide.tick_messages(now);
        f.ide.tick_messages(now + SETTLED);
        let n = open(&f.ide).unwrap();
        let closed = FromHost::Closed("x".into());
        host.fake.say.send(closed).unwrap();
        f.ide.pump_ext();
        assert!(all(&f.ide).is_empty() && !f.ide.has_overlay());
        let host = self::host(&mut f.ide);
        show(&host, &mut f.ide, false, &["Yes"]);
        // A press on the old one.
        f.ide.answer_message(n, Some(0));
        assert!(all(&f.ide)[0] > n && host.answers().is_empty());
    }
}
