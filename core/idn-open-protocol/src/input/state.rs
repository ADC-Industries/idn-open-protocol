//! What a worker keeps from session to session, by subject: its pictures, its sound, its
//! reports, its link attempts, finding its source again, and the routing source. (What
//! belongs to one session is in [`Session`], the endpoints media comes in on in
//! [`Intake`].)

use super::*;

/// Pictures: how they are asked for, and decoded.
pub(super) struct VideoState {
    /// The quality asked for (`ndi_video`): `low` or `high`.
    pub(super) quality: &'static str,
    /// When an idle decoder was last polled for pictures ([`Worker::tick`]).
    pub(super) decoder_polled: Instant,
    /// The decoder says by itself that a picture is ready
    /// ([`VideoDecoder::wake_by`](crate::codec::VideoDecoder::wake_by)).
    pub(super) decoder_wakes: bool,
    /// The last compressed picture's counter (§7.1.4). Kept from session to session: a
    /// resume says it (§E.4), and a session's first picture is a keyframe whatever it is.
    pub(super) hx_last_counter: Option<u64>,
    /// Pictures from shared memory on their way to the GPU (for an input given one).
    #[cfg(feature = "gpu")]
    pub(super) uploads: Option<crate::gpu::Uploads>,
    /// SpeedHQ pictures decoding on the side ([`InputConfig::parallel_decode`]).
    pub(super) ahead: Ahead,
    /// Field messages received that [`InputStats::video`] doesn't count (two make one
    /// frame): the report to the source counts messages (§E.5).
    pub(super) more_fields: usize,
}

impl VideoState {
    pub(super) fn new(low_bandwidth: bool) -> Self {
        VideoState {
            quality: if low_bandwidth { "low" } else { "high" },
            decoder_polled: Instant::now(),
            decoder_wakes: false,
            hx_last_counter: None,
            #[cfg(feature = "gpu")]
            uploads: None,
            ahead: Ahead::new(),
            more_fields: 0,
        }
    }
}

/// Sound: how it is asked for, and its buffers.
pub(super) struct SoundState {
    /// Whether lossless sound was wanted when the input was opened
    /// ([`InputConfig::wants_lossless`]): what its sessions ask for, except those with
    /// secure QUIC, which ask as the settings are then.
    pub(super) lossless: bool,
    /// The buffers of the sound handed on, used again: a block's go back when the program
    /// drops it ([`AudioIn`]'s drop), so none is made per block.
    pub(super) pool: crate::samples::SamplePool,
}

impl SoundState {
    pub(super) fn new(lossless: bool) -> Self {
        SoundState {
            lossless,
            pool: crate::samples::SamplePool::new(SOUND_POOL_KEEP),
        }
    }
}

/// Reports and measurements: to the source (§E.5), to the site's monitoring (§E.5.1), and
/// what was last logged.
pub(super) struct Reporting {
    /// When the input was opened: the clock of its pings.
    pub(super) started: Instant,
    pub(super) last_report: Instant,
    pub(super) next_ping: Instant,
    pub(super) ping_id: u64,
    /// Live status on the Discovery Server's monitoring channel (§E.5.1).
    pub(super) monitor: Option<crate::discovery::ds::Advertiser>,
    pub(super) monitor_at: Instant,
    pub(super) monitor_video: usize,
    /// When the source's identify request was last logged: at most once a second (§E.29).
    pub(super) identify_logged: Option<Instant>,
}

impl Reporting {
    pub(super) fn new(monitor: Option<crate::discovery::ds::Advertiser>) -> Self {
        Reporting {
            started: Instant::now(),
            last_report: Instant::now(),
            next_ping: Instant::now(),
            ping_id: 0,
            monitor,
            monitor_at: Instant::now(),
            monitor_video: 0,
            identify_logged: None,
        }
    }
}

/// The IDN link (§E.11): whether to try it, and how trying went.
pub(super) struct Linking {
    /// Its settings, when [`Transport::Link`] is on.
    pub(super) cfg: Option<crate::link::LinkConfig>,
    /// Whether the source's discovery hint offers the link (`None`: unknown).
    pub(super) hint: Option<bool>,
    /// Addresses whose link attempt failed, and when: TCP straight away for a while.
    pub(super) failed: BTreeMap<SocketAddr, Instant>,
    /// Senders whose link timed out once while TCP worked: a second time within the
    /// memory period, and UDP is taken as blocked (`failed`).
    pub(super) suspect: BTreeMap<SocketAddr, Instant>,
    /// A link attempt still running after TCP won the race.
    pub(super) probe: Option<(SocketAddr, mpsc::Receiver<Attempt>)>,
    /// When a running TCP session last tried to move to a link (§E.11.3).
    pub(super) last_upgrade: Option<Instant>,
    /// After moving to a link: the TCP session to close, and when at the latest.
    pub(super) retiring: Option<(u32, Instant)>,
}

impl Linking {
    pub(super) fn new(cfg: &InputConfig) -> Self {
        // The test switch's plain NDI receiver has no link (§E.18.8).
        let plain_ndi = cfg.secure.is_none() && crate::ext::test_plain_ndi();
        Linking {
            cfg: (cfg.transports.contains(&Transport::Link) && !plain_ndi)
                .then(|| cfg.link.clone().unwrap_or_default()),
            hint: None,
            failed: BTreeMap::new(),
            suspect: BTreeMap::new(),
            probe: None,
            last_upgrade: None,
            retiring: None,
        }
    }
}

/// The name the source at the last address must announce (`ndi_identify`).
pub(super) struct Expected {
    pub(super) name: String,
    pub(super) until: Instant,
    /// The Discovery Server didn't confirm the address: the session ends too when no name is
    /// announced by then.
    pub(super) must: bool,
}

/// Finding the source, and finding it again after a loss.
pub(super) struct Finding {
    /// A background resolution is in progress.
    pub(super) resolving: bool,
    pub(super) ever_connected: bool,
    /// Why the last attempt to connect failed, as logged (each reason once, not every
    /// retry).
    pub(super) last_failure: Option<String>,
    pub(super) last_addr: Option<SocketAddr>,
    /// The name the session's source announced (`ndi_identify`), and after a fast
    /// reconnect the one it must announce again, until when: since IDN's ports are one
    /// block, the last address could be another source of that machine after its program
    /// restarted.
    pub(super) peer_name: Option<String>,
    pub(super) expect_name: Option<Expected>,
    /// Where the source was last found by name, and the Discovery Server that named it: the
    /// address is remembered ([`known`]) once the source there announces itself.
    pub(super) listed: Option<(String, SocketAddr)>,
    /// The source (where it is, or was last tried) was found on the local network, the site not
    /// having its name ([`Found::stranger`]): nothing of the site's is offered to it, nor to
    /// where it routes this input.
    pub(super) stranger: bool,
    /// That it was has been logged: once, until the site has its name.
    pub(super) stranger_said: bool,
    /// Instance of the sender before the last reconnect, for `x_idn_resume`.
    pub(super) resume_from: Option<String>,
    pub(super) fast_until: Option<Instant>,
    pub(super) next_fast: Instant,
    /// Listens for the source being announced: while it is silent or lost.
    pub(super) watch: Option<announced::Watch>,
    /// How it is announced now, not acted on yet.
    pub(super) news: Option<announced::Announced>,
    /// The announcement last followed (its address and run): not followed twice, or a source
    /// that refuses this input would be tried without a pause.
    pub(super) followed: Option<(SocketAddr, Option<String>)>,
    /// The runs of its program this input had sessions with (their `x_idn_instance`), the
    /// newest last: an announcement left over from an older one isn't followed.
    pub(super) runs: Vec<String>,
    /// Where the source's port has answered TCP, as the run the session was with. Elsewhere
    /// a refusal says nothing: a firewall may pass the link's UDP and refuse TCP.
    pub(super) answers: Option<SocketAddr>,
    /// When the source was last lost (cleared on reconnecting): for 30 s after, it is
    /// looked for every second rather than every 2 s.
    pub(super) lost_at: Option<Instant>,
    /// How many sessions in a row ended soon without media (a refusal): those back off
    /// instead of retrying at once.
    pub(super) quick_drops: u32,
    /// The waits while the source keeps refusing (closing before any media, three
    /// times running): 2 s, doubling, up to 30 s.
    pub(super) refused_backoff: idn_common::backoff::Backoff,
}

impl Finding {
    pub(super) fn new() -> Self {
        Finding {
            resolving: false,
            ever_connected: false,
            last_failure: None,
            last_addr: None,
            peer_name: None,
            expect_name: None,
            listed: None,
            stranger: false,
            stranger_said: false,
            resume_from: None,
            fast_until: None,
            next_fast: Instant::now(),
            watch: None,
            news: None,
            followed: None,
            runs: Vec::new(),
            answers: None,
            lost_at: None,
            quick_drops: 0,
            refused_backoff: idn_common::backoff::Backoff::new(
                Duration::from_secs(2),
                Duration::from_secs(30),
            ),
        }
    }

    /// Notes the run of the source's program a session is with.
    pub(super) fn met(&mut self, instance: &str) {
        self.runs.retain(|r| r != instance);
        if self.runs.len() >= 8 {
            self.runs.remove(0);
        }
        self.runs.push(instance.to_owned());
    }
}

/// The routing source (§1.8), once it routed this input: whether it left, and whether to
/// follow it again.
#[derive(Default)]
pub(super) struct Router {
    /// The routing source left while its target stays (§1.8): when to look for it again.
    /// A router that ends and starts again (its machine's Node restarted) is followed
    /// again.
    pub(super) gone: Option<Instant>,
    /// When the routing source last routed this input, and whether that was a follow
    /// after it left: one that drops the connection again within [`ROUTER_STEADY`] of
    /// being followed closes its connections itself, and following it again would loop. (A
    /// first fix judged that by its address, and a router started again on the same port
    /// was never followed.)
    pub(super) routed_at: Option<Instant>,
    pub(super) followed_again: bool,
}
