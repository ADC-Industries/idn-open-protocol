//! The network side joined: the output, and with a Node the routable receiver whose lanes
//! feed the program's inputs.

use super::{Joined, Net};
use crate::Config;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{Output, OutputConfig, Publisher, PublisherConfig};
use idn_open_protocol::audio::{Follow, LaneConfig, RoutedLanes};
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
        let (input, lanes, desk) = (&self.input, &self.lanes, &self.desk);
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
                // Each route's lane lock to the Node, for its status and the Site Manager's.
                RoutedLanes::report_to(lanes, &rx);
                let (input, lanes2, latency) = (input.clone(), lanes.clone(), c.latency_ms);
                let (desk2, target2) = (desk.clone(), self.target_ms.clone());
                Some(
                    Router::start(n.clone(), rx, RouterConfig::default(), move |ev| {
                        match ev {
                            RouterEvent::Block(b) => {
                                // Its own, unless the site sets the receiver's (§A.12).
                                let want = b.latency_ms.unwrap_or(latency);
                                // The desk on this machine shares the program's clock (R.26):
                                // its sound needs only a buffer and a block of room.
                                // (Made at the driver's own latency all the same: a lane's
                                // first block is taken to the desk's right after.)
                                let near = desk2.want_ms.load(Ordering::Relaxed);
                                let held = if b.audio.via == "machine"
                                    && near > 0
                                    && b.latency_ms.is_none()
                                {
                                    want.min(near)
                                } else {
                                    want
                                };
                                RoutedLanes::play_in(&lanes2, &b, Follow::Held(held), || {
                                    Some(input.lock_ok().lane(&LaneConfig {
                                        latency_ms: want,
                                        max_correction_ppm: 1000.0,
                                        ..Default::default()
                                    }))
                                });
                                // A transmitter on this machine (shared memory): the desk,
                                // whose clock the program's buffers follow.
                                if b.audio.via == "machine" {
                                    desk2.arrived(
                                        b.tx,
                                        b.audio.channels.first().map_or(0, Vec::len),
                                        b.audio.header.sample_rate,
                                    );
                                }
                                // (The lanes held for the figure alone, after the push.)
                                let target = lanes2.lock_ok().target_ms();
                                target2.store(target, Ordering::Relaxed);
                            }
                            RouterEvent::Gone(tx) => {
                                let mut l = lanes2.lock_ok();
                                l.gone(tx);
                                target2.store(l.target_ms(), Ordering::Relaxed);
                                drop(l);
                                desk2.gone(tx);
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
