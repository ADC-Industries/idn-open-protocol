use super::*;

/// A way standing in for the LAN or the link: its machines, what it was sent.
pub(crate) struct FakeWay {
    pub(crate) name: &'static str,
    pub(crate) machines: Mutex<Vec<(String, UpdateFacts)>>,
    pub(crate) sent: Mutex<Vec<String>>,
    pub(crate) refuse: Option<String>,
    /// The machines whose held offer it was told to withdraw.
    pub(crate) withdrawn: Mutex<Vec<String>>,
    /// The machines it reaches now (`connected`).
    pub(crate) connected: Mutex<Vec<String>>,
    /// Gives no answer to a send (`Some(sent)`: whether it went out first).
    pub(crate) silent: Mutex<Option<bool>>,
}

impl UpdateWay for FakeWay {
    fn name(&self) -> &'static str {
        self.name
    }
    fn machines(&self) -> Vec<(String, UpdateFacts)> {
        self.machines.lock_ok().clone()
    }
    fn connected(&self, fp: &str) -> bool {
        self.connected.lock_ok().iter().any(|f| f == fp)
    }
    fn send(&self, fp: &str, _: &Release, _: &str, _: &str, _: bool, _: &str) -> Tried<()> {
        if let Some(why) = &self.refuse {
            return Tried::Refused(why.clone());
        }
        if let Some(sent) = *self.silent.lock_ok() {
            return Tried::NoAnswer {
                why: "the machine didn't answer".into(),
                sent,
            };
        }
        self.sent.lock_ok().push(fp.to_owned());
        Tried::Taken(())
    }
    fn rollback(&self, fp: &str, _: &str) -> io::Result<()> {
        self.sent.lock_ok().push(format!("rollback {fp}"));
        Ok(())
    }
    fn withdraw(&self, fp: &str, _: &str) {
        self.withdrawn.lock_ok().push(fp.to_owned());
    }
}

fn fake(name: &'static str, machines: &[(&str, &str, &str)]) -> Arc<FakeWay> {
    Arc::new(FakeWay {
        name,
        machines: Mutex::new(
            machines
                .iter()
                .map(|(fp, n, c)| {
                    (
                        fp.to_string(),
                        UpdateFacts {
                            name: n.to_string(),
                            carrier: c.to_string(),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
        ),
        sent: Mutex::default(),
        refuse: None,
        withdrawn: Mutex::default(),
        connected: Mutex::default(),
        silent: Mutex::default(),
    })
}

/// A signed release of `product` `version` kept in a manager's folder, its key trusted.
fn with_release(dir: &Path, product: &str, version: &str) -> Arc<Updates> {
    let key = dir.join("release.key");
    let public = release::keygen(&key, None).unwrap();
    let base = product.split('@').next().unwrap_or(product);
    release::write_carrier_keys(dir, &[(base.to_owned(), public)]).unwrap();
    let pkg = dir.join("pkg.bin");
    std::fs::write(&pkg, b"package").unwrap();
    let out = dir.join("r.idnrelease");
    release::make(
        &key,
        None,
        product,
        version,
        "a test",
        &[(release::platform(), pkg)],
        &out,
    )
    .unwrap();
    let a = Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: None,
    })
    .unwrap();
    let u = Updates::new(dir, a, test_store(dir), None);
    u.add_release(&out, "test").unwrap();
    u
}

impl Updates {
    /// `version` sent to the machines of `scope` at once.
    fn offer(
        &self,
        product: &str,
        version: &str,
        scope: &str,
        when: &str,
        by: &str,
    ) -> Result<Offered, SiteError> {
        let to = To::from_json(&json!(scope))?;
        self.send(product, version, &to, when, false, false, by)
            .map(|(o, _)| o)
    }

    /// A rollout to the machines `to`: its job.
    fn start(
        &self,
        product: &str,
        version: &str,
        to: Vec<String>,
        when: &str,
        staged: bool,
        by: &str,
    ) -> Result<Value, SiteError> {
        self.send(product, version, &To::These(to), when, staged, false, by)
            .map(|(_, job)| job)
    }
}

/// A store of its own for a test's manager, in its folder (not `site.redb`, which a
/// test may open beside it).
fn test_store(dir: &Path) -> idn_store::Store {
    idn_store::Store::open_redb(&dir.join("updates-test.redb")).unwrap()
}

/// One manager over both ways (E7): a machine on both is sent it on the LAN, one on
/// the link only there; another carrier's or a pinned one isn't; rollback goes the
/// way the machine is reached.
#[test]
fn one_manager_over_both_ways() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-ways");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake(
        "lan",
        &[
            ("aa", "Stage PC", "example-player"),
            ("bb", "Lobby", "other-app"),
        ],
    );
    let link = fake(
        "link",
        &[
            ("aa", "aa-link", "example-player"),
            ("cc", "Booth", "example-player"),
            ("dd", "Pinned", "example-player"),
        ],
    );
    u.set_lan(lan.clone());
    u.set_link(link.clone());
    u.set_pin("dd", true, "test").unwrap();
    let o = u
        .offer("example-player", "2.0.0", "all", "now", "test")
        .unwrap();
    assert_eq!(o.machines, ["Stage PC", "Booth"]);
    // (Booth: known to the link, not connected now. Held, and the answer says so.)
    assert_eq!(o.held, ["Booth"]);
    assert_eq!(
        o.refused,
        [(
            "Lobby".to_owned(),
            "carried by other-app, not example-player: its releases only".to_owned()
        )]
    );
    assert_eq!(*lan.sent.lock_ok(), ["aa"]);
    assert_eq!(*link.sent.lock_ok(), ["cc"]);
    // Named: another carrier's is an error with its name; a pinned one is sent it.
    let e = u
        .offer("example-player", "2.0.0", "machine:bb", "now", "test")
        .unwrap_err();
    assert!(
        e.to_string().starts_with("Lobby: carried by other-app"),
        "{e}"
    );
    let o = u
        .offer("example-player", "2.0.0", "machine:dd", "now", "test")
        .unwrap();
    assert_eq!(o.machines, ["Pinned"]);
    // Neither way: nothing.
    let o = u
        .offer("example-player", "2.0.0", "machine:ee", "now", "test")
        .unwrap();
    assert_eq!(o, Offered::default());
    u.rollback("cc", "test").unwrap();
    assert_eq!(link.sent.lock_ok().last().unwrap(), "rollback cc");
    assert_eq!(
        u.rollback("ee", "test").unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

/// A machine reached both ways is offered by its link record's tag (the LAN's facts
/// have none), and rolled back on the LAN with what the link
/// held for it withdrawn (2b-5).
#[test]
fn tags_and_rollback_across_the_ways() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-tags");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake("lan", &[("aa", "Stage PC", "example-player")]);
    let link = fake(
        "link",
        &[
            ("aa", "aa-link", "example-player"),
            ("cc", "Booth", "example-player"),
        ],
    );
    for (fp, f) in link.machines.lock_ok().iter_mut() {
        if fp == "aa" {
            f.tags.insert("plant".into(), "PD".into());
        }
    }
    u.set_lan(lan.clone());
    u.set_link(link.clone());
    let o = u
        .offer("example-player", "2.0.0", "tag:plant=PD", "now", "test")
        .unwrap();
    assert_eq!(o.machines, ["Stage PC"]);
    assert_eq!(*lan.sent.lock_ok(), ["aa"]);
    assert!(link.sent.lock_ok().is_empty());
    link.withdrawn.lock_ok().clear();
    u.rollback("aa", "test").unwrap();
    assert_eq!(lan.sent.lock_ok().last().unwrap(), "rollback aa");
    assert_eq!(*link.withdrawn.lock_ok(), ["aa"]);
}

/// A machine whose report gives only a default name (no name from the LAN way) goes by its
/// link record's name, else by its fingerprint where the site knows none.
#[test]
fn a_machine_with_a_default_name_goes_by_its_name_in_the_site() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-named");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake(
        "lan",
        &[("aa", "", "example-player"), ("bb", "", "example-player")],
    );
    u.set_lan(lan);
    u.set_link(fake("link", &[("aa", "Stage", "example-player")]));
    let names: BTreeMap<String, String> = u
        .census()
        .into_iter()
        .map(|(fp, _, f)| (fp, f.name))
        .collect();
    assert_eq!(
        (names["aa"].as_str(), names["bb"].as_str()),
        ("Stage", "bb")
    );
}

/// The staged rollout through the same ways: the first machine, then the rest once
/// its way says it is done; refusals said in the job.
#[test]
fn a_staged_rollout_over_both_ways() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-staged");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake("lan", &[("aa", "Stage PC", "example-player")]);
    let link = fake(
        "link",
        &[
            ("cc", "Booth", "example-player"),
            ("bb", "Lobby", "other-app"),
        ],
    );
    u.set_lan(lan.clone());
    u.set_link(link.clone());
    let to = ["aa", "bb", "cc"].map(String::from).to_vec();
    let j = u
        .start("example-player", "2.0.0", to, "now", true, "test")
        .unwrap();
    assert_eq!(j["state"], "first");
    assert_eq!(j["first"], "aa");
    assert_eq!(j["waiting"], json!(["cc"]));
    let states: Vec<&str> = j["sent"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["refused", "sent"]);
    // Not done yet: waits.
    u.tick();
    assert!(link.sent.lock_ok().is_empty());
    lan.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
    u.tick();
    assert_eq!(*link.sent.lock_ok(), ["cc"]);
    let s = u.state();
    assert_eq!(s["job"]["state"], "sent");
    assert_eq!(s["job"]["sent"][2]["state"], "held for the link");
    // Every machine refused: the reasons, each once.
    let e = u
        .start(
            "example-player",
            "2.0.0",
            vec!["bb".into()],
            "now",
            true,
            "test",
        )
        .unwrap_err();
    assert_eq!(e.code, Code::Conflict);
    assert_eq!(
        e.text,
        "carried by other-app, not example-player: its releases only"
    );
    assert_eq!(all_refused(&[]), "choose the machines");
}

/// The LAN gives no answer (a lab check): a machine whose link is connected is offered
/// it there, and the answer says which way; one with no link is "unanswered", not
/// refused, until what it reports settles it. The offer's audit entry comes first,
/// then one a machine with its way.
#[test]
fn no_answer_on_the_lan_goes_by_the_link() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-fallback");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake(
        "lan",
        &[
            ("aa", "Stage PC", "example-player"),
            ("bb", "Lobby", "example-player"),
        ],
    );
    let link = fake("link", &[("aa", "aa-link", "example-player")]);
    link.connected.lock_ok().push("aa".into());
    *lan.silent.lock_ok() = Some(true);
    u.set_lan(lan.clone());
    u.set_link(link.clone());
    let audit: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::default();
    let a = audit.clone();
    u.set_audit(Arc::new(
        move |_: &str, fp: &str, action: &str, d: Value| {
            a.lock_ok().push((fp.to_owned(), action.to_owned(), d));
        },
    ));
    let o = u
        .offer("example-player", "2.0.0", "all", "now", "test")
        .unwrap();
    assert_eq!(o.machines, ["Stage PC"]);
    assert_eq!(o.via["Stage PC"], "link");
    assert!(o.held.is_empty(), "its link is connected: {:?}", o.held);
    assert_eq!(o.unanswered, ["Lobby"]);
    assert!(o.refused.is_empty(), "{:?}", o.refused);
    assert!(lan.sent.lock_ok().is_empty());
    assert_eq!(*link.sent.lock_ok(), ["aa"]);
    let entries = audit.lock_ok().clone();
    let actions: Vec<&str> = entries.iter().map(|(_, a, _)| a.as_str()).collect();
    assert_eq!(
        actions,
        ["update.offer", "update.delivery", "update.delivery"]
    );
    let of = |fp: &str| {
        entries
            .iter()
            .find(|(f, a, _)| f == fp && a == "update.delivery")
            .map(|(_, _, d)| d.clone())
            .unwrap()
    };
    assert_eq!(of("aa")["via"], "link");
    assert_eq!(of("aa")["result"], "held for the link");
    assert_eq!(of("bb")["via"], "lan");
    assert_eq!(of("bb")["result"], "unanswered");
    // Nothing reported yet: still waited for.
    u.tick();
    assert_eq!(audit.lock_ok().len(), 3);
    // Its report of the version offered settles it, once.
    lan.machines.lock_ok()[1].1.update = Some(("installing".into(), "2.0.0".into()));
    u.tick();
    let last = audit.lock_ok().last().unwrap().clone();
    assert_eq!(
        (last.0.as_str(), last.1.as_str()),
        ("bb", "update.delivery")
    );
    assert_eq!(last.2["result"], "sent");
    assert_eq!(last.2["settled"], true);
    u.tick();
    assert_eq!(audit.lock_ok().len(), 4, "settled once");
}

/// A machine whose carrier is installing one, or on the stable track for a beta
/// release, is refused alike whichever way reaches it.
#[test]
fn refusals_are_one_rule() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-rule");
    let u = with_release(&dir, "example-player@beta", "2.1.0-Beta1");
    let r = u.open("example-player", "2.1.0-Beta1").unwrap();
    let facts = |update: Option<(&str, &str)>| UpdateFacts {
        name: "PC".into(),
        carrier: "example-player".into(),
        update: update.map(|(s, v)| (s.to_owned(), v.to_owned())),
        ..Default::default()
    };
    let why = u.refusal("aa", &facts(None), &r).unwrap();
    assert_eq!(
        why,
        format!(
            "a {} release, and the machine is on the {} track",
            release::BETA,
            release::STABLE
        )
    );
    let none = UpdateFacts::default();
    assert!(
        u.refusal("aa", &none, &r)
            .unwrap()
            .starts_with("no carrier registered")
    );
    let report = Element::new("idn_node_report")
        .with_attr("name", "PC")
        .with_child(
            Element::new("update")
                .with_attr("managed_by", "example-player")
                .with_attr("state", "installing")
                .with_attr("version", "2.0.0"),
        );
    let f = facts_of_report(&report);
    assert_eq!(f.name, "PC");
    // A default name isn't the machine's: the census names it.
    let default = report.clone().with_attr("name_default", "true");
    assert_eq!(facts_of_report(&default).name, "");
    assert_eq!(f.update, Some(("installing".into(), "2.0.0".into())));
    assert_eq!(managed_by_of(&report).as_deref(), Some("example-player"));
}

#[test]
fn versions_as_names_and_pieces_by_token() {
    for v in ["0.3.0", "0.3.0-rv9", "1.0.0+build.5", "v2_beta"] {
        assert!(release::safe_version(v), "{v}");
    }
    for v in ["", "../x", "a/b", ".hidden", "a b", "x\\y"] {
        assert!(!release::safe_version(v), "{v}");
    }
    let dir = idn_common::testing::TempDir::new("idn-site-updates");
    let a = Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: None,
    })
    .unwrap();
    let u = Updates::new(&dir, a, test_store(&dir), None);
    // Uploads in order only.
    u.upload_piece(0, b"abc").unwrap();
    assert!(u.upload_piece(10, b"x").is_err());
    u.upload_piece(3, b"def").unwrap();
    assert_eq!(
        std::fs::read(dir.join("releases").join("upload.part")).unwrap(),
        b"abcdef"
    );
    // Not a release: refused, and gone.
    assert!(u.upload_done("test").is_err());
    assert!(!dir.join("releases").join("upload.part").exists());
    let later = Instant::now() + Duration::from_secs(60);
    const P: &str = "example-player";
    u.tokens
        .lock_ok()
        .insert("t1".into(), (P.into(), "0.3.0".into(), later));
    u.tokens.lock_ok().insert(
        "t0".into(),
        (
            P.into(),
            "0.3.0".into(),
            Instant::now() - Duration::from_millis(1),
        ),
    );
    // No token, a wrong one, another version's, another product's, an expired one.
    for (p, v, t) in [
        (P, "0.3.0", ""),
        (P, "0.3.0", "t2"),
        (P, "0.2.0", "t1"),
        ("other-app", "0.3.0", "t1"),
        (P, "0.3.0", "t0"),
    ] {
        assert_eq!(
            u.piece(p, v, "linux-x86_64", 0, 10, t),
            Err("403 Forbidden"),
            "{p} {v} {t}"
        );
    }
    // The right token: then whether the release is here.
    assert_eq!(
        u.piece(P, "0.3.0", "linux-x86_64", 0, 10, "t1"),
        Err("404 Not Found")
    );
    // A new token drops the expired ones, the others kept.
    let t = u.new_token(P, "0.3.0");
    let tokens = u.tokens.lock_ok();
    assert!(tokens.contains_key(&t) && tokens.contains_key("t1"));
    assert!(!tokens.contains_key("t0"));
}

/// A staged rollout's release can't be removed while the rest wait; one gone all the
/// same (its files taken away) stops the rollout with the rest said, where it said
/// "sent" with them never sent.
#[test]
fn a_rollout_whose_release_goes() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-gone");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake(
        "lan",
        &[
            ("aa", "Stage PC", "example-player"),
            ("cc", "Booth", "example-player"),
        ],
    );
    u.set_lan(lan.clone());
    let to = vec!["aa".to_owned(), "cc".to_owned()];
    let j = u
        .start("example-player", "2.0.0", to, "now", true, "test")
        .unwrap();
    assert_eq!(j["state"], "first");
    let e = u
        .remove_release("example-player", "2.0.0", "test")
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    std::fs::remove_dir_all(dir.join("releases")).unwrap();
    lan.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
    u.tick();
    let job = u.job();
    assert_eq!(job["state"], "stopped: the release is gone", "{job}");
    assert_eq!(job["sent"][1]["fingerprint"], "cc", "{job}");
    assert_eq!(job["sent"][1]["ok"], false, "{job}");
    assert_eq!(*lan.sent.lock_ok(), ["aa"]);
}

/// The rollout under way is kept in the store: a manager made again (a restart) goes
/// on with it, the rest sent once the first is done (it was in memory only).
#[test]
fn a_rollout_goes_on_after_a_restart() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-kept");
    let made = with_release(&dir, "example-player", "2.0.0");
    let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    let lan = fake(
        "lan",
        &[
            ("aa", "Stage PC", "example-player"),
            ("cc", "Booth", "example-player"),
        ],
    );
    let u = Updates::new(&dir, made.authority.clone(), store.clone(), None);
    u.set_lan(lan.clone());
    let to = vec!["aa".to_owned(), "cc".to_owned()];
    u.start("example-player", "2.0.0", to, "now", true, "test")
        .unwrap();
    drop(u);
    let again = Updates::new(&dir, made.authority.clone(), store, None);
    again.set_lan(lan.clone());
    assert_eq!(again.job()["state"], "first");
    assert_eq!(again.job()["waiting"], json!(["cc"]));
    lan.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
    again.tick();
    assert_eq!(*lan.sent.lock_ok(), ["aa", "cc"]);
    assert_eq!(again.job()["state"], "sent");
}

/// A rollout taken up again after a restart keeps only the life its pieces' token had
/// left, not a fresh day each start.
#[test]
fn a_rollouts_token_keeps_only_the_life_it_had_left() {
    let start = 1_765_000_000_000;
    let day = TOKEN_FOR.as_millis() as i64;
    assert_eq!(
        token_left(start, start + 3_600_000),
        Some(TOKEN_FOR - Duration::from_secs(3600))
    );
    assert_eq!(token_left(start, start + day), None);
    assert_eq!(token_left(start, start + 30 * day), None, "a month on");
    assert_eq!(
        token_left(start, start - day),
        Some(TOKEN_FOR),
        "a clock set back"
    );
}

/// A machine pinned while a staged rollout waits on its first machine isn't sent the
/// release once the first is done.
#[test]
fn a_machine_pinned_during_a_staged_rollout_is_held_back() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-pin-staged");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake(
        "lan",
        &[
            ("aa", "Stage PC", "example-player"),
            ("cc", "Booth", "example-player"),
        ],
    );
    u.set_lan(lan.clone());
    let to = vec!["aa".to_owned(), "cc".to_owned()];
    u.start("example-player", "2.0.0", to, "now", true, "test")
        .unwrap();
    u.set_pin("cc", true, "test").unwrap();
    lan.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
    u.tick();
    assert_eq!(*lan.sent.lock_ok(), ["aa"]);
    assert!(u.job().to_string().contains("pinned"), "{}", u.job());
}

/// While the rest are sent, the kept rollout still lists each not yet sent: a stop then
/// (the kept job as it was) goes on at the next start and sends them (
/// it was kept "sent" with none waiting before any was sent).
#[test]
fn a_stop_while_the_rest_are_sent_goes_on_after_a_restart() {
    /// A LAN way that notes the kept rollout as the rest's first send starts.
    struct Peek {
        way: Arc<FakeWay>,
        store: idn_store::Store,
        kept: Mutex<Option<Vec<u8>>>,
    }
    impl UpdateWay for Peek {
        fn name(&self) -> &'static str {
            self.way.name()
        }
        fn machines(&self) -> Vec<(String, UpdateFacts)> {
            self.way.machines()
        }
        fn connected(&self, fp: &str) -> bool {
            self.way.connected(fp)
        }
        fn send(&self, fp: &str, r: &Release, t: &str, w: &str, d: bool, b: &str) -> Tried<()> {
            if fp != "aa" {
                let job = self.store.read(|x| x.get(JOB, "job")).unwrap();
                let mut kept = self.kept.lock_ok();
                if kept.is_none() {
                    *kept = job;
                }
            }
            self.way.send(fp, r, t, w, d, b)
        }
        fn rollback(&self, fp: &str, by: &str) -> io::Result<()> {
            self.way.rollback(fp, by)
        }
    }
    let dir = idn_common::testing::TempDir::new("idn-site-updates-cut-short");
    let u = with_release(&dir, "example-player", "2.0.0");
    let machines = [
        ("aa", "Stage PC", "example-player"),
        ("cc", "Booth", "example-player"),
    ];
    let lan = Arc::new(Peek {
        way: fake("lan", &machines),
        store: u.store.clone(),
        kept: Mutex::default(),
    });
    u.set_lan(lan.clone());
    let to = vec!["aa".to_owned(), "cc".to_owned()];
    u.start("example-player", "2.0.0", to, "now", true, "test")
        .unwrap();
    lan.way.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
    u.tick();
    assert_eq!(u.job()["state"], "sent");
    // What a stop in the middle of the send would have left kept.
    let kept = lan
        .kept
        .lock_ok()
        .take()
        .expect("the store read as cc was sent");
    let job: Job = serde_json::from_slice(&kept).unwrap();
    assert_eq!(job.rest, ["cc"], "cc still waiting while it is sent");
    assert_eq!(job.state, SENDING);
    u.store
        .write(|w| w.insert(JOB, "job", kept.as_slice()))
        .unwrap();
    let again = Updates::new(&dir, u.authority.clone(), u.store.clone(), None);
    let lan = fake("lan", &machines);
    again.set_lan(lan.clone());
    assert_eq!(again.job()["waiting"], json!(["cc"]));
    again.tick();
    assert_eq!(
        *lan.sent.lock_ok(),
        ["cc"],
        "the rest sent after the restart"
    );
    assert_eq!(again.job()["state"], "sent");
    assert_eq!(again.job()["waiting"], json!([]));
}

/// An offer is in the store before its first machine is sent it: the program ending in the
/// middle, the next start sends it on. One refused by the machine it was for leaves none.
#[test]
fn an_offer_cut_short_goes_on_at_the_next_start() {
    /// A LAN way that notes the job in the store as a machine is sent a release.
    struct Notes {
        way: Arc<FakeWay>,
        store: idn_store::Store,
        kept: Mutex<Option<Vec<u8>>>,
    }
    impl UpdateWay for Notes {
        fn name(&self) -> &'static str {
            self.way.name()
        }
        fn machines(&self) -> Vec<(String, UpdateFacts)> {
            self.way.machines()
        }
        fn connected(&self, fp: &str) -> bool {
            self.way.connected(fp)
        }
        fn send(&self, fp: &str, r: &Release, t: &str, w: &str, d: bool, b: &str) -> Tried<()> {
            *self.kept.lock_ok() = self.store.read(|x| x.get(JOB, "job")).unwrap();
            self.way.send(fp, r, t, w, d, b)
        }
        fn rollback(&self, fp: &str, by: &str) -> io::Result<()> {
            self.way.rollback(fp, by)
        }
    }
    let dir = idn_common::testing::TempDir::new("idn-site-updates-offer-cut");
    let u = with_release(&dir, "example-player", "2.0.0");
    let machines = [("aa", "Stage PC", "example-player")];
    let lan = Arc::new(Notes {
        way: fake("lan", &machines),
        store: u.store.clone(),
        kept: Mutex::default(),
    });
    u.set_lan(lan.clone());
    u.start(
        "example-player",
        "2.0.0",
        vec!["aa".to_owned()],
        "now",
        false,
        "test",
    )
    .unwrap();
    assert_eq!(u.job()["state"], "sent");
    assert_eq!(u.job()["waiting"], json!([]));
    let kept = lan.kept.lock_ok().take().expect("kept before it is sent");
    let job: Job = serde_json::from_slice(&kept).unwrap();
    assert_eq!(
        (job.state.as_str(), job.rest.as_slice()),
        (SENDING, &["aa".to_owned()][..])
    );
    u.store
        .write(|w| w.insert(JOB, "job", kept.as_slice()))
        .unwrap();
    let again = Updates::new(&dir, u.authority.clone(), u.store.clone(), None);
    let lan = fake("lan", &machines);
    again.set_lan(lan.clone());
    again.tick();
    assert_eq!(*lan.sent.lock_ok(), ["aa"]);
    assert_eq!(again.job()["state"], "sent");
}

/// A rollout stopped while its rest are sent: those whose turn hasn't come aren't sent it,
/// it stays "stopped" and is not taken up again; meanwhile no other starts and its release
/// can't be removed. With nothing under way there is nothing to stop.
#[test]
fn a_rollout_is_stopped_while_the_rest_are_sent() {
    /// A LAN way that stops the rollout as the rest's first send starts.
    struct Stops {
        way: Arc<FakeWay>,
        updates: Mutex<Option<Arc<Updates>>>,
    }
    impl UpdateWay for Stops {
        fn name(&self) -> &'static str {
            self.way.name()
        }
        fn machines(&self) -> Vec<(String, UpdateFacts)> {
            self.way.machines()
        }
        fn connected(&self, fp: &str) -> bool {
            self.way.connected(fp)
        }
        fn send(&self, fp: &str, r: &Release, t: &str, w: &str, d: bool, b: &str) -> Tried<()> {
            let mut updates = self.updates.lock_ok();
            if fp != "first"
                && let Some(u) = updates.take()
            {
                let e = u
                    .start("example-player", "2.0.0", vec![fp.into()], "now", true, "t")
                    .unwrap_err();
                assert!(e.text.contains("being sent"), "{e}");
                assert!(u.remove_release("example-player", "2.0.0", "t").is_err());
                assert!(u.stop());
                assert!(!u.stop(), "stopped already");
            }
            drop(updates);
            self.way.send(fp, r, t, w, d, b)
        }
        fn rollback(&self, fp: &str, by: &str) -> io::Result<()> {
            self.way.rollback(fp, by)
        }
    }
    let dir = idn_common::testing::TempDir::new("idn-site-updates-stopped");
    let u = with_release(&dir, "example-player", "2.0.0");
    assert!(!u.stop(), "nothing under way");
    // One group more than are sent at once.
    let group = sends_at_once();
    let names: Vec<String> = (0..group + 1).map(|n| format!("m{n:03}")).collect();
    let mut machines = vec![("first", "Stage PC", "example-player")];
    machines.extend(names.iter().map(|n| (n.as_str(), "Box", "example-player")));
    let lan = Arc::new(Stops {
        way: fake("lan", &machines),
        updates: Mutex::new(Some(u.clone())),
    });
    u.set_lan(lan.clone());
    let to = machines.iter().map(|m| m.0.to_owned()).collect();
    u.start("example-player", "2.0.0", to, "now", true, "test")
        .unwrap();
    lan.way.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
    u.tick();
    assert_eq!(u.job()["state"], "stopped");
    assert_eq!(u.job()["waiting"], json!([names[group]]));
    u.tick();
    assert_eq!(lan.way.sent.lock_ok().len(), 1 + group);
    assert!(u.remove_release("example-player", "2.0.0", "test").unwrap());
}

/// A rollout taken up after a restart waits for a machine of its rest that hasn't
/// reported yet (the LAN lists one once it reports) and sends it then: it was said "no
/// longer reachable" at the first tick.
#[test]
fn a_rollout_after_a_restart_waits_for_machines_not_listed_yet() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-not-listed");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake(
        "lan",
        &[
            ("aa", "Stage PC", "example-player"),
            ("cc", "Booth", "example-player"),
        ],
    );
    u.set_lan(lan);
    let to = vec!["aa".to_owned(), "cc".to_owned()];
    u.start("example-player", "2.0.0", to, "now", true, "test")
        .unwrap();
    // What a stop while the rest were sent leaves kept: cc still waiting.
    {
        let mut g = u.job.lock_ok();
        let j = g.as_mut().unwrap();
        j.first = None;
        j.state = SENDING.into();
        u.keep_job(Some(&*j));
    }
    let again = Updates::new(&dir, u.authority.clone(), u.store.clone(), None);
    // Only aa has reported since the restart.
    let lan = fake("lan", &[("aa", "Stage PC", "example-player")]);
    again.set_lan(lan.clone());
    again.tick();
    assert!(lan.sent.lock_ok().is_empty());
    assert_eq!(again.job()["state"], SENDING);
    assert_eq!(again.job()["waiting"], json!(["cc"]));
    lan.machines.lock_ok().push((
        "cc".to_owned(),
        UpdateFacts {
            name: "Booth".into(),
            carrier: "example-player".into(),
            ..Default::default()
        },
    ));
    again.tick();
    assert_eq!(*lan.sent.lock_ok(), ["cc"]);
    assert_eq!(again.job()["state"], "sent");
    assert_eq!(again.job()["waiting"], json!([]));
}

/// The pins live in the site's store: the file a Site Manager
/// from before kept is moved in once and removed, a pin lands in the store, a restart
/// reads it back; a file that can't be read stays an error, left in place.
#[test]
fn the_pins_move_into_the_store() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-pins");
    let a = Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: None,
    })
    .unwrap();
    std::fs::write(dir.join(PINS), br#"{"pinned": ["dd"]}"#).unwrap();
    let open = || idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    {
        let u = Updates::new(&dir, a.clone(), open(), None);
        assert!(!dir.join(PINS).exists(), "moved, the file gone");
        assert_eq!(u.pins().unwrap(), ["dd"]);
        u.set_link(fake("link", &[("ee", "Booth", "example-player")]));
        u.set_pin("ee", true, "test").unwrap();
        u.set_pin("dd", false, "test").unwrap();
        assert!(!dir.join(PINS).exists(), "never a file again");
    }
    let u = Updates::new(&dir, a.clone(), open(), None);
    assert_eq!(u.pins().unwrap(), ["ee"], "read back after a restart");
    drop(u);
    // A damaged file where the store has none: an error, left in place.
    let other = idn_common::testing::TempDir::new("idn-site-updates-pins-bad");
    std::fs::write(other.join(PINS), b"{not json").unwrap();
    let u = Updates::new(&other, a, test_store(&other), None);
    let e = u.pins().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
    assert!(other.join(PINS).exists());
    // Mended, it moves in at the next look.
    std::fs::write(other.join(PINS), br#"{"pinned": ["ff"]}"#).unwrap();
    assert_eq!(u.pins().unwrap(), ["ff"]);
    assert!(!other.join(PINS).exists());
}

/// A rollout under way as it lies in the store is read whole at the next start, by the names
/// its fields have there: an updated Site Manager goes on with the one it was in.
#[test]
fn a_rollout_kept_in_the_store_is_read_by_its_fields_names() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-kept-job");
    let u = with_release(&dir, "example-player", "2.0.0");
    // (No `downgrade`: not there in every one.)
    let kept = json!({
        "product": "example-player", "version": "2.0.0", "when": "now", "token": "t",
        "by": "sam", "first": null, "rest": ["cc", "dd"], "started_ms": now_ms(),
        "state": "sending",
        "sent": [["aa", {"Ok": "Lan"}], ["bb", {"Err": "disk full"}], ["ee", {"Ok": "Link"}],
            ["ff", {"Ok": "Unanswered"}]],
    })
    .to_string();
    u.store
        .write(|w| w.insert(JOB, "job", kept.as_bytes()))
        .unwrap();
    let again = Updates::new(&dir, u.authority.clone(), u.store.clone(), None);
    let job = again.job();
    assert_eq!(job["product"], "example-player");
    assert_eq!(job["version"], "2.0.0");
    assert_eq!(job["state"], "sending");
    assert_eq!(job["waiting"], json!(["cc", "dd"]));
    let sent = job["sent"].as_array().unwrap();
    let went = |i: usize| {
        let s = &sent[i];
        (s["fingerprint"].clone(), s["ok"].clone(), s["held"].clone())
    };
    assert_eq!(sent.len(), 4, "{job}");
    assert_eq!(went(0), (json!("aa"), json!(true), json!(false)));
    assert_eq!(went(1), (json!("bb"), json!(false), json!(false)));
    assert_eq!(sent[1]["error"], "disk full");
    assert_eq!(went(2), (json!("ee"), json!(true), json!(true)));
    assert_eq!(went(3), (json!("ff"), json!(false), json!(false)));
}

/// What `way` says of its machine number `i`'s update from now.
fn says(way: &FakeWay, i: usize, state: &str, version: &str) {
    way.machines.lock_ok()[i].1.update = Some((state.into(), version.into()));
}

/// The whole site sent a version again: the machines that have it are left out with that
/// reason and never the first, whether they report it or only answer so; with none that needs
/// it there is nothing to do.
#[test]
fn a_machine_that_has_the_version_is_left_out() {
    /// A LAN way whose machine `has` answers that it has the version.
    struct Has {
        way: Arc<FakeWay>,
        has: &'static str,
    }
    impl UpdateWay for Has {
        fn name(&self) -> &'static str {
            self.way.name()
        }
        fn machines(&self) -> Vec<(String, UpdateFacts)> {
            self.way.machines()
        }
        fn connected(&self, fp: &str) -> bool {
            self.way.connected(fp)
        }
        fn send(&self, fp: &str, r: &Release, t: &str, w: &str, d: bool, b: &str) -> Tried<()> {
            if fp == self.has {
                return Tried::Refused(
                    "example-player 2.0.0 is the version installed here already".into(),
                );
            }
            self.way.send(fp, r, t, w, d, b)
        }
        fn rollback(&self, fp: &str, by: &str) -> io::Result<()> {
            self.way.rollback(fp, by)
        }
    }
    let dir = idn_common::testing::TempDir::new("idn-site-updates-has-it");
    let u = with_release(&dir, "example-player", "2.0.0");
    let names = ["aa", "bb", "cc", "dd"];
    let machines = names.map(|fp| (fp, "PC", "example-player"));
    let lan = fake("lan", &machines);
    lan.connected.lock_ok().extend(names.map(String::from));
    says(&lan, 0, "done", "2.0.0");
    u.set_lan(Arc::new(Has {
        way: lan.clone(),
        has: "bb",
    }));
    let send = || {
        u.send("example-player", "2.0.0", &To::All, "now", true, false, "t")
            .unwrap()
            .1
    };
    let j = send();
    assert_eq!((&j["state"], &j["first"]), (&json!("first"), &json!("cc")));
    assert_eq!(j["waiting"], json!(["dd"]));
    for (i, fp) in ["aa", "bb"].into_iter().enumerate() {
        let s = &j["sent"][i];
        assert_eq!((&s["fingerprint"], &s["ok"]), (&json!(fp), &json!(false)));
        let why = s["error"].as_str().unwrap();
        assert!(why.contains("installed here already"), "{why}");
    }
    assert_eq!(*lan.sent.lock_ok(), ["cc"]);
    says(&lan, 2, "done", "2.0.0");
    u.tick();
    assert_eq!(*lan.sent.lock_ok(), ["cc", "dd"]);
    assert_eq!(u.job()["state"], "sent");
    // One left without it: sent it at once.
    for i in [1, 2] {
        says(&lan, i, "done", "2.0.0");
    }
    assert_eq!(send()["state"], "sent");
    assert_eq!(lan.sent.lock_ok().last().unwrap(), "dd");
    // None left.
    says(&lan, 3, "done", "2.0.0");
    let j = send();
    assert_eq!(j["state"], NOTHING_TO_DO);
    assert_eq!(j["sent"].as_array().unwrap().len(), 4);
    assert_eq!(lan.sent.lock_ok().len(), 3);
    assert!(!u.stop(), "nothing under way");
}

/// A version tried again after it failed: the failure the first machine reported before the
/// offer doesn't stop it, over a restart too; one that comes after does, also when it reads
/// the same.
#[test]
fn an_old_failure_does_not_stop_the_next_try() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-old-failure");
    let u = with_release(&dir, "example-player", "2.0.0");
    let machines = [
        ("aa", "Stage PC", "example-player"),
        ("cc", "Booth", "example-player"),
    ];
    let start = |u: &Updates| {
        let to = vec!["aa".to_owned(), "cc".to_owned()];
        let j = u.start("example-player", "2.0.0", to, "now", true, "test");
        assert_eq!(j.unwrap()["state"], "first");
    };
    const FAILED: &str = "stopped: the first machine failed";
    // Held for the link: the value kept there is the old one until the machine says another.
    let link = fake("link", &machines);
    says(&link, 0, "failed", "2.0.0");
    u.set_link(link.clone());
    start(&u);
    u.tick();
    assert_eq!(u.job()["state"], "first");
    says(&link, 0, "downloading", "2.0.0");
    u.tick();
    says(&link, 0, "failed", "2.0.0");
    let again = Updates::new(&dir, u.authority.clone(), u.store.clone(), None);
    again.set_link(link.clone());
    for u in [&u, &again] {
        u.tick();
        assert_eq!(u.job()["state"], FAILED);
    }
    assert_eq!(*link.sent.lock_ok(), ["aa"]);
    // On the LAN: the same report again, with nothing else heard between, is a new failure
    // once it came well after the offer.
    let lan = fake("lan", &machines);
    says(&lan, 0, "failed", "2.0.0");
    let heard = |ms: i64| lan.machines.lock_ok()[0].1.heard_ms = Some(ms);
    heard(now_ms());
    u.set_lan(lan.clone());
    start(&u);
    u.tick();
    assert_eq!(u.job()["state"], "first");
    heard(now_ms() + 10_000);
    u.tick();
    assert_eq!(u.job()["state"], FAILED);
    assert_eq!(*lan.sent.lock_ok(), ["aa"]);
}

/// An offer with no answer isn't settled by what the machine reported before it.
#[test]
fn an_unanswered_offer_is_settled_by_a_later_report() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-unanswered-old");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake("lan", &[("aa", "Stage PC", "example-player")]);
    says(&lan, 0, "failed", "2.0.0");
    *lan.silent.lock_ok() = Some(true);
    u.set_lan(lan.clone());
    u.offer("example-player", "2.0.0", "all", "now", "test")
        .unwrap();
    u.tick();
    assert_eq!(u.job()["sent"][0]["state"], "unanswered");
    says(&lan, 0, "installing", "2.0.0");
    u.tick();
    assert_eq!(u.job()["sent"][0]["state"], "sent");
}

/// A machine away when it was offered the release starts up and reports its last failure on
/// the LAN, which wasn't known of then: that one counts for nothing, over a restart too; the
/// next one there does. So for an offer that got no answer.
#[test]
fn an_old_failure_on_another_way_does_not_count() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-other-way");
    let u = with_release(&dir, "example-player", "2.0.0");
    let machines = [
        ("aa", "Stage PC", "example-player"),
        ("cc", "Booth", "example-player"),
    ];
    let link = fake("link", &machines);
    u.set_link(link.clone());
    let to = vec!["aa".to_owned(), "cc".to_owned()];
    u.start("example-player", "2.0.0", to, "now", true, "test")
        .unwrap();
    let lan = fake("lan", &machines[..1]);
    says(&lan, 0, "failed", "2.0.0");
    u.set_lan(lan.clone());
    u.tick();
    assert_eq!(u.job()["state"], "first");
    let again = Updates::new(&dir, u.authority.clone(), u.store.clone(), None);
    again.set_link(link);
    again.set_lan(lan.clone());
    again.tick();
    assert_eq!(again.job()["state"], "first");
    for state in ["downloading", "failed"] {
        says(&lan, 0, state, "2.0.0");
        again.tick();
    }
    assert_eq!(again.job()["state"], "stopped: the first machine failed");

    // No answer on the LAN, and then the link's kept value is all there is.
    let dir = idn_common::testing::TempDir::new("idn-site-updates-other-way-silent");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake("lan", &machines[..1]);
    *lan.silent.lock_ok() = Some(true);
    u.set_lan(lan.clone());
    u.offer("example-player", "2.0.0", "all", "now", "test")
        .unwrap();
    lan.machines.lock_ok().clear();
    let link = fake("link", &machines[..1]);
    says(&link, 0, "failed", "2.0.0");
    u.set_link(link.clone());
    u.tick();
    assert_eq!(u.job()["sent"][0]["state"], "unanswered");
    link.machines.lock_ok()[0].1.error = "disk full".into();
    u.tick();
    assert_eq!(u.job()["sent"][0]["state"], "refused");
}

/// A machine whose last word is that it had the version when it was offered it may have
/// another by now: asked like any other, but not as the first. One named alone is asked
/// whatever it reports.
#[test]
fn a_machine_that_had_the_version_is_asked_but_not_first() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-had-it");
    let u = with_release(&dir, "example-player", "2.0.0");
    let names = ["aa", "bb", "cc"];
    let link = fake("link", &names.map(|fp| (fp, "PC", "example-player")));
    // (The only one connected, too.)
    link.connected.lock_ok().push("aa".into());
    says(&link, 0, "failed", "2.0.0");
    link.machines.lock_ok()[0].1.error =
        "update: example-player 2.0.0 is the version installed here already".into();
    u.set_link(link.clone());
    let send = |to: &To| u.send("example-player", "2.0.0", to, "now", true, false, "t");
    let j = send(&To::All).unwrap().1;
    assert_eq!(j["first"], "bb");
    assert_eq!(j["waiting"], json!(["cc", "aa"]));
    assert!(u.stop());
    let j = send(&To::These(names.map(String::from).to_vec()))
        .unwrap()
        .1;
    assert_eq!(j["first"], "bb");
    says(&link, 1, "done", "2.0.0");
    u.tick();
    assert_eq!(u.job()["state"], "sent");
    assert!(link.sent.lock_ok().contains(&"aa".to_owned()));
    // Named alone: that one, and one that reports the version installed.
    for fp in ["aa", "bb"] {
        for to in [To::Machine(fp.into()), To::These(vec![fp.into()])] {
            link.sent.lock_ok().clear();
            send(&to).unwrap();
            assert_eq!(*link.sent.lock_ok(), [fp]);
        }
    }
}

/// There is nothing to do only when all that could take the release have it: one installing
/// another version could, one another application carries couldn't.
#[test]
fn nothing_to_do_is_said_only_when_all_have_it() {
    let dir = idn_common::testing::TempDir::new("idn-site-updates-nothing");
    let u = with_release(&dir, "example-player", "2.0.0");
    let lan = fake(
        "lan",
        &[
            ("aa", "Stage PC", "example-player"),
            ("bb", "Booth", "example-player"),
            ("cc", "Lobby", "other-app"),
        ],
    );
    says(&lan, 0, "done", "2.0.0");
    says(&lan, 1, "installing", "1.9.0");
    u.set_lan(lan.clone());
    let send = || {
        u.send("example-player", "2.0.0", &To::All, "now", true, false, "t")
            .unwrap()
    };
    let (offered, job) = send();
    assert_eq!(job, Value::Null);
    assert_eq!(offered.refused.len(), 3, "{:?}", offered.refused);
    says(&lan, 1, "done", "2.0.0");
    assert_eq!(send().1["state"], NOTHING_TO_DO);
    assert!(lan.sent.lock_ok().is_empty());
}
