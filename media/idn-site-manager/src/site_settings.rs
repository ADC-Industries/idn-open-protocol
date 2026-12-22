//! The site's one settings store (E6, idn-site-manager.md §SM.5.4): everything the site sets
//! for its machines, in one table of the site's store (`site.redb`, or Postgres: a full Site
//! Manager and a sidecar keep it alike), each entry at a scope: the site, a tag, a machine,
//! and for the site's options also an output or an input.
//!
//! - **Options** (options/1, extensions §E.20): the site authority's document is kept here
//!   ([`OptionsStore`]). The authority reads it as it opens and saves each change here
//!   before it takes and pushes it (it counts the version and checks the values).
//! - **Module files** (§SM.5.2): a module's settings, for the site, a tag or a machine.
//! - **Templates** (§SM.5.1): named sets of Node settings (the site's).
//!
//! What applies to a machine is resolved once, the most specific scope winning: the site's,
//! then its tags', then its own ([`SiteSettings::resolve`]; the options' document resolves
//! its own levels the same way, `SiteOptions::for_device`). The one push (§SM.5.3,
//! `config_of`) reads both from here.

use idn_open_protocol::trust::{OptionScope, OptionsStore, SiteOptions};
use idn_store::{Store, Table};
use std::collections::BTreeMap;
use std::io;

/// Every setting the site keeps: `<kind>\t<name>\t<scope>` → its value (an option's value,
/// a module file's TOML, a template's JSON).
pub(crate) const SETTINGS: Table<str, str> = Table::new("settings");

/// The options document's version: a row of its own (kind `meta`, at the site).
const OPTIONS_VERSION: &str = "options_version";

/// What an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// A site option (options/1): its key and value.
    Option,
    /// A module's settings file: its name and TOML.
    Module,
    /// A template of Node settings: its name and JSON.
    Template,
}

impl Kind {
    /// Its name in the store's keys.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Option => "option",
            Kind::Module => "module",
            Kind::Template => "template",
        }
    }

    fn from_name(s: &str) -> Option<Kind> {
        [Kind::Option, Kind::Module, Kind::Template]
            .into_iter()
            .find(|k| k.name() == s)
    }

    /// Whether this kind is set at `scope`: options at the site, a machine, an output or
    /// an input (options/1's own levels: a trust device knows no tags); module files at
    /// the site, a tag or a machine; templates at the site only.
    pub fn takes(self, scope: &Scope) -> bool {
        match self {
            Kind::Option => !matches!(scope, Scope::Tag(..)),
            Kind::Module => matches!(scope, Scope::Site | Scope::Tag(..) | Scope::Machine(_)),
            Kind::Template => *scope == Scope::Site,
        }
    }
}

/// Where a setting applies.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// Every machine of the site (`site`).
    Site,
    /// The machines with this tag (`tag:<key>=<value>`, the link record's tags).
    Tag(String, String),
    /// One machine, by fingerprint (`machine:<fp>`; options/1 calls it a device).
    Machine(String),
    /// An output, by the name its application gave it (`output:<name>`; options only).
    Output(String),
    /// An input, by its receiver name (`input:<name>`; options only).
    Input(String),
}

impl Scope {
    /// From its text (`site`, `tag:<key>=<value>`, `machine:<fp>`, `output:<name>`,
    /// `input:<name>`); `None` for anything else (no tab anywhere: it separates the
    /// store's key).
    pub fn parse(s: &str) -> Option<Scope> {
        if s == "site" {
            return Some(Scope::Site);
        }
        let (kind, rest) = s.split_once(':')?;
        if rest.is_empty() || rest.contains('\t') {
            return None;
        }
        Some(match kind {
            "tag" => {
                let (k, v) = rest.split_once('=')?;
                if k.is_empty() {
                    return None;
                }
                Scope::Tag(k.to_owned(), v.to_owned())
            }
            "machine" => Scope::Machine(rest.to_owned()),
            "output" => Scope::Output(rest.to_owned()),
            "input" => Scope::Input(rest.to_owned()),
            _ => return None,
        })
    }

    /// Its text, as [`parse`](Self::parse) reads it.
    pub fn text(&self) -> String {
        match self {
            Scope::Site => "site".to_owned(),
            Scope::Tag(k, v) => format!("tag:{k}={v}"),
            Scope::Machine(fp) => format!("machine:{fp}"),
            Scope::Output(n) => format!("output:{n}"),
            Scope::Input(n) => format!("input:{n}"),
        }
    }

    /// How specific it is, for precedence: the site 0, a tag 1, a machine 2 (an output or
    /// an input, inside a machine, 3).
    pub fn rank(&self) -> u8 {
        match self {
            Scope::Site => 0,
            Scope::Tag(..) => 1,
            Scope::Machine(_) => 2,
            Scope::Output(_) | Scope::Input(_) => 3,
        }
    }

    /// Whether it applies to machine `fp` with `tags` as a whole (an output's or an
    /// input's never does: it applies to that output or input).
    pub fn applies_to(&self, fp: &str, tags: &BTreeMap<String, String>) -> bool {
        match self {
            Scope::Site => true,
            Scope::Tag(k, v) => tags.get(k).is_some_and(|x| x == v),
            Scope::Machine(f) => f == fp,
            Scope::Output(_) | Scope::Input(_) => false,
        }
    }

    /// The options/1 level it is; `None` for a tag (options/1 has none).
    pub fn option_scope(&self) -> Option<OptionScope> {
        Some(match self {
            Scope::Site => OptionScope::Site,
            Scope::Tag(..) => return None,
            Scope::Machine(fp) => OptionScope::Device(fp.clone()),
            Scope::Output(n) => OptionScope::Output(n.clone()),
            Scope::Input(n) => OptionScope::Input(n.clone()),
        })
    }

    /// The scope of an options/1 level.
    pub fn of_option(s: &OptionScope) -> Scope {
        match s {
            OptionScope::Site => Scope::Site,
            OptionScope::Device(fp) => Scope::Machine(fp.clone()),
            OptionScope::Output(n) => Scope::Output(n.clone()),
            OptionScope::Input(n) => Scope::Input(n.clone()),
        }
    }
}

/// One entry of the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// What it is.
    pub kind: Kind,
    /// Where it applies.
    pub scope: Scope,
    /// Its name: an option's key, a module file's or a template's name.
    pub name: String,
    /// Its value: an option's value, a module file's TOML, a template's JSON.
    pub value: String,
}

/// The store's key of an entry.
fn key(kind: &str, name: &str, scope: &str) -> String {
    format!("{kind}\t{name}\t{scope}")
}

/// A key's (kind, name, scope).
fn parse_key(k: &str) -> Option<(&str, &str, &str)> {
    let mut it = k.splitn(3, '\t');
    Some((it.next()?, it.next()?, it.next()?))
}

/// The options' version of a store put back from a backup (`w`, a write of it) raised past
/// any a machine may hold. The backup's is lower than those of the changes made after it,
/// and a machine passes over a document not newer than the one it holds: it went on with
/// the options from after the backup, and every later change (a key or a login withdrawn)
/// was passed over until the versions caught up. The clock doesn't go back: at least the
/// time in milliseconds, as a revocation list's number. With no options kept too: the
/// machines may hold ones first set after the backup. A version that can't be read is left
/// for the start to refuse.
pub(crate) fn renew_options_version(w: &idn_store::Write<'_>) -> io::Result<()> {
    w.create_table(SETTINGS)?;
    let k = key("meta", OPTIONS_VERSION, "site");
    let held = match w.get(SETTINGS, k.as_str())? {
        None => Ok(0),
        Some(v) => v.trim().parse::<u64>(),
    };
    if let Ok(held) = held {
        let next = held.saturating_add(1).max(idn_common::epoch::millis());
        w.insert(SETTINGS, k.as_str(), next.to_string().as_str())?;
    }
    Ok(())
}

/// The site's one settings store, on the site's store. Cheap to clone.
#[derive(Clone)]
pub struct SiteSettings {
    store: Store,
}

impl std::fmt::Debug for SiteSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SiteSettings({})", self.store.describe())
    }
}

impl SiteSettings {
    /// The settings on the site's store `store` (its table made at the first start).
    pub fn open(store: &Store) -> io::Result<SiteSettings> {
        store.write(|w| w.create_table(SETTINGS))?;
        Ok(SiteSettings {
            store: store.clone(),
        })
    }

    /// The settings on the site's store `store` for reading only (nothing made: a table
    /// never made reads as empty): the command line's, beside a Site Manager whose state
    /// is in Postgres.
    pub(crate) fn reading(store: &Store) -> SiteSettings {
        SiteSettings {
            store: store.clone(),
        }
    }

    /// The site's store these settings are on.
    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    /// Every entry, in the store's order (kind, name, scope); the options' version row
    /// left out.
    pub fn entries(&self) -> io::Result<Vec<Entry>> {
        let mut out = Vec::new();
        self.store.read(|r| {
            r.scan(SETTINGS, .., false, |k, value| {
                if let Some((kind, name, scope)) = parse_key(&k)
                    && let (Some(kind), Some(scope)) = (Kind::from_name(kind), Scope::parse(scope))
                {
                    out.push(Entry {
                        kind,
                        scope,
                        name: name.to_owned(),
                        value,
                    });
                }
                Ok(true)
            })
        })?;
        Ok(out)
    }

    /// The entries of one kind.
    pub fn of_kind(&self, kind: Kind) -> io::Result<Vec<Entry>> {
        Ok(self
            .entries()?
            .into_iter()
            .filter(|e| e.kind == kind)
            .collect())
    }

    /// One entry's value.
    pub fn get(&self, kind: Kind, scope: &Scope, name: &str) -> io::Result<Option<String>> {
        let k = key(kind.name(), name, &scope.text());
        self.store.read(|r| r.get(SETTINGS, k.as_str()))
    }

    /// Sets an entry (replacing one of the same kind, scope and name). Refused: a scope the
    /// kind isn't set at ([`Kind::takes`]), an empty name or one with a tab or a line
    /// break. Options are set through the site authority (it checks and counts them), not
    /// here: refused too.
    pub fn put(&self, kind: Kind, scope: &Scope, name: &str, value: &str) -> io::Result<()> {
        check(kind, scope, name)?;
        if kind == Kind::Option {
            return Err(idn_common::err::invalid_input(
                "options are set through the site authority",
            ));
        }
        let k = key(kind.name(), name, &scope.text());
        self.store.write(|w| w.insert(SETTINGS, k.as_str(), value))
    }

    /// Removes an entry; whether there was one. (Options: through the site authority.)
    pub fn remove(&self, kind: Kind, scope: &Scope, name: &str) -> io::Result<bool> {
        if kind == Kind::Option {
            return Err(idn_common::err::invalid_input(
                "options are set through the site authority",
            ));
        }
        let k = key(kind.name(), name, &scope.text());
        self.store
            .write(|w| Ok(w.remove(SETTINGS, k.as_str())?.is_some()))
    }

    /// What of `kind` applies to machine `fp` with `tags`, by name: the site's, then its
    /// tags' (in the store's order), then its own; the most specific wins a name.
    pub fn resolve(
        &self,
        kind: Kind,
        fp: &str,
        tags: &BTreeMap<String, String>,
    ) -> io::Result<BTreeMap<String, String>> {
        let mut found: Vec<(u8, String, String)> = self
            .of_kind(kind)?
            .into_iter()
            .filter(|e| e.scope.applies_to(fp, tags))
            .map(|e| (e.scope.rank(), e.name, e.value))
            .collect();
        // (Stable: within a rank, the store's order.)
        found.sort_by_key(|(rank, ..)| *rank);
        Ok(found.into_iter().map(|(_, n, v)| (n, v)).collect())
    }

    /// The module files for machine `fp` with `tags` ([`resolve`](Self::resolve)); none
    /// (said, after `log_name` when there is one) when the store can't be read.
    pub fn modules_for(
        &self,
        fp: &str,
        tags: &BTreeMap<String, String>,
        log_name: Option<&str>,
    ) -> BTreeMap<String, String> {
        self.resolve(Kind::Module, fp, tags).unwrap_or_else(|e| {
            crate::link::server::log_as(log_name, &format!("site manager: settings: {e}"));
            BTreeMap::new()
        })
    }

    /// The site's options document as kept here (its version included; device scopes'
    /// names are the authority's, empty here). An empty one when none is kept yet.
    pub fn options(&self) -> io::Result<SiteOptions> {
        Ok(self.load()?.unwrap_or_default())
    }
}

/// Refuses a scope `kind` isn't set at, and a name that can't be one.
fn check(kind: Kind, scope: &Scope, name: &str) -> io::Result<()> {
    if !kind.takes(scope) {
        return Err(idn_common::err::invalid_input(format!(
            "{} can't be set at {}",
            kind.name(),
            scope.text()
        )));
    }
    if name.is_empty() || name.chars().any(|c| c == '\t' || c == '\n' || c == '\r') {
        return Err(idn_common::err::invalid_input(
            "a name: not empty, no tabs or line breaks",
        ));
    }
    Ok(())
}

impl OptionsStore for SiteSettings {
    fn load(&self) -> io::Result<Option<SiteOptions>> {
        let mut version: Option<String> = None;
        let mut entries: Vec<(OptionScope, String, String)> = Vec::new();
        self.store.read(|r| {
            r.scan(SETTINGS, .., false, |k, value| {
                match parse_key(&k) {
                    Some(("meta", OPTIONS_VERSION, "site")) => version = Some(value),
                    Some(("option", name, scope)) => {
                        if let Some(sc) = Scope::parse(scope).and_then(|s| s.option_scope()) {
                            entries.push((sc, name.to_owned(), value));
                        }
                    }
                    _ => {}
                }
                Ok(true)
            })
        })?;
        if version.is_none() && entries.is_empty() {
            return Ok(None);
        }
        // A version there but not a number is a damaged store, not a new site.
        let version = match version {
            None => 0,
            Some(v) => v.trim().parse::<u64>().map_err(|_| {
                idn_common::err::invalid_data(format!(
                    "the site's options: version {v:?} can't be read"
                ))
            })?,
        };
        Ok(Some(SiteOptions::from_entries(version, entries)))
    }

    fn save(&self, doc: &SiteOptions) -> io::Result<()> {
        // Each kept as it reads back: an option at a scope its text can't say (a device,
        // output or input with no name, or one with a tab or line break), or a name that
        // can't be one, is refused before anything is written (it was taken and pushed,
        // then gone at the next start).
        for (scope, name, _) in doc.entries() {
            let text = Scope::of_option(&scope).text();
            if Scope::parse(&text).is_none() || text.contains(['\n', '\r']) {
                return Err(idn_common::err::invalid_input(format!(
                    "an option's target: not empty, no tabs or line breaks ({text:?})"
                )));
            }
            check(Kind::Option, &Scope::of_option(&scope), &name)?;
        }
        // In one transaction: the old options out, the new ones and their version in.
        self.store.write(|w| {
            w.retain(SETTINGS, |k: &str, _: &str| !k.starts_with("option\t"))?;
            for (scope, name, value) in doc.entries() {
                let k = key("option", &name, &Scope::of_option(&scope).text());
                w.insert(SETTINGS, k.as_str(), value.as_str())?;
            }
            let v = key("meta", OPTIONS_VERSION, "site");
            w.insert(SETTINGS, v.as_str(), doc.version.to_string().as_str())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(name: &str) -> (idn_common::testing::TempDir, SiteSettings) {
        let dir = idn_common::testing::TempDir::new(name);
        let store = Store::open_redb(&dir.path().join("site.redb")).unwrap();
        let s = SiteSettings::open(&store).unwrap();
        (dir, s)
    }

    fn tags(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
        kv.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// A store put back from a backup: its options kept, their version past any made after
    /// the backup (each change counts one up), again at each restore; with no options kept
    /// too; one that can't be read is left as it is.
    #[test]
    fn a_restored_stores_options_are_newer_than_any_held() {
        let (_d, s) = settings("idn-sm-settings-renewed");
        let renew = || s.store().write(renew_options_version).unwrap();
        let now = idn_common::epoch::millis();
        renew();
        let none = s.options().unwrap();
        assert!(none.version >= now && none.entries().is_empty());
        let mut doc = SiteOptions::default();
        doc.set(&OptionScope::Site, "secure.require", "true", "")
            .unwrap();
        s.save(&doc).unwrap();
        renew();
        let got = s.options().unwrap();
        assert!(got.version >= now, "{}", got.version);
        assert_eq!(got.entries(), doc.entries());
        // A clock behind the version kept: still counted up.
        let ahead = SiteOptions::from_entries(u64::MAX - 5, doc.entries());
        s.save(&ahead).unwrap();
        renew();
        assert_eq!(s.options().unwrap().version, u64::MAX - 4);
        let k = key("meta", OPTIONS_VERSION, "site");
        s.store()
            .write(|w| w.insert(SETTINGS, k.as_str(), "damaged"))
            .unwrap();
        renew();
        assert!(s.options().is_err(), "still refused");
    }

    /// The most specific scope wins a name: a machine's own over its tag's over the
    /// site's; a tag the machine doesn't have, or another machine's, never applies.
    #[test]
    fn machine_over_tag_over_site() {
        let (_d, s) = settings("idn-sm-settings-scopes");
        let site = Scope::Site;
        let pd = Scope::Tag("plant".into(), "PD".into());
        let other_tag = Scope::Tag("plant".into(), "XX".into());
        let me = Scope::Machine("fp1".into());
        let other = Scope::Machine("fp2".into());
        s.put(Kind::Module, &site, "silo", "level = 'site'")
            .unwrap();
        s.put(Kind::Module, &site, "pumps", "p = 'site'").unwrap();
        s.put(Kind::Module, &site, "doors", "d = 'site'").unwrap();
        s.put(Kind::Module, &pd, "silo", "level = 'tag'").unwrap();
        s.put(Kind::Module, &pd, "pumps", "p = 'tag'").unwrap();
        s.put(Kind::Module, &other_tag, "doors", "d = 'other tag'")
            .unwrap();
        s.put(Kind::Module, &me, "silo", "level = 'machine'")
            .unwrap();
        s.put(Kind::Module, &other, "pumps", "p = 'other machine'")
            .unwrap();
        let got = s.modules_for("fp1", &tags(&[("plant", "PD")]), None);
        assert_eq!(
            got["silo"], "level = 'machine'",
            "machine over tag over site"
        );
        assert_eq!(got["pumps"], "p = 'tag'", "tag over site");
        assert_eq!(got["doors"], "d = 'site'", "only the machine's tags");
        // Without the tag: the site's and its own.
        let bare = s.modules_for("fp1", &BTreeMap::new(), None);
        assert_eq!(bare["silo"], "level = 'machine'");
        assert_eq!(bare["pumps"], "p = 'site'");
        // Removed: the next scope's shows again.
        assert!(s.remove(Kind::Module, &me, "silo").unwrap());
        assert!(!s.remove(Kind::Module, &me, "silo").unwrap());
        let got = s.modules_for("fp1", &tags(&[("plant", "PD")]), None);
        assert_eq!(got["silo"], "level = 'tag'");
    }

    /// Each kind at its own scopes; options only through the authority.
    #[test]
    fn kinds_take_their_scopes() {
        let (_d, s) = settings("idn-sm-settings-kinds");
        let tag = Scope::Tag("role".into(), "batch".into());
        assert!(
            s.put(Kind::Module, &Scope::Output("Program".into()), "m", "")
                .is_err()
        );
        assert!(s.put(Kind::Template, &tag, "t", "{}").is_err());
        assert!(s.put(Kind::Option, &Scope::Site, "quality", "80").is_err());
        assert!(s.put(Kind::Module, &tag, "bad\tname", "").is_err());
        assert!(!Kind::Option.takes(&tag));
        for text in [
            "site",
            "tag:plant=PD",
            "machine:ab12",
            "output:Main out",
            "input:Stage left",
        ] {
            assert_eq!(Scope::parse(text).unwrap().text(), text);
        }
        for bad in ["", "tag:", "tag:=x", "tag:plant", "device:ab", "machine:"] {
            assert!(Scope::parse(bad).is_none(), "{bad:?}");
        }
    }

    /// The options document kept here whole: its levels, unknown keys and version, and
    /// the store's other entries untouched by a save.
    #[test]
    fn the_options_document_round_trips() {
        let (_d, s) = settings("idn-sm-settings-options");
        assert_eq!(s.load().unwrap(), None, "a new site keeps none");
        s.put(Kind::Module, &Scope::Site, "silo", "x = 1").unwrap();
        let mut doc = SiteOptions::default();
        doc.set(&OptionScope::Site, "adapt.floor", "50", "")
            .unwrap();
        doc.set(&OptionScope::Device("fp1".into()), "adapt.floor", "60", "")
            .unwrap();
        doc.set(&OptionScope::Output("Program".into()), "quality", "90", "")
            .unwrap();
        doc.set(
            &OptionScope::Input("Stage left".into()),
            "sync.group",
            "stage",
            "",
        )
        .unwrap();
        doc.set(&OptionScope::Site, "future.thing", "kept", "")
            .unwrap();
        s.save(&doc).unwrap();
        let back = s.load().unwrap().unwrap();
        assert_eq!(back, doc);
        assert_eq!(back.for_device("fp1").u32("adapt.floor"), Some(60));
        // A key removed is gone from the store too; the module file stays.
        doc.unset(&OptionScope::Site, "future.thing");
        s.save(&doc).unwrap();
        let back = s.load().unwrap().unwrap();
        assert_eq!(back.for_device("x").get("future.thing"), None);
        assert_eq!(back.version, doc.version);
        assert_eq!(s.of_kind(Kind::Module).unwrap().len(), 1);
    }
}
