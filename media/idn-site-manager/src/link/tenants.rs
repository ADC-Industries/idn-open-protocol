//! Several link-only Site Managers in one process, one for each of an application's
//! tenants (spec/extensions/idn-site-manager-tenants.md): each its own volume, CA, tokens,
//! machines, inbox, dead letters and API key, all behind one HTTP listener, every request
//! (the API, the event stream, the WebSocket link at `/idn/link`) handed to the Site
//! Manager its `Host` names. A host no tenant has is answered 404 and never linked.
//!
//! Routing only chooses which Site Manager sees a request; each still checks everything
//! itself. A machine's certificate is checked against the CA of the Site Manager its link
//! reached, inside IDN's own TLS (the tunnel's or proxy's HTTPS outside it proves
//! nothing), so a machine one tenant's CA signed that is sent to another's host fails
//! that tenant's check, whatever the `Host` said; a token or API key is looked up in the
//! one Site Manager's volume only.

use crate::link::http::RouterOptions;
use crate::link::server::SiteManager;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::{MethodRouter, any_service, get};
use idn_common::sync::RwLockOk as _;
use idn_web::TrustedProxies;
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, RwLock};

/// What a tenant's routes are built with. (No `Debug`: it holds the key.)
#[derive(Clone)]
pub struct TenantOptions {
    /// The application's API key for this tenant (`Authorization: Bearer …`). Each
    /// tenant's own: a key two tenants shared would reach both.
    pub api_key: String,
    /// Whose forwarded-address headers this tenant's routes believe.
    pub trust: TrustedProxies,
}

#[derive(Clone)]
struct Tenant {
    sm: SiteManager,
    /// The tenant's whole router, as one service (every method, every path).
    routes: MethodRouter,
    /// Kept to refuse a second tenant with the same key.
    api_key: Arc<String>,
}

/// The tenants by host name. Cheap to clone; tenants can be added and removed while
/// [`Tenants::router`] serves.
#[derive(Clone, Default)]
pub struct Tenants(Arc<RwLock<Kept>>);

#[derive(Default)]
struct Kept {
    by_host: BTreeMap<String, Tenant>,
    /// [`Tenants::shutdown`] began: no tenant is added after it (one a reload started
    /// meanwhile would never be stopped).
    stopping: bool,
}

/// A request's host as tenants are kept: the name without its port, lower case, without
/// a final dot, an IPv6 address without its brackets. `None` for nothing usable.
pub fn normal_host(raw: &str) -> Option<String> {
    let (h, _) = idn_common::net::split_host(raw.trim());
    let h = h.trim_end_matches('.').to_ascii_lowercase();
    let ok = !h.is_empty()
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._:".contains(c));
    ok.then_some(h)
}

/// The host a request is for: its one `Host` header (HTTP/1.1), else the address's own
/// (HTTP/2's `:authority`). Two `Host` headers, or a `Host` that disagrees with an
/// absolute address in the request line: `None`, as a proxy in front may have read the
/// other one and checked it for another tenant.
fn host_of(req: &Request) -> Option<String> {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let from_header = match (hosts.next(), hosts.next()) {
        (Some(h), None) => Some(normal_host(h.to_str().ok()?)?),
        (None, _) => None,
        (Some(_), Some(_)) => return None,
    };
    let from_uri = req.uri().authority().map(|a| normal_host(a.as_str()));
    match (from_header, from_uri) {
        (Some(h), None) => Some(h),
        (Some(h), Some(Some(u))) if h == u => Some(h),
        (None, Some(u)) => u,
        _ => None,
    }
}

/// A host name as a tenant is added: no port, no path.
fn tenant_host(text: &str) -> io::Result<String> {
    let t = text.trim();
    if idn_common::net::split_host(t).1.is_some() {
        return Err(idn_common::err::invalid_input(format!(
            "tenant host {t}: a name without a port (the HTTP listener's port is every tenant's)"
        )));
    }
    normal_host(t).ok_or_else(|| {
        idn_common::err::invalid_input(format!("tenant host {t:?}: not a host name"))
    })
}

impl Tenants {
    pub fn new() -> Tenants {
        Tenants::default()
    }

    /// Adds a tenant: requests for `host` (any case, any port) go to `sm` from now on,
    /// through its own routes (the API, `/healthz`, `/idn/link`; never
    /// Voice, which listens on ports and reads settings that are the process's, not a
    /// tenant's).
    /// Refused: a host already taken, a Site Manager on a volume another tenant has, an
    /// empty API key or one another tenant has.
    pub fn add(&self, host: &str, sm: SiteManager, opts: TenantOptions) -> io::Result<()> {
        let host = tenant_host(host)?;
        if opts.api_key.trim().is_empty() {
            return Err(idn_common::err::invalid_input(format!(
                "tenant {host}: an API key is needed"
            )));
        }
        let routes = any_service(crate::link::http::router_opts(
            sm.clone(),
            opts.api_key.clone(),
            RouterOptions {
                voice: false,
                voice_routes: None,
                trust: opts.trust,
            },
        ));
        let mut kept = self.0.write_ok();
        if kept.stopping {
            return Err(idn_common::err::other(format!(
                "tenant {host}: not added, the tenants are stopping"
            )));
        }
        let all = &mut kept.by_host;
        if all.contains_key(&host) {
            return Err(idn_common::err::invalid_input(format!(
                "tenant {host}: already there"
            )));
        }
        if let Some((other, _)) = all.iter().find(|(_, t)| t.sm.data_dir() == sm.data_dir()) {
            return Err(idn_common::err::invalid_input(format!(
                "tenant {host}: {} is tenant {other}'s volume",
                sm.data_dir().display()
            )));
        }
        if let Some((other, _)) = all.iter().find(|(_, t)| *t.api_key == opts.api_key) {
            return Err(idn_common::err::invalid_input(format!(
                "tenant {host}: the same API key as tenant {other} (each needs its own)"
            )));
        }
        all.insert(
            host,
            Tenant {
                sm,
                routes,
                api_key: Arc::new(opts.api_key),
            },
        );
        Ok(())
    }

    /// Removes a tenant: its host answered 404 from now on, then the Site Manager stopped
    /// as at the end ([`SiteManager::shutdown`]: no new links, the store's commit
    /// finished, its machines' links closed, the tasks it runs for its life ended and its
    /// QUIC endpoint closed). It is given back; its UDP port and database are let go once
    /// the last handle (this one, requests still being answered) is dropped.
    pub async fn remove(&self, host: &str) -> Option<SiteManager> {
        let host = normal_host(host)?;
        let t = self.0.write_ok().by_host.remove(&host)?;
        t.sm.shutdown().await;
        Some(t.sm)
    }

    /// The Site Manager of `host`, if a tenant has it.
    pub fn get(&self, host: &str) -> Option<SiteManager> {
        let host = normal_host(host)?;
        self.0.read_ok().by_host.get(&host).map(|t| t.sm.clone())
    }

    /// The tenants' hosts, in order.
    pub fn hosts(&self) -> Vec<String> {
        self.0.read_ok().by_host.keys().cloned().collect()
    }

    /// Every tenant's Site Manager stopped ([`SiteManager::shutdown`]), together; they
    /// stay listed (a stopping Site Manager answers and refuses links as it should). No
    /// tenant is added from now on.
    pub async fn shutdown(&self) {
        let all: Vec<SiteManager> = {
            let mut kept = self.0.write_ok();
            kept.stopping = true;
            kept.by_host.values().map(|t| t.sm.clone()).collect()
        };
        // (Each a task of its own: one that blocks holds up neither the others nor the
        // caller's clock.)
        futures::future::join_all(
            all.into_iter()
                .map(|sm| tokio::spawn(async move { sm.shutdown().await })),
        )
        .await;
    }

    /// The one router for every tenant: `/healthz` answered here for any host (a
    /// container's health check names none), everything else handed to the tenant the
    /// request's host names, or 404 `no such site`. Serve it with the connection's address
    /// (`into_make_service_with_connect_info::<SocketAddr>()`), which each tenant's routes
    /// read for where a request came from.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .fallback(dispatch)
            .with_state(self.clone())
    }
}

async fn dispatch(State(tenants): State<Tenants>, req: Request) -> Response {
    let routes = host_of(&req).and_then(|h| {
        tenants
            .0
            .read_ok()
            .by_host
            .get(&h)
            .map(|t| t.routes.clone())
    });
    match routes {
        // (The request whole, its extensions too: the connection's address, and the
        // upgrade a WebSocket needs.)
        Some(r) => <MethodRouter as axum::handler::Handler<(), ()>>::call(r, req, ()).await,
        None => crate::link::http::err(StatusCode::NOT_FOUND, "no such site"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(host: Option<&str>, uri: &str) -> Request {
        let mut b = axum::http::Request::builder().uri(uri);
        if let Some(h) = host {
            b = b.header(header::HOST, h);
        }
        b.body(axum::body::Body::empty()).unwrap()
    }

    #[test]
    fn hosts_are_read_without_port_or_case() {
        assert_eq!(
            normal_host("Acme.Example.COM:443").as_deref(),
            Some("acme.example.com")
        );
        assert_eq!(
            normal_host("acme.example.com.").as_deref(),
            Some("acme.example.com")
        );
        assert_eq!(normal_host("[::1]:8080").as_deref(), Some("::1"));
        assert_eq!(normal_host("127.0.0.1").as_deref(), Some("127.0.0.1"));
        assert_eq!(normal_host(""), None);
        assert_eq!(normal_host("a b"), None);
        assert_eq!(normal_host("user@host"), None);
        assert_eq!(
            host_of(&req(Some("A.example:80"), "/api")).as_deref(),
            Some("a.example")
        );
        assert_eq!(
            host_of(&req(None, "http://a.example/api")).as_deref(),
            Some("a.example")
        );
        assert_eq!(
            host_of(&req(Some("a.example"), "http://a.example:8080/api")).as_deref(),
            Some("a.example")
        );
        // Disagreeing: neither.
        assert_eq!(
            host_of(&req(Some("a.example"), "http://b.example/api")),
            None
        );
        assert_eq!(host_of(&req(None, "/api")), None);
        let mut two = req(Some("a.example"), "/api");
        two.headers_mut()
            .append(header::HOST, "b.example".parse().unwrap());
        assert_eq!(host_of(&two), None);
    }

    #[test]
    fn a_tenant_host_has_no_port() {
        assert!(tenant_host("acme.example.com:443").is_err());
        assert!(tenant_host("").is_err());
        assert_eq!(
            tenant_host(" ACME.example.com ").unwrap(),
            "acme.example.com"
        );
        assert_eq!(tenant_host("[::1]").unwrap(), "::1");
    }
}
