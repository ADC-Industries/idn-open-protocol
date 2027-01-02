//! Site-wide options (`options/1`, spec §E.20): set at the authority, delivered to
//! enrolled devices, resolved per output and input,
//! and applied to configurations with the application's own values winning.

use crate::common::{Site, device_config, site, wait_connected};
use idn_common::testing::TempDir;
use idn_open_protocol::api::{OutputConfig, PublisherConfig};
use idn_open_protocol::channel::{ChannelConfig, TroubleResponse};
use idn_open_protocol::input::InputConfig;
use idn_open_protocol::trust::{Enrollment, OptionScope, SiteOptions};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A device named `name`, its state in `dir`, joining through `server` with the site's
/// site's passphrase: back once enrolled and connected.
fn device(server: &str, dir: &Path, name: &str) -> Arc<Enrollment> {
    let e = Enrollment::start(device_config(server, dir, name, Some("hall passphrase"))).unwrap();
    wait_connected(&e);
    e
}

/// [`device`] in `site`'s folder.
fn member(site: &Site, name: &str) -> Arc<Enrollment> {
    device(&site.server, &site.dir.join(name), name)
}

#[test]
fn options_reach_devices() {
    let site = site("opts", Some("hall passphrase"));
    let authority = &site.authority;
    let _desk = member(&site, "Desk (App)");
    let plain = member(&site, "Narthex (App)");

    // Set at the authority: pushed to the connected devices.
    let v = authority
        .set_option(&OptionScope::Site, "adapt.floor", "60")
        .unwrap();
    assert_eq!(v, 1);
    let got = plain
        .wait_options(0, Duration::from_secs(3))
        .expect("pushed");
    assert_eq!(got.version, 1);
    assert_eq!(
        got.for_device(&plain.fingerprint()).u32("adapt.floor"),
        Some(60)
    );

    // A device-level and an output-level value, set at the authority; a bad value is
    // refused.
    let v = authority
        .set_option(
            &OptionScope::Device(plain.fingerprint()),
            "channel.max_rate_mbps",
            "50",
        )
        .unwrap();
    assert_eq!(v, 2);
    authority
        .set_option(
            &OptionScope::Output("Program".into()),
            "mcast.mode",
            "encrypted",
        )
        .unwrap();
    assert!(
        authority
            .set_option(&OptionScope::Site, "adapt.floor", "999")
            .is_err(),
        "a bad value is refused"
    );
    // (Changed only at the authority: remote administration over the trust connection
    // was removed.)

    // The plain device has version 3 with the device name filled in by the authority.
    let got = plain
        .wait_options(2, Duration::from_secs(3))
        .expect("pushed");
    assert_eq!(got.version, 3);
    assert!(got.to_xml().contains("Narthex"), "{}", got.to_xml());
    let fp = plain.fingerprint();
    assert_eq!(got.for_device(&fp).get("channel.max_rate_mbps"), Some("50"));
    assert_eq!(
        got.for_output(&fp, "Program").get("mcast.mode"),
        Some("encrypted")
    );
    assert_eq!(got.for_output(&fp, "Other").get("mcast.mode"), None);
    assert_eq!(
        got.for_output("someone-else", "Program")
            .get("channel.max_rate_mbps"),
        None
    );

    assert_eq!(authority.options().entries().len(), 3);

    // A device that connects later gets the document on connection; it also survives a
    // restart of the device (kept on disk).
    let late = member(&site, "Late (App)");
    let got = late
        .wait_options(0, Duration::from_secs(3))
        .expect("on connect");
    assert_eq!(got.version, 3);
    drop(late);
    // (In force first, then written: whoever reads the options doesn't wait for the disk.)
    let file = site.dir.join("Late (App)/options.xml");
    idn_common::testing::wait_for("the options kept", Duration::from_secs(10), || {
        file.exists()
    });
    let kept = std::fs::read_to_string(&file).unwrap();
    assert_eq!(SiteOptions::from_xml(&kept).unwrap().version, 3);

    // Unset: the version counts up and the value is gone.
    authority
        .unset_option(&OptionScope::Device(fp.clone()), "channel.max_rate_mbps")
        .unwrap();
    let got = plain
        .wait_options(3, Duration::from_secs(3))
        .expect("pushed");
    assert_eq!(got.for_device(&fp).get("channel.max_rate_mbps"), None);
}

#[test]
fn apply_site_fills_what_the_site_sets_and_local_values_win() {
    let mut s = SiteOptions::default();
    s.set(&OptionScope::Site, "quality", "80", "").unwrap();
    s.set(&OptionScope::Site, "frames.enabled", "true", "")
        .unwrap();
    s.set(&OptionScope::Site, "link.enabled", "false", "")
        .unwrap();
    s.set(
        &OptionScope::Output("Program".into()),
        "mcast.mode",
        "encrypted",
        "",
    )
    .unwrap();
    s.set(
        &OptionScope::Output("Program".into()),
        "mcast.signed",
        "false",
        "",
    )
    .unwrap();
    s.set(
        &OptionScope::Input("Stage left".into()),
        "sync.group",
        "stage",
        "",
    )
    .unwrap();
    s.set(
        &OptionScope::Input("Stage left".into()),
        "sync.delay",
        "frames:3",
        "",
    )
    .unwrap();
    s.set(
        &OptionScope::Device("d1".into()),
        "channel.max_rate_mbps",
        "40",
        "",
    )
    .unwrap();
    s.set(
        &OptionScope::Device("d1".into()),
        "channel.trouble",
        "all",
        "",
    )
    .unwrap();

    s.set(&OptionScope::Site, "adapt.loss_pct", "2.5", "")
        .unwrap();
    s.set(&OptionScope::Site, "networks.mode", "both", "")
        .unwrap();

    let mut out = OutputConfig::new("Program");
    assert_eq!(out.loss_pct, 0.5);
    out.apply_site(&s.for_output("d1", "Program"));
    assert_eq!(out.loss_pct, 2.5);
    let both = idn_open_protocol::roads::Networks::both();
    assert_eq!(out.networks, Some(both));
    assert_eq!(out.quality, 80);
    assert!(out.frame_streams);
    let mc = out.multicast.as_ref().expect("multicast turned on");
    assert_eq!(mc.mode, idn_open_protocol::mcast::Mode::Encrypted);
    assert!(!mc.signatures);
    // The application's own values: one the site doesn't set is left as it was; one it
    // sets is the site's until the application sets its own after (the test set 92 and
    // read it straight back, nothing between).
    let mut mine = OutputConfig::new("Program");
    (mine.quality, mine.quality_floor) = (92, 37);
    mine.apply_site(&s.for_output("d1", "Program"));
    assert_eq!(mine.quality_floor, 37, "not the site's to set here");
    assert_eq!(mine.quality, 80, "the site's, applied first");
    // Another output: nothing about multicast.
    let mut other = OutputConfig::new("Other");
    other.apply_site(&s.for_output("d1", "Other"));
    assert!(other.multicast.is_none());
    assert_eq!(other.quality, 80);

    let mut p = PublisherConfig::default();
    assert!(p.link.is_some());
    p.apply_site(&s.for_device("d1"));
    assert!(p.link.is_none(), "link.enabled=false");

    let mut i = InputConfig::new("CAM (Main)");
    i.receiver_name = "Stage left".into();
    i.apply_site(&s.for_input("d1", "Stage left"));
    assert!(i.frame_streams);
    assert!(i.link.is_none());
    let sync = i.sync.as_ref().expect("sync on");
    assert_eq!(sync.group, "stage");
    assert_eq!(sync.delay, idn_open_protocol::sync::SyncDelay::Frames(3));
    let mut j = InputConfig::new("CAM (Main)");
    j.apply_site(&s.for_input("d1", "Lobby"));
    assert!(j.sync.is_none());

    let dir = TempDir::new("opts-cfg");
    let e = crate::common::device("127.0.0.1:1", &dir, "x (App)", None);
    let mut c = ChannelConfig::new(e);
    c.apply_site(&s.for_device("d1"));
    assert_eq!(c.max_rate, Some(5_000_000));
    assert_eq!(c.on_video_trouble, TroubleResponse::AllTransfers);
}
