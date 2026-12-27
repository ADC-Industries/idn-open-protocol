//! Sync groups across programs and machines (spec/extensions/idn-extensions.md §E.14.4): a
//! program tells its Node what its receivers need in each group, and hears each group's
//! floor, the least delay that suits the displays fed by other programs and machines.
//!
//! ```xml
//! <sync_needs><group name="stage" need_ms="42.5"/></sync_needs>
//! <sync_floors><group name="stage" ms="50.0"/></sync_floors>
//! ```
//! The needs go out from a thread of their own, started with the first synced receiver: a
//! Node that is slow or gone holds up neither the groups' delays nor any media.

use super::{Conn, Refused};
use crate::sync::{MAX_GROUP, MAX_GROUPS};
use crate::xml::Element;
use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// How often the needs are looked at: the receivers report once a second.
const EVERY: Duration = Duration::from_secs(1);
/// Needs that didn't change are sent again after this long (the Node forgets them after 15 s).
const AGAIN: Duration = Duration::from_secs(5);
/// A need that moved by this much is sent at once.
const CHANGE_MS: f64 = 1.0;
/// How long the Node's answer is waited for.
const ANSWER: Duration = Duration::from_secs(2);
/// A Node that refused the needs (one that doesn't know them) is left alone this long.
const REFUSED: Duration = Duration::from_secs(60);
/// The largest figure taken, ms: the longest delay of a group.
const MOST_MS: f64 = 10_000.0;

/// Groups with their figures, held to the limits: a name to [`MAX_GROUP`] characters (two
/// that are then the same: the larger figure), a figure that is no number or negative left
/// out, and the first [`MAX_GROUPS`] by name.
fn limited<'a>(groups: impl Iterator<Item = (&'a str, f64)>) -> BTreeMap<String, f64> {
    let mut all = BTreeMap::new();
    for (name, ms) in groups.filter(|(_, ms)| ms.is_finite() && *ms >= 0.0) {
        let name = name.chars().take(MAX_GROUP).collect();
        raise(&mut all, name, ms.min(MOST_MS));
    }
    all.into_iter().take(MAX_GROUPS).collect()
}

/// `ms` for `name`, unless it has more already.
fn raise(all: &mut BTreeMap<String, f64>, name: String, ms: f64) {
    let v = all.entry(name).or_insert(ms);
    *v = v.max(ms);
}

fn element<'a>(name: &str, figure: &str, groups: impl Iterator<Item = (&'a str, f64)>) -> Element {
    limited(groups)
        .iter()
        .fold(Element::new(name), |e, (group, ms)| {
            e.with_child(
                Element::new("group")
                    .with_attr("name", group)
                    .with_attr(figure, &format!("{ms:.1}")),
            )
        })
}

fn of(e: &Element, figure: &str) -> BTreeMap<String, f64> {
    limited(e.children_named("group").filter_map(|g| {
        let ms = g.attr(figure)?.trim().parse::<f64>().ok()?;
        Some((g.attr("name")?, ms))
    }))
}

/// `<sync_needs>`: the largest need of a program's receivers in each group.
pub fn needs_element(needs: &[(String, f64)]) -> Element {
    let groups = needs.iter().map(|(n, ms)| (n.as_str(), *ms));
    element("sync_needs", "need_ms", groups)
}

/// The groups and needs of a `<sync_needs>`, by name.
pub fn needs_of(e: &Element) -> Vec<(String, f64)> {
    of(e, "need_ms").into_iter().collect()
}

/// `<sync_floors>`: the least delay of each group.
pub fn floors_element(floors: &BTreeMap<String, f64>) -> Element {
    let groups = floors.iter().map(|(n, ms)| (n.as_str(), *ms));
    element("sync_floors", "ms", groups)
}

/// The groups and floors of a `<sync_floors>`.
pub fn floors_of(e: &Element) -> BTreeMap<String, f64> {
    of(e, "ms")
}

/// What the Node was last told, on this connection.
#[derive(Default)]
struct Told {
    /// The needs it took, and when.
    needs: Option<(Vec<(String, f64)>, Instant)>,
    refused: Option<Instant>,
}

impl Told {
    /// Whether to send `needs` now.
    fn due(&self, needs: &[(String, f64)], now: Instant) -> bool {
        if self
            .refused
            .is_some_and(|at| now.duration_since(at) < REFUSED)
        {
            return false;
        }
        let Some((last, at)) = &self.needs else {
            return !needs.is_empty();
        };
        let same = last.len() == needs.len()
            && last
                .iter()
                .zip(needs)
                .all(|(a, b)| a.0 == b.0 && (a.1 - b.1).abs() < CHANGE_MS);
        !same || (!needs.is_empty() && now.duration_since(*at) >= AGAIN)
    }
}

/// A Node connection of this program, and the floors it gave.
struct Link {
    conn: Weak<Conn>,
    floors: BTreeMap<String, f64>,
    told: Told,
    /// Its refusal is in the log: once is enough.
    logged: bool,
}

static LINKS: Mutex<Vec<Link>> = Mutex::new(Vec::new());

fn find<'a>(links: &'a mut [Link], conn: &Conn) -> Option<&'a mut Link> {
    links
        .iter_mut()
        .find(|l| std::ptr::eq(l.conn.as_ptr(), conn))
}

/// The floors of all connections together become the groups'. Called with the list held, so
/// that the last change is the one that stays.
fn apply(links: &[Link]) {
    let mut all = BTreeMap::new();
    for (name, ms) in links.iter().flat_map(|l| &l.floors) {
        raise(&mut all, name.clone(), *ms);
    }
    crate::sync::set_site_floors(&all);
}

/// Takes `conn`'s floors from now on, and tells it the needs.
pub(crate) fn join(conn: &Arc<Conn>) {
    LINKS.lock_ok().push(Link {
        conn: Arc::downgrade(conn),
        floors: BTreeMap::new(),
        told: Told::default(),
        logged: false,
    });
    ask(conn);
}

/// Asks for the floors; the answer comes as an event ([`heard`]). Nothing on a connection
/// that didn't [`join`] (a check's).
pub(crate) fn ask(conn: &Conn) {
    if find(&mut LINKS.lock_ok(), conn).is_some() {
        conn.send(Element::new("sync_floors"));
    }
}

/// The Node's `<sync_floors>`, asked for or pushed.
pub(crate) fn heard(conn: &Conn, m: &Element) {
    let mut links = LINKS.lock_ok();
    if let Some(l) = find(&mut links, conn) {
        l.floors = floors_of(m);
        apply(&links);
    }
}

/// The connection was lost: this program is on its own, and the next connection is told
/// everything again.
pub(crate) fn lost(conn: &Conn) {
    let mut links = LINKS.lock_ok();
    if let Some(l) = find(&mut links, conn) {
        l.floors.clear();
        l.told = Told::default();
        apply(&links);
    }
}

/// Starts the thread that tells the needs; called once, with the first synced receiver.
pub(crate) fn start() {
    let _ = std::thread::Builder::new()
        .name("idn-sync-needs".into())
        .spawn(|| {
            loop {
                std::thread::sleep(EVERY);
                tell();
            }
        });
}

/// Tells each Node connection the needs, where it is time to. One not answered is told again
/// the next time.
fn tell() {
    let needs = crate::sync::needs_now();
    let now = Instant::now();
    let due: Vec<Arc<Conn>> = {
        let mut links = LINKS.lock_ok();
        let before = links.len();
        links.retain(|l| l.conn.strong_count() > 0);
        if links.len() != before {
            apply(&links);
        }
        links
            .iter()
            .filter(|l| l.told.due(&needs, now))
            .filter_map(|l| l.conn.upgrade())
            .collect()
    };
    for conn in due {
        let answer = conn.request(needs_element(&needs), ANSWER);
        if let Some(l) = find(&mut LINKS.lock_ok(), &conn) {
            answered(l, &needs, &answer, now);
        }
    }
}

fn answered(l: &mut Link, needs: &[(String, f64)], answer: &io::Result<Element>, now: Instant) {
    match answer {
        Ok(_) => {
            l.told = Told {
                needs: Some((needs.to_vec(), now)),
                refused: None,
            }
        }
        Err(e) if Refused::of(e).is_some() => {
            l.told.refused = Some(now);
            if !l.logged {
                l.logged = true;
                crate::log::log(&format!(
                    "sync groups: in step within this program only, the Node takes no needs: {e}"
                ));
            }
        }
        Err(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_conn;
    use super::*;

    fn needs(list: &[(&str, f64)]) -> Vec<(String, f64)> {
        list.iter().map(|(n, ms)| ((*n).to_owned(), *ms)).collect()
    }

    #[test]
    fn needs_and_floors_round_trip() {
        let n = needs(&[("a \"b\" <c>", 0.0), ("stage", 42.5)]);
        let e = needs_element(&n);
        assert_eq!(e.name, "sync_needs");
        assert_eq!(needs_of(&crate::xml::parse(&e.to_xml()).unwrap()), n);
        let f: BTreeMap<String, f64> = n.into_iter().collect();
        let e = floors_element(&f);
        assert_eq!(e.name, "sync_floors");
        assert_eq!(floors_of(&crate::xml::parse(&e.to_xml()).unwrap()), f);
        assert!(needs_of(&needs_element(&[])).is_empty());
    }

    #[test]
    fn bad_figures_and_too_much_are_left_out() {
        let long = "x".repeat(MAX_GROUP + 5);
        let e = crate::xml::parse(&format!(
            "<sync_floors><group name=\"none\"/><group name=\"word\" ms=\"soon\"/>\
             <group name=\"nan\" ms=\"NaN\"/><group name=\"inf\" ms=\"inf\"/>\
             <group name=\"less\" ms=\"-1\"/><group ms=\"5\"/><group name=\"big\" ms=\"1e9\"/>\
             <group name=\"{long}\" ms=\"7\"/><group name=\"ok\" ms=\"50\"/></sync_floors>"
        ))
        .unwrap();
        let got: Vec<_> = floors_of(&e).into_iter().collect();
        assert_eq!(
            got,
            needs(&[("big", MOST_MS), ("ok", 50.0), (&long[..MAX_GROUP], 7.0)])
        );
        let many: Vec<_> = (0..100).rev().map(|i| (format!("g{i:03}"), 1.0)).collect();
        assert_eq!(needs_element(&many).children.len(), MAX_GROUPS);
        let e = many.iter().fold(Element::new("sync_needs"), |e, (n, _)| {
            e.with_child(
                Element::new("group")
                    .with_attr("name", n)
                    .with_attr("need_ms", "1"),
            )
        });
        let got = needs_of(&e);
        assert_eq!(got.len(), MAX_GROUPS);
        assert_eq!((&*got[0].0, &*got[63].0), ("g000", "g063"));
    }

    /// Sent on a change of 1 ms or another list, else every 5 s; an empty list once.
    #[test]
    fn needs_go_out_on_a_change_and_every_five_seconds() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let told = |list: &[(&str, f64)]| Told {
            needs: Some((needs(list), t0)),
            refused: None,
        };
        assert!(!Told::default().due(&[], t0), "nothing to say yet");
        assert!(Told::default().due(&needs(&[("a", 1.0)]), t0));
        let t = told(&[("a", 40.0)]);
        assert!(!t.due(&needs(&[("a", 40.9)]), at(4)));
        assert!(t.due(&needs(&[("a", 40.9)]), at(5)));
        assert!(t.due(&needs(&[("a", 41.0)]), at(1)));
        assert!(t.due(&needs(&[("b", 40.0)]), at(1)));
        assert!(t.due(&needs(&[("a", 40.0), ("b", 1.0)]), at(1)));
        assert!(t.due(&[], at(1)), "the empty list, once");
        assert!(!told(&[]).due(&[], at(100)));
    }

    #[test]
    fn a_node_that_refuses_is_left_alone_for_a_minute() {
        let mut l = Link {
            conn: Weak::new(),
            floors: BTreeMap::new(),
            told: Told::default(),
            logged: false,
        };
        let (n, t0) = (needs(&[("a", 40.0)]), Instant::now());
        let refusal = Element::new("error").with_attr("code", "bad_request");
        answered(&mut l, &n, &Err(Refused::error(&refusal)), t0);
        assert!(l.logged);
        assert!(!l.told.due(&n, t0 + Duration::from_secs(59)));
        assert!(l.told.due(&n, t0 + Duration::from_secs(60)));
        // No answer in time is no refusal: again the next time.
        l.told = Told::default();
        answered(&mut l, &n, &Err(io::ErrorKind::TimedOut.into()), t0);
        assert!(l.told.due(&n, t0));
        answered(&mut l, &n, &Ok(Element::new("ok")), t0);
        assert!(!l.told.due(&n, t0));
    }

    /// The Node hears a receiver's need, never the floor it gave, and hears when the receiver
    /// is gone; the floors end with the connection. A connection that didn't join has no say.
    #[test]
    fn a_node_hears_the_needs_and_its_floors_end_with_it() {
        let _one = crate::sync::FLOOR_TESTS.lock_ok();
        let (tx, mut sent) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = test_conn(tx);
        join(&conn);
        let first = crate::xml::parse(&sent.blocking_recv().unwrap()).unwrap();
        assert_eq!(first.name, "sync_floors");
        let heard_needs = Arc::new(Mutex::new(Vec::<Vec<(String, f64)>>::new()));
        let (weak, all) = (Arc::downgrade(&conn), heard_needs.clone());
        std::thread::spawn(move || {
            while let Some(m) = sent.blocking_recv() {
                let m = crate::xml::parse(&m).expect("XML");
                all.lock_ok().push(needs_of(&m));
                let Some(c) = weak.upgrade() else { return };
                c.dispatch(Element::new("ok").with_attr("id", m.attr("id").expect("an id")));
            }
        });
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let w = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let id = crate::sync::member_id();
        let group = format!("told-{id}");
        let floors = |ms: f64| floors_element(&BTreeMap::from([(group.clone(), ms)]));
        heard(&conn, &floors(300.0));
        crate::sync::report(
            id,
            true,
            &group,
            Some(42.5),
            42.5,
            20.0,
            Arc::new(Mutex::new(w)),
        );
        // What the Node last heard of the group.
        let last = || {
            let all = heard_needs.lock_ok();
            let of_group = |n: &Vec<(String, f64)>| n.iter().find(|(g, _)| *g == group).cloned();
            all.last().map(of_group)
        };
        let long = Duration::from_secs(20);
        idn_common::testing::wait_for("the need", long, || {
            last() == Some(Some((group.clone(), 42.5)))
        });
        crate::sync::leave(id);
        idn_common::testing::wait_for("its end", long, || last() == Some(None));

        let held = || find(&mut LINKS.lock_ok(), &conn).map(|l| l.floors.len());
        assert_eq!(held(), Some(1));
        assert_eq!(crate::sync::site_floor(&group), Some(300.0));
        lost(&conn);
        assert_eq!(held(), Some(0));
        assert_eq!(crate::sync::site_floor(&group), None);
        let (tx, mut sent) = tokio::sync::mpsc::unbounded_channel::<String>();
        let other = test_conn(tx);
        ask(&other);
        heard(&other, &floors(300.0));
        assert!(sent.try_recv().is_err(), "nothing asked");
        assert_eq!(crate::sync::site_floor(&group), None);
    }
}
