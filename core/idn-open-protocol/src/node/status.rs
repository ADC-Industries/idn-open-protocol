//! Parts of the Node's `<status>` (idn-node.md §N.4.2) read as types, for a program that
//! is its client without the local API's token (a tray, say): the link to the active
//! site with its outbox (§N.44), and the SQL module's queries (§N.47.6.4).

use crate::xml::Element;

/// The link to the active site ([`SiteLink::from_status`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct SiteLink {
    /// The slot (`site-N`) whose site the link reaches.
    pub slot: String,
    /// Connected to its Site Manager now (false: connecting, or waiting to try again).
    pub connected: bool,
    /// `quic` or `websocket`, while connected.
    pub transport: Option<String>,
    /// Why the last attempt failed, while not connected.
    pub error: Option<String>,
    /// The outbox, when the Node said it.
    pub outbox: Option<Outbox>,
}

/// The link's outbox: what waits to be sent to the Site Manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Outbox {
    /// Items waiting.
    pub queued: u64,
    /// Their size, in bytes.
    pub queued_bytes: u64,
    /// Items dropped over the limit.
    pub dropped: u64,
    /// The outbox's limit, in bytes.
    pub limit_bytes: u64,
}

impl SiteLink {
    /// From the status's `<site_link>`; `None` while the link doesn't run for a site.
    pub fn from_status(status: &Element) -> Option<SiteLink> {
        let l = status.child("site_link")?;
        let text = |k: &str| l.attr(k).filter(|v| !v.is_empty()).map(str::to_owned);
        Some(SiteLink {
            slot: l.attr("slot").unwrap_or("").to_owned(),
            connected: l.attr("state") == Some("connected"),
            transport: text("transport"),
            error: text("error"),
            outbox: Outbox::from_site_link(l),
        })
    }
}

impl Outbox {
    /// From `<site_link>`'s `queued`, `queued_bytes`, `dropped` and `limit_bytes`; `None`
    /// without them.
    fn from_site_link(l: &Element) -> Option<Outbox> {
        let n = |k: &str| l.attr(k).and_then(|v| v.parse::<u64>().ok());
        Some(Outbox {
            queued: n("queued")?,
            queued_bytes: n("queued_bytes")?,
            dropped: n("dropped")?,
            limit_bytes: n("limit_bytes")?,
        })
    }
}

/// One of the SQL module's queries ([`SqlQuery::from_status`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct SqlQuery {
    /// Its name as set.
    pub name: String,
    /// `starting`, `ok`, `unavailable`, `timeout`, `error`, `waiting` or `refused`.
    pub state: String,
    /// When it last ran (Unix milliseconds; 0: not yet).
    pub last_run_ms: i64,
    /// When it last ran well (Unix milliseconds; 0: not yet).
    pub last_ok_ms: i64,
    /// Rows its last good run read.
    pub rows: u64,
}

impl SqlQuery {
    /// From the status's `<sql>`: every query, by name; empty while the module runs none.
    pub fn from_status(status: &Element) -> Vec<SqlQuery> {
        let Some(s) = status.child("sql") else {
            return Vec::new();
        };
        s.children_named("query")
            .map(|q| SqlQuery {
                name: q.attr("name").unwrap_or("").to_owned(),
                state: q.attr("state").unwrap_or("").to_owned(),
                last_run_ms: q
                    .attr("last_run_ms")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0),
                last_ok_ms: q
                    .attr("last_ok_ms")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0),
                rows: q.attr("rows").and_then(|v| v.parse().ok()).unwrap_or(0),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_link_and_the_queries_read_from_the_status() {
        let e = crate::xml::parse(
            r#"<status name="PC">
                 <site_link slot="site-1" state="connected" transport="quic" error=""
                   queued="3" queued_bytes="2048" dropped="1" limit_bytes="1048576"/>
                 <sql>
                   <query name="orders" state="ok" last_run_ms="20" last_ok_ms="20" rows="12"/>
                   <query name="stock" state="unavailable" last_run_ms="30" last_ok_ms="10"
                     rows="4"/>
                 </sql>
               </status>"#,
        )
        .unwrap();
        let l = SiteLink::from_status(&e).unwrap();
        assert_eq!(l.slot, "site-1");
        assert!(l.connected);
        assert_eq!(l.transport.as_deref(), Some("quic"));
        assert_eq!(l.error, None);
        assert_eq!(
            l.outbox,
            Some(Outbox {
                queued: 3,
                queued_bytes: 2048,
                dropped: 1,
                limit_bytes: 1_048_576,
            })
        );
        let q = SqlQuery::from_status(&e);
        assert_eq!(q.len(), 2);
        assert_eq!(
            (q[1].name.as_str(), q[1].state.as_str()),
            ("stock", "unavailable")
        );
        assert_eq!((q[1].last_run_ms, q[1].last_ok_ms, q[1].rows), (30, 10, 4));
    }

    #[test]
    fn neither_while_the_node_says_none() {
        let e = crate::xml::parse(
            r#"<status name="PC"><site_link slot="site-1" state="connecting" transport=""
                 error="refused"/></status>"#,
        )
        .unwrap();
        let l = SiteLink::from_status(&e).unwrap();
        assert!(!l.connected);
        assert_eq!(l.error.as_deref(), Some("refused"));
        assert_eq!(l.outbox, None);
        assert!(SqlQuery::from_status(&e).is_empty());
        assert_eq!(SiteLink::from_status(&Element::new("status")), None);
    }
}
