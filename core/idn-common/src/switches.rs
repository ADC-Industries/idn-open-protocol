//! Every environment variable the programs read, in one place, so that all of them say
//! "off" one way (scattered through the code, they had three). The switches that turn
//! something on or off take one set of values: `0`, `off`, `false` or `no` (any case) is
//! off; anything else set is on. A test checks that every `IDN_*` name in the code is here.

/// What a variable is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// On unless set off: for comparing against the way it was done before.
    Default,
    /// Off unless set on.
    Opt,
    /// A value (a path, an address, a number, a choice).
    Value,
    /// A secret: read once, never logged.
    Secret,
    /// Read when building, not by the programs.
    Build,
    /// Read by IDN's own scripts (building, packaging, exporting), not by the programs.
    Script,
    /// For tests, benchmarks and lab runs only.
    Test,
}

/// A variable: its name, its kind, and what it does (who reads it).
#[derive(Debug, Clone, Copy)]
pub struct Switch {
    pub name: &'static str,
    pub kind: Kind,
    pub what: &'static str,
}

const fn s(name: &'static str, kind: Kind, what: &'static str) -> Switch {
    Switch { name, kind, what }
}

use Kind::*;

/// All of them, by name.
pub const ALL: &[Switch] = &[
    s(
        "IDN_ACTIONS",
        Value,
        "IDN Node (Linux service): its actions only from this root-owned file (idn-node.md §N.47.4)",
    ),
    s(
        "IDN_AOIP_CAPS",
        Value,
        "the network audio device: plain leaves its sample-rate and encoding capability bits clear (a controller then says it doesn't support them; the default sets them, shown as fixed)",
    ),
    s(
        "IDN_AOIP_CONTROLLERS",
        Value,
        "the network audio device: the IPv4 addresses (separated by commas) whose controllers may change it (default: any)",
    ),
    s(
        "IDN_AOIP_LOCKED",
        Opt,
        "the network audio device: no controller may change it (default: any may)",
    ),
    s("IDN_API_KEY", Secret, "Site Manager: the API key"),
    s(
        "IDN_AUDIO_HOST",
        Value,
        "idn-audio: the sound system to use (ALSA, PipeWire, JACK, WASAPI, ASIO)",
    ),
    s(
        "IDN_AUDIO_PLUGINS",
        Test,
        "plugin host test: a folder holding IDN.clap and IDN.vst3 (IDN Send, IDN Return)",
    ),
    s(
        "IDN_AUDIT_PAGE",
        Value,
        "Site Manager: the most audit lines one read of /api/v1/audit or /api/audit gives (default 5000, at least 10; §SM.3.3)",
    ),
    s(
        "IDN_BACKUP_PASSPHRASE",
        Secret,
        "Site Manager: the passphrase site backups are sealed with",
    ),
    s(
        "IDN_BENCH_NO_FTZ",
        Test,
        "desk_bench: 1 leaves denormals as they are",
    ),
    s("IDN_BENCH_TRACE", Test, "desk_bench: 1 traces one block"),
    s(
        "IDN_BIN",
        Script,
        "scripts/dev (common.sh): the built programs' folder (default target/release)",
    ),
    s(
        "IDN_BLOCKED_SIGNAL_CHILD",
        Test,
        "shutdown test: marks its child process",
    ),
    s("IDN_BUILD", Build, "the build's tag (Build TAG)"),
    s("IDN_BUILD_DATE", Build, "the build's date"),
    s(
        "IDN_BUILD_KIT",
        Script,
        "scripts/dev (common.sh): the build kit's folder (default the one beside the repository)",
    ),
    s(
        "IDN_CAMERA_CLSID",
        Build,
        "IDN Camera (Windows): the class id of idn_camera.dll, {XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}, for a product's own camera (default IDN's own, {6EB55C36-2402-46E0-89C1-D28956A21F23})",
    ),
    s(
        "IDN_CAMERA_NAME",
        Build,
        "IDN Camera (Windows): the name programs list the camera by, 1 to 64 characters (default IDN Camera)",
    ),
    s(
        "IDN_CAP",
        Script,
        "package.sh, build-android.sh: what builds run through (default scripts/dev/capped.sh, a memory cap; none: plain cargo)",
    ),
    s(
        "IDN_CAPTIONS_SCORES",
        Opt,
        "captions: log the lines sent with whisper's scores",
    ),
    s(
        "IDN_CAPTIONS_WORKER",
        Value,
        "captions: the program whisper runs in at low priority (`PROGRAM --idn-captions-worker`; default the program that carries the helpers when one is set, else idn next to the program, else on PATH); off: in the program itself",
    ),
    s(
        "IDN_CAPTURE_GPU",
        Default,
        "idn capture: pictures made planar on the GPU while receivers take them there (§E.27)",
    ),
    s(
        "IDN_CAP_OWNER",
        Script,
        "capped.sh: the PIDs of the scripts running it (package.sh, test-all.sh, build-android.sh add their own); its build stops when one of them is gone",
    ),
    s(
        "IDN_CARD_ADMIN_PIN",
        Secret,
        "idn-release: the YubiKey's admin PIN",
    ),
    s("IDN_CARD_PIN", Secret, "idn-release: the YubiKey's PIN"),
    s(
        "IDN_CARD_REALTIME",
        Default,
        "sound cards: the thread a card calls with or for its samples asks for real-time scheduling",
    ),
    s(
        "IDN_CHANNEL_TCP_RETRY_S",
        Value,
        "channel/1: seconds between QUIC tries for a peer reached over TCP (default 60)",
    ),
    s(
        "IDN_CLOCK",
        Default,
        "the Node: the site clock (PTP); off runs none (tests)",
    ),
    s(
        "IDN_CLOCK_AUTO_BACK_S",
        Value,
        "the Node: with the clock's protocol automatic, seconds without a v1 leader heard before a bridge goes back to v2 (default 300; 4 to 86400, a value out of range not taken)",
    ),
    s(
        "IDN_CLOCK_CRASH_TEST",
        Test,
        "the desk's and the switcher's clocks: one panic about 5 s in, to see them restart",
    ),
    s(
        "IDN_CLOCK_LEADERS",
        Value,
        "the site clock: the identities (16 hex digits, separated by commas) of the clocks it may follow (default: any)",
    ),
    s(
        "IDN_CLOCK_PORTS",
        Value,
        "the Node: the PTP ports (event,general), for tests",
    ),
    s(
        "IDN_CLOCK_STEP_MS",
        Value,
        "the site clock: how far off its leader, in milliseconds, one measurement must be to step a clock that follows; a smaller error is turned away slowly, about 0.2 ms a second (default 5; 1 to 1000, a value out of range not taken)",
    ),
    s(
        "IDN_CLOUDFLARED",
        Value,
        "Site Manager: the cloudflared program its tunnel runs (default: cloudflared on the PATH)",
    ),
    s(
        "IDN_CLOUD_REACH_S",
        Value,
        "copies to the cloud: seconds a silent store or remote has to say it is there before a copy begins, all that is asked of it together (5 to 600, default 60)",
    ),
    s(
        "IDN_CLOUD_S3_UPLOADS",
        Value,
        "copies to an S3 store: files sent, or moved in it, at once (1 to 16, default 4); the plan's speed limit is for all of them together",
    ),
    s(
        "IDN_CLOUD_SPEED_SHARE",
        Default,
        "cloud transfers share the location's speed limit with the machine's other programs (off: this program keeps the whole limit to itself)",
    ),
    s(
        "IDN_CODEC_INGEST_URL",
        Secret,
        "idn codec ingest: the stream's address (it may hold a password or a key)",
    ),
    s(
        "IDN_COMMAND_WAIT_S",
        Value,
        "Site Manager: seconds a machine has to answer identify or a service's restart, either way (default 5; §SM.7.6)",
    ),
    s(
        "IDN_CPU_IDCT",
        Value,
        "SpeedHQ decoding on the CPU: f32 (fast) or f64 (exact) inverse DCT",
    ),
    s(
        "IDN_CRASH_TEST",
        Test,
        "crash reports: crash on purpose to test them",
    ),
    s(
        "IDN_CWASIO_DIR",
        Value,
        "ASIO on Linux: another folder than /etc/cwASIO for cwASIO's list of drivers (asio-interface.md §A.5)",
    ),
    s("IDN_DATA", Value, "Site Manager: its data folder"),
    s(
        "IDN_DATA_DOWNLOAD_KEEP_FREE_GB",
        Value,
        "IDN Data: a download is stopped when it leaves less than this many GB free on the media disk (default 2)",
    ),
    s(
        "IDN_DATA_DOWNLOAD_MAX_GB",
        Value,
        "IDN Data: a download bigger than this many GB is stopped (default 64; 0: no limit)",
    ),
    s(
        "IDN_DATA_PANEL_KEY",
        Secret,
        "IDN Data: the panel key handed from the Node",
    ),
    s(
        "IDN_DDNS",
        Value,
        "Site Manager: its own DDNS updater: dyndns2, cloudflare or duckdns (default off; idn-site-manager.md §SM.17)",
    ),
    s(
        "IDN_DDNS_CHECK_S",
        Value,
        "Site Manager: seconds between DDNS checks of the public address and the names (default 300, 60-86400)",
    ),
    s(
        "IDN_DDNS_HOST",
        Value,
        "Site Manager: the DNS names its DDNS updater keeps current, comma separated",
    ),
    s(
        "IDN_DDNS_IPV6",
        Opt,
        "Site Manager: its DDNS updater keeps the names' IPv6 (AAAA) too",
    ),
    s(
        "IDN_DDNS_SERVER",
        Value,
        "Site Manager: dyndns2's update server (https; /nic/update when no path is given)",
    ),
    s(
        "IDN_DDNS_TOKEN",
        Secret,
        "Site Manager: DDNS password or API token",
    ),
    s("IDN_DDNS_USER", Value, "Site Manager: dyndns2's user"),
    s(
        "IDN_DEAD_MAX_DAYS",
        Value,
        "Site Manager: how many days a dead letter is kept after its last refusal (default 30, 1 to 3650)",
    ),
    s(
        "IDN_DEAD_MAX_PER_MACHINE",
        Value,
        "Site Manager: the most dead letters kept for one machine (default 1000); past it the oldest are dropped",
    ),
    s(
        "IDN_DECODER",
        Value,
        "video decoders: auto, gpu or software",
    ),
    s(
        "IDN_DESK_BENCH_NEW",
        Test,
        "desk_bench: 1 adds the busy desk with every bus's loudness and FX returns into aux",
    ),
    s(
        "IDN_DESK_BLOCK",
        Value,
        "the IDN Mixer: this machine's default block for a desk with none saved (32, 64, 128 or 256)",
    ),
    s(
        "IDN_DISCOVERY_PUBLIC",
        Value,
        "Site Manager: the addresses its discovery server is reached at besides its own (a container's published port), address[:port] in numbers, comma separated (at most 8)",
    ),
    s(
        "IDN_DISPLAY_APART_MS",
        Value,
        "idn-display: sound further from its pictures than this is told as a problem (ms, default 80), once it has been for IDN_DISPLAY_APART_S",
    ),
    s(
        "IDN_DISPLAY_APART_S",
        Value,
        "idn-display: how long sound has to be too far from its pictures before that is told (s, default 5)",
    ),
    s(
        "IDN_DISPLAY_BY_TIME",
        Default,
        "idn-display: a wall's pictures shown each at the refresh nearest its moment, on screens driven directly (§D.8.7)",
    ),
    s(
        "IDN_DISPLAY_DEEP",
        Default,
        "idn-display: sources above 8 bits and HDR ones asked for in 16 bits a sample, made into 10-bit RGB on its GPU and dithered as they are drawn (§D.1)",
    ),
    s(
        "IDN_DISPLAY_GPU_DECODE",
        Default,
        "idn-display: SpeedHQ's inverse DCT on its GPU (§D.1)",
    ),
    s(
        "IDN_DISPLAY_GPU_TONEMAP",
        Default,
        "idn-display: HDR pictures tone-mapped on its GPU, decoded there or on the CPU (§D.1)",
    ),
    s(
        "IDN_DISPLAY_MADE_WITHIN_MS",
        Value,
        "idn-display: once a picture is made ready to draw later than this after it came, only the newest waits for its turn (ms, default 50)",
    ),
    s(
        "IDN_DISPLAY_SCREEN_MS",
        Value,
        "idn-display, and the Android display where its app says nothing (`screenMs`): how long the screen itself takes to show a picture it was given, counted in where picture and sound are lined up (ms, default 0, at most 500)",
    ),
    s(
        "IDN_DISPLAY_TONE_KNEE",
        Value,
        "idn-display: HDR on its GPU: light above this share of the SDR white is bent under it instead of cut off at it (0 to 1, default 1: cut off, nothing bent)",
    ),
    s(
        "IDN_DISPLAY_TONE_PEAK",
        Value,
        "idn-display: with IDN_DISPLAY_TONE_KNEE below 1: the light that becomes white, more is cut off (nits, default 1000, 203 to 10000)",
    ),
    s(
        "IDN_DISPLAY_WAIT_MB",
        Value,
        "idn-display: the most memory pictures waiting for their moment take (MB, default 512, 16 to 65536); past it they are shown early",
    ),
    s(
        "IDN_DISPLAY_WAIT_MS",
        Value,
        "idn-display: the longest a picture waits for its moment (ms, default 2000, at most 10000); with a longer wait asked for they are shown early",
    ),
    s(
        "IDN_DOOR_HANDSHAKES",
        Value,
        "Site Manager tenants: QUIC connections being set up at once on the door they share, in all (default 64; 1 to 4096)",
    ),
    s(
        "IDN_DOOR_HANDSHAKES_PER_SITE",
        Value,
        "Site Manager tenants: QUIC connections being set up at once on the shared door for one site; one more is told to try again soon (default 16; 1 to the door's)",
    ),
    s(
        "IDN_DOWNLINK_HOLD_DAYS",
        Value,
        "Node: days a `to/` message no device has subscribed for is held at the local MQTT endpoint (default 7; 0 until taken)",
    ),
    s(
        "IDN_DOWNLINK_RETRY_S",
        Value,
        "Site Manager: seconds before a message nothing on the machine took is sent down again (default 30)",
    ),
    s(
        "IDN_DOWNLINK_TRIES",
        Value,
        "Site Manager: how often an item for a machine is tried again (a timeout, a link error) before it becomes a dead letter (default 10)",
    ),
    s(
        "IDN_ENCODER_TRIAL",
        Default,
        "video encoders: where several GPU encoders do a codec, each measured once for a size on this machine, in the background, and the first that keeps up used from then on (gpu-encoders.txt in the state folder)",
    ),
    s(
        "IDN_ENDPOINT_API_KEY",
        Secret,
        "the sidecar's compose file (installer/docker): the endpoint's API key, handed to the Site Manager as IDN_API_KEY",
    ),
    s(
        "IDN_EVENTS_BACK_S",
        Value,
        "Site Manager: seconds after its start the machines connected before it have to come back; one that hasn't by then is `offline` (default 60, at least 1; §SM.7.5)",
    ),
    s(
        "IDN_EVENTS_KEPT",
        Value,
        "Site Manager: journal events kept (default 100000, at least 1000; §SM.7.5)",
    ),
    s(
        "IDN_EVENTS_PAGE",
        Value,
        "Site Manager: the most journal events a reader following the newest is given at once (default 500; §SM.7.5)",
    ),
    s(
        "IDN_FAKE_MACHINE",
        Test,
        "the napi package's tests (tests/helpers.mjs): the idn-fake-machine program to run",
    ),
    s(
        "IDN_FILES_MACHINE_SHARE",
        Value,
        "Site Manager: the most of its large files' room promised to one machine for files it offered, percent (default 50, 1 to 100); an offer past it refused",
    ),
    s(
        "IDN_FILES_MAX_GB",
        Value,
        "Site Manager: all the large files it keeps, GiB (default 100); a new one beyond it refused",
    ),
    s(
        "IDN_FILE_FETCHES",
        Value,
        "Site Manager: large-file fetches at once per machine's link, each way (default 4)",
    ),
    s(
        "IDN_FILE_INDEX_CHANGED",
        Value,
        "Site Manager: the most file ids changed between two looks at the file store's index kept to look at again; past it the folder is walked whole (default 4096, 16 to 1000000)",
    ),
    s(
        "IDN_FILE_INDEX_NAMES",
        Value,
        "Site Manager: the most names the file store's index holds; a folder with more is walked at every look (default 100000, 100 to 5000000)",
    ),
    s(
        "IDN_FILE_INDEX_REWALK_S",
        Value,
        "Site Manager: seconds between full walks of the file store's folder (default 60, 5 to 86400)",
    ),
    s(
        "IDN_FILE_INDEX_STILL_MS",
        Value,
        "Site Manager: how long the file store's folder must be still before its time alone is trusted, ms (default 2000, 100 to 60000)",
    ),
    s(
        "IDN_FILE_INDEX_WATCH",
        Value,
        "Site Manager: the file store's folder watched by the system: auto (default), on, off (Linux only so far)",
    ),
    s(
        "IDN_FILE_MAX_GB",
        Value,
        "Site Manager: the largest file a machine or the application may send over the link, GiB (default 16)",
    ),
    s(
        "IDN_FILE_RATE",
        Value,
        "Site Manager: file bytes per second over each link, each way (default: no cap)",
    ),
    s("IDN_FUZZ_ITERS", Test, "fuzz tests: how many inputs"),
    s(
        "IDN_GPU_DOWNLOADS",
        Value,
        "decoders: GPU pictures downloaded at once (default 2)",
    ),
    s(
        "IDN_GPU_ENCODE",
        Default,
        "recording and streaming: pictures drawn into the encoder on the GPU (§E.27)",
    ),
    s(
        "IDN_GPU_ENCODER",
        Value,
        "the GPU encoder tried first: vaapi, nvenc, nvenc-cuda, vulkan, amf, qsv",
    ),
    s(
        "IDN_GPU_IDCT",
        Value,
        "SpeedHQ reconstructed on the GPU (switcher, display, OBS plugin): f32 or f64 inverse DCT (else f64 where the GPU has it)",
    ),
    s(
        "IDN_GPU_RETRY_S",
        Value,
        "a step on the GPU that failed (SpeedHQ rebuilt or encoded there, HDR tone-mapped, inputs' filters and colours) is done on the CPU and tried again after this, s, twice as long after each failure up to the second number (default 10,600; 0: not until a restart)",
    ),
    s(
        "IDN_GPU_SHQ",
        Default,
        "outputs: SpeedHQ encoded on the GPU (§E.27)",
    ),
    s(
        "IDN_HEAVY_LOCK",
        Script,
        "scripts/lock.sh: another heavy-build lock file than /tmp/heavy-build.lock (for trying the scripts out)",
    ),
    s(
        "IDN_HEAVY_LOCK_HELD",
        Script,
        "scripts/lock.sh (package.sh, test-all.sh, build-napi.sh, build-android.sh): 1 when the caller holds the heavy-build lock already",
    ),
    s(
        "IDN_HELPER_ARGS",
        Value,
        "the arguments IDN_HELPER_PROGRAM takes before a helper's name (a JSON list); handed on by a host program's helpers",
    ),
    s(
        "IDN_HELPER_PROGRAM",
        Value,
        "the one program that runs every IDN helper (idn, idn-plugin-host, idn-session, idn-switcher, idn-display, idn-aoip), started with the helper's name; handed on by a host program's helpers",
    ),
    s("IDN_HTTP", Value, "Site Manager: its web address"),
    s(
        "IDN_HTTP_CONNECTIONS",
        Value,
        "Site Manager: connections at once on the link's HTTP port, WebSockets not counted (default 1024; 0: no limit); one more is closed",
    ),
    s(
        "IDN_HTTP_PER_ADDRESS",
        Value,
        "Site Manager: of those, from one remote address (default 256; 0: no limit; a quarter of it while many are open); the proxies trusted (loopback, IDN_TRUST_PROXY) aren't limited by it",
    ),
    s(
        "IDN_INBOX_MAX_ITEMS",
        Value,
        "Site Manager: the most items one machine may have waiting in the inbox (default 100000); past it the oldest become inbox_full dead letters",
    ),
    s(
        "IDN_INBOX_MAX_MB",
        Value,
        "Site Manager: the most MiB one machine may have waiting in the inbox (default 512); past it the oldest become inbox_full dead letters",
    ),
    s(
        "IDN_INPUT_OPEN_RETRY_S",
        Value,
        "Displays, the OBS plugin, a switcher's desks, a desk's switcher: the longest wait in seconds between tries to open an input whose local ports couldn't be opened (default 30)",
    ),
    s(
        "IDN_INPUT_RECORD",
        Test,
        "remote input recorded, not sent to the screen (tests)",
    ),
    s(
        "IDN_JOIN_TOKEN",
        Secret,
        "idn-node join: the enrolment token when join is given none",
    ),
    s(
        "IDN_KEY_PASSPHRASE",
        Secret,
        "idn-release: the key file's passphrase",
    ),
    s(
        "IDN_KIT",
        Script,
        "package.sh, setup-windows-kit.sh: the Windows build kit's folder (default build-kit/windows)",
    ),
    s(
        "IDN_LAB_STALL_FRAME_CLOCK",
        Test,
        "switcher: its frame clock's thread sleeps on purpose, `ms` or `ms/every_ms` (1-2000 ms, every 100-60000 ms, default 1000), at the start of a frame; not set or 0: never",
    ),
    s(
        "IDN_LAB_STALL_TAP_WORKER",
        Test,
        "switcher: an input tap's worker thread sleeps on purpose, `ms`, `ms/every_ms` or `ms/every_ms/name` (as IDN_LAB_STALL_FRAME_CLOCK; with a name only the inputs whose source name or label has it); not set or 0: never",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_AFTER_DAYS",
        Value,
        "IDN Node's library: items not read and not changed for this many days are moved into its bucket (default 0: the rule is off)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_COPY_AFTER_MIN",
        Value,
        "IDN Node's library: a copy of each item is sent to its bucket this many minutes after it came in or last changed, its file kept (default 0: never by itself)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_COPY_KINDS",
        Value,
        "IDN Node's library: the kinds of item IDN_LIBRARY_ARCHIVE_COPY_AFTER_MIN sends, joined by commas (default all but recording)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_DROP_IDLE_S",
        Value,
        "IDN Node's library: an item's file isn't archived until it has gone unread through the library for this many seconds (default 60)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_DROP_NEEDS_CONTENT_CHECK",
        Default,
        "IDN Node's library: the file of an item whose copy in the bucket could be checked by its size alone is never removed; off: it may be",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_FOLDER",
        Value,
        "IDN Node's library: the folder at its archive's storage location its items go into (default idn-library; /: the location's top)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_FREE_MIN_GB",
        Value,
        "IDN Node's library: while its disk has fewer GiB free than this, files of items with a copy in the bucket are removed, the longest unread first (default 0: never)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_KEEP_COPY_ON_RESTORE",
        Opt,
        "IDN Node's library: an archived item brought back keeps its copy in the bucket",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_LOCATION",
        Value,
        "IDN Node's library: the id of the storage location its archived items are kept in (none: no archive)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_MIN_MB",
        Value,
        "IDN Node's library: the archive rule leaves items smaller than this many MiB in the folder (default 1)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_NAME",
        Value,
        "IDN Node's library: the library's part of the archived items' paths (default the library's name)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_RECORDINGS_AFTER_DAYS",
        Value,
        "IDN Node's library: recordings not read and not changed for this many days have their sound files moved into its bucket (default 0: the rule never archives a recording)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN",
        Default,
        "IDN Node's library: a fetch of an archived item (or an archived recording's track) brings it back by itself; off: served from a copy fetched from the bucket",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN_MAX_MB",
        Value,
        "IDN Node's library: archived items bigger than this many MiB are not brought back on open, the open refused for the application to ask first (default 0: no limit)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_SMALL_FILES_AFTER_S",
        Value,
        "IDN Node's library: seconds an archived recording's changed markers, manifest, edit lists and mix versions must have stayed as they are before they are sent to the bucket again (default 60; at most 86400)",
    ),
    s(
        "IDN_LIBRARY_ARCHIVE_VERIFY_BEFORE_DROP",
        Default,
        "IDN Node's library: before the file of an item with a copy in the bucket is removed its SHA-256 is worked out again; off: only when its size or time has changed",
    ),
    s(
        "IDN_LIBRARY_BENCH_MB",
        Test,
        "the library-over-the-link speed test: the file's size in MB (default 512)",
    ),
    s(
        "IDN_LIBRARY_LISTENED",
        Opt,
        "IDN Node's library: keep the listened-to log (who played or fetched which item, when)",
    ),
    s(
        "IDN_LIBRARY_LISTENED_KEEP_DAYS",
        Value,
        "IDN Node's library: days an entry of the listened-to log is kept (default 365)",
    ),
    s(
        "IDN_LIBRARY_PLAY_CACHE_DAYS",
        Value,
        "IDN Node's library, recordings played in a browser: days a coded segment unused is kept (default 30; 1 to 365)",
    ),
    s(
        "IDN_LIBRARY_PLAY_CACHE_MB",
        Value,
        "IDN Node's library, recordings played in a browser: the coded segments kept on its disk at most, MB (default 2000; 64 to 1000000)",
    ),
    s(
        "IDN_LIBRARY_PLAY_ENCODES",
        Value,
        "IDN Node's library, recordings played in a browser: segments coded at once (default half the CPUs, 2 at least; 1 to 64)",
    ),
    s(
        "IDN_LIBRARY_PLAY_KBPS_MONO",
        Value,
        "IDN Node's library, recordings played in a browser: a mono track's Opus bitrate, kbit/s (default 64; 16 to 256)",
    ),
    s(
        "IDN_LIBRARY_PLAY_KBPS_STEREO",
        Value,
        "IDN Node's library, recordings played in a browser: a stereo track's and the mix's Opus bitrate, kbit/s (default 96; 24 to 510)",
    ),
    s(
        "IDN_LIBRARY_PLAY_PER_S",
        Value,
        "IDN Node's library, recordings played in a browser: waveform pairs a second when an ask names none (default 100; 1 to 1000)",
    ),
    s(
        "IDN_LIBRARY_PLAY_PREROLL_MS",
        Value,
        "IDN Node's library, recordings played in a browser: sound coded before each segment and dropped by its decoder, ms (default 80; 80 to 1000)",
    ),
    s(
        "IDN_LIBRARY_PLAY_SEGMENT_MS",
        Value,
        "IDN Node's library, recordings played in a browser: the segments' length, ms (default 10000; 1000 to 60000)",
    ),
    s(
        "IDN_LIBRARY_PLAY_WAIT_S",
        Value,
        "IDN Node's library, recordings played in a browser: how long an ask waits for its segment's coding before it is answered busy, s (default 60; 5 to 600)",
    ),
    s(
        "IDN_LIBRARY_SHARE_WAIT_S",
        Value,
        "IDN Node's library: seconds one step of a change on an indexed folder's disk may take without going on before the folder counts as away (default 10; 3 to 120)",
    ),
    s(
        "IDN_LIB_ORPHAN_CHILD",
        Test,
        "library test: marks the process whose child must end with it",
    ),
    s(
        "IDN_LINK_CC",
        Value,
        "the site link: its congestion control",
    ),
    s(
        "IDN_LINK_IDLE_S",
        Value,
        "the machine link (Node and Site Manager): seconds a QUIC link may hear nothing before it counts as lost, so a machine cut off is offline this long after (3-300; default 10; keep-alives at a third of it; both sides' shorter holds)",
    ),
    s(
        "IDN_LINK_IPV6_BLOCK",
        Value,
        "Site Manager: the prefix length an IPv6 address is counted by for IDN_LINK_PER_ADDRESS (32-128; default 64: one /64 counts as one address; 128: each address alone); IPv4 addresses are counted alone",
    ),
    s(
        "IDN_LINK_PER_ADDRESS",
        Value,
        "Site Manager: machine links open at once from one remote address, an IPv6 one with its block (IDN_LINK_IPV6_BLOCK) (default 128, room for a large site behind one router; 0: no limit; loopback isn't limited); one more is closed, logged once a minute per address or block",
    ),
    s(
        "IDN_LINK_QUIC_RETRY_S",
        Value,
        "the Node's link: while on the WebSocket, the longest wait in seconds between tries of QUIC (10-3600; default 300; the first try 10 s after the link came up, the wait doubling up to this)",
    ),
    s(
        "IDN_LINK_SAMPLE_S",
        Value,
        "Site Manager: seconds between samples of each machine link's round trip, traffic and loss (2-300; default 10)",
    ),
    s(
        "IDN_LINK_SERVICES",
        Value,
        "Site Manager: the services machines may open streams to, `name=host:port|machine:NAME/svc|handler[@tag|tag]`, comma separated",
    ),
    s(
        "IDN_LINK_STREAMS",
        Value,
        "Site Manager: open streams per machine's link (default 64)",
    ),
    s(
        "IDN_LINK_TEST_BUSY_KBPS",
        Value,
        "Site Manager: a link test is refused while the machine's link carried more than this either way in its last sample, kbit/s (default 2000; 0: never refused for it)",
    ),
    s(
        "IDN_LINK_TEST_MB",
        Value,
        "Site Manager: the most MiB one way of a link test sends (1-1024; default 16)",
    ),
    s(
        "IDN_LINK_TEST_MS",
        Value,
        "Site Manager: the longest one way of a link test sends, ms (200-30000; default 5000)",
    ),
    s(
        "IDN_LISTEN_PASSWORD",
        Secret,
        "idn codec listen: the listeners' password",
    ),
    s(
        "IDN_LISTEN_PER_ADDRESS",
        Value,
        "idn codec listen: listeners from one address at once (default 64)",
    ),
    s(
        "IDN_LOGIN_HOURS",
        Value,
        "every program with a panel or an API session, and Voice's page: hours a login lasts (default 12; 1 to 720)",
    ),
    s(
        "IDN_LOGS_WAIT_S",
        Value,
        "Site Manager: seconds a machine has to send its logs when asked, either way (default 20; §SM.7.6)",
    ),
    s(
        "IDN_LOG_JSON",
        Value,
        "Site Manager: logs as JSON lines with a level on stdout (on/off; on by default in the sidecar)",
    ),
    s(
        "IDN_LOG_QUEUE",
        Value,
        "every program: log lines that may wait to be written, and as many for standard output (default 2000; 1 to 100000); more are left out, and counted",
    ),
    s(
        "IDN_MACHINE",
        Default,
        "machine/2: shared memory between programs on one machine (§E.26)",
    ),
    s(
        "IDN_MACHINE_NUMBERS",
        Value,
        "machine/2: frames' numbers an output keeps for its rings (64-16384; default 2048); a receiver's thread further behind leaves its frame out of the rings. This process's memory only, not the rings' shared layout",
    ),
    s(
        "IDN_MALLOC_ARENAS",
        Value,
        "glibc's most allocator arenas in IDN's long-running programs (1-64; default 4)",
    ),
    s(
        "IDN_MALLOC_MMAP_KB",
        Value,
        "glibc's fixed mmap threshold in IDN's long-running programs, KiB (16-32768; default 256)",
    ),
    s(
        "IDN_MALLOC_TUNE",
        Default,
        "glibc's allocator kept from holding freed memory (idn_common::memory; off: glibc's own behaviour)",
    ),
    s(
        "IDN_MDNS_FALLBACK",
        Default,
        "a source's name the site's Discovery Server doesn't have looked for on the local network (mDNS) too, and received as a stranger's (off: only the site's list)",
    ),
    s(
        "IDN_MEDIA_ACK_MS",
        Value,
        "media connections: the longest a receiver is asked to hold an acknowledgement back, ms (1-25; unset: the receiver's own, 25)",
    ),
    s(
        "IDN_MEDIA_OPEN_WAIT_S",
        Value,
        "files played from a network address: how long opening one waits for its server, and then reading what it holds, s (default 10; 1 to 600)",
    ),
    s(
        "IDN_MEDIA_PLAYLIST_LOOKS",
        Value,
        "files played from this machine: how often an HLS playlist without an end is looked at again, about each half part's length, with nothing new in it before it has ended (default 20; 2 to 1000)",
    ),
    s(
        "IDN_MEDIA_PORTS",
        Value,
        "media ports, one per connection: FIRST-LAST (default 29300-29499), or off (the system picks)",
    ),
    s(
        "IDN_MEDIA_TRACE",
        Test,
        "media connections: 1 logs each sending side's window, lost packets and round trip once a second",
    ),
    s(
        "IDN_MEDIA_WINDOW_PACKETS",
        Value,
        "media connections: full packets a sender may always have on their way, whatever was lost before (2-64; default 10; 2: the usual congestion control's own floor)",
    ),
    s(
        "IDN_MEDIA_WORKER",
        Value,
        "the program media files are read and made in, started with the argument media-worker (default: what the host gave, else idn-codec in IDN's programs folder)",
    ),
    s(
        "IDN_MESSAGING",
        Value,
        "Site Manager: text messages in IDN Voice (on/off; unset: as IDN_VOICE); on with IDN_VOICE off: Voice runs with messages alone",
    ),
    s(
        "IDN_MIXER_PLAYER_CACHE_GB",
        Value,
        "the desk's track player: tracks at another rate kept once converted at most, GB (default 20; 0: only those of the set list loaded); past it those not loaded for longest go",
    ),
    s("IDN_MQTT", Value, "Site Manager: its MQTT address"),
    s(
        "IDN_MQTT_COMMANDS",
        Opt,
        "Site Manager: act on commands published to its MQTT broker (`idn/<machine>/cmd/…`, `res/`, `nack/`, `to/`; idn-site-manager.md §SM.6); off unless set, the broker carrying what is published and the HTTP API being the command path",
    ),
    s(
        "IDN_MQTT_RETAINED_MAX",
        Value,
        "MQTT broker (the Site Manager's and a Node's local one): messages retained at most, all topics together; a client's past it is refused (default 100000)",
    ),
    s(
        "IDN_MQTT_RETAINED_MB",
        Value,
        "MQTT broker (the Site Manager's and a Node's local one): MiB of retained messages at most; a client's past it is refused (default 256)",
    ),
    s(
        "IDN_MULTICAST_INTERFACE",
        Value,
        "every output that chose none itself: the network its multicast stream goes out on, as this machine's IPv4 address there (default: the program's own interface where it was given one, else as the system chooses)",
    ),
    s(
        "IDN_NATIVE",
        Value,
        "the napi package's loader (index.js): another native module (.node file) to load than the package's own",
    ),
    s(
        "IDN_NETAUDIO_UNCHECKED",
        Test,
        "the IDN Node: offers the network audio device settings not yet checked on real equipment (R.32 stage 2; lab runs only)",
    ),
    s(
        "IDN_NETWORKS",
        Value,
        "every program that sends: how many networks an output that chose nothing itself sends over at once, one, both or auto, then, after a colon, the interfaces by name or address (both:eth0,eth1); default one",
    ),
    s(
        "IDN_NET_PATH",
        Value,
        "the path to other machines when the system can't tell (wired, wi-fi, tunnel): a container's virtual link reads as a tunnel on a wired network underneath",
    ),
    s("IDN_NODE", Value, "the IDN Node's endpoint; off: none"),
    s(
        "IDN_NODE_INPUT",
        Secret,
        "idn-node set KEY=-: the secret value read instead of standard input (a LAN password, a site password)",
    ),
    s(
        "IDN_NODE_SILENT_S",
        Value,
        "Site Manager: seconds a Node's trust connection may go without a report and still count as reaching it; past that, settings, commands and updates go by its link and the machine list leaves `trust` out (default 75, at least 10; Nodes report at least every 30 s; §SM.7.6)",
    ),
    s(
        "IDN_NO_LINUX_TEST",
        Script,
        "package.sh: 1 skips the Linux test run",
    ),
    s(
        "IDN_OBS_CLANG_ARGS",
        Build,
        "OBS plugin: extra arguments for its bindings",
    ),
    s("IDN_OBS_INCLUDE", Build, "OBS plugin: OBS's headers"),
    s("IDN_OBS_LIB", Build, "OBS plugin: OBS's libraries"),
    s(
        "IDN_OBS_SHQ_GPU",
        Value,
        "OBS plugin: SpeedHQ on the GPU (on) or the CPU (off); else as the source says",
    ),
    s(
        "IDN_ODBC_LIB",
        Build,
        "The Node with the odbc feature: where libodbc is",
    ),
    s(
        "IDN_OFFLINE_DESK_KEY",
        Secret,
        "the IDN Node: hands an offline desk it starts the key of that run (its API's password from the network)",
    ),
    s(
        "IDN_OSC_PUSH_MS",
        Value,
        "the IDN Mixer: the shortest time between two pushes of changes to an OSC subscriber, in ms (10-1000, default 50)",
    ),
    s(
        "IDN_PACKAGE_FRESH",
        Script,
        "package.sh: 1 starts a run over instead of resuming the last one",
    ),
    s(
        "IDN_PACKAGE_NAPI",
        Script,
        "package.sh: builds the Node.js add-on's release file too, as --napi does (on unless empty or off)",
    ),
    s(
        "IDN_PASSPHRASE",
        Secret,
        "the site's passphrase, at least 8 characters: a machine that knows it joins the site by itself, nobody asked, and media between machines that know it is encrypted (the site's keys are not)",
    ),
    s(
        "IDN_PICTURE_WAIT_MS",
        Value,
        "every IDN program: how long a picture may wait in one queue on its way, in ms, before the oldest goes when a newer comes (default 100; 20 to 5000; 0: limited by the queue's number of pictures only)",
    ),
    s(
        "IDN_PLAYER_10BIT",
        Default,
        "the file player: a 10-bit file's pictures sent in 10 bits (off: 8, less CPU and network)",
    ),
    s(
        "IDN_PLUGINS_NO_SHM",
        Opt,
        "plugin host: sound through its pipe, not shared memory",
    ),
    s("IDN_PLUGIN_HOST", Value, "the plugin host program to start"),
    s(
        "IDN_PORTMAP",
        Opt,
        "Site Manager: ask the router to forward the QUIC port (PCP, NAT-PMP, UPnP IGD) and offer what it maps to machines on the WebSocket (idn-link.md §L.4.4; off unless set; the site setting takes its place once set)",
    ),
    s(
        "IDN_PORTMAP_GATEWAY",
        Value,
        "Site Manager: the router's IPv4 address for PCP and NAT-PMP port mapping (default: the default route's gateway, found on Linux only; idn-link.md §L.4.4)",
    ),
    s(
        "IDN_PUBLIC_SCAN",
        Script,
        "export-public.sh: the file saying what an export must not contain",
    ),
    s(
        "IDN_PUBLIC_URLS",
        Value,
        "Site Manager: its public addresses",
    ),
    s(
        "IDN_QUALITY_STEP",
        Value,
        "adapt/1: the qualities receivers are given lie this far apart, so they share encodes (1-20; default 4; 1: each its own)",
    ),
    s("IDN_QUIC", Value, "Site Manager: its QUIC address"),
    s(
        "IDN_QUIC_PUBLIC",
        Value,
        "Site Manager: the public host:port addresses of its QUIC port, comma separated (at most 8), offered in this order to machines on the WebSocket (idn-link.md §L.4.4)",
    ),
    s(
        "IDN_RCLONE",
        Value,
        "backup: the rclone program to run (default: beside IDN's programs)",
    ),
    s(
        "IDN_REAL_PLUGINS",
        Test,
        "plugin host test: a folder of real plugins",
    ),
    s(
        "IDN_RELEASE_KEYS",
        Value,
        "IDN Site Manager: carriers' release keys it trusts besides its own (PRODUCT:HEX entries, comma-separated: each key signs that product's releases only)",
    ),
    s(
        "IDN_RELEASE_MAX_GB",
        Value,
        "IDN Site Manager: the largest release file it takes (LAN and link), in GiB (default 8)",
    ),
    s(
        "IDN_REQUESTS_PER_MACHINE",
        Value,
        "Site Manager: the most requests one machine may have waiting for an answer (default 16, 1 to 256); one more is refused",
    ),
    s(
        "IDN_REVOCATIONS_FIRST",
        Value,
        "Site Manager: sidecar: machine links wait after each start until the application applies its revocations (on/off, default on)",
    ),
    s("IDN_ROUTING_LOG", Opt, "routing: log each route's notes"),
    s(
        "IDN_SEEN_PER_MACHINE",
        Value,
        "Site Manager: the most ids of one machine's items kept to tell a repeat by, for a day (default 1000000, 1000 to 100000000); past it the machine's oldest go",
    ),
    s(
        "IDN_SETTINGS_RETRY_S",
        Value,
        "Site Manager: seconds between tries of settings a machine hasn't taken yet, while it is reached either way (default 15, at least 1; §SM.5.3)",
    ),
    s(
        "IDN_SHARE_DIRECT",
        Default,
        "Wayland screens: read straight from the compositor where it allows (else the portal)",
    ),
    s(
        "IDN_SHARE_DMABUF",
        Default,
        "Wayland screens: the desktop's pictures taken as DMA-BUF on the GPU",
    ),
    s(
        "IDN_SHM_GROUP",
        Value,
        "machine/2: the group whose other accounts' programs may read and write this program's rings (Linux: when it is in the group too; Windows: the rings' access list) (§E.26; default idn; off: this account only)",
    ),
    s(
        "IDN_SHOT",
        Test,
        "plugin host test: screenshots of plugin windows",
    ),
    s(
        "IDN_SHQ_DECODE",
        Value,
        "switcher, display: SpeedHQ made into pictures by the gpu (the inverse DCT) or the cpu, always; auto (the default): both tried once on the stream's own pictures, the GPU first, and the better one kept for that size and rate on this machine",
    ),
    s(
        "IDN_SHQ_GPU_MOST_MB",
        Value,
        "tests: the largest picture SpeedHQ decoding takes on the GPU, in MB (larger ones on the CPU)",
    ),
    s(
        "IDN_SIDECAR",
        Opt,
        "Site Manager: run as an application's own endpoint, no MQTT broker (idn-site-manager-sidecar.md)",
    ),
    s(
        "IDN_SIDECAR_IMAGE",
        Value,
        "the sidecar's compose file (installer/docker): the image to run (default idn-site-manager-sidecar:latest)",
    ),
    s(
        "IDN_SITE_HOST_NAME",
        Value,
        "the name of the machine a Site Manager runs on (its Node sets it; a restore)",
    ),
    s(
        "IDN_SITE_HOST_SPKI",
        Value,
        "the key of the machine a Site Manager runs on, hex (its Node sets it; a restore)",
    ),
    s(
        "IDN_SITE_LINK_RELAY",
        Value,
        "idn link connect: the IDN Node's loopback relay to the site's door (set by the Node)",
    ),
    s(
        "IDN_SITE_LINK_SLEW_PPM",
        Value,
        "idn link: how fast the times of a far source's pictures and sound are moved here, together, to follow its clock and the way, in parts per million (default 500, 10 to 10000)",
    ),
    s(
        "IDN_SITE_LINK_SOURCES",
        Value,
        "idn link: the most sources of one far end offered here (default 256, 1 to 1024); the rest are left out, said once in the log",
    ),
    s(
        "IDN_SITE_LINK_TOKEN",
        Secret,
        "idn link: the loopback hand-off's token (set by the Node or the Site Manager)",
    ),
    s(
        "IDN_SITE_MANAGER_ARGS",
        Value,
        "the Site Manager's Linux service unit (installer/linux): more arguments, from idn-site-manager.env",
    ),
    s(
        "IDN_SITE_MANAGER_DIR",
        Value,
        "the Site Manager's state folder",
    ),
    s(
        "IDN_SITE_MANAGER_IMAGE",
        Value,
        "the Site Manager's compose file (installer/docker): the image to run (default idn-site-manager:latest)",
    ),
    s("IDN_SITE_PASSWORD", Secret, "the Site Manager's password"),
    s(
        "IDN_SITE_SERVICE",
        Test,
        "the site's mDNS service type (tests: one of their own)",
    ),
    s(
        "IDN_SNAPSHOT_DIR",
        Value,
        "Site Manager: the folders /api/snapshot may write into (comma separated; every mode)",
    ),
    s(
        "IDN_SOUND_SAFETY_PCT",
        Value,
        "displays, plug-ins, idn audio recv and hosts that play on a card: percent of the delay a source's connection itself needs that are waited on top, never less than 0.3 ms (0-50; default 5; 0: the 0.3 ms alone); a desk, a switcher and in-ears have a setting of their own",
    ),
    s(
        "IDN_SOUND_STATUS_FAST",
        Opt,
        "idn audio send and recv: the status line each second and not every ten; idn-display: the delay of picture and sound, part by part, each second, on its error output (of the display service: on the service's, so in the Node's log where that runs it)",
    ),
    s(
        "IDN_SOUND_THREADS",
        Value,
        "every program that sends: the most threads one output's sound is sent by (1-32; default half the machine's cores, 8 at most). One does it until it has too much to do",
    ),
    s(
        "IDN_SOUND_WAIT_MS",
        Value,
        "every program that sends: ms sound may wait for a receiver that is slow to take it, before the oldest is left out (50-5000; default 500)",
    ),
    s(
        "IDN_SOURCE_ASK_MS",
        Value,
        "every program that receives: ms an IDN link may hear nothing before its source is sent something to answer, and its port asked 300 ms (or three round trips) later if it doesn't (100-2000; default 500)",
    ),
    s(
        "IDN_SOURCE_GONE_MS",
        Value,
        "every program that receives: ms an IDN link may hear nothing, although its source was asked, before the source is lost and connected to anew (1000-6000; default 3000; 6000: left to the link's idle timeout)",
    ),
    s(
        "IDN_SQLITE_ODBC",
        Test,
        "The SQL module's tests: the SQLite ODBC driver's library",
    ),
    s(
        "IDN_STALLED_HOOK_CHILD",
        Test,
        "shutdown test: marks its child process",
    ),
    s(
        "IDN_STATE_DIR",
        Value,
        "where the programs keep their state",
    ),
    s(
        "IDN_STOP_WAIT_MS",
        Value,
        "programs that run others (the Node, the switcher, the Site Manager): how long one asked to stop may take before it is ended, in ms (default 2000, 100 to 60000)",
    ),
    s(
        "IDN_STOP_WORD",
        Value,
        "set by the IDN Node's supervisor for the programs it runs: a file that is there while one is stopped because somebody asked for that (supervisor::stop_was_asked), not because whoever runs it ends",
    ),
    s(
        "IDN_STORAGE_FOLDERS",
        Value,
        "Site Manager: the folders a storage location made over an endpoint's API (/api/storage) may lie in, comma separated; unset: no folder locations over it",
    ),
    s(
        "IDN_STORAGE_RAW_RCLONE",
        Opt,
        "Site Manager: storage locations of kind rclone may be made over an endpoint's API (/api/storage) too",
    ),
    s(
        "IDN_STORE",
        Secret,
        "Site Manager: the store: unset or `redb` (site.redb), a postgres:// URL or a key=value connection string (idn-store.md §ST.10)",
    ),
    s(
        "IDN_STORE_ANSWER_TIMEOUT",
        Value,
        "Site Manager: seconds a call to the Postgres store waits before the server is asked whether it is still there; one that doesn't answer that in about 3 s is taken as gone and every call fails at once until it does, a slow statement is waited for (default 5; 0: never asked)",
    ),
    s(
        "IDN_STORE_CA",
        Value,
        "Site Manager: a PEM file of certificates to trust for the Postgres store's TLS, those alone in place of the public authorities, and the server's certificate then checked (sslmode unset or require is taken as verify-ca, as libpq does; the URL's sslrootcert does the same)",
    ),
    s(
        "IDN_STORE_KEY",
        Secret,
        "Site Manager: a key (64 hex digits) the state folder's files are sealed under in the Postgres store, so a copy of the database alone doesn't give them away (idn-store.md §ST.6); without the key they were sealed under the start fails",
    ),
    s(
        "IDN_STORE_KEY_OLD",
        Secret,
        "Site Manager: the key the Postgres store's files were sealed under before: with IDN_STORE_KEY they are sealed again under the new one, alone they are opened and kept unsealed",
    ),
    s(
        "IDN_STORE_MIGRATE",
        Opt,
        "Site Manager: make the Postgres store's schema and tables at the start",
    ),
    s(
        "IDN_STORE_POOL",
        Value,
        "stores on Postgres: how many connections for reads the stores of one process that connect to the same database with the same settings share at the most, one store one less (default 8, at least 2; 0: none shared, each store has up to 4 of its own)",
    ),
    s(
        "IDN_STORE_READER_IDLE",
        Value,
        "a store on Postgres: how long, in seconds, a connection beyond those at rest (each store's writer, and one for reads) stays open unused (default 300; 0: for good)",
    ),
    s(
        "IDN_STORE_SCHEMA",
        Value,
        "Site Manager: the Postgres store's schema (one per tenant; default idn)",
    ),
    s(
        "IDN_STORE_STATEMENT_TIMEOUT",
        Value,
        "Site Manager: the longest one statement of the Postgres store's writer may run, in seconds (default 60; 0: no limit; a statement_timeout in the URL's options is kept instead)",
    ),
    s(
        "IDN_STREAM_IDLE_S",
        Value,
        "Site Manager: seconds a stream with no bytes either way stays open (default 1800)",
    ),
    s(
        "IDN_STREAM_VOICE_NOTICES",
        Value,
        "Site Manager as an endpoint: Voice's live notices held for the event stream's reader; past it the oldest go (default 1024; 16 to 65536)",
    ),
    s(
        "IDN_STUN",
        Value,
        "Site Manager: STUN servers for hole punching, comma separated (default stun.cloudflare.com:3478, stun.l.google.com:19302; off: none, idn-link.md §L.4.4)",
    ),
    s(
        "IDN_SUPERVISED",
        Opt,
        "set by the IDN Node's supervisor for the programs it runs: a program ending with 75 (supervisor::AGAIN_NOW) is started again at once (a desk moved to a new sample rate)",
    ),
    s(
        "IDN_SWITCHER_CLOCK",
        Value,
        "switcher: what its frame clock follows: auto (the site's time while usable, the default) or own",
    ),
    s(
        "IDN_SWITCHER_COEFS",
        Default,
        "switcher: SpeedHQ cameras reconstructed on its GPU",
    ),
    s(
        "IDN_SWITCHER_DELAYS_WHOLE",
        Opt,
        "switcher: delayed pictures that don't fit in the GPU's memory are all kept and shown, at the cost of the program's frames (default: fewer of them are shown)",
    ),
    s(
        "IDN_SWITCHER_DELAY_MB",
        Value,
        "switcher: the memory the pictures of an input kept for its delay inputs may take at most, MiB (64 or more; default no limit); past it the delay is cut short",
    ),
    s(
        "IDN_SWITCHER_FILTERS_CPU",
        Opt,
        "switcher: inputs' filters on the CPU",
    ),
    s(
        "IDN_SWITCHER_GPU_COPIES",
        Opt,
        "switcher: on an integrated GPU, copy pictures as on a card of its own",
    ),
    s(
        "IDN_SWITCHER_GPU_FAIL_TEST",
        Test,
        "idn-switcher: the compositor's GPU given up as failed about 5 s in, once, to see it taken again",
    ),
    s(
        "IDN_SWITCHER_GPU_INPUTS",
        Default,
        "switcher: inputs given its GPU (pictures kept there, §E.27)",
    ),
    s(
        "IDN_SWITCHER_GPU_MIXES",
        Default,
        "switcher: mixes sent from the GPU while taken there",
    ),
    s(
        "IDN_SWITCHER_GPU_PREVIEW",
        Default,
        "switcher: the preview output drawn and sent on its GPU",
    ),
    s(
        "IDN_SWITCHER_GRID_PICK",
        Default,
        "switcher: a faster source's pictures picked by the site's grid while both are on the site's time (off: taken as they come)",
    ),
    s(
        "IDN_SWITCHER_HDR_WAITING",
        Value,
        "switcher: how many pictures of an HDR program may wait for the thread that makes them HDR and sends them while it is recorded or streamed (default 4, 1 to 32); past it the oldest is left out, and counted",
    ),
    s(
        "IDN_SWITCHER_HELD_MB",
        Value,
        "switcher: the memory an input's delayed pictures may take at most, MiB, here and on the GPU (default 2048, 64 or more, and no more than the machine has); past it the oldest are shown early",
    ),
    s(
        "IDN_SWITCHER_KEPT_GPU_MB",
        Value,
        "switcher: the memory on the GPU the pictures an input keeps for its picture delay and its delay inputs may take, MiB (default 512); past it the newest are read into this machine's memory",
    ),
    s(
        "IDN_SWITCHER_KEPT_GPU_READ",
        Value,
        "switcher: the most of each frame's time that reading those may take, percent (default 25; 0: none are read); what can't be read in that isn't kept, and the delayed pictures are shown less often",
    ),
    s(
        "IDN_SWITCHER_KEPT_GPU_TOTAL_MB",
        Value,
        "switcher: the memory on the GPU those pictures of all inputs together may take, MiB (default a quarter of the GPU's memory, 1024 where that isn't known); past it the inputs that keep most there keep less",
    ),
    s(
        "IDN_SWITCHER_LOCAL",
        Default,
        "switcher: its own file players in-process",
    ),
    s(
        "IDN_SWITCHER_PICTURE_PRIORITY",
        Default,
        "switcher: the thread that makes the program's pictures runs ahead of the machine's ordinary work while the GPU composes, behind the sound",
    ),
    s(
        "IDN_SWITCHER_READ_KEPT",
        Value,
        "switcher: how many of the program's frames may wait on the GPU for its receivers to read them (default 4, 1 to 16); past it the oldest nobody reads yet is passed over for the newest",
    ),
    s(
        "IDN_SWITCHER_RING_READ",
        Default,
        "switcher: a program only receivers want in memory read back by their own threads, straight into shared memory where only that wants it (off: by the frame clock, into this memory)",
    ),
    s(
        "IDN_SWITCHER_SAME_FRAME",
        Opt,
        "switcher: a frame composed on the GPU goes out in the turn it was composed in, not with the next (a frame less delay, for a GPU that is done well inside a frame)",
    ),
    s(
        "IDN_SWITCHER_SCENES_CPU",
        Opt,
        "switcher: scenes drawn on the CPU",
    ),
    s(
        "IDN_SWITCHER_SCENES_ON_CLOCK",
        Default,
        "switcher: with a GPU, the scenes in use drawn as part of the frames that show them, from the same pictures (off: by a thread of their own, ahead of the frames)",
    ),
    s(
        "IDN_SWITCHER_SEND_LATE_MS",
        Value,
        "switcher: sound handed to its outputs later than this after it was due is counted as sent late, ms (default 10, 0 to 1000)",
    ),
    s(
        "IDN_SWITCHER_SOFTWARE_GPU",
        Opt,
        "switcher: allow a software GPU",
    ),
    s(
        "IDN_SWITCHER_SOUND_AHEAD_PCT",
        Value,
        "switcher: where pictures leave after they are due, how much of each stretch of sound handed on (10.7 ms) may leave ahead of its own picture, % (default 50: its middle leaves with its picture; 100: its first sample; 0: its last)",
    ),
    s(
        "IDN_SWITCHER_SOUND_WAIT_MS",
        Value,
        "switcher: how long the stream's sound goes on from its old source at most while the new one gets ready, ms, beside the new one's delay (default 500, 0 to 5000; 0: changed at once, silent until the new one plays)",
    ),
    s(
        "IDN_SYNC_CLOCK_EARLY_FOR_MS",
        Value,
        "sync: how long the clock of a source that names this machine's site clock must have been ahead before it is no longer believed, ms (default 250, 0 to 60000)",
    ),
    s(
        "IDN_SYNC_CLOCK_EARLY_MOST_MS",
        Value,
        "sync: how far the clock of a source that names this machine's site clock may be off before it is no longer believed, beside what the measurement can err by, ms (default 20, 1 to 10000)",
    ),
    s(
        "IDN_SYNC_CLOCK_LATE_FOR_MS",
        Value,
        "sync: how long the clock of a source that names this machine's site clock must have been behind before it is no longer believed, ms (default 1000, 0 to 60000)",
    ),
    s(
        "IDN_SYNC_CLOCK_RIGHT_FOR_S",
        Value,
        "sync: how long a source's site clock must have been right before it is believed again, s (default 10, 1 to 600)",
    ),
    s(
        "IDN_SYNC_FALL_AFTER_S",
        Value,
        "sync: how long a group's delay is held after a receiver last needed all of it, before it comes down, s (default 30, 5 to 600)",
    ),
    s(
        "IDN_SYNC_MAX_NEED_MS",
        Value,
        "sync: the most a receiver may ask to wait",
    ),
    s(
        "IDN_SYNC_MAX_OPEN_NEED_MS",
        Value,
        "sync: the most a receiver without the site's credentials may ask to wait, ms (default 500)",
    ),
    s(
        "IDN_SYNC_RISE_AFTER",
        Value,
        "sync: in how many separate seconds of the last 10 pictures must have been late before a receiver needs more for it (default 2, 1 to 10)",
    ),
    s(
        "IDN_SYNC_SETTLE_MS",
        Value,
        "sync: how long a new connection's pictures don't count in what its receiver needs, ms (default 1000, at most 10000)",
    ),
    s(
        "IDN_TEMP_LEFTOVER_S",
        Value,
        "every program: seconds after which a temporary file a write left behind (its process died mid-write) is removed from the state folder at start (default 3600, at least 600)",
    ),
    s(
        "IDN_TENANTS",
        Value,
        "Site Manager: a tenants file (JSON): one sidecar Site Manager per application tenant in this process, each request routed by its Host (idn-site-manager-tenants.md)",
    ),
    s("IDN_TEST_LOG", Test, "tests: the library's log printed"),
    s(
        "IDN_TEST_PLAIN_NDI",
        Test,
        "tests: talk the plain NDI-Compatible protocol (no IDN extensions)",
    ),
    s(
        "IDN_TEST_POSTGRES",
        Test,
        "The store tests: a Postgres URL to test in",
    ),
    s(
        "IDN_TEST_POSTGRES_TLS",
        Test,
        "the store's TLS test: a Postgres URL with TLS on, whose sslrootcert names the server's authority",
    ),
    s(
        "IDN_TEST_REQUIRE",
        Test,
        "tests: the needs that must be here, comma separated (postgres, s3, gpu, ffmpeg, ...: testing::NEEDS) or all: a test skipping itself for want of one fails instead",
    ),
    s(
        "IDN_TEST_S3",
        Test,
        "the object store tests: a store to test in, as endpoint,region,bucket,access key,secret key (path-style)",
    ),
    s(
        "IDN_TOKEN",
        Secret,
        "idn iem listen: the desk token when --token isn't given",
    ),
    s(
        "IDN_TOKENS_KEPT_DAYS",
        Value,
        "Site Manager: days a join token is kept after it ran out (default 30; 0 to 3650)",
    ),
    s(
        "IDN_TOKENS_PER_USER",
        Value,
        "Site Manager: one user's most login tokens in the record revoked one by one; past it that user's soonest ending leave it (default 200; 10 to 10000; §SM.3.5)",
    ),
    s(
        "IDN_TRUST_PROXY",
        Value,
        "Site Manager: addresses of tunnels or proxies whose forwarded-address headers are believed (comma-separated; loopback too); with IDN_TENANTS, the default of a tenant that names none",
    ),
    s(
        "IDN_TUNNEL",
        Value,
        "Site Manager: run a Cloudflare Tunnel: token, quick or off (default off; idn-site-manager.md §SM.17)",
    ),
    s(
        "IDN_TUNNEL_HOST",
        Value,
        "Site Manager: the public name its Cloudflare Tunnel serves (added to the machines' addresses)",
    ),
    s(
        "IDN_TUNNEL_TOKEN",
        Secret,
        "Site Manager: its Cloudflare Tunnel's token",
    ),
    s(
        "IDN_UPDATE_INSTALL_TIMEOUT_S",
        Value,
        "the Node: seconds a carrier's install may stay `installing` before it is recorded failed (default 3600)",
    ),
    s(
        "IDN_UPDATE_SENDS",
        Value,
        "Site Manager: update offers sent at once in a rollout (default 16; 1 to 256)",
    ),
    s("IDN_VAAPI_DEVICE", Value, "VA-API: the render node"),
    s(
        "IDN_VALUES_PER_MACHINE",
        Value,
        "Site Manager: the most values kept as one machine's newest, retained on MQTT (default 10000, 1 to 1000000); a new name past it isn't kept",
    ),
    s(
        "IDN_VIEW_HOSTS",
        Value,
        "viewing and listening pages without a password: other names they answer to (comma-separated)",
    ),
    s(
        "IDN_VIEW_ORIGINS",
        Value,
        "idn codec view: pages on other origins that may use it without a password (comma-separated, http://HOST:PORT)",
    ),
    s(
        "IDN_VIEW_PASSWORD",
        Secret,
        "idn codec: the viewers' password",
    ),
    s(
        "IDN_VOICE",
        Value,
        "Site Manager: IDN Voice at /voice and its ports (on/off; off by default in the sidecar; elsewhere: Voice runs in the idn-voice-server program, which takes this and IDN_MESSAGING from the Site Manager)",
    ),
    s(
        "IDN_VOICE_CERT_SHA256",
        Value,
        "IDN Voice: the SHA-256 of the certificate handsets reach it by (a proxy's), told to handsets at enrolment (idn-voice.md §V.13)",
    ),
    s(
        "IDN_VOICE_FEED_TOKEN",
        Secret,
        "idn codec voice-feed / voice-out: the token the Site Manager gave the program (§V.9)",
    ),
    s(
        "IDN_VOICE_HTTPS",
        Value,
        "IDN Voice at the Site Manager (IDN's link on the same UDP address) or in idn-voice-server: its HTTPS listener (ADDR:PORT, PORT, or off; default [::]:29203, every address, IPv4 too; at a Site Manager whose API has a port of its own that one plus one)",
    ),
    s(
        "IDN_VOICE_LINK",
        Value,
        "idn-voice-server: the UDP address of IDN's link for handsets, Voice's own (ADDR:PORT, PORT, or off; default: the HTTPS port's number on every address)",
    ),
    s(
        "IDN_VOICE_LINK_PUBLIC",
        Value,
        "idn-voice-server: where that link is reached from outside (comma-separated HOST:PORT), told to handsets beside the server's own addresses",
    ),
    s(
        "IDN_VOICE_LOCAL_PORT",
        Value,
        "idn-voice-server: the port on 127.0.0.1 where programs on this machine reach Voice over plain HTTP (its feeds, the administrators' API with the program key; default 29205, or a free one while that is another program's; 0: a free one; the Site Manager's GET /api/v1/voice names it as local)",
    ),
    s(
        "IDN_VOICE_ORIGINS",
        Value,
        "IDN Voice: other origins whose web pages may use it, guests included (comma-separated https://HOST[:PORT]; unset: the site's own pages alone)",
    ),
    s(
        "IDN_VOICE_REC_DELETE_TRIES",
        Value,
        "IDN Voice at the Site Manager: tries of one recording's removal from its storage location before it is left there (default 3)",
    ),
    s(
        "IDN_VOICE_REC_FOLDER",
        Value,
        "IDN Voice at the Site Manager: the folder in the storage location the recordings go under (default voice; /: its top)",
    ),
    s(
        "IDN_VOICE_REC_LOCATION",
        Value,
        "IDN Voice at the Site Manager: the id of the storage location the recordings are kept in (IDN_VOICE_REC_STORE=location)",
    ),
    s(
        "IDN_VOICE_REC_RETRY_MAX_S",
        Value,
        "IDN Voice at the Site Manager: the longest wait between tries while the recordings' location fails, seconds (default 300)",
    ),
    s(
        "IDN_VOICE_REC_RETRY_MIN_S",
        Value,
        "IDN Voice at the Site Manager: the first wait after the recordings' location failed, seconds (default 5)",
    ),
    s(
        "IDN_VOICE_REC_SITE",
        Value,
        "IDN Voice at the Site Manager: the site's part of the recordings' names (default the site CA's fingerprint, first 16 hex digits)",
    ),
    s(
        "IDN_VOICE_REC_STORE",
        Value,
        "IDN Voice at the Site Manager: where recordings are kept (database or location; default database)",
    ),
    s(
        "IDN_VOICE_REC_TIMEOUT_S",
        Value,
        "IDN Voice at the Site Manager: the longest one recording's sending, reading or removal may take, seconds (default 120)",
    ),
    s(
        "IDN_VOICE_REC_UPLOADS",
        Value,
        "IDN Voice at the Site Manager: recordings sent to their location at once (default 2)",
    ),
    s(
        "IDN_VOICE_SERVER_AWAY_S",
        Value,
        "Site Manager with Voice elsewhere: seconds its Voice server isn't heard before the health calls it a problem (voice_away; default 30)",
    ),
    s(
        "IDN_VOICE_SITE_AWAY_S",
        Value,
        "idn-voice-server: seconds what the Site Manager last said of the site's users is believed while it doesn't answer; their sessions end after that (default 600; 0: for ever)",
    ),
    s(
        "IDN_VOICE_SITE_RECORD_TRIES",
        Value,
        "idn-voice-server: how often the Site Manager may fail to take one audit record or publication, a look each time, before the one after it is tried in its place; that one taken, the first is left out and logged (default 10)",
    ),
    s(
        "IDN_VOICE_SITE_REFRESH_S",
        Value,
        "idn-voice-server: seconds between two looks at the Site Manager for what changed: users, passwords, withdrawn tokens (default 5)",
    ),
    s(
        "IDN_VOICE_START_TOLD_S",
        Value,
        "idn-voice-server: seconds Voice may take to start, tried again meanwhile, before the event voice_failed says that it couldn't (default 30; 0: at once)",
    ),
    s(
        "IDN_VOICE_TRANSCRIPT_IN_PROCESS",
        Value,
        "IDN Voice at the Site Manager: on = whisper for transcripts runs in this process, with no worker program (default off)",
    ),
    s(
        "IDN_VOICE_TRANSCRIPT_MODELS",
        Value,
        "IDN Voice at the Site Manager: the folder whisper's models for transcripts are read from (default: models in the state folder)",
    ),
    s(
        "IDN_VOICE_TRANSCRIPT_THREADS",
        Value,
        "IDN Voice at the Site Manager: the CPU threads one transcript job uses (default 0: all but two)",
    ),
    s(
        "IDN_VOICE_TRANSCRIPT_WORKER",
        Value,
        "IDN Voice at the Site Manager: the program whisper runs in for transcripts (default: looked for beside this one)",
    ),
    s(
        "IDN_VOICE_URLS",
        Value,
        "IDN Voice: the addresses handsets are told to reach it at (comma-separated https:// URLs)",
    ),
    s(
        "IDN_VULKAN_ENCODE",
        Default,
        "Vulkan Video encoders (FFmpeg's *_vulkan) offered",
    ),
    s(
        "IDN_WASAPI_LOW",
        Default,
        "idn-audio on Windows: the low-latency shared mode (IAudioClient3) under 10 ms",
    ),
    s(
        "IDN_WORKER_SECRET",
        Secret,
        "idn-session --desktop: the one-time secret the Node's service launched it with (§N.48.2)",
    ),
    s("IDN_WORKER_THREADS", Value, "the worker pool's threads"),
];

/// The variable named `name` as registered; panics (in tests and debug builds) for one
/// that isn't, so a new one can't be read without being listed.
fn known(name: &str) -> &'static Switch {
    let found = ALL.iter().find(|s| s.name == name);
    debug_assert!(
        found.is_some(),
        "{name} is not in idn_common::switches::ALL"
    );
    found.unwrap_or(&ALL[0])
}

/// Whether `v` says off: the off words of [`crate::text::parse_on_off`] (`0`, `off`,
/// `false`, `no`, any case), the one list settings and switches share.
pub fn says_off(v: &str) -> bool {
    crate::text::parse_on_off(v) == Some(false)
}

/// Whether the switch `name` is on: a [`Kind::Default`] one unless set off, any other
/// only when set and not off.
pub fn on(name: &str) -> bool {
    let k = known(name).kind;
    match std::env::var(name) {
        Ok(v) => !says_off(&v),
        Err(_) => k == Kind::Default,
    }
}

/// Whether the switch `name` is off (`!on`).
pub fn off(name: &str) -> bool {
    !on(name)
}

/// The variable `name`'s value, if set and not empty.
pub fn value(name: &str) -> Option<String> {
    known(name);
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Secret switch `name` if set, else the first line typed on standard input after
/// `prompt` (printed on standard output), its line end trimmed: a passphrase for a
/// command run by hand or from a script.
pub fn secret_or_ask(name: &str, prompt: &str) -> std::io::Result<String> {
    if let Some(v) = value(name) {
        return Ok(v);
    }
    println!("{prompt}");
    let mut l = String::new();
    std::io::stdin().read_line(&mut l)?;
    Ok(l.trim_end_matches(['\r', '\n']).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_once_each_in_order() {
        for w in ALL.windows(2) {
            assert!(w[0].name < w[1].name, "{} before {}", w[0].name, w[1].name);
        }
    }

    #[test]
    fn off_is_said_one_way() {
        for v in ["0", "off", "OFF", "false", "No", " 0 "] {
            assert!(says_off(v), "{v}");
        }
        for v in ["1", "on", "yes", "true", "f32"] {
            assert!(!says_off(v), "{v}");
        }
    }

    /// What is on unless set off is a [`Kind::Default`]: an [`Kind::Opt`] is off while not
    /// set. (Sharing the cloud's speed limit was an `Opt`, and so never on by itself.)
    #[test]
    fn what_is_described_by_its_off_is_on_by_default() {
        for s in ALL.iter().filter(|s| s.kind == Kind::Opt) {
            assert!(!s.what.starts_with("off:"), "{}", s.name);
        }
        assert_eq!(known("IDN_CLOUD_SPEED_SHARE").kind, Kind::Default);
        if std::env::var_os("IDN_CLOUD_SPEED_SHARE").is_none() {
            assert!(on("IDN_CLOUD_SPEED_SHARE"));
        }
    }

    /// A variable whose name says it holds a secret is one ([`Kind::Secret`]: kept out of
    /// the programs IDN starts), but for the few listed here; and those whose name doesn't
    /// say so.
    #[test]
    fn names_that_sound_secret_are_secret() {
        const WORDS: [&str; 12] = [
            "KEY",
            "KEYS",
            "TOKEN",
            "TOKENS",
            "PASSWORD",
            "PASSWORDS",
            "PASSPHRASE",
            "PASSPHRASES",
            "SECRET",
            "SECRETS",
            "PIN",
            "PINS",
        ];
        // Public keys, and two numbers.
        const NOT_SECRET: [&str; 3] = [
            "IDN_RELEASE_KEYS",
            "IDN_TOKENS_KEPT_DAYS",
            "IDN_TOKENS_PER_USER",
        ];
        // Addresses that may hold a login.
        const SECRET_TOO: [&str; 3] = ["IDN_CODEC_INGEST_URL", "IDN_NODE_INPUT", "IDN_STORE"];
        for name in NOT_SECRET.iter().chain(&SECRET_TOO) {
            assert!(ALL.iter().any(|s| s.name == *name), "{name} is gone");
        }
        for s in ALL {
            let sounds = s.name.split('_').any(|w| WORDS.contains(&w));
            let want = (sounds && !NOT_SECRET.contains(&s.name)) || SECRET_TOO.contains(&s.name);
            if want {
                assert_eq!(s.kind, Kind::Secret, "{}", s.name);
            }
        }
    }

    /// Every `IDN_*` name in the code's sources is listed (so none grows up unknown again):
    /// the Rust sources' quoted names, and every name the scripts, the JavaScript, the
    /// service units, `.env` and compose files read or set.
    #[test]
    fn every_name_in_the_code_is_listed() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut missing = std::collections::BTreeSet::new();
        let mut stack = vec![
            root.join("core"),
            root.join("media"),
            root.join("tools"),
            root.join("scripts"),
            root.join("installer"),
        ];
        let known = |name: &str| ALL.iter().any(|s| s.name[4..] == *name);
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    if p.file_name()
                        .is_some_and(|n| n != "target" && n != "node_modules")
                    {
                        stack.push(p);
                    }
                    continue;
                }
                let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("");
                let script = matches!(
                    ext,
                    "js" | "mjs" | "cjs" | "sh" | "service" | "env" | "yml" | "yaml"
                );
                if ext != "rs" && !script {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                // Rust: a quoted name; elsewhere any whole name (`$IDN_X`,
                // `process.env.IDN_X`, `IDN_X=`).
                for (at, _) in text.match_indices("IDN_") {
                    let before = text[..at].chars().next_back();
                    let part = &text[at + 4..];
                    let name: String = part
                        .chars()
                        .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                        .collect();
                    let whole = !name.is_empty()
                        && !name.ends_with('_')
                        && before.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
                    let read = if script {
                        whole
                    } else {
                        whole && before == Some('"') && part[name.len()..].starts_with('"')
                    };
                    if read && !known(&name) {
                        missing.insert(format!("IDN_{name} ({})", p.display()));
                    }
                }
            }
        }
        assert!(missing.is_empty(), "not in switches::ALL: {missing:?}");
    }
}
