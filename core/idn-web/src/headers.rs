//! A request's headers read one way everywhere: the bearer token, a cookie, the `Set-Cookie`
//! an answer gives, a Host's name and port, and whether a name is this machine's loopback.
//! For this module's own [`Request`](super::Request) and for the `http` crate's
//! `HeaderMap` (axum's), so every IDN server reads them alike (each had its own copy,
//! differing on case, spaces and repeated headers).

use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

/// Headers a request carries, as the helpers here read them.
pub trait Headers {
    /// Every value of header `name` (given in lower case), in the order they came.
    fn header_values<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str>;

    /// [`came_by_https`] for these headers (usable where only the trait is in scope).
    fn came_by_https(&self, peer: IpAddr, tls: bool, trusted: impl Fn(IpAddr) -> bool) -> bool {
        came_by_https(self, peer, tls, trusted)
    }
}

/// Header names in lower case, one value each (repeated cookies joined with `; `, as
/// [`serve`](super::serve) reads them).
impl Headers for HashMap<String, String> {
    fn header_values<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.get(name).map(String::as_str).into_iter()
    }
}

impl Headers for super::Request {
    fn header_values<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.headers.header_values(name)
    }
}

/// The `http` crate's (axum's, hyper's); values that aren't text are left out.
impl Headers for tungstenite::http::HeaderMap {
    fn header_values<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.get_all(name)
            .into_iter()
            .filter_map(|v| v.to_str().ok())
    }
}

/// The token of `Authorization: Bearer …`: the scheme in any case, the token trimmed; an
/// empty one, or another scheme, is none.
pub fn bearer<H: Headers + ?Sized>(h: &H) -> Option<&str> {
    let v = h.header_values("authorization").next()?.trim();
    let (scheme, token) = v.split_once(char::is_whitespace)?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Cookie `name`'s value: from every `Cookie` header (HTTP/2 and some proxies send one a
/// cookie), its `;`-separated pairs trimmed; the first of that name.
pub fn cookie<'a, H: Headers + ?Sized>(h: &'a H, name: &str) -> Option<&'a str> {
    h.header_values("cookie")
        .flat_map(|v| v.split(';'))
        .find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k.trim() == name).then(|| v.trim())
        })
}

/// A cookie's `SameSite`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    /// Sent only with requests from the site's own pages (a panel's session).
    Strict,
    /// Also on following a link from elsewhere (a sign-in link).
    Lax,
    /// Also inside another site's page; always with `Secure` (browsers drop it without).
    None,
}

/// A `Set-Cookie` value, made with [`set_cookie`]; written out by `Display`.
#[derive(Debug, Clone)]
pub struct SetCookie<'a> {
    name: &'a str,
    value: &'a str,
    path: &'a str,
    max_age: Option<Duration>,
    same_site: SameSite,
    http_only: bool,
    secure: bool,
}

/// A `Set-Cookie` value for `name` = `value` (both cookie-safe: a token, an id), as the
/// panels' sessions set them: `Path=/`, `HttpOnly`, `SameSite=Strict`, until the browser
/// closes, not `Secure`; each changed by its method. `set_cookie(name, "").max_age(ZERO)`
/// removes it.
pub fn set_cookie<'a>(name: &'a str, value: &'a str) -> SetCookie<'a> {
    SetCookie {
        name,
        value,
        path: "/",
        max_age: None,
        same_site: SameSite::Strict,
        http_only: true,
        secure: false,
    }
}

impl<'a> SetCookie<'a> {
    /// Kept this long (whole seconds; zero removes it).
    pub fn max_age(mut self, d: Duration) -> Self {
        self.max_age = Some(d);
        self
    }

    pub fn same_site(mut self, s: SameSite) -> Self {
        self.same_site = s;
        self
    }

    /// Sent only over HTTPS (set it whenever the page came over HTTPS).
    pub fn secure(mut self, on: bool) -> Self {
        self.secure = on;
        self
    }

    /// Out of reach of the page's scripts (on by default).
    pub fn http_only(mut self, on: bool) -> Self {
        self.http_only = on;
        self
    }

    pub fn path(mut self, p: &'a str) -> Self {
        self.path = p;
        self
    }
}

impl fmt::Display for SetCookie<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}; Path={}", self.name, self.value, self.path)?;
        if self.http_only {
            f.write_str("; HttpOnly")?;
        }
        f.write_str(match self.same_site {
            SameSite::Strict => "; SameSite=Strict",
            SameSite::Lax => "; SameSite=Lax",
            SameSite::None => "; SameSite=None",
        })?;
        if let Some(d) = self.max_age {
            write!(f, "; Max-Age={}", d.as_secs())?;
        }
        if self.secure || self.same_site == SameSite::None {
            f.write_str("; Secure")?;
        }
        Ok(())
    }
}

/// The client's own address: `peer` (who connected), unless `peer` is a proxy `trusted`
/// says is this server's (a tunnel on this machine). Then `X-Forwarded-For` read from the
/// right: each proxy adds the address it was reached from, so the first not trusted is
/// the client; the leftmost is what the client itself sent (anyone could pick their
/// address for a login limit). With no such entry, `CF-Connecting-IP` or `X-Real-IP`.
/// An entry may carry a port (`1.2.3.4:80`, `[::1]:80`) or brackets (`[::1]`). A value
/// that isn't an address is the unspecified one (all such counted together).
pub fn client_ip<H: Headers + ?Sized>(
    h: &H,
    peer: IpAddr,
    trusted: impl Fn(IpAddr) -> bool,
) -> IpAddr {
    if !trusted(peer) {
        return peer;
    }
    let parse = |a: &str| forwarded_ip(a).unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    let hops: Vec<&str> = h
        .header_values("x-forwarded-for")
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .collect();
    if let Some(a) = hops
        .iter()
        .rev()
        .find(|a| forwarded_ip(a).is_none_or(|ip| !trusted(ip)))
    {
        return parse(a);
    }
    for k in ["cf-connecting-ip", "x-real-ip"] {
        if let Some(v) = h.header_values(k).next() {
            return parse(v);
        }
    }
    peer
}

/// A forwarded-address entry's address: `1.2.3.4`, `::1`, `[::1]`, `1.2.3.4:80` or
/// `[::1]:80`; `None` when it is none of these.
fn forwarded_ip(a: &str) -> Option<IpAddr> {
    let a = a.trim();
    a.parse::<IpAddr>()
        .ok()
        .or_else(|| a.parse::<std::net::SocketAddr>().ok().map(|s| s.ip()))
        .or_else(|| {
            a.strip_prefix('[')
                .and_then(|a| a.strip_suffix(']'))
                .and_then(|a| a.parse::<IpAddr>().ok())
        })
}

/// The tunnels and proxies whose forwarded-address headers (`X-Forwarded-For`,
/// `CF-Connecting-IP`, `X-Real-IP`, `X-Forwarded-Proto`) a server believes; anyone else's
/// are ignored, since anyone can send them and login limits count by the address they
/// name. Pass [`trusts`](Self::trusts) as [`client_ip`]'s and [`came_by_https`]'s
/// `trusted`. A server may keep one per site it serves (the Site Manager's tenants each
/// have their own).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedProxies {
    /// A connection from this machine (a tunnel beside the server).
    pub loopback: bool,
    /// These addresses too (a tunnel in another container).
    pub addrs: Vec<IpAddr>,
}

impl Default for TrustedProxies {
    /// Loopback only.
    fn default() -> Self {
        TrustedProxies {
            loopback: true,
            addrs: Vec::new(),
        }
    }
}

impl TrustedProxies {
    /// Loopback and the addresses in `IDN_TRUST_PROXY` (comma separated). An entry that
    /// isn't an address is left out, said in the log.
    pub fn from_env() -> TrustedProxies {
        let text = idn_common::switches::value("IDN_TRUST_PROXY").unwrap_or_default();
        let mut addrs = Vec::new();
        for a in text.split(',').map(str::trim).filter(|a| !a.is_empty()) {
            match a.parse() {
                Ok(ip) => addrs.push(ip),
                Err(_) => idn_open_protocol::log::log(&format!(
                    "IDN_TRUST_PROXY: {a}: not an address, left out"
                )),
            }
        }
        TrustedProxies {
            loopback: true,
            addrs,
        }
    }

    /// Whether `ip`'s forwarded-address headers are believed. An IPv4 address reached
    /// over an IPv6 socket (`::ffff:a.b.c.d`) is that IPv4 address, on either side.
    pub fn trusts(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        (self.loopback && ip.is_loopback()) || self.addrs.iter().any(|a| a.to_canonical() == ip)
    }
}

/// Whether the client reached this server by HTTPS: over this server's own TLS (`tls`),
/// or through a proxy `trusted` says is this server's (`peer` is it) that says so in
/// `X-Forwarded-Proto` (its last entry: the one the nearest proxy set; trimmed, any
/// case) or, with none, Cloudflare's `CF-Visitor` (`{"scheme":"https"}`). The headers of
/// anyone else are not believed (anyone can send them). Gives a yes or no only: never
/// put a header's own value into a URL.
pub fn came_by_https<H: Headers + ?Sized>(
    h: &H,
    peer: IpAddr,
    tls: bool,
    trusted: impl Fn(IpAddr) -> bool,
) -> bool {
    if tls {
        return true;
    }
    if !trusted(peer) {
        return false;
    }
    let proto = h
        .header_values("x-forwarded-proto")
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .last();
    if let Some(p) = proto {
        return p.eq_ignore_ascii_case("https");
    }
    h.header_values("cf-visitor").next().is_some_and(|v| {
        let compact: String = v
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        compact.contains(r#""scheme":"https""#)
    })
}

/// Whether a browser's request comes from a page of this server: no `Origin` is (a
/// program sends none); an `Origin` whose `host[:port]` is the `Host` the request was sent
/// to (any case) is; an `Origin` with no `Host` is not. The scheme isn't compared (a server
/// behind a tunnel or proxy sees plain HTTP from an HTTPS page; [`same_origin_by`] when it
/// knows). The core panels, the link's UI and Voice each had a copy (refactor 2026-12-02).
pub fn same_origin<H: Headers + ?Sized>(h: &H) -> bool {
    origin_is_host(h, None)
}

/// [`same_origin`], the `Origin`'s scheme also the one the request came by (`https`).
pub fn same_origin_by<H: Headers + ?Sized>(h: &H, https: bool) -> bool {
    origin_is_host(h, Some(if https { "https" } else { "http" }))
}

fn origin_is_host<H: Headers + ?Sized>(h: &H, scheme: Option<&str>) -> bool {
    let Some(origin) = h.header_values("origin").next() else {
        // No Origin: a program, or a browser's same-origin GET. A browser that says the
        // request is another site's without naming it is refused (a lab check).
        return !h
            .header_values("sec-fetch-site")
            .any(|v| v.trim().eq_ignore_ascii_case("cross-site"));
    };
    let Some((s, rest)) = origin.split_once("://") else {
        return false;
    };
    if scheme.is_some_and(|want| !s.eq_ignore_ascii_case(want)) {
        return false;
    }
    // `https://h` is `h:443`; behind a proxy that rewrites Host, the host the browser
    // asked for is in `X-Forwarded-Host` (a Site Manager UI's changes
    // failed through its tunnel). Taken from anyone: a page elsewhere can't send it, nor
    // the change header this guards, without a CORS preflight that is never approved.
    let norm = |a: &str| {
        let a = a.trim().to_ascii_lowercase();
        match (s.to_ascii_lowercase().as_str(), a.rsplit_once(':')) {
            ("https", Some((h, "443"))) | ("http", Some((h, "80"))) if !h.ends_with(':') => {
                h.to_owned()
            }
            _ => a,
        }
    };
    let want = norm(rest);
    h.header_values("host")
        .chain(
            h.header_values("x-forwarded-host")
                .flat_map(|v| v.split(',')),
        )
        .any(|host| norm(host) == want)
}

/// `host[:port]` split (the shared one, [`idn_common::net::split_host`]).
pub use idn_common::net::split_host;

pub use idn_open_protocol::access::is_loopback_name;

/// [`is_loopback_name`] for a Host header checked against DNS rebinding: `localhost` and
/// loopback addresses only, not the names under `localhost` (a browser or resolver that
/// sends `x.localhost` to DNS lets an attacker's name pass, rebound to 127.0.0.1).
pub fn is_loopback_host(name: &str) -> bool {
    let n = name.trim().trim_end_matches('.');
    let bare = n
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .unwrap_or(n);
    (bare.eq_ignore_ascii_case("localhost") || bare.parse::<IpAddr>().is_ok())
        && is_loopback_name(n)
}

#[cfg(test)]
mod tests;
