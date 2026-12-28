//! The thread of the extension host as the app sees it: plain values both ways. `native.rs` runs it.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;

use openide_agent::config::EditorConfig;
use serde_json::Value;

use super::runtime::RuntimeDir;
use super::store::Installed;

/// What waits for the app. Then the session waits, and after it the host.
const FROM_HOST: usize = 256;
/// What waits for the session. Then the host counts as stuck.
const TO_HOST: usize = 1024;

pub struct Launch {
    pub runtime: RuntimeDir,
    /// Where settings, stored values and logs of the extensions are.
    pub data: PathBuf,
    pub folder: Option<PathBuf>,
    pub extensions: Vec<Installed>,
    pub editor: EditorConfig,
    /// Variables that hold API keys.
    pub scrub_env: Vec<String>,
    /// For what the user must hear of a settings file. Not `FromHost`: of a host that was stopped nobody reads that.
    pub kept: Sender<String>,
}

/// Its texts come from the host and are not fit to be shown yet.
#[derive(Debug)]
pub enum FromHost {
    Ready,
    /// To be answered once.
    Call {
        req: u32,
        service: &'static str,
        method: String,
        args: Vec<Value>,
    },
    Cancel(#[allow(dead_code, reason = "what waits for the user cannot be cancelled")] u32),
    /// The session answered.
    Saw {
        service: &'static str,
        method: String,
        args: Vec<Value>,
    },
    Reply {
        id: u64,
        result: Result<Value, String>,
    },
    Log(String),
    /// The last one. Why, for the user: what follows "Extensions stopped: ", without a full stop.
    Closed(String),
}

#[derive(Debug)]
pub enum ToHost {
    Answer {
        req: u32,
        result: Result<Value, String>,
    },
    /// The same for `$getCommands`. The list can be large, and whether somebody still holds it says if all were taken.
    Commands { req: u32, list: Arc<Value> },
    Call {
        id: u64,
        service: &'static str,
        method: &'static str,
        args: Vec<Value>,
    },
    /// The settings file of the extensions again, and these of ours.
    ReadSettings(EditorConfig),
}

/// Dropping it ends the host, as `stop` does.
pub struct Host {
    to: SyncSender<ToHost>,
    nudge: Box<dyn Fn() + Send>,
    /// `None` once it is stopped.
    running: Option<Running>,
}

struct Running {
    from: Receiver<FromHost>,
    stop: Box<dyn FnOnce(Receiver<FromHost>) + Send>,
    thread: JoinHandle<()>,
}

/// The other ends of a `Host`.
pub struct Ends {
    pub sent: Receiver<ToHost>,
    pub say: SyncSender<FromHost>,
}

impl Host {
    /// `nudge` is called after each `send`. `stop` must not wait. It gets what the app did not take, and drops it
    /// first, so that a session goes on that waits for room in it: on another thread, as it can be much. `run` gives the thread with the other ends.
    pub fn new(
        nudge: impl Fn() + Send + 'static,
        stop: impl FnOnce(Receiver<FromHost>) + Send + 'static,
        run: impl FnOnce(Ends) -> JoinHandle<()>,
    ) -> Host {
        let (to, sent) = sync_channel(TO_HOST);
        let (say, from) = sync_channel(FROM_HOST);
        let thread = run(Ends { sent, say });
        let stop = Box::new(stop);
        Host {
            to,
            nudge: Box::new(nudge),
            running: Some(Running { from, stop, thread }),
        }
    }

    /// False if too much waits already: the host does not read.
    pub fn send(&self, m: ToHost) -> bool {
        // If the session has ended, `Closed` is on its way and says why.
        let sent = self.to.try_send(m);
        if sent.is_ok() {
            (self.nudge)();
        }
        !matches!(sent, Err(TrySendError::Full(_)))
    }

    /// True: there may be more.
    pub fn take(&self, most: usize) -> (Vec<FromHost>, bool) {
        let from = self.running.iter().flat_map(|r| r.from.try_iter());
        let got: Vec<_> = from.take(most).collect();
        let more = got.len() == most;
        (got, more)
    }

    /// At once. The thread ends when the process is gone, after about 6 s if that does not end by itself.
    pub fn stop(mut self) -> JoinHandle<()> {
        self.end().expect("only this and `drop` end it")
    }

    fn end(&mut self) -> Option<JoinHandle<()>> {
        let Running { from, stop, thread } = self.running.take()?;
        stop(from);
        Some(thread)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.end();
    }
}

/// The app's side of a test: what it sent, and what the host says.
#[cfg(test)]
pub struct Fake {
    pub sent: Receiver<ToHost>,
    pub say: SyncSender<FromHost>,
    pub stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(test)]
impl Host {
    /// A host without a thread or a process.
    pub fn fake() -> (Host, Fake) {
        let stopped = std::sync::Arc::<std::sync::atomic::AtomicBool>::default();
        let told = stopped.clone();
        let stop = move |_| told.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut ends = None;
        let host = Host::new(
            || (),
            stop,
            |e| {
                ends = Some(e);
                std::thread::spawn(|| ())
            },
        );
        let Ends { sent, say } = ends.expect("`new` gives them");
        let fake = Fake { sent, say, stopped };
        (host, fake)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

    #[test]
    fn what_waits_is_bounded_both_ways() {
        let (host, fake) = Host::fake();
        let settings = || ToHost::ReadSettings(EditorConfig::default());
        assert!((0..TO_HOST).all(|_| host.send(settings())));
        assert!(!host.send(settings()));
        assert_eq!(fake.sent.try_iter().count(), TO_HOST);
        let said = (0..).take_while(|_| fake.say.try_send(FromHost::Ready).is_ok());
        assert_eq!(said.count(), FROM_HOST);
        assert!(matches!(host.take(200), (got, true) if got.len() == 200));
        assert!(matches!(host.take(200), (got, false) if got.len() == 56));
        // It ended by itself, and will say so.
        drop(fake.sent);
        assert!(host.send(settings()));
    }

    #[test]
    fn a_dropped_host_is_stopped() {
        let (host, fake) = Host::fake();
        drop(host);
        assert!(fake.stopped.load(Ordering::Relaxed));
        assert!(fake.say.send(FromHost::Ready).is_err());
        let (host, fake) = Host::fake();
        host.stop().join().unwrap();
        assert!(fake.stopped.load(Ordering::Relaxed));
    }
}
