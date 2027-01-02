//! App data in a program of its own: people's requests, and what becomes of their sessions
//! and of the pushes to them, handed to the Site Manager for the site's program ([`wire::DATA`]) by a thread of its own,
//! and the program's answers given back ([`Waiting::answer`]). Live only, as in the Site
//! Manager's process: while it is away a request is refused at once, and what is told of a
//! session then is lost (the program reads the sessions there are as it starts). No payload is
//! in a log line or an error.

use crate::remote::{Clock, Remote};
use crate::wire::{self, Answer, AnswerSaid, Became, Said, SaidOne, SessionIs};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_voice::data::{
    DataAnswer, DataDelivery, DataFrom, DataHost, DataReply, DataRequest, SessionEvent,
};
use serde_json::Value;
use std::collections::HashMap;
use std::io;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};

/// What waits to be handed over at most; past it requests are refused.
const TO_SAY: usize = 4096;
/// Handed over in one call, and about its bytes at most.
const AT_ONCE: (usize, usize) = (64, 1024 * 1024);
/// An answer is waited for this long at most (Voice's own `data_timeout_s` is 60 s at most, and
/// has told the session by then).
const KEPT_MS: u64 = 65_000;

/// The requests handed over and not answered yet, by the names the Site Manager was given.
pub(crate) struct Waiting {
    /// This run's: an answer to a request of the one before finds nothing.
    run: String,
    clock: Clock,
    st: Mutex<Waits>,
}

#[derive(Default)]
struct Waits {
    last: u64,
    by_name: HashMap<String, (u64, DataReply)>,
}

impl Waiting {
    pub(crate) fn new(clock: Clock) -> Waiting {
        Waiting {
            run: idn_open_protocol::random::token_hex(8),
            clock,
            st: Mutex::default(),
        }
    }

    /// `reply` kept; the request's name.
    fn put(&self, reply: DataReply) -> String {
        let now = (self.clock)();
        let mut st = self.st.lock_ok();
        st.by_name.retain(|_, (until, _)| *until > now);
        st.last += 1;
        let name = format!("{}-{}", self.run, st.last);
        st.by_name.insert(name.clone(), (now + KEPT_MS, reply));
        name
    }

    fn take(&self, name: &str) -> Option<DataReply> {
        self.st.lock_ok().by_name.remove(name).map(|(_, r)| r)
    }

    /// The program's answer to one of them; too late, it goes nowhere.
    pub(crate) fn answer(&self, a: AnswerSaid) {
        // (The lock let go before the reply is used.)
        let Some(reply) = self.take(&a.request) else {
            return;
        };
        match a.answer {
            Answer::Given { status, payload } => reply.send(DataAnswer { status, payload }),
            Answer::Refused { code, text } => {
                reply.refuse(Code::sent(Some(&code), Code::NotRunning).why(text));
            }
        }
    }
}

/// Where app data goes while Voice runs in a program of its own.
pub(crate) struct ToSite {
    remote: Remote,
    waiting: Arc<Waiting>,
    say: SyncSender<SaidOne>,
}

impl ToSite {
    /// With the thread that hands it over, which ends once this is let go of.
    pub(crate) fn start(remote: Remote, waiting: Arc<Waiting>) -> io::Result<ToSite> {
        let (say, said) = sync_channel(TO_SAY);
        let (r, w) = (remote.clone(), waiting.clone());
        std::thread::Builder::new()
            .name("idn-voice-data".into())
            .spawn(move || hands_over(&r, &w, &said))?;
        Ok(ToSite {
            remote,
            waiting,
            say,
        })
    }
}

fn hands_over(remote: &Remote, waiting: &Waiting, said: &Receiver<SaidOne>) {
    let size = |s: &SaidOne| match s {
        SaidOne::Request { payload, .. } => payload.len(),
        SaidOne::Session { .. } | SaidOne::Delivery(_) => 0,
    };
    while let Ok(first) = said.recv() {
        let mut bytes = size(&first);
        let mut all = vec![first];
        while all.len() < AT_ONCE.0
            && bytes < AT_ONCE.1
            && let Ok(next) = said.try_recv()
        {
            bytes += size(&next);
            all.push(next);
        }
        hand_over(remote, waiting, all);
    }
}

/// One call with all of it; its requests refused when it doesn't get there.
fn hand_over(remote: &Remote, waiting: &Waiting, all: Vec<SaidOne>) {
    let names: Vec<String> = all
        .iter()
        .filter_map(|s| match s {
            SaidOne::Request { request, .. } => Some(request.clone()),
            SaidOne::Session { .. } | SaidOne::Delivery(_) => None,
        })
        .collect();
    let said = Said { said: all };
    let got = match remote.reached() {
        true => remote.call::<_, Value>("POST", wire::DATA, Some(&said)),
        false => Err(io::ErrorKind::NotConnected.into()),
    };
    if got.is_err() {
        for name in names {
            if let Some(reply) = waiting.take(&name) {
                reply.refuse(away());
            }
        }
    }
}

fn away() -> Refusal {
    Code::SiteAway.why("the site's Site Manager doesn't answer now; try again in a moment")
}

fn whose(d: DataFrom) -> SessionIs {
    SessionIs {
        key: d.key,
        session: d.session,
        name: d.name,
    }
}

impl DataHost for ToSite {
    fn request(&self, r: DataRequest, answer: DataReply) {
        if !self.remote.reached() {
            return answer.refuse(away());
        }
        let request = self.waiting.put(answer);
        let said = SaidOne::Request {
            request: request.clone(),
            from: whose(r.from),
            id: r.id,
            topic: r.topic,
            payload: r.payload,
        };
        let refused = match self.say.try_send(said) {
            Ok(()) => return,
            Err(TrySendError::Full(_)) => {
                Code::TooMany.why("too many requests wait for the site's program; try again")
            }
            Err(TrySendError::Disconnected(_)) => away(),
        };
        if let Some(reply) = self.waiting.take(&request) {
            reply.refuse(refused);
        }
    }

    fn session(&self, what: SessionEvent, who: DataFrom) {
        let what = match what {
            SessionEvent::Started => Became::Started,
            SessionEvent::Resumed => Became::Resumed,
            SessionEvent::Ended => Became::Ended,
        };
        // (Too much waits: as one that falls behind loses it.)
        let _ = self.say.try_send(SaidOne::Session {
            what,
            who: whose(who),
        });
    }

    fn delivered(&self, d: DataDelivery) {
        // (Lost, it can still be asked for.)
        let _ = self.say.try_send(SaidOne::Delivery(d));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::channel;

    /// An answer goes to the request it names, once; one too late, or of another run, nowhere.
    #[test]
    fn an_answer_finds_its_request_once() {
        let now = Arc::new(AtomicU64::new(1_000));
        let clock = now.clone();
        let w = Waiting::new(Arc::new(move || clock.load(Ordering::Relaxed)));
        let ask = |w: &Waiting| {
            let (tx, rx) = channel();
            let name = w.put(DataReply::to(move |a| {
                let _ = tx.send(a);
            }));
            (name, rx)
        };
        let given = |name: &str| AnswerSaid {
            request: name.to_owned(),
            answer: Answer::Given {
                status: "ok".into(),
                payload: Some("p".into()),
            },
        };
        let (one, rx) = ask(&w);
        let (two, refused) = ask(&w);
        assert_ne!(one, two);
        w.answer(given("another-1"));
        w.answer(given(&one));
        w.answer(given(&one));
        assert_eq!(rx.try_recv().unwrap().unwrap().status, "ok");
        assert!(rx.try_recv().is_err());
        w.answer(AnswerSaid {
            request: two,
            answer: Answer::Refused {
                code: "too_many".into(),
                text: "later".into(),
            },
        });
        assert_eq!(refused.try_recv().unwrap().unwrap_err().code, Code::TooMany);
        // Forgotten once nobody waits for it any more.
        let (old, gone) = ask(&w);
        now.fetch_add(KEPT_MS + 1, Ordering::Relaxed);
        let _ = ask(&w);
        w.answer(given(&old));
        assert!(gone.try_recv().is_err());
    }
}
