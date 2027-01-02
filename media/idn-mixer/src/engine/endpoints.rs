//! Named output endpoints (a client's Config › Engine & I/O): each a
//! name and some of the desk's outputs (which the output patch fills), published as its
//! own IDN output, `"<desk> <name>"`, so a receiver takes the PA, a wedge or the lobby on
//! its own, and the site lists who receives each (idn-routing.md §A.16). The desk's own
//! output (all its outputs) stays as it was.

use super::*;
use idn_open_protocol::api::{AudioBlock, AudioOptions, Listener, Output, OutputConfig, Publisher};
use idn_open_protocol::node::routing::AudioOrigin;

/// At most this many endpoints.
pub const MAX_ENDPOINTS: usize = 32;

/// One endpoint as published now.
struct Live {
    id: String,
    name: String,
    /// The desk outputs it carries (from 0), in order.
    outputs: Vec<usize>,
    labels: Vec<String>,
    /// Shared so callers can let go of `live` before calling into it (identifying writes
    /// to its receivers' sockets, and the out thread takes `live` every block).
    out: Arc<Output>,
}

/// The endpoints' IDN outputs, kept as the desk's settings say.
pub(super) struct Endpoints {
    /// (Another once the Node a waiting desk started without answers.)
    publisher: Mutex<Publisher>,
    /// Taken by the out thread every block: held only to read or change the list, never
    /// while an output is made or let go (that opens sockets, tells its receivers and
    /// waits for its worker: a second or more, the PA dropping out meanwhile).
    live: Mutex<Vec<Live>>,
    /// One reconcile at a time (two at once made the same endpoint twice).
    reconciling: Mutex<()>,
    /// The ids refused (not `eN`), each logged once.
    refused: Mutex<std::collections::BTreeSet<String>>,
}

/// The times a block of the desk's goes to the network with.
#[derive(Clone, Copy, Debug)]
pub(super) struct Goes {
    /// The site time the block was due, 100 ns.
    pub stamp: i64,
    /// Where its first sample lies on the desk's timeline, and what has been added to the
    /// sound since. `None`: the desk's clock has no name.
    pub account: Option<idn_sound::time::Account>,
}

impl Goes {
    /// The options the block is sent with; `paced_by_site`: the desk's clock follows site
    /// time ([`AudioOptions::paced_by_site`]).
    pub fn options(self, paced_by_site: bool) -> AudioOptions {
        AudioOptions {
            paced_by_site,
            // The moment the block was due, not the moment its thread got to send it:
            // receivers playing by time measure against it (stamped at the send, the clock
            // thread's and the sending thread's late starts read as drift).
            timestamp: Some(self.stamp),
            account: self.account,
            ..AudioOptions::default()
        }
    }
}

impl Endpoints {
    pub(super) fn new(publisher: Publisher) -> Endpoints {
        Endpoints {
            publisher: Mutex::new(publisher),
            live: Mutex::new(Vec::new()),
            reconciling: Mutex::new(()),
            refused: Mutex::default(),
        }
    }

    /// The IDN source name endpoint `name` of desk `desk` publishes as.
    pub(super) fn output_name(desk: &str, name: &str) -> String {
        idn_open_protocol::discovery::extra_source_name(desk, name)
    }

    /// The endpoints of desk `desk`, which took no receiver as the Node hadn't answered, go
    /// on with `publisher`'s encryption, as do those made from now on.
    pub(super) fn take_site(&self, desk: &str, publisher: &Publisher) -> io::Result<()> {
        let _one = self.reconciling.lock_ok();
        *self.publisher.lock_ok() = publisher.clone();
        let live: Vec<(Arc<Output>, Vec<String>)> = {
            let live = self.live.lock_ok();
            live.iter()
                .map(|l| (l.out.clone(), l.labels.clone()))
                .collect()
        };
        let mut all = Ok(());
        for (out, labels) in live {
            let took = out.take_site(publisher);
            out.set_audio_origin(&Self::origin(desk, &labels));
            all = all.and(took);
        }
        all
    }

    /// Where an endpoint's sound comes from: desk `desk`, its channels `labels`.
    fn origin(desk: &str, labels: &[String]) -> AudioOrigin {
        AudioOrigin {
            kind: "desk".into(),
            device: desk.to_owned(),
            channels: labels.to_vec(),
        }
    }

    /// Brings the outputs in line with `s`: new endpoints published, removed ones gone, a
    /// renamed one or one with other outputs made again (its receivers reconnect), new
    /// labels told as its origin. What changes is worked out under `live`; outputs are let
    /// go and made outside it.
    pub(super) fn reconcile(&self, desk: &str, s: &Settings, outputs: usize) {
        let _one = self.reconciling.lock_ok();
        let carried = |e: &crate::desk::Endpoint| -> Vec<usize> {
            e.outputs
                .iter()
                // (From 1; a 0 in a desk file written by hand is no output.)
                .filter_map(|o| o.checked_sub(1))
                .filter(|&o| o < outputs)
                .collect()
        };
        // Ids are `eN` (`endpoint_add`, and a loaded desk's are made so): anything else
        // isn't published (`desk` would collide with the desk's own output in the state's
        // `listeners`). An id twice (a loaded desk's never is): its first.
        let mut wanted: Vec<&crate::desk::Endpoint> = Vec::new();
        for e in &s.endpoints {
            if !crate::desk::is_endpoint_id(&e.id) {
                if self.refused.lock_ok().insert(e.id.clone()) {
                    idn_open_protocol::log::log(&format!(
                        "mixer: the output endpoint {:?} isn't published: its id {:?} isn't e1, e2, ...",
                        e.name, e.id
                    ));
                }
            } else if e
                .name
                .trim()
                .eq_ignore_ascii_case(super::iem_link::IEM_FLOW_NAME)
            {
                // The IEM flow's name, from a desk file (the commands refuse it): two
                // outputs under one name.
                if self.refused.lock_ok().insert(e.id.clone()) {
                    idn_open_protocol::log::log(&format!(
                        "mixer: the output endpoint {:?} isn't published: it has the IEM flow's name",
                        e.name
                    ));
                }
            } else if !wanted.iter().any(|w| w.id == e.id) {
                wanted.push(e);
            }
        }
        let mut relabel: Vec<(Arc<Output>, Vec<String>)> = Vec::new();
        let mut make: Vec<(&crate::desk::Endpoint, Vec<usize>, Vec<String>)> = Vec::new();
        let gone: Vec<Live> = {
            let mut live = self.live.lock_ok();
            let (keep, gone): (Vec<Live>, Vec<Live>) = live.drain(..).partition(|l| {
                wanted
                    .iter()
                    .any(|&e| e.id == l.id && e.name == l.name && carried(e) == l.outputs)
            });
            *live = keep;
            for &e in &wanted {
                let outs = carried(e);
                let labels: Vec<String> = outs.iter().map(|&o| s.output_label(o)).collect();
                if let Some(l) = live.iter_mut().find(|l| l.id == e.id) {
                    if l.labels != labels {
                        relabel.push((l.out.clone(), labels.clone()));
                        l.labels = labels;
                    }
                } else if !outs.is_empty() {
                    make.push((e, outs, labels));
                }
            }
            gone
        };
        // Let go first: a renamed or changed one's old output before its new one.
        drop(gone);
        for (out, labels) in relabel {
            out.set_audio_origin(&Self::origin(desk, &labels));
            out.set_audio_labels(labels);
        }
        let mut made = Vec::new();
        let publisher = self.publisher.lock_ok().clone();
        for (e, outs, labels) in make {
            let name = Self::output_name(desk, &e.name);
            let cfg = OutputConfig {
                audio_labels: labels.clone(),
                roles: vec![ENDPOINT_ROLE.into()],
                // The desk asks an endpoint's receivers to identify (§M.30).
                identify: true,
                ..OutputConfig::new(&name)
            };
            match Output::new(&publisher, cfg) {
                Ok(out) => {
                    out.set_audio_origin(&Self::origin(desk, &labels));
                    made.push(Live {
                        id: e.id.clone(),
                        name: e.name.clone(),
                        outputs: outs,
                        labels,
                        out: Arc::new(out),
                    });
                }
                Err(err) => idn_open_protocol::log::log(&format!(
                    "mixer: the output endpoint {name:?}: {err}"
                )),
            }
        }
        self.live.lock_ok().extend(made);
    }

    /// One block of the desk's outputs to each endpoint (its outputs' channels, shared
    /// with the block: not copied); `paced_by_site`: the desk's clock follows site time
    /// ([`AudioOptions::paced_by_site`]); `goes`: its times.
    pub(super) fn send(
        &self,
        block: &[idn_open_protocol::api::Samples],
        rate: u32,
        paced_by_site: bool,
        goes: Goes,
    ) {
        let live = self.live.lock_ok();
        for l in live.iter() {
            let channels = l
                .outputs
                .iter()
                .map(|&o| block.get(o).cloned().unwrap_or_default())
                .collect();
            let _ = l.out.send_audio(
                AudioBlock::shared(rate, channels),
                goes.options(paced_by_site),
            );
        }
    }

    /// For a test: the port endpoint `id` is received at.
    #[cfg(test)]
    pub(super) fn port(&self, id: &str) -> Option<u16> {
        let live = self.live.lock_ok();
        live.iter().find(|l| l.id == id).map(|l| l.out.port())
    }

    /// Tells each endpoint's receivers how late the desk's processing has its channels, of
    /// the desk outputs' figures `late`, and its last stage `last` (ms).
    pub(super) fn send_late(&self, late: &[f64], last: f64) {
        let outs: Vec<(Arc<Output>, Vec<usize>)> = self
            .live
            .lock_ok()
            .iter()
            .map(|l| (l.out.clone(), l.outputs.clone()))
            .collect();
        for (out, outputs) in outs {
            let ms = outputs.iter().map(|&o| late.get(o).copied().unwrap_or(0.0));
            let _ = out.send_metadata(&crate::switchers::late_xml(ms, last));
        }
    }

    /// The endpoints published now: `[{id, name, source, channels}]` (`source`: the IDN
    /// source name receivers take).
    pub(super) fn state(&self) -> Value {
        let live = self.live.lock_ok();
        json!(
            live.iter()
                .map(|l| json!({
                    "id": l.id,
                    "name": l.name,
                    "source": l.out.name(),
                    "channels": l.labels,
                }))
                .collect::<Vec<_>>()
        )
    }

    /// Who listens to each endpoint now: its id and its output's receivers.
    pub(super) fn listeners(&self) -> Vec<(String, Vec<Listener>)> {
        let outs: Vec<(String, Arc<Output>)> = self
            .live
            .lock_ok()
            .iter()
            .map(|l| (l.id.clone(), l.out.clone()))
            .collect();
        outs.into_iter()
            .map(|(id, out)| (id, out.listeners()))
            .collect()
    }

    /// The blocks of the endpoints' sound that receivers didn't get, counted for each receiver,
    /// and the most threads that send the sound of one of them.
    pub(super) fn sound_sent(&self) -> (u64, usize) {
        let outs: Vec<Arc<Output>> = (self.live.lock_ok().iter())
            .map(|l| l.out.clone())
            .collect();
        outs.iter().fold((0, 0), |(lost, threads), out| {
            let st = out.stats();
            (lost + st.sound_dropped, threads.max(st.sound_threads))
        })
    }

    /// Endpoint `id`'s receivers asked to identify themselves (`identify/1`): the one named
    /// `receiver`, or every one; how many were asked. `None`: no such endpoint published.
    pub(super) fn identify_receivers(
        &self,
        id: &str,
        receiver: Option<&str>,
        seconds: u32,
        tone: bool,
    ) -> Option<usize> {
        let out = self
            .live
            .lock_ok()
            .iter()
            .find(|l| l.id == id)
            .map(|l| l.out.clone())?;
        Some(out.identify_receivers(receiver, seconds, tone))
    }
}

/// What programs looking for a desk's endpoints find them by (§E.2.2's roles).
pub const ENDPOINT_ROLE: &str = "desk-endpoint/1";

impl Console {
    /// Who listens to the desk's outputs (§M.28): the desk's own output first (`None`),
    /// then each endpoint's by its id, each receiver with its name, what it is (a
    /// sound card, a program, another desk, ...; `other` when it doesn't say) and how the
    /// sound reaches it.
    pub fn listeners(&self) -> Vec<(Option<String>, Vec<Listener>)> {
        let mut all = vec![(None, self.shared.out.listeners())];
        all.extend(
            self.shared
                .endpoints
                .listeners()
                .into_iter()
                .map(|(id, l)| (Some(id), l)),
        );
        all
    }

    /// [`listeners`](Self::listeners) as the state shows them: `{"desk": [...], "<endpoint
    /// id>": [...]}`, each `{name, kind, transport}`.
    pub(super) fn listeners_state(&self) -> Value {
        let mut m = serde_json::Map::new();
        for (id, l) in self.listeners() {
            let l: Vec<Value> = l
                .iter()
                .map(|r| json!({"name": r.name, "kind": r.kind, "transport": r.transport}))
                .collect();
            m.insert(id.unwrap_or_else(|| "desk".into()), Value::Array(l));
        }
        Value::Object(m)
    }

    fn edit_endpoints(
        &self,
        f: impl FnMut(&mut Settings) -> Result<(), String>,
    ) -> Result<(), String> {
        change_settings(&self.shared, false, f)?;
        self.changed();
        Ok(())
    }

    /// `endpoint_add {name, outputs: [desk outputs from 1]}` → its `id`; or, in place of
    /// `outputs`, `bus: "main" | n`: the main mix or mix bus n, on the desk outputs the
    /// output patch has them on (two free ones patched to them when it has none).
    pub fn endpoint_add(&self, v: &Value) -> Result<String, String> {
        let name = endpoint_name(&v["name"])?;
        let bus = endpoint_bus(v.get("bus"))?;
        let outputs = match bus {
            Some(_) => Vec::new(),
            None => endpoint_outputs(&v["outputs"], self.shared.said.io().1)?,
        };
        let mut id = String::new();
        self.edit_endpoints(|s| {
            if s.endpoints.len() >= MAX_ENDPOINTS {
                return Err(format!("at most {MAX_ENDPOINTS} endpoints"));
            }
            // (Without case, as names on the network compare: "PA" and "pa" were one.)
            if s.endpoints
                .iter()
                .any(|e| e.name.eq_ignore_ascii_case(&name))
            {
                return Err(format!("an endpoint is already named {name:?}"));
            }
            let mut n = s.endpoints.len() + 1;
            while s.endpoints.iter().any(|e| e.id == format!("e{n}")) {
                n += 1;
            }
            id = format!("e{n}");
            let outputs = match bus {
                Some(j) => bus_outputs(s, j)?,
                None => outputs.clone(),
            };
            s.endpoints.push(crate::desk::Endpoint {
                id: id.clone(),
                name: name.clone(),
                outputs,
            });
            Ok(())
        })?;
        self.reconcile_endpoints();
        Ok(id)
    }

    /// `endpoint {id, name?, outputs? | bus?}` (`bus` as [`endpoint_add`](Self::endpoint_add)'s).
    pub fn endpoint(&self, v: &Value) -> Result<(), String> {
        let id = v["id"].as_str().ok_or("id: the endpoint")?.to_owned();
        let name = v.get("name").map(endpoint_name).transpose()?;
        let outs = match v.get("outputs") {
            Some(o) => Some(endpoint_outputs(o, self.shared.said.io().1)?),
            None => None,
        };
        let bus = endpoint_bus(v.get("bus"))?;
        self.edit_endpoints(|s| {
            if let Some(n) = &name
                && s.endpoints
                    .iter()
                    .any(|e| e.id != id && e.name.eq_ignore_ascii_case(n))
            {
                return Err(format!("an endpoint is already named {n:?}"));
            }
            let outs = match bus {
                Some(j) if s.endpoints.iter().any(|e| e.id == id) => Some(bus_outputs(s, j)?),
                _ => outs.clone(),
            };
            let e = s
                .endpoints
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or(format!("no endpoint {id:?}"))?;
            if let Some(n) = &name {
                e.name.clone_from(n);
            }
            if let Some(o) = outs {
                e.outputs = o;
            }
            Ok(())
        })?;
        self.reconcile_endpoints();
        Ok(())
    }

    /// `endpoint_remove {id}`.
    pub fn endpoint_remove(&self, v: &Value) -> Result<(), String> {
        let id = v["id"].as_str().ok_or("id: the endpoint")?.to_owned();
        self.edit_endpoints(|s| {
            let before = s.endpoints.len();
            s.endpoints.retain(|e| e.id != id);
            if s.endpoints.len() == before {
                return Err(format!("no endpoint {id:?}"));
            }
            Ok(())
        })?;
        self.reconcile_endpoints();
        Ok(())
    }

    /// The endpoints' outputs brought in line with the settings now.
    pub(super) fn reconcile_endpoints(&self) {
        reconcile(&self.shared);
    }
}

/// [`Endpoints::reconcile`] for the desk now.
pub(super) fn reconcile(sh: &Shared) {
    sh.endpoints
        .reconcile(&sh.cfg.name, &sh.said.settings(), sh.said.io().1);
}

fn endpoint_name(v: &Value) -> Result<String, String> {
    let n = v.as_str().map(str::trim).unwrap_or("");
    if n.is_empty() || n.chars().count() > 40 || n.chars().any(char::is_control) {
        return Err("name: 1 to 40 characters".into());
    }
    // Published as `<desk> <name>`, as the IEM flow is as `<desk> IEM` (names on the
    // network compare without case): two outputs under one name, a receiver could take
    // the PA's mix for the IEM's.
    if n.eq_ignore_ascii_case(super::iem_link::IEM_FLOW_NAME) {
        return Err(format!(
            "name: {n:?} is the desk's IEM flow's; another name"
        ));
    }
    Ok(n.to_owned())
}

/// An endpoint's `bus` field: the first of the two bus channels it names (the output
/// patch's `bus:J` numbers): `"main"` is 0, mix bus n is 2n. `None` when not given.
fn endpoint_bus(v: Option<&Value>) -> Result<Option<usize>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s == "main" => Ok(Some(0)),
        Some(n) => match n.as_u64() {
            Some(n) if (1..=crate::desk::AUX as u64).contains(&n) => Ok(Some(2 * n as usize)),
            _ => Err(format!("bus: \"main\", or 1 to {}", crate::desk::AUX)),
        },
    }
}

/// The two desk outputs (from 1) that carry bus channels `j` and `j + 1`: those the
/// output patch has them on, else free outputs patched to them now.
fn bus_outputs(s: &mut Settings, j: usize) -> Result<Vec<usize>, String> {
    let mut out = Vec::with_capacity(2);
    for bus in [j, j + 1] {
        let tap = format!("bus:{bus}");
        let at = match s.outputs.iter().position(|p| *p == tap) {
            Some(o) => o,
            None => {
                let free =
                    s.outputs.iter().position(String::is_empty).ok_or(
                        "no free desk output to put the bus on (the output patch is full)",
                    )?;
                s.outputs[free] = tap;
                free
            }
        };
        out.push(at + 1);
    }
    Ok(out)
}

fn endpoint_outputs(v: &Value, outputs: usize) -> Result<Vec<usize>, String> {
    let list = v
        .as_array()
        .ok_or("outputs: a list of desk outputs, from 1")?;
    let mut out = Vec::new();
    for o in list {
        let o = o
            .as_u64()
            .filter(|&o| o >= 1 && o as usize <= outputs)
            .ok_or(format!("outputs: 1 to {outputs}"))? as usize;
        if !out.contains(&o) {
            out.push(o);
        }
    }
    if out.is_empty() || out.len() > 64 {
        return Err("outputs: 1 to 64 of them".into());
    }
    Ok(out)
}

#[cfg(test)]
mod id_tests {
    use crate::desk::is_endpoint_id;

    /// Only `eN` ids are published; `desk` (the desk's own list in `listeners`) isn't.
    #[test]
    fn endpoint_ids() {
        for ok in ["e1", "e2", "e32", "e100"] {
            assert!(is_endpoint_id(ok), "{ok}");
        }
        for bad in ["desk", "e", "", "E1", "e1x", "x1", "e-1", " e1"] {
            assert!(!is_endpoint_id(bad), "{bad:?}");
        }
    }
}
