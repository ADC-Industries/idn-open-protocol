//! Remote access (idn-site-manager.md §SM.17.2): everything that makes the site reachable
//! from off site, as one setting a host shows on its own page and one status. The
//! forwarded address, hole punching (STUN), port mapping, the DDNS updater, the tunnel and
//! site media; the reach of each service through the door.

use super::*;
use crate::link::{ddns, tunnel};
use crate::saved::{Kept, read_kept, unread};

/// The DDNS updater's setting (as `IDN_DDNS…` say it).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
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

impl std::fmt::Debug for DdnsAccess {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            provider,
            hosts,
            server,
            user,
            token: _,
            token_set,
            check_s,
            ipv6,
        } = self;
        f.debug_struct("DdnsAccess")
            .field("provider", provider)
            .field("hosts", hosts)
            .field("server", server)
            .field("user", user)
            .field("token", &idn_common::secret::hidden(&self.token))
            .field("token_set", token_set)
            .field("check_s", check_s)
            .field("ipv6", ipv6)
            .finish()
    }
}

/// The tunnel's setting (as `IDN_TUNNEL…` say it).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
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

impl std::fmt::Debug for TunnelAccess {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            mode,
            token: _,
            token_set,
            host,
        } = self;
        f.debug_struct("TunnelAccess")
            .field("mode", mode)
            .field("token", &idn_common::secret::hidden(&self.token))
            .field("token_set", token_set)
            .field("host", host)
            .finish()
    }
}

/// Everything that makes the site reachable from off site.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoteAccess {
    /// The door's public `host:port` addresses (forwarded on the router by hand, a VPN's),
    /// in the order machines try them, at most 8 (empty: none).
    #[serde(default)]
    pub quic_public: Vec<String>,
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
    /// Why the saved DDNS and tunnel tokens can't be read now (read only): whether one is
    /// set isn't known then, and a change is refused. Or why one of them isn't used (it was
    /// given for other settings): saved again with its token, it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_error: Option<String>,
}

/// DDNS and tunnel as set through the API, kept with the link's settings (their tokens in
/// [`REMOTE_TOKENS`]); once there, they take the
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
    /// The provider, server and user the DDNS token was given for, and the tunnel's mode and
    /// name: beside other settings (the change that gave it was cut off before they were
    /// kept) a token isn't used. (It went to the provider set before.) Not in the file:
    /// taken as this site's settings'.
    #[serde(default)]
    ddns_for: Option<(String, Option<String>, Option<String>)>,
    #[serde(default)]
    tunnel_for: Option<(String, Option<String>)>,
}

impl RemoteTokens {
    /// The tokens of `ddns` and `tunnel`, with what each is for.
    fn of(ddns: Option<&DdnsAccess>, tunnel: Option<&TunnelAccess>) -> RemoteTokens {
        RemoteTokens {
            ddns: ddns.and_then(|d| d.token.clone()),
            tunnel: tunnel.and_then(|t| t.token.clone()),
            ddns_for: ddns.map(ddns_goes_to),
            tunnel_for: tunnel.map(tunnel_goes_to),
        }
    }

    /// The DDNS token when it is `d`'s.
    fn ddns_of(&self, d: &DdnsAccess) -> Option<&String> {
        let its = self.ddns_for.as_ref().is_none_or(|f| *f == ddns_goes_to(d));
        self.ddns.as_ref().filter(|_| its)
    }

    /// The tunnel's token when it is `t`'s.
    fn tunnel_of(&self, t: &TunnelAccess) -> Option<&String> {
        let its = self
            .tunnel_for
            .as_ref()
            .is_none_or(|f| *f == tunnel_goes_to(t));
        self.tunnel.as_ref().filter(|_| its)
    }

    /// Why a token of these isn't used with the settings `r`, for people; `None`: each is.
    fn misfit(&self, r: &SavedRemote) -> Option<String> {
        let ddns = r.ddns.as_ref();
        let tunnel = r.tunnel.as_ref();
        let what = if self.ddns.is_some() && ddns.is_some_and(|d| self.ddns_of(d).is_none()) {
            "DDNS"
        } else if self.tunnel.is_some() && tunnel.is_some_and(|t| self.tunnel_of(t).is_none()) {
            "tunnel"
        } else {
            return None;
        };
        Some(format!(
            "the {what} token saved was given for other settings (a change was cut off): it \
             isn't used; save remote access again with its token"
        ))
    }
}

/// Where the DDNS token of `d` goes.
fn ddns_goes_to(d: &DdnsAccess) -> (String, Option<String>, Option<String>) {
    (d.provider.clone(), d.server.clone(), d.user.clone())
}

/// What the tunnel token of `t` is for.
fn tunnel_goes_to(t: &TunnelAccess) -> (String, Option<String>) {
    (t.mode.clone(), t.host.clone())
}

/// The tokens in the state folder `dir` (none saved: none). The error: they can't be read
/// now, and stay as they are (they were moved away without a word, and DDNS and the tunnel
/// were off from the next start).
fn read_tokens(dir: &std::path::Path, log_name: Option<&str>) -> io::Result<RemoteTokens> {
    match read_kept(&dir.join(REMOTE_TOKENS), |b| serde_json::from_slice(b).ok()) {
        Kept::Read(t) => Ok(t.unwrap_or_default()),
        Kept::Damaged(why) => {
            log_as(
                log_name,
                &format!("site manager: the remote access tokens: {why}"),
            );
            Ok(RemoteTokens::default())
        }
        Kept::Unread(why) => {
            let no = unread(&format!("the remote access tokens: {why}"));
            Err(no.code.io(no.text))
        }
    }
}

impl SavedRemote {
    /// As saved, with those of the tokens `t` that are for them.
    fn with_tokens(&self, t: RemoteTokens) -> SavedRemote {
        let mut r = self.clone();
        if let Some(d) = r.ddns.as_mut() {
            d.token = t.ddns_of(d).cloned();
        }
        if let Some(x) = r.tunnel.as_mut() {
            x.token = t.tunnel_of(x).cloned();
        }
        r
    }
}

/// One change of the remote access setting at a time, from the tokens there are read to the
/// change taken up: two at once kept one's tokens beside the other's settings, and a token
/// then went to another provider.
static CHANGING: Mutex<()> = Mutex::new(());

/// How long after a start that couldn't read the tokens they are tried again, and again.
const TOKENS_AGAIN: Duration = Duration::from_secs(10);

/// How a service is reached from off site.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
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
    /// The tunnel to run for this setting. `program`: where the host said `cloudflared`
    /// is ([`OffSite::cloudflared`], else its start settings' tunnel's); none said:
    /// `IDN_CLOUDFLARED`, else looked for.
    fn settings(
        &self,
        http: SocketAddr,
        program: Option<&std::path::Path>,
    ) -> io::Result<tunnel::Settings> {
        let mut s = tunnel::Settings::parse(
            Some(&self.mode),
            self.token.as_deref(),
            self.host.as_deref(),
            idn_common::switches::value("IDN_CLOUDFLARED").as_deref(),
            &http.to_string(),
        )?
        .ok_or_else(|| idn_common::err::invalid_input("tunnel: mode token or quick"))?;
        if let Some(p) = program {
            s.program = Some(p.to_owned());
        }
        Ok(s)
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
    /// Where the host said `cloudflared` is: [`OffSite::cloudflared`], else its start
    /// settings' tunnel's program.
    fn cloudflared(&self) -> Option<&std::path::Path> {
        let cfg = &self.0.cfg;
        cfg.off_site.cloudflared.as_deref().or_else(|| {
            cfg.off_site
                .tunnel
                .as_ref()
                .and_then(|t| t.program.as_deref())
        })
    }

    /// The remote access setting now (tokens left out).
    pub fn remote_access(&self) -> RemoteAccess {
        let s = self.saved_settings();
        let r = self.reach();
        let ((ddns, tunnel), tokens_error) = match self.remote_saved_or_env(&s) {
            Ok(r) => (r, self.tokens_misfit(&s)),
            // (The settings all the same, without the tokens.)
            Err(e) => {
                let r = s.remote.clone().unwrap_or_default();
                ((r.ddns, r.tunnel), Some(e.to_string()))
            }
        };
        RemoteAccess {
            quic_public: r.public.clone(),
            stun: r.stun.clone(),
            portmap: r.portmap,
            ddns: ddns.as_ref().map(DdnsAccess::shown),
            tunnel: tunnel.as_ref().map(TunnelAccess::shown),
            site_media: s.site_media.clone().unwrap_or_default(),
            tokens_error,
        }
    }

    /// Changes the remote access setting as a whole (checked first: nothing changes when
    /// any part is wrong), kept in one write of the settings to the site's store (the
    /// tokens in their own private file first); each part takes effect at once, once kept.
    /// A DDNS or tunnel token left out keeps the one there is; while those can't be read, any
    /// change is refused. (It was applied part by
    /// part: a write error half way left some parts changed and the caller told it failed.)
    pub fn set_remote_access(&self, mut ra: RemoteAccess) -> io::Result<()> {
        let _one = CHANGING.lock_ok();
        let saved = self.saved_settings();
        let (old_ddns, old_tunnel) = self.remote_saved_or_env(&saved)?;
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
            .listen
            .http
            .unwrap_or_else(|| ([127, 0, 0, 1], idn_common::ports::SITE_MANAGER_HTTP).into());
        let tunnel = ra
            .tunnel
            .as_ref()
            .map(|t| t.settings(http, self.cloudflared()))
            .transpose()?;
        ra.site_media.check()?;
        let public = machine_links::quic_public_checked(&ra.quic_public)?;
        let stun = machine_links::stun_checked(&ra.stun)?;
        // On a door several sites share these three are the door's: the same as shown
        // pass (a page sends back what it read), a change is refused.
        let shared = self.door_is_shared();
        if shared {
            let now = self.reach_core();
            if public != now.public || stun != now.stun || ra.portmap != now.portmap {
                return Err(shared_door_refusal());
            }
        }
        // Then kept: the tokens (their own private file), then the settings in one write.
        // The settings not written, the tokens before are put back: a token never stays
        // beside settings it wasn't given for.
        let tokens_at = self.0.cfg.data_dir.join(REMOTE_TOKENS);
        let tokens_before = match std::fs::read(&tokens_at) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            // (They couldn't be put back.)
            Err(e) => {
                let no = unread(&format!("{}: {e}", tokens_at.display()));
                return Err(no.code.io(no.text));
            }
        };
        let t = RemoteTokens::of(ra.ddns.as_ref(), ra.tunnel.as_ref());
        idn_common::fsutil::write_private(&tokens_at, &serde_json::to_vec(&t).unwrap_or_default())?;
        let mut media_changed = false;
        let kept = self.update_settings(|s| {
            if !shared {
                s.quic_public = Some(public.clone());
                s.stun = Some(stun.clone());
                s.portmap = Some(ra.portmap);
            }
            s.remote = Some(SavedRemote {
                ddns: ra.ddns.clone(),
                tunnel: ra.tunnel.clone(),
            });
            media_changed = s.site_media.as_ref() != Some(&ra.site_media);
            s.site_media = Some(ra.site_media.clone());
        });
        if let Err(e) = kept {
            let back = match &tokens_before {
                Some(b) => idn_common::fsutil::write_private(&tokens_at, b),
                None => std::fs::remove_file(&tokens_at),
            };
            if let Err(b) = back {
                self.log(&format!(
                    "site manager: the remote access tokens not put back: {b}"
                ));
            }
            return Err(e);
        }
        // Then taken up, all of it (nothing here can fail).
        if !shared {
            self.quic_public_now(public);
            self.stun_servers_now(stun);
            self.portmap_now(ra.portmap);
        }
        if media_changed {
            self.0.site_media_now.notify_one();
        }
        self.run_ddns(ddns);
        self.run_tunnel(tunnel);
        Ok(())
    }

    /// Why a saved token isn't used ([`RemoteTokens::misfit`]).
    fn tokens_misfit(&self, s: &SavedSettings) -> Option<String> {
        let cfg = &self.0.cfg;
        let t = read_tokens(&cfg.data_dir, cfg.log_name.as_deref()).ok()?;
        t.misfit(s.remote.as_ref()?)
    }

    /// DDNS and tunnel as saved through the API, else as the start settings say (the API's
    /// win, §SM.2.6). The error: saved, and their tokens can't be read now.
    fn remote_saved_or_env(
        &self,
        s: &SavedSettings,
    ) -> io::Result<(Option<DdnsAccess>, Option<TunnelAccess>)> {
        let cfg = &self.0.cfg;
        Ok(match &s.remote {
            Some(r) => {
                let r = r.with_tokens(read_tokens(&cfg.data_dir, cfg.log_name.as_deref())?);
                (r.ddns, r.tunnel)
            }
            None => (
                cfg.off_site.ddns.as_ref().map(DdnsAccess::of),
                cfg.off_site.tunnel.as_ref().map(TunnelAccess::of),
            ),
        })
    }

    /// The start settings' DDNS updater and tunnel taken into the saved settings, once:
    /// at the first start that has either while none has been saved.
    /// From then on they are the API's, as if set there: shown, changed and switched off
    /// there, and a save of another part keeps them (the API's page sends back what it
    /// read). Before, they ran only while nothing was saved and were kept nowhere: the
    /// first save of anything else, sent without them, switched them off. The tokens go to their private file first, as when set through the API;
    /// not kept (a write error), they run from the start settings this once, and the next
    /// start tries again.
    fn import_remote_once(&self) {
        let cfg = &self.0.cfg;
        let (ddns, tunnel) = (
            cfg.off_site.ddns.as_ref().map(DdnsAccess::of),
            cfg.off_site.tunnel.as_ref().map(TunnelAccess::of),
        );
        let tokens = RemoteTokens::of(ddns.as_ref(), tunnel.as_ref());
        let kept = idn_common::fsutil::write_private(
            &cfg.data_dir.join(REMOTE_TOKENS),
            &serde_json::to_vec(&tokens).unwrap_or_default(),
        )
        .and_then(|()| {
            self.update_settings(|s| {
                if s.remote.is_none() {
                    s.remote = Some(SavedRemote {
                        ddns: ddns.clone(),
                        tunnel: tunnel.clone(),
                    });
                }
            })
        });
        self.log(&match kept {
            Ok(_) => format!(
                "site manager: remote access: the start settings'{}{} taken into the saved \
                 settings, once: changed through the API from here on (IDN_DDNS…, \
                 IDN_TUNNEL… are no longer read for them)",
                if ddns.is_some() { " DDNS updater" } else { "" },
                match (ddns.is_some(), tunnel.is_some()) {
                    (true, true) => " and tunnel",
                    (false, true) => " tunnel",
                    _ => "",
                },
            ),
            Err(e) => format!(
                "site manager: remote access: the start settings' DDNS updater and tunnel \
                 not taken into the saved settings ({e}): run from the start settings \
                 this once"
            ),
        });
    }

    /// The DDNS and tunnel settings to start with: the saved ones; none saved yet, the
    /// start settings', taken into the saved settings first
    /// ([`import_remote_once`](Self::import_remote_once)). A saved one that no longer reads
    /// (a provider gone) is logged and off. With tokens that can't be read now neither runs
    /// yet: tried again every [`TOKENS_AGAIN`] until they can.
    pub(super) fn remote_at_start(&self) -> (Option<ddns::Settings>, Option<tunnel::Settings>) {
        let cfg = &self.0.cfg;
        if self.saved_settings().remote.is_none()
            && (cfg.off_site.ddns.is_some() || cfg.off_site.tunnel.is_some())
        {
            self.import_remote_once();
        }
        if self.saved_settings().remote.is_none() {
            return (cfg.off_site.ddns.clone(), cfg.off_site.tunnel.clone());
        }
        self.saved_remote().unwrap_or_else(|e| {
            self.log(&format!(
                "site manager: remote access: DDNS and the tunnel wait for their tokens: {e}"
            ));
            self.keep_task(self.0.rt.spawn(self.clone().remote_when_read()));
            (None, None)
        })
    }

    /// The saved DDNS and tunnel taken up once their tokens can be read, after a start that
    /// couldn't read them.
    async fn remote_when_read(self) {
        loop {
            tokio::time::sleep(TOKENS_AGAIN).await;
            let me = self.clone();
            // (The read tries again a few times, waiting in between.)
            let done = tokio::task::spawn_blocking(move || me.remote_taken_up()).await;
            if done.unwrap_or(true) {
                return;
            }
        }
    }

    /// The saved DDNS and tunnel run, but one a change made meanwhile runs already; whether
    /// their tokens could be read.
    fn remote_taken_up(&self) -> bool {
        let _one = CHANGING.lock_ok();
        let Ok((d, t)) = self.saved_remote() else {
            return false;
        };
        if self.stopping() {
            return true;
        }
        self.log("site manager: remote access: the tokens can be read again");
        if self.0.ddns_task.lock_ok().is_none() {
            self.run_ddns(d);
        }
        if self.0.tunnel_task.lock_ok().is_none() {
            self.run_tunnel(t);
        }
        true
    }

    /// The saved DDNS and tunnel settings to run. The error: their tokens can't be read now.
    fn saved_remote(&self) -> io::Result<(Option<ddns::Settings>, Option<tunnel::Settings>)> {
        let saved = self.saved_settings();
        let (d, t) = self.remote_saved_or_env(&saved)?;
        if let Some(why) = self.tokens_misfit(&saved) {
            self.log(&format!("site manager: remote access: {why}"));
        }
        let http = self
            .0
            .cfg
            .listen
            .http
            .unwrap_or_else(|| ([127, 0, 0, 1], idn_common::ports::SITE_MANAGER_HTTP).into());
        let d = d.as_ref().and_then(|d| {
            d.settings()
                .inspect_err(|e| self.log(&format!("ddns: {e}")))
                .ok()
        });
        let t = t.as_ref().and_then(|t| {
            t.settings(http, self.cloudflared())
                .inspect_err(|e| self.log(&format!("tunnel: {e}")))
                .ok()
        });
        Ok((d, t))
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
            self.0.store.clone(),
            self.0.cfg.data_dir.clone(),
            self.0.ddns.clone(),
            move || {
                me.upgrade()
                    .map(|s| SiteManager(s).reach_core().stun)
                    .unwrap_or_default()
            },
            self.0.cfg.log_name.clone(),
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
        if t.mode == tunnel::Mode::Quick && self.0.cfg.listen.public_urls.is_empty() {
            self.log(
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
            self.0.cfg.log_name.clone(),
        ));
        *self.0.tunnel_task.lock_ok() = Some(h.abort_handle());
        self.keep_task(h);
    }

    /// Each service's reach from off site now.
    pub(super) fn services_reach(&self, r: &Reach) -> Services {
        // (On a shared door: this site's services, not the other sites'.)
        let door: Vec<&'static str> = match (self.door(), self.door_site_name()) {
            (Some(d), Some(site)) => d.services_of(&site),
            (Some(d), None) => d.services(),
            (None, _) => Vec::new(),
        };
        let outside = r.quic && (!r.public.is_empty() || r.mapped.is_some() || r.learned.is_some());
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Tokens that can't be read (a folder where their file is) stay where they are and are
    /// an error, not "none set"; damaged ones are set aside.
    #[test]
    fn tokens_that_cant_be_read_stay() {
        let d = idn_common::testing::TempDir::new("idn-sm-remote-tokens");
        let file = d.join(REMOTE_TOKENS);
        assert!(read_tokens(&d, None).unwrap().tunnel.is_none());
        std::fs::create_dir(&file).unwrap();
        assert!(read_tokens(&d, None).is_err());
        assert!(file.is_dir());
        assert!(idn_common::fsutil::set_aside_copies(&file).is_empty());
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, br#"{"tunnel": "t0ken"}"#).unwrap();
        let t = read_tokens(&d, None).unwrap();
        assert_eq!(t.tunnel.as_deref(), Some("t0ken"));
        std::fs::write(&file, b"{\"tunn").unwrap();
        assert!(read_tokens(&d, None).unwrap().tunnel.is_none());
        assert_eq!(idn_common::fsutil::set_aside_copies(&file).len(), 1);
    }

    /// A token beside settings it wasn't given for isn't used, and that is said; one from a
    /// file that doesn't say is.
    #[test]
    fn a_token_goes_only_where_it_was_given_for() {
        let d = |provider: &str| DdnsAccess {
            provider: provider.into(),
            token: Some("t0ken".into()),
            ..Default::default()
        };
        let set = |provider: &str| SavedRemote {
            ddns: Some(d(provider)),
            tunnel: None,
        };
        let kept = || {
            let t = RemoteTokens::of(Some(&d("cloudflare")), None);
            serde_json::from_slice::<RemoteTokens>(&serde_json::to_vec(&t).unwrap()).unwrap()
        };
        let token = |r: SavedRemote| r.ddns.unwrap().token;
        assert_eq!(kept().misfit(&set("cloudflare")), None);
        assert_eq!(
            token(set("cloudflare").with_tokens(kept())).as_deref(),
            Some("t0ken")
        );
        assert!(kept().misfit(&set("duckdns")).unwrap().contains("DDNS"));
        assert_eq!(token(set("duckdns").with_tokens(kept())), None);
        let before: RemoteTokens = serde_json::from_str(r#"{"ddns": "t0ken"}"#).unwrap();
        assert_eq!(before.misfit(&set("duckdns")), None);
        assert!(token(set("duckdns").with_tokens(before)).is_some());
    }

    /// A tunnel set through the API has no program of its own: the one its host said is
    /// run; none said, it is looked for.
    #[test]
    fn an_api_set_tunnel_runs_the_program_its_host_said() {
        let t = TunnelAccess {
            mode: "quick".into(),
            token: None,
            token_set: false,
            host: None,
        };
        let http: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let said = std::path::Path::new("/opt/host/cloudflared");
        assert_eq!(
            t.settings(http, Some(said)).unwrap().program.as_deref(),
            Some(said)
        );
        if idn_common::switches::value("IDN_CLOUDFLARED").is_none() {
            assert_eq!(t.settings(http, None).unwrap().program, None);
        }
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn a_debug_line_has_no_secret() {
        let ddns = DdnsAccess {
            token: Some("hunter2".into()),
            ..Default::default()
        };
        let line = format!("{:?}", ddns);
        assert!(!line.contains("hunter2"), "{line}");
        let tunnel = TunnelAccess {
            token: Some("hunter2".into()),
            ..Default::default()
        };
        let line = format!("{:?}", tunnel);
        assert!(!line.contains("hunter2"), "{line}");
    }
}
