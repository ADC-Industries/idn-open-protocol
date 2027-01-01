//! The site's tokens checked here, whether or not the Site Manager can be asked: as the site's
//! machines do, with its public key and the options that withdraw tokens, both as the Site
//! Manager last said them ([`SiteNow`]). One for Voice is judged whole ([`check`]); of any other
//! key only that it is no good can be told ([`nobody_s`]).

use crate::wire::SiteNow;
use idn_open_protocol::trust::token::{self, Scope, TokenError, VOICE_APP};
use idn_open_protocol::trust::{OptionScope, SiteOptions};
use idn_voice::User;

/// The audience of the Site Manager's own API: its named keys', and a person's access tokens.
pub const SITE_API: &str = "app:site-manager";

/// Who a token signs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signed {
    pub user: User,
    /// One of the site's users; `false`: another name the site's program issued it for (a
    /// phone's, a PC's), which is on no list and so never missing from one.
    pub listed: bool,
}

/// Who `tok` signs in to Voice at `now` (Unix seconds), as `site` last was; `None`: nobody.
/// The rule of the Site Manager's own check: a site user their role now, at most the token's
/// (`read`: a viewer); any other name a program may issue tokens for a viewer for `read`, an
/// operator for `control`; a named key nobody.
pub fn check(site: &SiteNow, tok: &str, now: u64) -> Option<Signed> {
    let claims = verified(site, tok, VOICE_APP, now)?.ok()?;
    if claims.key || claims.sub.starts_with("key:") {
        return None;
    }
    let control = claims.scope == Scope::Control;
    if let Some(u) = site.users.iter().find(|u| u.user.name == claims.sub) {
        let user = if control {
            u.user.clone().into()
        } else {
            User::with_role(&claims.sub, "viewer", false)
        };
        return Some(Signed { user, listed: true });
    }
    if token::host_name_error(&claims.sub).is_some() {
        return None;
    }
    let role = if control { "operator" } else { "viewer" };
    Some(Signed {
        user: User::with_role(&claims.sub, role, false),
        listed: false,
    })
}

/// `tok` held against `site` as it last was, for `engine`; `None`: the site's key isn't known.
fn verified(
    site: &SiteNow,
    tok: &str,
    engine: &str,
    now: u64,
) -> Option<Result<token::Claims, TokenError>> {
    let ca: [u8; 32] = idn_common::hex::unhex(&site.ca_public)?.try_into().ok()?;
    let marks = site
        .marks
        .iter()
        .map(|(k, v)| (OptionScope::Site, k.clone(), v.clone()));
    let options = SiteOptions::from_entries(0, marks);
    let want = token::Expect {
        ca_public: &ca,
        site: &site.site,
        engine,
        machine: "*",
        now,
    };
    Some(token::verify(tok, &want, &options))
}

/// Whether `key`, which isn't a token for Voice, says itself that its time is over at `now`
/// (Unix seconds).
pub fn is_past(key: &str, now: u64) -> bool {
    token::peek(key).is_ok_and(|c| c.exp.saturating_add(token::SKEW) < now)
}

/// Whether the site can only say of `key`, which isn't a token for Voice, that it is nobody's: a
/// token (`idn1.…`) that isn't whole, that the site didn't sign, that is for another site or
/// another program than the Site Manager, that is past its date, or that was withdrawn by what
/// the site last said (`site`; `None`: nothing, and the form and the date alone count).
/// `false`: that is the site's to tell, as it is of every key of another form.
pub fn nobody_s(site: Option<&SiteNow>, key: &str, now: u64) -> bool {
    if !key.starts_with(token::PREFIX) {
        return false;
    }
    if token::peek(key).is_err() || is_past(key, now) {
        return true;
    }
    match site.and_then(|s| verified(s, key, SITE_API, now)) {
        // (Issued in the future: a clock was set, which passes.)
        None | Some(Ok(_) | Err(TokenError::NotYet)) => false,
        Some(Err(_)) => true,
    }
}
