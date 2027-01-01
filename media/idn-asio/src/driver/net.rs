//! The network side joined: the output, and with a Node the routable receiver that
//! feeds the program's inputs.

use super::routed::delay_mode;
use super::{Joined, Net};
use crate::Config;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{Output, OutputConfig, Publisher, PublisherConfig};
use idn_open_protocol::node::Node;
use idn_open_protocol::node::routing::{AudioReceiver, Router, RouterConfig, RouterEvent};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

impl Net {
    /// The output and, with a Node, the routable receiver, for a driver set up as `c`; what
    /// the program runs already takes them from then on. `Ok(false)`: `ends` was set
    /// meanwhile (the driver closed), and nothing of it stays on the network.
    pub(super) fn join(
        &self,
        c: &Config,
        node: Option<Arc<Node>>,
        mdns: Option<bool>,
        ends: &AtomicBool,
    ) -> Result<bool, String> {
        let publisher = Publisher::new(PublisherConfig {
            secure: node.as_ref().map(|n| n.secure_config()),
            mdns,
            ..Default::default()
        })
        .map_err(|e| format!("IDN: {e}"))?;
        let out = (c.outputs > 0)
            .then(|| {
                Output::new(
                    &publisher,
                    OutputConfig {
                        audio_labels: (1..=c.outputs).map(|i| format!("Out {i}")).collect(),
                        ..OutputConfig::new(&c.name)
                    },
                )
            })
            .transpose()
            .map_err(|e| format!("IDN output: {e}"))?;
        let router = match (&node, c.inputs) {
            (Some(n), k) if k > 0 => {
                let labels: Vec<String> = (1..=k).map(|i| format!("In {i}")).collect();
                let rx = Arc::new(
                    AudioReceiver::register_as(
                        n,
                        &c.name,
                        k,
                        &labels,
                        idn_open_protocol::node::routing::ReceiverKind::AsioDriver,
                    )
                    .map_err(|e| format!("IDN inputs: {e}"))?,
                );
                // Each route's playout to the Node, for its status and the Site Manager's,
                // with the inputs' need to the site.
                let routed = self.routed.clone();
                routed.report_to(&rx);
                let own = c.latency_by_hand.then_some(c.latency_ms);
                let desk = self.desk.clone();
                Some(
                    Router::start(n.clone(), rx, RouterConfig::default(), move |ev| {
                        match ev {
                            RouterEvent::Block(b) => {
                                // Its own delay, unless the site sets the receiver's (§A.12).
                                routed.arrived(&b, delay_mode(b.latency_ms, own));
                                // A transmitter on this machine (shared memory): the desk,
                                // whose clock the program's buffers follow.
                                if b.audio.via == "machine" {
                                    desk.arrived(
                                        b.tx,
                                        b.audio.channels.first().map_or(0, Vec::len),
                                        b.audio.header.sample_rate,
                                    );
                                }
                            }
                            RouterEvent::Connected(tx) => routed.connected(tx),
                            RouterEvent::Gone(tx) => {
                                routed.gone(tx);
                                desk.gone(tx);
                            }
                            // Identify (not announced: this router leaves `identify` off) and later events.
                            _ => {}
                        }
                    })
                    .map_err(|e| format!("IDN inputs: {e}"))?,
                )
            }
            _ => None,
        };
        // (Looked at under the lock `Driver::end_wait` sets it under: a driver closed before
        // this keeps nothing, one closed after it lets go of all this itself.)
        let mut addr = self.out_addr.lock_ok();
        if ends.load(Ordering::Relaxed) {
            drop(addr);
            return Ok(false);
        }
        *addr = out.as_ref().map(|o| (o.name().to_owned(), o.port()));
        *self.out.lock_ok() = out;
        *self.joined.lock_ok() = Some(Joined {
            _publisher: publisher,
            _router: router,
        });
        Ok(true)
    }
}
