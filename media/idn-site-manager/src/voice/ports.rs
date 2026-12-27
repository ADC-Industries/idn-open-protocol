//! Voice's own ways in beside the Site Manager's HTTP port: its HTTPS port and IDN's link on
//! the site's door (§V.14), with the one certificate both present. What can't be had at the
//! start (the port another program's, the certificate's folder on a full disk) is tried again
//! until it is, told as an event ([`super::FAILED`]) once and once when it is over. (It was
//! tried once: handsets on the site's network stayed out until the Site Manager was started
//! again.)

use super::{FAILED, bind_tcp, trouble};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use idn_voice::{LinkName, Voice, VoiceLink};
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The wait before the next try, and the most it grows to.
const RETRY: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(60));

/// The certificate and its SHA-256 (`AA:BB:…`).
pub(super) type Certificate = (Arc<rustls::ServerConfig>, String);

/// Voice's certificate, made once in its folder `dir`.
pub(super) fn certificate(dir: &Path) -> io::Result<Certificate> {
    let (tls, fp) = idn_web::self_signed(dir, "IDN Site Manager (Voice)")?;
    let pin = idn_voice::model::cert_fingerprint_text(&fp)
        .ok_or_else(|| io::Error::other("the certificate's SHA-256 isn't one"))?;
    Ok((tls, pin))
}

/// What of them there is now.
#[derive(Default)]
pub(crate) struct Ports(Mutex<Now>);

#[derive(Default)]
struct Now {
    /// The HTTPS port served, and its certificate's SHA-256.
    https: Option<(u16, Option<String>)>,
    /// On the site's door: leaves it when dropped.
    link: Option<VoiceLink>,
    /// Why there is none of either, though asked for.
    https_error: Option<String>,
    link_error: Option<String>,
    /// Voice stops: nothing is opened any more.
    stopped: bool,
}

impl Ports {
    /// With this HTTPS port served.
    #[cfg(test)]
    pub(super) fn serving(https: Option<(u16, Option<String>)>) -> Arc<Ports> {
        Arc::new(Ports(Mutex::new(Now {
            https,
            ..Default::default()
        })))
    }

    /// The HTTPS port served now, and its certificate's SHA-256.
    pub(super) fn https(&self) -> Option<(u16, Option<String>)> {
        self.0.lock_ok().https.clone()
    }

    /// Why one of them isn't there now.
    pub(super) fn error(&self) -> Option<String> {
        let now = self.0.lock_ok();
        now.https_error.clone().or_else(|| now.link_error.clone())
    }

    /// The same as the health says it.
    pub(super) fn trouble(&self) -> Option<&'static str> {
        let now = self.0.lock_ok();
        match (&now.https_error, &now.link_error) {
            (Some(_), _) => Some(trouble::NO_HTTPS),
            (None, Some(_)) => Some(trouble::NO_LINK),
            (None, None) => None,
        }
    }

    /// Voice stops: off the door, and nothing opened from now on.
    pub(super) fn stop(&self) {
        let link = {
            let mut now = self.0.lock_ok();
            now.stopped = true;
            now.link.take()
        };
        drop(link);
    }
}

/// What opens them.
pub(super) struct Doors {
    pub(super) voice: Voice,
    /// Where the HTTPS port is to be; `None`: none.
    pub(super) https: Option<SocketAddr>,
    /// The site's door; `None`: no link.
    pub(super) door: Option<Arc<idn_nat::door::Door>>,
    /// The server name handsets send there.
    pub(super) name: LinkName,
    /// The certificate, once it could be made.
    pub(super) tls: Option<Certificate>,
    pub(super) rt: tokio::runtime::Handle,
    pub(super) log_name: Option<String>,
    pub(super) journal: Option<crate::journal::Journal>,
    pub(super) ports: Arc<Ports>,
}

impl Doors {
    /// Opens what is asked for; the rest tried again on Voice's runtime, with which it ends.
    pub(super) fn open(mut self) {
        // (A port just let go of by the program before is waited for a moment.)
        if self.look(true) {
            return;
        }
        let rt = self.rt.clone();
        rt.spawn(async move {
            let mut waits = Backoff::new(RETRY.0, RETRY.1);
            let mut doors = self;
            loop {
                tokio::time::sleep(waits.next()).await;
                // (The certificate is a file: off the runtime's threads.)
                let look = tokio::task::spawn_blocking(move || {
                    let done = doors.look(false);
                    (doors, done)
                });
                match look.await {
                    Ok((d, false)) => doors = d,
                    _ => return,
                }
            }
        });
    }

    /// One try at each that isn't there: whether all are, or Voice stops.
    fn look(&mut self, first: bool) -> bool {
        let (has_https, has_link) = {
            let now = self.ports.0.lock_ok();
            if now.stopped {
                return true;
            }
            (now.https.is_some(), now.link.is_some())
        };
        let mut made = Ok(());
        if self.tls.is_none() && (self.https.is_some() || self.door.is_some()) {
            made = certificate(&self.voice.cfg.dir).map(|c| self.tls = Some(c));
        }
        let made = made.map_err(|e| format!("its certificate: {e}"));
        if let Some(addr) = self.https.filter(|_| !has_https) {
            let r = made.clone().and_then(|()| self.serve_https(addr, first));
            self.told("https", r);
        }
        if let Some(door) = self.door.clone().filter(|_| !has_link) {
            let r = made.and_then(|()| self.serve_link(&door));
            self.told("link", r);
        }
        let now = self.ports.0.lock_ok();
        now.stopped
            || (now.https.is_some() || self.https.is_none())
                && (now.link.is_some() || self.door.is_none())
    }

    fn serve_https(&self, addr: SocketAddr, first: bool) -> Result<(), String> {
        let (tls, pin) = self.tls.clone().ok_or("no certificate")?;
        let bound = match first {
            true => crate::ports::bind_soon(|| bind_tcp(addr)),
            false => bind_tcp(addr),
        };
        // (Told before anybody can come in by it.)
        if self.voice.cert_sha256() != Some(pin.as_str()) {
            self.voice.set_cert_sha256(&pin);
        }
        let port = bound
            .and_then(|l| {
                let port = l.local_addr()?.port();
                let mut now = self.ports.0.lock_ok();
                if !now.stopped {
                    self.voice.serve_tls(l, tls, &self.rt)?;
                    now.https = Some((port, Some(pin.clone())));
                }
                Ok(port)
            })
            .map_err(|e| format!("{addr}: {e}"))?;
        self.say(&format!(
            "Voice over HTTPS on {} (certificate SHA-256 {pin})",
            SocketAddr::new(addr.ip(), port)
        ));
        Ok(())
    }

    fn serve_link(&self, door: &Arc<idn_nat::door::Door>) -> Result<(), String> {
        let (tls, pin) = self.tls.clone().ok_or("no certificate")?;
        let certs = tls.cert_resolver.clone();
        let link = self
            .voice
            .serve_link(door, certs, &pin, &self.name, &self.rt)
            .map_err(|e| e.to_string())?;
        let on = match &self.name {
            LinkName::Routed(site) => format!("the shared door as {site}"),
            _ => "the door".to_owned(),
        };
        let line = format!(
            "Voice over IDN's link on {on}, UDP {} (certificate SHA-256 {})",
            link.port(),
            link.cert_sha256()
        );
        {
            let mut now = self.ports.0.lock_ok();
            if now.stopped {
                drop(now);
                // (Stopped meanwhile: off the door again.)
                drop(link);
                return Ok(());
            }
            now.link = Some(link);
        }
        self.say(&line);
        Ok(())
    }

    /// How a try at `part` went: kept, and said when it is news.
    fn told(&self, part: &str, r: Result<(), String>) {
        let (what, instead) = match part {
            "https" => ("HTTPS", "handsets need the HTTP port's tunnel"),
            _ => ("link", "handsets use the WebSocket"),
        };
        let error = r.err();
        let was = {
            let mut now = self.ports.0.lock_ok();
            if now.stopped {
                return;
            }
            let kept = match part {
                "https" => &mut now.https_error,
                _ => &mut now.link_error,
            };
            let told = error.as_ref().map(|e| format!("{what} off: {e}"));
            std::mem::replace(kept, told)
        };
        let event = |level: &str, text: &str, fields: serde_json::Value| {
            if let Some(j) = &self.journal {
                j.emit(FAILED, level, text, fields);
            }
        };
        match &error {
            Some(e) => {
                if was.as_deref() != Some(&*format!("{what} off: {e}")) {
                    self.say(&format!(
                        "Voice's {what} off ({e}), tried again; {instead} until then"
                    ));
                }
                if was.is_none() {
                    event(
                        "error",
                        &format!("IDN Voice's {what} is off: {e}"),
                        serde_json::json!({"part": part, "error": e}),
                    );
                }
            }
            None if was.is_some() => event(
                "ok",
                &format!("IDN Voice's {what} is there again"),
                serde_json::json!({"part": part, "over": true}),
            ),
            None => {}
        }
    }

    fn say(&self, line: &str) {
        let line = format!("site manager: {line}");
        crate::link::server::log_as(self.log_name.as_deref(), &line);
    }
}
