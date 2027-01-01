//! The machine's IDN Node, which may answer only after the service started (both start at
//! boot, in any order): the site's tokens and the media folder come with it.

use super::Service;
use crate::commands::{NODE_AGAIN, NODE_AGAIN_MOST};
use idn_common::backoff::Backoff;
use idn_open_protocol::node::Node;
use idn_open_protocol::node::folders::OwnFolder;
use std::io::{Error, ErrorKind};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// How often a Node that refuses this program is asked again: that changes only by hand,
/// and each try is a line in its log.
const REFUSED_AGAIN: Duration = Duration::from_secs(60);

/// The Node, once it answered.
#[derive(Clone, Default)]
pub(super) struct TheNode(Arc<OnceLock<Arc<Node>>>);

impl TheNode {
    /// The check of the site's tokens: every one is refused until the Node is there.
    pub(super) fn tokens(&self) -> Arc<idn_web::TokenCheck> {
        let node = self.0.clone();
        idn_web::TokenCheck::builder("display")
            .membership(move || node.get().map(|n| n.enrollment().clone()))
            .build()
    }

    /// Connects to it and hands the service what comes with it (what of that it has
    /// already isn't asked again).
    fn reach(&self, svc: &Service) -> std::io::Result<()> {
        let node = match self.0.get() {
            Some(n) => n,
            None => {
                let n = Arc::new(Node::connect("idn-display-service")?);
                // What the service has for the machine's cloud backup.
                n.keep_telling_folders(vec![OwnFolder::settings("display", svc.dir())]);
                // Failure events to the Site Manager's log through it (§N.41).
                svc.log.to_node(n.clone());
                self.0.get_or_init(|| n)
            }
        };
        svc.set_media(Some(node.media_dir()?));
        Ok(())
    }

    /// Reaches it now, or else on a thread of its own as soon as it answers.
    pub(super) fn find(&self, svc: &Arc<Service>) {
        let Err(e) = self.reach(svc) else {
            return;
        };
        let mut said = self.why_not(&e);
        idn_common::err_line!("idn-display: {said}; tried again until it answers");
        let (me, svc) = (self.clone(), Arc::downgrade(svc));
        let mut waits = Backoff::new(NODE_AGAIN, NODE_AGAIN_MOST);
        let mut wait = again(&e, &mut waits);
        let started = std::thread::Builder::new()
            .name("idn-display-node".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(wait);
                    let Some(svc) = svc.upgrade() else { return };
                    match me.reach(&svc) {
                        Ok(()) => {
                            idn_common::err_line!(
                                "idn-display: this computer's IDN Node answers: the site's tokens and the media folder from now on"
                            );
                            return;
                        }
                        Err(e) => {
                            wait = again(&e, &mut waits);
                            let now = me.why_not(&e);
                            if now != said {
                                idn_common::err_line!("idn-display: {now}");
                                said = now;
                            }
                        }
                    }
                }
            });
        if let Err(e) = started {
            idn_common::err_line!("idn-display: the IDN Node isn't looked for ({e})");
        }
    }

    /// What the service is without after a try that failed with `e`.
    fn why_not(&self, e: &Error) -> String {
        match self.0.get() {
            None => format!(
                "no IDN Node ({e}): no site tokens, the API on this machine only, no media folder"
            ),
            Some(_) => format!("the IDN Node didn't tell its media folder ({e})"),
        }
    }
}

/// The wait before the next try after `e`.
fn again(e: &Error, waits: &mut Backoff) -> Duration {
    match e.kind() {
        ErrorKind::Unsupported | ErrorKind::PermissionDenied => REFUSED_AGAIN,
        _ => waits.next(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Node not running is looked for often at first; one that refuses this program,
    /// rarely.
    #[test]
    fn a_refusing_node_is_asked_rarely() {
        let mut waits = Backoff::new(NODE_AGAIN, NODE_AGAIN_MOST);
        let gone = Error::new(ErrorKind::NotFound, "no IDN Node");
        let blocked = Error::new(ErrorKind::Unsupported, "IDN Node refused: blocked");
        assert_eq!(again(&gone, &mut waits), NODE_AGAIN);
        assert_eq!(again(&blocked, &mut waits), REFUSED_AGAIN);
        assert!(again(&gone, &mut waits) > NODE_AGAIN);
        for _ in 0..10 {
            assert!(again(&gone, &mut waits) <= NODE_AGAIN_MOST);
        }
    }

    /// Without the Node no token can be checked, and what is missing is said.
    #[test]
    fn no_tokens_before_the_node() {
        let node = TheNode::default();
        assert!(!node.tokens().available());
        let e = Error::new(ErrorKind::NotFound, "no IDN Node");
        assert!(node.why_not(&e).contains("no site tokens"));
    }
}
