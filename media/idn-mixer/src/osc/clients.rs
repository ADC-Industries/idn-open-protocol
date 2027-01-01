//! Who is on the port: subscribers, answer budgets, senders taken and refused, messages handled.

use super::*;

pub(super) struct Subscriber {
    pub(super) to: SocketAddr,
    pub(super) until: Instant,
    pub(super) meters: bool,
    /// A new subscriber's: the desk it was sent whole (the settings and the preamps),
    /// until the out thread takes it to count its first changes from.
    pub(super) welcome: Option<(Arc<Value>, Flat)>,
}

/// The settings by address, in their order ([`flatten`]).
type FlatList = Vec<(String, Value)>;

/// The commands that may wait behind the port's thread ([`Shared::behind`]); one more is
/// answered `/error`.
const BEHIND_AT_MOST: usize = 64;

pub(super) struct Shared {
    /// Itself, for what is done behind it.
    me: Weak<Shared>,
    pub(super) console: Arc<Console>,
    pub(super) socket: UdpSocket,
    /// The UDP port it listens on.
    pub(super) port: u16,
    /// The senders listened to; empty: any on this network ([`listened_to`]).
    pub(super) allow: Vec<IpAddr>,
    /// What has come and is not done yet.
    pub(super) waiting: Waiting,
    /// The commands that may wait on a disk ([`Turn::Behind`]) are done here, in their
    /// order: the messages after them go on.
    pub(super) behind: Line,
    pub(super) subscribers: Mutex<Vec<Subscriber>>,
    pub(super) stop: AtomicBool,
    /// The desk's settings as JSON, by the desk's version: made again only when it
    /// changed (every message serialised all of it).
    pub(super) cached: Mutex<Option<(u64, Arc<Value>)>>,
    /// Those settings by address, kept in the same way (each query flattened all of them).
    pub(super) flat: Mutex<Option<(u64, Arc<FlatList>)>>,
    /// What each sender address has been answered lately.
    pub(super) answered: Mutex<Answered>,
    /// Who is on the port (§M.38). Taken after `subscribers` when both are, never
    /// before.
    pub(super) book: Mutex<Book>,
}

/// Subscribers at most (each new one is sent the whole desk).
pub(super) const MAX_SUBSCRIBERS: usize = 16;
/// Of them, at most this many from one address (its ports): one sender can't take every
/// place.
pub(super) const MAX_SUBSCRIBERS_PER_ADDRESS: usize = 4;

/// The messages of one packet done at most; the rest are left out, and that is answered.
/// (A packet has room for thousands of queries, and the desk's OSC did nothing else while
/// it worked through them.)
pub(super) const MAX_MESSAGES: usize = 256;
/// The time one packet's commands that do more than change settings (a snapshot recalled, a
/// preset loaded) are worked on at most; those after it are left out, and that is answered.
pub(super) const PACKET_TIME: Duration = Duration::from_millis(500);
/// What a query takes of its address's budget before it is looked up, whatever it finds
/// (bytes): one that finds nothing costs the desk as much as one that does.
pub(super) const QUERY_COST: usize = 1024;

/// What is sent to one address (answers to queries, subscriptions and errors, and the
/// changes and meters pushed to a subscriber): on average at most this many bytes a
/// second. A query of `/` is answered with the whole desk, so
/// with no limit an 8-byte message from a forged address on this network made the desk
/// send hundreds of kilobytes at it, again and again.
pub const ANSWER_BYTES_PER_S: f64 = 256.0 * 1024.0;
/// The bytes one sender address may be answered at once before the rate applies (one
/// answer is always sent whole while any of it is left).
pub const ANSWER_BURST: f64 = 256.0 * 1024.0;
/// Sender addresses tracked at most; past it, a new address is answered only once an
/// old one's budget is whole again.
pub(super) const MAX_ANSWERED: usize = 1024;

/// Each sender address's budget for answers: bytes left and when it was last counted.
#[derive(Default)]
pub(super) struct Answered(HashMap<IpAddr, (f64, Instant)>);

impl Answered {
    /// Whether `bytes` may be sent to `ip` now (counted when so). An answer is sent
    /// whole while the budget has anything left, and may take it below nothing.
    pub(super) fn take(&mut self, ip: IpAddr, bytes: usize, now: Instant) -> bool {
        let refilled = |(left, at): (f64, Instant)| {
            (left + now.saturating_duration_since(at).as_secs_f64() * ANSWER_BYTES_PER_S)
                .min(ANSWER_BURST)
        };
        if !self.0.contains_key(&ip) && self.0.len() >= MAX_ANSWERED {
            // An address whose budget is whole again is as good as untracked.
            self.0.retain(|_, b| refilled(*b) < ANSWER_BURST);
            if self.0.len() >= MAX_ANSWERED {
                return false;
            }
        }
        let b = self.0.entry(ip).or_insert((ANSWER_BURST, now));
        let left = refilled(*b);
        if left <= 0.0 {
            *b = (left, now);
            return false;
        }
        *b = (left - bytes as f64, now);
        true
    }

    /// Whether `ip`'s budget holds what is sent to it back now (spent, and not back yet).
    pub(super) fn holding(&self, ip: IpAddr, now: Instant) -> bool {
        self.0.get(&ip).is_some_and(|&(left, at)| {
            left + now.saturating_duration_since(at).as_secs_f64() * ANSWER_BYTES_PER_S <= 0.0
        })
    }
}

/// Senders remembered at once at most (§M.38); past it, the one heard longest ago that
/// isn't subscribing is forgotten for a new one.
pub(super) const MAX_CLIENTS: usize = 64;
/// Refused senders remembered: the ones heard last.
pub(super) const MAX_REFUSED: usize = 16;

/// A sender the desk took messages from (its address and port).
#[derive(Debug, Clone)]
pub(super) struct Client {
    /// Its first and its last message, Unix ms.
    pub(super) first_heard: u64,
    pub(super) last_heard: u64,
    /// Its last message, for the keep time.
    pub(super) heard_at: Instant,
    pub(super) messages: u64,
    /// The address pattern of its last message (`/ch/3/fader`; never its arguments).
    pub(super) last: String,
}

/// A sender whose messages were not taken (not on the allow list, or not on this
/// network): when last heard, and how many.
#[derive(Debug, Clone)]
pub(super) struct Refused {
    pub(super) last_heard: u64,
    pub(super) heard_at: Instant,
    pub(super) messages: u64,
}

/// What is sent back for a message once the changes made with it are in force.
struct Answer {
    to: SocketAddr,
    /// The values under this address, as they are then.
    values_of: Option<String>,
    error: Option<String>,
}

/// What comes of the packets done together.
#[derive(Default)]
struct Work {
    answers: Vec<Answer>,
    /// The commands run, each its sender's and by its address, as the desk counts them
    /// ([`Console::counted`]).
    asked: Vec<(SocketAddr, String)>,
}

impl Answer {
    fn error(to: SocketAddr, e: String) -> Answer {
        Answer {
            to,
            values_of: None,
            error: Some(e),
        }
    }
}

/// Who is on the port (§M.38): nothing kept across a restart.
#[derive(Default)]
pub(super) struct Book {
    pub(super) clients: BTreeMap<SocketAddr, Client>,
    /// By address alone, the one heard last first.
    pub(super) refused: Vec<(IpAddr, Refused)>,
}

/// Seconds, to a tenth.
pub(super) fn tenths(d: Duration) -> f64 {
    (d.as_secs_f64() * 10.0).round() / 10.0
}

/// The desk's handle on the OSC port serving it, while one does (§M.38): who is on it,
/// for `osc_clients` and the state. (Not held: the port holds the desk.)
#[derive(Default)]
pub(crate) struct Port(Mutex<Option<Weak<Shared>>>);

impl Port {
    pub(super) fn attach(&self, sh: &Arc<Shared>) {
        *self.0.lock_ok() = Some(Arc::downgrade(sh));
    }

    /// Let go, unless another port has been attached since.
    pub(super) fn detach(&self, sh: &Arc<Shared>) {
        let mut g = self.0.lock_ok();
        if g.as_ref().is_some_and(|w| w.as_ptr() == Arc::as_ptr(sh)) {
            *g = None;
        }
    }

    pub(super) fn serving(&self) -> Option<Arc<Shared>> {
        self.0.lock_ok().as_ref().and_then(Weak::upgrade)
    }

    /// `osc_clients`' answer.
    pub(crate) fn clients(&self) -> Value {
        match self.serving() {
            Some(sh) => sh.clients_json(Instant::now()),
            None => json!({"port": null, "clients": [], "refused": []}),
        }
    }

    /// The state's `osc`: `{"port", "open", "clients", "subscribers"}`.
    pub(crate) fn counts(&self) -> Value {
        match self.serving() {
            Some(sh) => sh.counts(),
            None => json!({"port": null, "open": false, "clients": 0, "subscribers": 0}),
        }
    }
}

/// A sender on this network: loopback, private, link-local (IPv4), unique-local or
/// link-local (IPv6). With no allow list, only these are listened to: OSC has no
/// password, and an answer to a forged address reflects at it.
pub(super) fn on_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_loopback() || v.is_private() || v.is_link_local(),
        IpAddr::V6(v) => {
            v.is_loopback()
                || (v.segments()[0] & 0xfe00) == 0xfc00
                || (v.segments()[0] & 0xffc0) == 0xfe80
                || v.to_ipv4_mapped().is_some_and(|m| on_lan(IpAddr::V4(m)))
        }
    }
}

/// Whether a sender is listened to: one of `allow` (`--osc-allow`), or with none, one on
/// this network ([`on_lan`]).
pub(super) fn listened_to(allow: &[IpAddr], ip: IpAddr) -> bool {
    if allow.is_empty() {
        on_lan(ip)
    } else {
        allow.contains(&ip)
    }
}

impl Shared {
    pub(super) fn new(
        console: Arc<Console>,
        socket: UdpSocket,
        port: u16,
        allow: Vec<IpAddr>,
    ) -> Arc<Shared> {
        Arc::new_cyclic(|me| Shared {
            me: me.clone(),
            console,
            socket,
            port,
            allow,
            waiting: Waiting::default(),
            behind: Line::new("idn-mixer-osc-behind", BEHIND_AT_MOST),
            subscribers: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            cached: Mutex::new(None),
            flat: Mutex::new(None),
            answered: Mutex::new(Answered::default()),
            book: Mutex::new(Book::default()),
        })
    }

    /// The subscribers now.
    pub(super) fn subscribing(&self) -> Vec<SocketAddr> {
        self.subscribers.lock_ok().iter().map(|s| s.to).collect()
    }

    /// A message taken from `from` at `now` (`addr`: its address pattern; `None`: a packet
    /// that couldn't be read): counted; a new sender listed (`joined`), the one heard
    /// longest ago and not subscribing forgotten for it when the list is full (`left`).
    /// The state moves only for one come or gone.
    pub(super) fn heard(&self, from: SocketAddr, addr: Option<&str>, now: Instant) {
        let ms = idn_common::epoch::millis();
        {
            let mut b = self.book.lock_ok();
            if let Some(c) = b.clients.get_mut(&from) {
                c.last_heard = ms;
                c.heard_at = now;
                c.messages += 1;
                if let Some(a) = addr {
                    c.last.clear();
                    c.last.push_str(a);
                }
                return;
            }
        }
        // (The subscribers read with the book let go: they are taken first.)
        let subscribing = self.subscribing();
        let (joined, gone) = {
            let mut b = self.book.lock_ok();
            let mut gone = None;
            if b.clients.len() >= MAX_CLIENTS {
                let oldest = b
                    .clients
                    .iter()
                    .filter(|(a, _)| !subscribing.contains(*a))
                    .min_by_key(|(_, c)| c.heard_at)
                    .map(|(a, _)| *a);
                let Some(a) = oldest else { return };
                gone = b.clients.remove(&a).map(|c| (a, c));
            }
            let c = Client {
                first_heard: ms,
                last_heard: ms,
                heard_at: now,
                messages: 1,
                last: addr.unwrap_or("").to_owned(),
            };
            b.clients.insert(from, c.clone());
            (c, gone)
        };
        if let Some((a, c)) = gone {
            self.say("left", a, &c, now);
        }
        self.say("joined", from, &joined, now);
        self.console.touch();
    }

    /// A packet from `ip` not taken (not on the allow list, or not on this network):
    /// remembered among the refused, the ones heard last.
    pub(super) fn refused(&self, ip: IpAddr, now: Instant) {
        let mut b = self.book.lock_ok();
        let i = b.refused.iter().position(|(a, _)| *a == ip);
        let before = i.map_or(0, |i| b.refused.remove(i).1.messages);
        b.refused.insert(
            0,
            (
                ip,
                Refused {
                    last_heard: idn_common::epoch::millis(),
                    heard_at: now,
                    messages: before + 1,
                },
            ),
        );
        b.refused.truncate(MAX_REFUSED);
    }

    /// What time does (§M.38): subscriptions not renewed end (`unsubscribed`), then the
    /// senders not heard for `keep` that don't subscribe are forgotten (`left`).
    pub(super) fn sweep(&self, now: Instant, keep: Duration) {
        let ended: Vec<SocketAddr> = {
            let mut subs = self.subscribers.lock_ok();
            let ended = subs
                .iter()
                .filter(|s| s.until <= now)
                .map(|s| s.to)
                .collect();
            subs.retain(|s| s.until > now);
            ended
        };
        let subscribing = self.subscribing();
        let (ended, gone) = {
            let mut b = self.book.lock_ok();
            let ended: Vec<(SocketAddr, Client)> = ended
                .into_iter()
                .filter_map(|a| Some((a, b.clients.get(&a)?.clone())))
                .collect();
            let stale: Vec<SocketAddr> = b
                .clients
                .iter()
                .filter(|(a, c)| {
                    !subscribing.contains(*a) && now.saturating_duration_since(c.heard_at) >= keep
                })
                .map(|(a, _)| *a)
                .collect();
            let gone: Vec<(SocketAddr, Client)> = stale
                .into_iter()
                .filter_map(|a| Some((a, b.clients.remove(&a)?)))
                .collect();
            (ended, gone)
        };
        for (a, c) in &ended {
            self.say("unsubscribed", *a, c, now);
        }
        for (a, c) in &gone {
            self.say("left", *a, c, now);
        }
        if !ended.is_empty() || !gone.is_empty() {
            self.console.touch();
        }
    }

    /// A sender as `osc_clients` lists it, at `now`.
    pub(super) fn client_json(&self, to: SocketAddr, c: &Client, now: Instant) -> Value {
        let sub = self
            .subscribers
            .lock_ok()
            .iter()
            .find(|s| s.to == to && s.until > now)
            .map(|s| (s.meters, s.until));
        let held = self.answered.lock_ok().holding(to.ip(), now);
        json!({
            "address": to.ip().to_string(),
            "port": to.port(),
            "first_heard": c.first_heard,
            "last_heard": c.last_heard,
            "ago_s": tenths(now.saturating_duration_since(c.heard_at)),
            "messages": c.messages,
            "last": c.last,
            "subscriber": sub.is_some(),
            "meters": sub.is_some_and(|s| s.0),
            "subscribed_for_s": sub.map(|s| tenths(s.1.saturating_duration_since(now))),
            "held": held,
        })
    }

    /// `osc_client {what, …the sender as listed}` on the desk's push channels.
    pub(super) fn say(&self, what: &str, to: SocketAddr, c: &Client, now: Instant) {
        let mut v = self.client_json(to, c, now);
        v["what"] = json!(what);
        let text = format!("OSC sender {to} {what}");
        self.console
            .failure_events()
            .put(idn_web::problems::event("osc_client", "info", &text, v));
    }

    /// The sender `to` as listed now, said as `what` (when it is listed).
    pub(super) fn say_of(&self, what: &str, to: SocketAddr, now: Instant) {
        let c = self.book.lock_ok().clients.get(&to).cloned();
        if let Some(c) = c {
            self.say(what, to, &c, now);
        }
    }

    /// `osc_clients`' answer at `now`.
    pub(super) fn clients_json(&self, now: Instant) -> Value {
        let (clients, refused) = {
            let b = self.book.lock_ok();
            let clients: Vec<(SocketAddr, Client)> =
                b.clients.iter().map(|(a, c)| (*a, c.clone())).collect();
            (clients, b.refused.clone())
        };
        json!({
            "port": self.port,
            "clients": clients
                .iter()
                .map(|(a, c)| self.client_json(*a, c, now))
                .collect::<Vec<_>>(),
            "refused": refused
                .iter()
                .map(|(ip, r)| json!({
                    "address": ip.to_string(),
                    "last_heard": r.last_heard,
                    "ago_s": tenths(now.saturating_duration_since(r.heard_at)),
                    "messages": r.messages,
                }))
                .collect::<Vec<_>>(),
        })
    }

    /// The state's `osc`.
    pub(super) fn counts(&self) -> Value {
        let subscribers = self.subscribers.lock_ok().len();
        let clients = self.book.lock_ok().clients.len();
        json!({
            "port": self.port,
            // No allow list: any sender on this network moves the desk.
            "open": self.allow.is_empty(),
            "clients": clients,
            "subscribers": subscribers,
        })
    }

    /// Messages to `to` within its address's budget (`ANSWER_BYTES_PER_S`): answers and
    /// pushes to subscribers alike, so a subscription from a forged address can't make
    /// the desk flood it either. Whether they were sent.
    pub(super) fn send(&self, to: SocketAddr, msgs: &[Message], now: Instant) -> bool {
        let p = packets(msgs);
        let bytes = p.iter().map(Vec::len).sum();
        if !self.answered.lock_ok().take(to.ip(), bytes, now) {
            return false;
        }
        for p in p {
            let _ = self.socket.send_to(&p, to);
        }
        true
    }

    /// An answer to what `to` sent: within its address's budget, or not sent.
    pub(super) fn answer(&self, to: SocketAddr, msgs: &[Message]) {
        self.send(to, msgs, Instant::now());
    }

    /// The settings in force, as JSON.
    pub(super) fn settings(&self) -> Arc<Value> {
        let version = self.console.version();
        let mut c = self.cached.lock_ok();
        if let Some((v, s)) = c.as_ref()
            && *v == version
        {
            return s.clone();
        }
        let s =
            Arc::new(serde_json::to_value(&*self.console.settings_said()).unwrap_or(Value::Null));
        *c = Some((version, s.clone()));
        s
    }

    /// [`Self::settings`] by address.
    fn flat(&self) -> Arc<FlatList> {
        let version = self.console.version();
        let mut c = self.flat.lock_ok();
        if let Some((v, f)) = c.as_ref()
            && *v == version
        {
            return f.clone();
        }
        let f = Arc::new(flatten(&self.settings()));
        *c = Some((version, f.clone()));
        f
    }

    /// Whether a query of `from`'s may be looked up now: [`QUERY_COST`] taken from its
    /// address's budget, before any work is done for it.
    pub(super) fn may_query(&self, from: SocketAddr) -> bool {
        self.answered
            .lock_ok()
            .take(from.ip(), QUERY_COST, Instant::now())
    }

    /// The X32 preamps' values under `addr` (§M.23.1; not in the settings).
    pub(super) fn preamps(&self, addr: &str) -> Vec<Message> {
        let addr = addr.trim_end_matches('/');
        self.console
            .preamp_osc()
            .into_iter()
            .filter(|(a, _)| a == addr || a.starts_with(&format!("{addr}/")))
            .filter_map(|(a, v)| Some(Message::new(a, vec![arg_of(&v)?])))
            .collect()
    }

    /// A packet of `from`'s: put with those that wait, its messages counted. (On the
    /// thread that reads the port: it does nothing that waits for the desk.)
    pub(super) fn arrived(&self, from: SocketAddr, msgs: Vec<Message>) {
        let now = Instant::now();
        for m in msgs.iter().take(MAX_MESSAGES) {
            self.heard(from, Some(m.addr.as_str()), now);
        }
        let sent = msgs.len();
        if sent > MAX_MESSAGES {
            let e = format!("one packet's messages: the first {MAX_MESSAGES} of {sent} done");
            self.answer(from, &[Message::new("/error", vec![Arg::Str(e)])]);
        }
        let left = self.waiting.put(from, msgs);
        if left > 0 {
            let e = format!("busy: too many messages wait: {left} of these {sent} not done");
            self.answer(from, &[Message::new("/error", vec![Arg::Str(e)])]);
        }
    }

    /// Does the messages of `packets`, one after another: the settings they change are in
    /// force together, from one sample, when this returns, and only then are they answered
    /// (what a query finds has every change before it).
    pub(super) fn packets(&self, packets: &[Packet]) {
        self.packets_after(packets, Duration::ZERO);
    }

    /// [`Self::packets`], `spent` of each one's [`PACKET_TIME`] gone already.
    pub(super) fn packets_after(&self, packets: &[Packet], spent: Duration) {
        let mut work = Work::default();
        let ((), failed) = self.console.together(|| {
            for p in packets {
                self.packet(p, spent, &mut work);
            }
        });
        let Work { mut answers, asked } = work;
        for (n, e) in failed {
            if let Some((from, addr)) = asked.get(n) {
                answers.extend(self.refused_answer(*from, addr, &e));
            }
        }
        for a in answers {
            self.say_answer(a);
        }
    }

    /// `a` sent, its values as they are now.
    fn say_answer(&self, a: Answer) {
        let mut msgs = Vec::new();
        if let Some(addr) = &a.values_of {
            msgs = query_flat(addr, &self.flat());
            if a.error.is_none() {
                msgs.extend(self.preamps(addr));
            }
        }
        msgs.extend((a.error).map(|e| Message::new("/error", vec![Arg::Str(e)])));
        self.answer(a.to, &msgs);
    }

    /// `cmd` of `from`'s message `addr`, done behind this thread; refused, `from` is told as
    /// of any other. `Err`: too many wait already.
    fn do_behind(
        &self,
        from: SocketAddr,
        addr: &str,
        cmd: String,
        body: Value,
    ) -> Result<(), Full> {
        // (It finds the changes before it in force.)
        self.console.settle();
        let (me, addr) = (self.me.clone(), addr.to_owned());
        self.behind.give(move || {
            let Some(sh) = me.upgrade() else { return };
            let who = idn_web::Who::osc(from.ip());
            if let Err(e) = sh.console.command_as(&who, &cmd, &body)
                && let Some(a) = sh.refused_answer(from, &addr, &e)
            {
                sh.say_answer(a);
            }
        })
    }

    /// One packet's messages. What only changes settings is always done, and what goes behind
    /// this thread; the other commands for [`PACKET_TIME`] together (`time` of it gone), and
    /// those left out are told.
    fn packet(&self, p: &Packet, mut time: Duration, work: &mut Work) {
        let mut left = 0;
        for m in p.msgs.iter().flatten() {
            if time >= PACKET_TIME && self.takes_time(m) {
                left += 1;
                continue;
            }
            time += self.message(m, p.from, work);
        }
        if left > 0 {
            let e = format!(
                "one packet's messages: {left} of {} not done, those before them took too long",
                p.sent
            );
            work.answers.push(Answer::error(p.from, e));
        }
    }

    /// Whether `msg` is a command that takes this thread's time: it does more than change
    /// settings, and is done here. (A recording's end was left out after a slow recall, and
    /// the recording went on.)
    fn takes_time(&self, msg: &Message) -> bool {
        matches!(command_for(msg, &self.settings()),
            Ok(Some((cmd, body))) if !self.console.joins(&cmd, &body) && !self.goes_behind(&cmd))
    }

    /// Whether `cmd` is done behind this thread now.
    fn goes_behind(&self, cmd: &str) -> bool {
        match turn_of(cmd) {
            Turn::Now => false,
            Turn::Behind => true,
            Turn::AfterThose => self.behind.busy(),
        }
    }

    /// One message from `from`; the time it took, when it is a command that does more than
    /// change settings.
    fn message(&self, msg: &Message, from: SocketAddr, work: &mut Work) -> Duration {
        match msg.addr.as_str() {
            "/subscribe" => {
                self.subscribe(msg, from);
                return Duration::ZERO;
            }
            "/unsubscribe" => {
                self.unsubscribe(from);
                return Duration::ZERO;
            }
            _ => {}
        }
        match command_for(msg, &self.settings()) {
            Ok(None) => {
                if self.may_query(from) {
                    work.answers.push(Answer {
                        to: from,
                        values_of: Some(msg.addr.clone()),
                        error: None,
                    });
                }
            }
            Ok(Some((cmd, _))) if cmd.is_empty() => {}
            Ok(Some((cmd, body))) => {
                if self.goes_behind(&cmd) {
                    if let Err(e) = self.do_behind(from, &msg.addr, cmd, body) {
                        let e = format!("{}: busy: {e}", msg.addr);
                        work.answers.push(Answer::error(from, e));
                    }
                    return Duration::ZERO;
                }
                let started = (!self.console.joins(&cmd, &body)).then(Instant::now);
                // Written in the audit as this sender's (§M.25).
                let who = idn_web::Who::osc(from.ip());
                self.console.counted();
                work.asked.push((from, msg.addr.clone()));
                if let Err(e) = self.console.command_as(&who, &cmd, &body) {
                    (work.answers).extend(self.refused_answer(from, &msg.addr, &e));
                }
                return started.map_or(Duration::ZERO, |t| t.elapsed());
            }
            Err(e) => work.answers.push(Answer::error(from, e)),
        }
        Duration::ZERO
    }

    /// What `from` is sent for its change of `addr` refused, `e` why: the control goes back to
    /// where the desk is. (`None`: its address's budget is spent.)
    fn refused_answer(&self, from: SocketAddr, addr: &str, e: &str) -> Option<Answer> {
        self.may_query(from).then(|| Answer {
            to: from,
            values_of: Some(addr.trim_end_matches("/travel").to_owned()),
            error: Some(format!("{addr}: {e}")),
        })
    }

    /// `/subscribe` from `from`, or its subscription renewed.
    fn subscribe(&self, msg: &Message, from: SocketAddr) {
        // Only from a sender listened to (as every message, checked where it is
        // received; again here, as subscribing makes the desk send to it unasked).
        if !listened_to(&self.allow, from.ip()) {
            return;
        }
        let meters = matches!(msg.args.first(), Some(Arg::Str(s)) if s == "meters");
        let mut subs = self.subscribers.lock_ok();
        let fresh = !subs.iter().any(|s| s.to == from);
        if fresh {
            let here = subs.iter().filter(|s| s.to.ip() == from.ip()).count();
            let full = if here >= MAX_SUBSCRIBERS_PER_ADDRESS {
                Some(format!("{here} from this address already"))
            } else {
                (subs.len() >= MAX_SUBSCRIBERS).then(|| format!("{} already", subs.len()))
            };
            if let Some(why) = full {
                drop(subs);
                let e = format!("/subscribe: too many subscribers: {why}");
                self.answer(from, &[Message::new("/error", vec![Arg::Str(e)])]);
                return;
            }
        }
        // A new subscriber gets everything, so it starts in step: the desk read
        // with the list held, and listed with it, so the out thread's first
        // changes for it count from what it was sent. A renewal
        // keeps one not taken yet.
        let welcome = if fresh {
            let pre: Flat = self.console.preamp_osc().into_iter().collect();
            Some((self.settings(), pre))
        } else {
            subs.iter_mut()
                .find(|s| s.to == from)
                .and_then(|s| s.welcome.take())
        };
        let all = welcome.as_ref().filter(|_| fresh).map(|(s, pre)| {
            let mut all = query("/", s);
            for (a, v) in pre {
                all.extend(arg_of(v).map(|x| Message::new(a.clone(), vec![x])));
            }
            all
        });
        subs.retain(|s| s.to != from);
        subs.push(Subscriber {
            to: from,
            until: Instant::now() + SUBSCRIPTION,
            meters,
            welcome,
        });
        drop(subs);
        if fresh {
            self.say_of("subscribed", from, Instant::now());
            self.console.touch();
        }
        if let Some(all) = all
            && !self.send(from, &all, Instant::now())
        {
            // Not sent (its address's budget spent): the out thread sends it all,
            // as changes from nothing, once the budget is back (
            // it was never sent, only later changes).
            if let Some(s) = self.subscribers.lock_ok().iter_mut().find(|s| s.to == from) {
                s.welcome = Some((Arc::new(Value::Null), Flat::new()));
            }
        }
    }

    /// `/unsubscribe` from `from`.
    fn unsubscribe(&self, from: SocketAddr) {
        let was = {
            let mut subs = self.subscribers.lock_ok();
            let n = subs.len();
            subs.retain(|s| s.to != from);
            subs.len() != n
        };
        if was {
            self.say_of("unsubscribed", from, Instant::now());
            self.console.touch();
        }
    }
}
