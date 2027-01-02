//! Routers: sources with no media of their own whose receivers follow the source they are
//! switched to (a routing source, §1.8).

use super::*;

impl Router {
    /// Starts the router `name` (`HOST (name)` on the network), routing nowhere yet.
    pub fn new(publisher: &Publisher, name: &str) -> io::Result<Router> {
        Self::on_port(publisher, name, 0)
    }

    /// [`Router::new`] on TCP port `port` (0: any free one), for a firewall's rule.
    pub fn on_port(publisher: &Publisher, name: &str, port: u16) -> io::Result<Router> {
        let route = Arc::new(crate::sender::Route::default());
        let output = Output::start(
            publisher,
            OutputConfig {
                port,
                ..OutputConfig::new(name)
            },
            Some(route.clone()),
        )?;
        let wanted: Arc<Mutex<Option<String>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let browser = crate::discovery::shared(crate::discovery::BrowserConfig {
            // The publisher's interface when one was given (its address then), else all.
            interface: (!publisher.0.host.all_interfaces).then_some(publisher.0.host.addr),
            // Its Discovery Server too: its own, or the IDN Node's, followed.
            discovery_server: match &publisher.0.server {
                ListServer::Fixed(a) => Some(a.to_string()),
                _ => None,
            },
            secure: match &publisher.0.server {
                ListServer::Node(_) => publisher.0.secure.clone(),
                _ => None,
            },
            mdns_fallback: None,
        })?;
        let me = output.name().to_owned();
        // The wanted source's address, looked up by name (again every half second: a
        // source that moves or comes back later is followed).
        let finder = {
            let (route, wanted, stop) = (route.clone(), wanted.clone(), stop.clone());
            std::thread::Builder::new()
                .name("idn-router".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let want = wanted.lock_ok().clone();
                        if let Some(w) = want.filter(|w| !w.eq_ignore_ascii_case(&me)) {
                            let found = match w.parse::<SocketAddr>() {
                                Ok(a) => Some((w.clone(), a)),
                                Err(_) => browser
                                    .sources()
                                    .into_iter()
                                    .find(|s| s.name.eq_ignore_ascii_case(&w))
                                    .and_then(|s| Some((s.name.clone(), s.socket_addr()?))),
                            };
                            // Not found (yet): receivers stay where they are.
                            if found.is_some() {
                                route.set(found);
                            }
                        }
                        // (Woken at once by `route`, and when the router is dropped.)
                        std::thread::park_timeout(std::time::Duration::from_millis(500));
                    }
                })?
        };
        Ok(Router {
            output,
            route,
            wanted,
            stop,
            finder: Some(finder),
        })
    }

    /// Switches the router to `source` (`HOST (name)`, or `address:port`): its receivers
    /// move there as soon as it is found on the network. `None` leaves them where they
    /// are.
    pub fn route(&self, source: Option<&str>) {
        *self.wanted.lock_ok() = source
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        // Looked for now. (It waited for the finder's next look, up to half a second.)
        if let Some(t) = &self.finder {
            t.thread().unpark();
        }
    }

    /// The source asked for with [`Router::route`].
    pub fn wanted(&self) -> Option<String> {
        self.wanted.lock_ok().clone()
    }

    /// The source receivers are being sent to, once found: its full name.
    pub fn target(&self) -> Option<String> {
        self.route.get().map(|(name, _)| name)
    }

    /// The router's full name on the network, `HOST (name)`.
    pub fn name(&self) -> &str {
        self.output.name()
    }

    /// Receivers connected to the router now.
    pub fn receivers(&self) -> usize {
        self.output.receivers()
    }

    /// The router's TCP port.
    pub fn port(&self) -> u16 {
        self.output.port()
    }
}

impl RouterSet {
    /// No routers yet; the ones [`apply`](Self::apply) starts are announced by
    /// `publisher` (a clone of it is kept).
    pub fn new(publisher: &Publisher) -> RouterSet {
        RouterSet {
            publisher: publisher.clone(),
            running: Default::default(),
            failed: Default::default(),
            say: Box::new(crate::log::log),
        }
    }

    /// Its messages (a router started, switched, ended, or couldn't start) to `say`
    /// instead of the library's log: the IDN Node's own log, under its title.
    pub fn log_to(mut self, say: impl Fn(&str) + Send + 'static) -> RouterSet {
        self.say = Box::new(say);
        self
    }

    /// Starts, switches and ends routers to match `want`: each router's name and the
    /// source it sends its receivers to (empty: nowhere yet), in order (the Node's
    /// `routers` setting, `idn_node_support::bridges::RoutersSetting::routers`). A router
    /// renamed in case only starts again: its network name is the old one until then.
    pub fn apply(&mut self, want: &[(String, String)]) {
        use idn_common::backoff::Backoff;
        let (say, publisher) = (&self.say, &self.publisher);
        let wanted = |k: &str| want.iter().find(|(n, _)| n.to_lowercase() == k);
        self.running.retain(|k, (r, _, _)| {
            let keep = wanted(k.as_str()).is_some_and(|(n, _)| r.name() == publisher.full_name(n));
            if !keep {
                say(&format!("router {} ended", r.name()));
            }
            keep
        });
        self.failed.retain(|k, _| wanted(k.as_str()).is_some());
        let mut seen = std::collections::BTreeSet::new();
        for (name, source) in want {
            let key = name.to_lowercase();
            // One router per name in any case, the first entry's (as `wanted` finds it): a
            // later one of the same name ("É" and "é") switched it back and forth at every
            // call.
            if !seen.insert(key.clone()) {
                continue;
            }
            if !self.running.contains_key(&key) {
                // One that couldn't start waits longer each time (tried at every call,
                // once a second, it filled the Node's log).
                if self
                    .failed
                    .get(&key)
                    .is_some_and(|f| Instant::now() < f.retry)
                {
                    continue;
                }
                match Router::new(&self.publisher, name) {
                    Ok(r) => {
                        say(&format!("router {} started", r.name()));
                        self.failed.remove(&key);
                        self.running
                            .insert(key.clone(), (r, String::new(), name.clone()));
                    }
                    Err(e) => {
                        let f = self.failed.entry(key).or_insert_with(|| RouterFailed {
                            retry: Instant::now(),
                            waits: Backoff::new(
                                std::time::Duration::from_secs(1),
                                std::time::Duration::from_secs(60),
                            ),
                            name: String::new(),
                            error: String::new(),
                        });
                        let wait = f.waits.next();
                        f.retry = Instant::now() + wait;
                        f.name.clone_from(name);
                        f.error = e.to_string();
                        say(&format!(
                            "router {name}: {e} (trying again in {} s)",
                            wait.as_secs()
                        ));
                        continue;
                    }
                }
            }
            let Some((r, last, _)) = self.running.get_mut(&key) else {
                continue;
            };
            if last != source {
                r.route(Some(source.as_str()).filter(|s| !s.is_empty()));
                match source.as_str() {
                    "" => say(&format!("router {}: nowhere (receivers stay)", r.name())),
                    s => say(&format!("router {} → {s}", r.name())),
                }
                last.clone_from(source);
            }
        }
    }

    /// The router named `name` (any case) while it runs.
    pub fn get(&self, name: &str) -> Option<&Router> {
        self.running.get(&name.to_lowercase()).map(|(r, _, _)| r)
    }

    /// The routers running now.
    pub fn routers(&self) -> impl Iterator<Item = &Router> {
        self.running.values().map(|(r, _, _)| r)
    }

    /// How each router of the last [`apply`](Self::apply) is doing, by its name as set
    /// (in name order): running, or failed to start with why and when it is tried again.
    pub fn states(&self) -> Vec<(String, RouterState)> {
        let mut all: Vec<(String, RouterState)> = self
            .running
            .values()
            .map(|(r, _, name)| {
                (
                    name.clone(),
                    RouterState::Running {
                        full_name: r.name().to_owned(),
                        port: r.port(),
                    },
                )
            })
            .chain(self.failed.values().map(|f| {
                (
                    f.name.clone(),
                    RouterState::Failed {
                        error: f.error.clone(),
                        retry: f.retry,
                    },
                )
            }))
            .collect();
        all.sort_by_key(|(n, _)| n.to_lowercase());
        all
    }

    /// How many routers run now.
    pub fn len(&self) -> usize {
        self.running.len()
    }

    /// Whether no router runs.
    pub fn is_empty(&self) -> bool {
        self.running.is_empty()
    }
}
