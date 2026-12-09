//! Remote access (idn-site-manager.md §SM.17.2): everything that makes the site reachable
//! from off site, as one setting a host shows on its own page and one status. The
//! forwarded address, hole punching (STUN), port mapping, the DDNS updater, the tunnel and
//! site media; the reach of each service through the door.

use super::*;
use crate::link::{ddns, tunnel};

/// The DDNS updater's setting (as `IDN_DDNS…` say it).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DdnsAccess {
    /// `dyndns2`, `cloudflare` or `duckdns`.
    pub provider: String,
    /// The names kept current.
    pub hosts: Vec<String>,
    /// dyndns2's server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// dyndns2's user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// The password or token: never given out (`token_set` says there is one); left out
    /// of a change, the one there is stays.
    #[serde(default, skip_serializing)]
    pub token: Option<String>,
    /// A token is set (read only).
    #[serde(default)]
    pub token_set: bool,
    /// How often the address is checked, seconds (`None`: the default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_s: Option<u64>,
    /// The names' IPv6 (`AAAA`) kept too.
    #[serde(default)]
    pub ipv6: bool,
}

/// The tunnel's setting (as `IDN_TUNNEL…` say it).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TunnelAccess {
    /// `token` (one made in Cloudflare's dashboard) or `quick` (a throwaway name).
    pub mode: String,
    /// The tunnel's token: never given out; left out of a change, the one there is stays.
    #[serde(default, skip_serializing)]
    pub token: Option<String>,
    /// A token is set (read only).
    #[serde(default)]
    pub token_set: bool,
    /// The public name a token tunnel serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// Everything that makes the site reachable from off site.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoteAccess {
    /// The door's `host:port` as forwarded on the router by hand (`None`: none).
    #[serde(default)]
    pub quic_public: Option<String>,
    /// STUN servers for hole punching (empty: no hole punching).
    #[serde(default)]
    pub stun: Vec<String>,
    /// Ask the router to forward the door's port (PCP, NAT-PMP, UPnP IGD).
    #[serde(default)]
    pub portmap: bool,
    /// The DDNS updater (`None`: off).
    #[serde(default)]
    pub ddns: Option<DdnsAccess>,
    /// The tunnel (`None`: off).
    #[serde(default)]
    pub tunnel: Option<TunnelAccess>,
    /// Remote sites' and off-site machines' media (§SM.17.1).
    #[serde(default)]
    pub site_media: SiteMedia,
}

/// DDNS and tunnel as set through the API, kept on the volume; once there, they take the
/// place of `IDN_DDNS…` and `IDN_TUNNEL…` (remote access saved through the API wins over
/// the start settings, idn-site-manager.md §SM.2.6).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct SavedRemote {
    #[serde(default)]
    ddns: Option<DdnsAccess>,
    #[serde(default)]
    tunnel: Option<TunnelAccess>,
}

/// The saved DDNS and tunnel tokens: a file of their own, readable by the service only
/// (the settings file holds no secrets).
const REMOTE_TOKENS: &str = "remote-tokens.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct RemoteTokens {
    #[serde(default)]
    ddns: Option<String>,
    #[serde(default)]
    tunnel: Option<String>,
}

impl SavedRemote {
    /// As saved, with the tokens from their file.
    fn with_tokens(&self, dir: &std::path::Path) -> SavedRemote {
        let t: RemoteTokens = idn_common::fsutil::load_json(&dir.join(REMOTE_TOKENS))
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut r = self.clone();
        if let Some(d) = r.ddns.as_mut() {
            d.token = t.ddns;
        }
        if let Some(x) = r.tunnel.as_mut() {
            x.token = t.tunnel;
        }
        r
    }
}

/// How a service is reached from off site.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reached {
    /// On the door's UDP port (forwarded, mapped or punched).
    Yes,
    /// Only over HTTPS (the tunnel or a proxy to the HTTP port), slower.
    ViaWebsocket,
    /// Not from off site.
    #[default]
    No,
}

/// Each service's reach from off site.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Services {
    pub machine_link: Reached,
    pub voice: Reached,
    pub site_media: Reached,
}

/// Site media's state in the reach status.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SiteMediaReach {
    pub on: bool,
    /// The gateway runs now.
    pub running: bool,
    /// What last went wrong.
    pub error: Option<String>,
}

impl DdnsAccess {
    fn settings(&self) -> io::Result<ddns::Settings> {
        let mut s = ddns::Settings::parse(
            Some(&self.provider),
            Some(&self.hosts.join(",")),
            self.server.as_deref(),
            self.user.as_deref(),
            self.token.as_deref(),
            self.check_s.map(|c| c.to_string()).as_deref(),
        )?
        .ok_or_else(|| {
            idn_common::err::invalid_input("ddns: provider dyndns2, cloudflare or duckdns")
        })?;
        s.ipv6 = self.ipv6;
        Ok(s)
    }

    /// As shown: the token left out.
    fn shown(&self) -> DdnsAccess {
        DdnsAccess {
            token_set: self.token.as_deref().is_some_and(|t| !t.is_empty()),
            token: None,
            ..self.clone()
        }
    }

    /// The start settings' updater (`IDN_DDNS…`, read once and checked by
    /// [`ddns::Settings::from_env`]) as this setting says it.
    fn of(d: &ddns::Settings) -> DdnsAccess {
        let (server, user) = match &d.provider {
            ddns::Provider::Dyndns2 { url, user } => (Some(url.clone()), Some(user.clone())),
            _ => (None, None),
        };
        DdnsAccess {
            provider: d.provider.name().to_owned(),
            hosts: d.hosts.clone(),
            server,
            user: user.filter(|u| !u.is_empty()),
            token: Some(d.token.clone()),
            token_set: false,
            check_s: Some(d.check.as_secs()),
            ipv6: d.ipv6,
        }
    }
}

impl TunnelAccess {
    fn settings(&self, http: SocketAddr) -> io::Result<tunnel::Settings> {
        tunnel::Settings::parse(
            Some(&self.mode),
            self.token.as_deref(),
            self.host.as_deref(),
            idn_common::switches::value("IDN_CLOUDFLARED").as_deref(),
            &http.to_string(),
        )?
        .ok_or_else(|| idn_common::err::invalid_input("tunnel: mode token or quick"))
    }

    fn shown(&self) -> TunnelAccess {
        TunnelAccess {
            token_set: self.token.as_deref().is_some_and(|t| !t.is_empty()),
            token: None,
            ..self.clone()
        }
    }

    /// The start settings' tunnel (`IDN_TUNNEL…`, read once and checked by
    /// [`tunnel::Settings::from_env`]) as this setting says it.
    fn of(t: &tunnel::Settings) -> TunnelAccess {
        let (token, host) = match &t.mode {
            tunnel::Mode::Token { token, host } => (Some(token.clone()), host.clone()),
            tunnel::Mode::Quick => (None, None),
        };
        TunnelAccess {
            mode: t.mode.name().to_owned(),
            token,
            token_set: false,
            host,
        }
    }
}

impl SiteManager {
    /// The remote access setting now (tokens left out).
    pub fn remote_access(&self) -> RemoteAccess {
        let s = load_settings(&self.0.cfg.data_dir);
        let r = self.reach();
        let (ddns, tunnel) = self.remote_saved_or_env(&s);
        RemoteAccess {
            quic_public: r.public.clone(),
            stun: r.stun.clone(),
            portmap: r.portmap,
            ddns: ddns.as_ref().map(DdnsAccess::shown),
            tunnel: tunnel.as_ref().map(TunnelAccess::shown),
            site_media: s.site_media.clone().unwrap_or_default(),
        }
    }

    /// Changes the remote access setting as a whole (checked first: nothing changes when
    /// any part is wrong), kept on the volume; each part takes effect at once. A DDNS or
    /// tunnel token left out keeps the one there is.
    pub fn set_remote_access(&self, mut ra: RemoteAccess) -> io::Result<()> {
        let saved = load_settings(&self.0.cfg.data_dir);
        let (old_ddns, old_tunnel) = self.remote_saved_or_env(&saved);
        // A DDNS token left out is kept only for the same provider, server and user: one
        // given for another provider, or sent to another server, would give it out.
        if let Some(d) = ra.ddns.as_mut()
            && d.token.is_none()
        {
            d.token = old_ddns
                .filter(|o| o.provider == d.provider && o.server == d.server && o.user == d.user)
                .and_then(|o| o.token);
        }
        if let Some(t) = ra.tunnel.as_mut()
            && t.token.is_none()
        {
            t.token = old_tunnel.and_then(|o| o.token);
        }
        // Checked, all of it.
        let ddns = ra.ddns.as_ref().map(DdnsAccess::settings).transpose()?;
        let http = self
            .0
            .cfg
            .http
            .unwrap_or_else(|| ([127, 0, 0, 1], idn_common::ports::SITE_MANAGER_HTTP).into());
        let tunnel = ra.tunnel.as_ref().map(|t| t.settings(http)).transpose()?;
        ra.site_media.check()?;
        if let Some(p) = ra
            .quic_public
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            && !idn_nat::punch::valid_public(p)
        {
            return Err(idn_common::err::invalid_input(
                "quic_public: a host:port, as forwarded on the router",
            ));
        }
        // Then applied.
        self.set_quic_public(ra.quic_public.as_deref())?;
        self.set_stun_servers(&ra.stun)?;
        self.set_portmap(ra.portmap)?;
        let t = RemoteTokens {
            ddns: ra.ddns.as_ref().and_then(|d| d.token.clone()),
            tunnel: ra.tunnel.as_ref().and_then(|t| t.token.clone()),
        };
        idn_common::fsutil::write_private(
            &self.0.cfg.data_dir.join(REMOTE_TOKENS),
            &serde_json::to_vec(&t).unwrap_or_default(),
        )?;
        let mut s = load_settings(&self.0.cfg.data_dir);
        s.remote = Some(SavedRemote {
            ddns: ra.ddns.clone(),
            tunnel: ra.tunnel.clone(),
        });
        self.save_settings(&s)?;
        if s.site_media.as_ref() != Some(&ra.site_media) {
            self.set_site_media(ra.site_media)?;
        }
        self.run_ddns(ddns);
        self.run_tunnel(tunnel);
        Ok(())
    }

    /// DDNS and tunnel as saved through the API, else as the start settings say (the API's
    /// win, §SM.2.6).
    fn remote_saved_or_env(&self, s: &SiteSettings) -> (Option<DdnsAccess>, Option<TunnelAccess>) {
        match s
            .remote
            .as_ref()
            .map(|r| r.with_tokens(&self.0.cfg.data_dir))
        {
            Some(r) => (r.ddns, r.tunnel),
            None => (
                self.0.cfg.ddns.as_ref().map(DdnsAccess::of),
                self.0.cfg.tunnel.as_ref().map(TunnelAccess::of),
            ),
        }
    }

    /// The DDNS and tunnel settings to start with: the API's saved ones over the start
    /// settings'. A saved one that no longer reads (a provider gone) is logged and off.
    pub(super) fn remote_at_start(&self) -> (Option<ddns::Settings>, Option<tunnel::Settings>) {
        let s = load_settings(&self.0.cfg.data_dir);
        let Some(r) = s.remote.map(|r| r.with_tokens(&self.0.cfg.data_dir)) else {
            return (self.0.cfg.ddns.clone(), self.0.cfg.tunnel.clone());
        };
        let http = self
            .0
            .cfg
            .http
            .unwrap_or_else(|| ([127, 0, 0, 1], idn_common::ports::SITE_MANAGER_HTTP).into());
        let d = r.ddns.as_ref().and_then(|d| {
            d.settings()
                .inspect_err(|e| idn_open_protocol::log::log(&format!("ddns: {e}")))
                .ok()
        });
        let t = r.tunnel.as_ref().and_then(|t| {
            t.settings(http)
                .inspect_err(|e| idn_open_protocol::log::log(&format!("tunnel: {e}")))
                .ok()
        });
        (d, t)
    }

    /// Runs the DDNS updater with `d` in place of the one running (`None`: off).
    pub(super) fn run_ddns(&self, d: Option<ddns::Settings>) {
        if let Some(t) = self.0.ddns_task.lock_ok().take() {
            t.abort();
        }
        *self.0.ddns.lock_ok() = None;
        let Some(d) = d else {
            return;
        };
        let me = std::sync::Arc::downgrade(&self.0);
        let h = self.0.rt.spawn(crate::link::ddns::run(
            d,
            self.0.cfg.data_dir.clone(),
            self.0.ddns.clone(),
            move || {
                me.upgrade()
                    .map(|s| s.reach.lock_ok().stun.clone())
                    .unwrap_or_default()
            },
        ));
        *self.0.ddns_task.lock_ok() = Some(h.abort_handle());
        self.keep_task(h);
    }

    /// Runs the tunnel with `t` in place of the one running (`None`: off; its address no
    /// longer given to machines).
    pub(super) fn run_tunnel(&self, t: Option<tunnel::Settings>) {
        if let Some(h) = self.0.tunnel_task.lock_ok().take() {
            h.abort();
        }
        *self.0.tunnel.lock_ok() = None;
        let Some(t) = t else {
            if self.0.tunnel_url.lock_ok().take().is_some() {
                let me = self.clone();
                self.0
                    .rt
                    .spawn(async move { me.push_site_settings().await });
            }
            return;
        };
        // A quick tunnel's name changes at each start, and its machines' links end with
        // the old one: without an address of their own they can't learn the new.
        if t.mode == tunnel::Mode::Quick && self.0.cfg.public_urls.is_empty() {
            idn_open_protocol::log::log(
                "tunnel: warning: machines joined through a quick tunnel lose it at its next start: set IDN_PUBLIC_URLS or use a token tunnel",
            );
        }
        let me = std::sync::Arc::downgrade(&self.0);
        let h = self.0.rt.spawn(crate::link::tunnel::run(
            t,
            self.0.tunnel.clone(),
            move |a| {
                if let Some(s) = me.upgrade() {
                    SiteManager(s).set_tunnel_url(a);
                }
            },
        ));
        *self.0.tunnel_task.lock_ok() = Some(h.abort_handle());
        self.keep_task(h);
    }

    /// Each service's reach from off site now.
    pub(super) fn services_reach(&self, r: &Reach) -> Services {
        let door: Vec<&'static str> = self
            .0
            .door
            .lock_ok()
            .as_ref()
            .map(|d| d.services())
            .unwrap_or_default();
        let outside = r.quic && (r.public.is_some() || r.mapped.is_some() || r.learned.is_some());
        let websocket = self.0.tunnel_url.lock_ok().is_some()
            || self
                .public_urls()
                .iter()
                .any(|u| u.starts_with("wss://") || u.starts_with("ws://"));
        let of = |on_door: bool| match (on_door && outside, websocket) {
            (true, _) => Reached::Yes,
            (false, true) => Reached::ViaWebsocket,
            (false, false) => Reached::No,
        };
        let link = of(door.contains(&"machine link"));
        let media_on = self.site_media().on;
        Services {
            machine_link: link,
            voice: of(door.contains(&"voice")),
            // On the machine link: as it is, when the gateway runs.
            site_media: if media_on && self.0.gateway.lock_ok().error.is_none() {
                link
            } else {
                Reached::No
            },
        }
    }
}
