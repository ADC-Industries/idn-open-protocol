//! A tenant's or an application's own limits, as JSON, set over the process's.

use super::*;

/// A tenant's or an application's own [`InboxLimits`], as JSON: each key left out leaves
/// the limit as it was. Unknown keys are refused; ranges are checked at the start
/// ([`Config::check`]).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InboxSet {
    /// [`InboxLimits::max_items`].
    pub max_items: Option<u64>,
    /// [`InboxLimits::max_mb`].
    pub max_mb: Option<u64>,
    /// [`InboxLimits::dead_max_per_machine`].
    pub dead_max_per_machine: Option<u64>,
    /// [`InboxLimits::dead_max_age`], days.
    pub dead_max_days: Option<u64>,
    /// [`InboxLimits::downlink_retry`], seconds.
    pub downlink_retry_s: Option<u64>,
    /// [`InboxLimits::downlink_tries`].
    pub downlink_tries: Option<u32>,
    /// [`InboxLimits::tokens_kept`], days.
    pub tokens_kept_days: Option<u64>,
    /// [`InboxLimits::voice_notices`].
    pub voice_notices: Option<usize>,
    /// [`InboxLimits::requests_max`].
    pub requests_max: Option<usize>,
    /// [`InboxLimits::values_max`].
    pub values_max: Option<usize>,
    /// [`InboxLimits::seen_max`].
    pub seen_max: Option<u64>,
}

impl InboxSet {
    /// The keys given set in `to`.
    pub fn apply(&self, to: &mut InboxLimits) {
        if let Some(n) = self.max_items {
            to.max_items = n;
        }
        if let Some(n) = self.max_mb {
            to.max_mb = n;
        }
        if let Some(n) = self.dead_max_per_machine {
            to.dead_max_per_machine = n;
        }
        if let Some(n) = self.dead_max_days {
            to.dead_max_age = days(n);
        }
        if let Some(n) = self.downlink_retry_s {
            to.downlink_retry = Duration::from_secs(n);
        }
        if let Some(n) = self.downlink_tries {
            to.downlink_tries = n;
        }
        if let Some(n) = self.tokens_kept_days {
            to.tokens_kept = days(n);
        }
        if let Some(n) = self.voice_notices {
            to.voice_notices = n;
        }
        if let Some(n) = self.requests_max {
            to.requests_max = n;
        }
        if let Some(n) = self.values_max {
            to.values_max = n;
        }
        if let Some(n) = self.seen_max {
            to.seen_max = n;
        }
    }
}

/// A tenant's or an application's own [`FileLimits`], as JSON: each key left out leaves
/// the limit as it was. Unknown keys are refused; ranges are checked at the start
/// ([`Config::check`]).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilesSet {
    /// [`FileLimits::max_gb`].
    pub max_gb: Option<u64>,
    /// [`FileLimits::store_max_gb`].
    pub store_max_gb: Option<u64>,
    /// [`FileLimits::machine_share`], percent.
    pub machine_share: Option<u8>,
    /// [`FileLimits::rate`], bytes per second; `null` or left out: as it was (no cap by
    /// default).
    pub rate: Option<u64>,
    /// [`FileLimits::fetches`].
    pub fetches: Option<usize>,
}

impl FilesSet {
    /// The keys given set in `to`.
    pub fn apply(&self, to: &mut FileLimits) {
        if let Some(n) = self.max_gb {
            to.max_gb = n;
        }
        if let Some(n) = self.store_max_gb {
            to.store_max_gb = n;
        }
        if let Some(n) = self.machine_share {
            to.machine_share = n;
        }
        if let Some(n) = self.rate {
            to.rate = Some(n);
        }
        if let Some(n) = self.fetches {
            to.fetches = n;
        }
    }
}

/// A tenant's or an application's own [`LinkLimits`], as JSON: each key left out leaves
/// the limit as it was. Unknown keys are refused; ranges are checked at the start
/// ([`Config::check`]).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinkSet {
    /// [`LinkLimits::per_address`] (0: no limit).
    pub per_address: Option<usize>,
    /// [`LinkLimits::ipv6_block`].
    pub ipv6_block: Option<u8>,
    /// [`LinkLimits::sample`], seconds.
    pub sample_s: Option<u64>,
    /// [`LinkLimits::test_mb`].
    pub test_mb: Option<u64>,
    /// [`LinkLimits::test_time`], ms.
    pub test_ms: Option<u64>,
    /// [`LinkLimits::test_busy_kbps`] (0: never refused for it).
    pub test_busy_kbps: Option<u64>,
    /// [`LinkLimits::stream_max`].
    pub stream_max: Option<usize>,
    /// [`LinkLimits::stream_idle`], seconds.
    pub stream_idle_s: Option<u64>,
}

impl LinkSet {
    /// The keys given set in `to`.
    pub fn apply(&self, to: &mut LinkLimits) {
        if let Some(n) = self.per_address {
            to.per_address = n;
        }
        if let Some(n) = self.ipv6_block {
            to.ipv6_block = n;
        }
        if let Some(n) = self.sample_s {
            to.sample = Duration::from_secs(n);
        }
        if let Some(n) = self.test_mb {
            to.test_mb = n;
        }
        if let Some(n) = self.test_ms {
            to.test_time = Duration::from_millis(n);
        }
        if let Some(n) = self.test_busy_kbps {
            to.test_busy_kbps = n;
        }
        if let Some(n) = self.stream_max {
            to.stream_max = n;
        }
        if let Some(n) = self.stream_idle_s {
            to.stream_idle = Duration::from_secs(n);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::refused;
    use super::*;

    /// A tenant's own limits, as the tenants file gives them: set over the process's,
    /// one out of range refused at the start by its field, an unknown key refused as read.
    #[test]
    fn a_tenants_limits_are_set_and_checked() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Tenant {
            #[serde(default)]
            inbox: InboxSet,
            #[serde(default)]
            files: FilesSet,
            #[serde(default)]
            link: LinkSet,
        }
        let with = |json: serde_json::Value| -> Config {
            let t: Tenant = serde_json::from_value(json).unwrap();
            let mut c = Config::default();
            t.inbox.apply(&mut c.inbox);
            t.files.apply(&mut c.files);
            t.link.apply(&mut c.link);
            c
        };
        let c = with(serde_json::json!({
            "inbox": {"max_items": 50, "max_mb": 8, "dead_max_days": 2, "downlink_retry_s": 5},
            "files": {"max_gb": 2, "rate": 1_000_000, "machine_share": 20},
            "link": {"per_address": 0, "test_ms": 1000, "stream_idle_s": 60}
        }));
        c.check().unwrap();
        assert_eq!((c.inbox.max_items, c.inbox.max_mb), (50, 8));
        assert_eq!(c.inbox.dead_max_age, Duration::from_secs(2 * DAY));
        assert_eq!(c.inbox.downlink_retry, Duration::from_secs(5));
        assert_eq!(
            c.inbox.downlink_tries, DOWNLINK_TRIES,
            "left out: as it was"
        );
        assert_eq!((c.files.max_gb, c.files.rate), (2, Some(1_000_000)));
        assert_eq!(c.files.store_max_gb, FileLimits::default().store_max_gb);
        assert_eq!(c.files.machine_share, 20);
        let more = with(serde_json::json!({
            "inbox": {"requests_max": 300, "values_max": 5}, "files": {"machine_share": 0}
        }));
        let few = with(serde_json::json!({"inbox": {"seen_max": 999}}));
        refused(few, "inbox.seen_max");
        assert_eq!((more.inbox.requests_max, more.inbox.values_max), (300, 5));
        refused(more, "inbox.requests_max");
        let more = with(serde_json::json!({"files": {"machine_share": 0}}));
        refused(more, "files.machine_share");
        assert_eq!(c.link.per_address, 0);
        assert_eq!(c.link.test_time, Duration::from_millis(1000));
        assert_eq!(c.link.stream_idle, Duration::from_secs(60));
        assert_eq!(c.link.sample, bandwidth::SAMPLE_DEFAULT);
        // Nothing given: the process's.
        let c = with(serde_json::json!({}));
        assert_eq!(c.inbox.max_items, INBOX_MAX_ITEMS);
        // Out of range: refused at the start, named.
        let c = with(serde_json::json!({"inbox": {"max_items": 0}}));
        let e = refused(c, "inbox.max_items");
        assert!(e.contains("at least 1"), "{e}");
        // A misspelt key isn't ignored.
        let e = serde_json::from_value::<Tenant>(serde_json::json!({"inbox": {"max_item": 5}}))
            .err()
            .expect("an unknown key")
            .to_string();
        assert!(e.contains("max_item"), "{e}");
    }
}
