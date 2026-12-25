# Changelog

Notable changes to the `idn-open-protocol` library and the programs built on it, for
people who integrate against the crate. Newest first.

## How to read this, and what to depend on

- **Versioning.** The crate is pre-1.0 (`0.y.z`). Under Cargo's rules a `0.y` → `0.(y+1)`
  bump may change the public API; a `0.y.z` → `0.y.(z+1)` bump does not. We follow that:
  breaking changes to the library API land on a minor bump and are listed here.
- **Pin a released tag.** Integrators should depend on a tagged release, not `main`.
  The repository is https://github.com/ADC-Industries/idn-open-protocol; the current tag
  is the newest release on its releases page
  (https://github.com/ADC-Industries/idn-open-protocol/releases). `main` moves between
  releases and may break at any commit; tags do not move. In `Cargo.toml`, with `TAG`
  that release's tag:

  ```toml
  idn-open-protocol = { git = "https://github.com/ADC-Industries/idn-open-protocol", tag = "TAG" }
  ```

- **Structs you only read are `#[non_exhaustive]`.** Returned/monitoring types
  (`api::OutputStats`, `api::TappedFrame`, the `api::SendError` enum) carry
  `#[non_exhaustive]`, so new fields/variants can be added without breaking you — provided
  you match with a trailing `..` and never destructure them exhaustively.
- **Structs you build take `..Default::default()` or a constructor.** `PublisherConfig`
  implements `Default`; `OutputConfig` starts from `OutputConfig::new(name)`. Build them
  that way, not with an exhaustive struct literal, so a later added field doesn't break you:

  ```rust
  let cfg = PublisherConfig { groups: vec!["stage".into()], ..Default::default() };
  let mut out = OutputConfig::new("Program");
  out.frame_rate = (30000, 1001);
  ```

## [v0.4.54-Beta89] — 2026-12-25 (pre-release)

### Added

- **`setup_load` answers what isn't here**: `{"missing": [{part, name, error, waiting}]}`, an
  input, scene, layer, mix, timer or setting that isn't as the setup has it, and whether it comes
  by itself later; empty when all of it is here. MEDIA-API.md §3.
- **`idn_common::fsutil::read_saved`**: reads a saved file and tells a damaged one, set aside,
  from one that can't be read now (`Saved`).
- **`idn_common::worker::join_within`**: waits for a thread to end, for a limited time.
- **`idn_common::worker::join_taken`**: waits for a thread kept in a `Mutex`, with the lock free.
- **`idn_common::runtime::Builder`**: a tokio runtime of any kind IDN uses (worker threads, or
  the calling thread; its threads' name; a limit on its blocking threads).
- **`idn_open_protocol::fetch`**: the file fetch's messages, statuses, resume rule and check
  without a transport, used by the site channel and the machine link. An error of
  `Channel::fetch` tells the holder's last word ("no such file", "refused") from a failure
  worth another try, with `fetch::is_final_answer`. `Channel::file_info` gives the description
  a push offers.
- **`idn_library::recording::NamedFiles`, `Places` and `Store`**: a recording's mix versions
  and edit lists, with the recording or on one machine only: their files' names, listed,
  found, saved, moved, renamed and removed. `desk_files_unsent` tells which changed since they
  were last sent.
- **`idn_library::recording::RecordingFolder`**: a recording's folder as the desk, the library
  and the Node read it: its manifest, its tracks, the parts of a track, whether it is
  finished; with `part_name`, `PARTS_MAX` and `DEPTH_MAX`.
- **`idn_common::wav::WavChunks`** reads a WAV's chunks one after the other, `WavFmt` its
  format.
- **Passphrases and passwords from standard input or a file**: `--passphrase` (the tools and
  `idn discovery-server`), `--password` (`idn-codec view` and `listen`) and `idn-node join
  --token` take `-` (the first line of standard input) and `@FILE`, so they stay out of process
  listings; `idn-node join` alone takes `IDN_JOIN_TOKEN`. (A passphrase or password that itself
  is `-` or starts with `@` is now given from a file or the environment.)
- **`idn_common::secret`**: `Secret`, a string hidden in debug lines and wiped when dropped, and
  `idn_common::text::url_parts` and `url_masked` for showing an address.
- **Voice: the recordings' disk almost full is a problem**: `disk_low` in the health's
  `voice.problems` (`path`, `free_gb` and `free_bytes` with it) while the disk is, looked at from
  Voice's start and about once a minute. (It was a line in the log, and only as a recording
  started.) `VoiceProblem` has the three optional fields. HOSTING.md.
- **Switcher: a stream's trouble and a full disk are problems**: in the state's `problems` while
  they last, `stream_trouble` (`{destination, health, why}`) and a recording's `disk_low`
  (`{destination, path, free_gb, free_bytes}`), as the alerts tell them. MEDIA-API.md §2.
- **Site Manager: the store in the health.** `GET /api/health` and the Node.js binding's
  `health()` have `store.failing_since_ms`: since when the store's database gives no answer, null
  while it does. `Store::unreachable_since_ms` for a program with a store of its own. HOSTING.md.
- **`SiteManager::reset_admin_password`** sets the site password as the program starts, also over
  a stored one that can't be read; `set_admin_password` refuses then.
- **`IDN_STORE_ANSWER_TIMEOUT`**: how long a call to the Postgres store waits before the server
  is asked whether it is still there (default 5 s; 0: never asked).

### Changed

- **Switcher: several services may run in one process**, each with a `ServiceConfig::dir` of its
  own. `Service::folder` is gone: use `Service::dir`.
- **Switcher: `SwitcherConfig::local_cue_web`** replaces the process-wide `show::LOCAL_CUE_WEB`;
  `show::run_external` takes whether this machine may be asked as its second argument.
- Switcher: the state no longer reads its files each time it is asked for. A file changed by hand
  in the folder of a running switcher (a setup copied in or removed) shows at the next start, or
  once the switcher writes there.
- **Switcher: a mix that follows the program is scaled on its own thread** when it is made on
  the CPU, no longer on the frame clock: a large camera or a 2160p program with such mixes
  takes less of each frame's time. Its pictures and their stamps are as before.
- **`Supervisor::supervise` stops the programs no longer wanted together**, as `stop_all` does:
  two seconds at most in all, not two seconds for each.
- **IDN Voice: a recording's waveform is kept apart from its entry**, so lists, searches and
  bulk calls no longer read every waveform. In the crate, `Store::transmission` and
  `Store::transmissions` give none for a recording analysed from now on:
  `transmission_with_peaks` and `transmissions_with_peaks` do. The HTTP API's answers are as
  before, for recordings already kept too.
- **`idn_voice_audio::ogg` is the one Ogg Opus module**, with `Writer`, `packets`, `page_at`,
  `Joiner` and `tag_comments`. `packet_samples` and `MAX_PACKET_SAMPLES` are there (they were
  in `opus`), without the feature `opus` too. `ogg::crc32` and `opus_head` are gone,
  `opus_tags` takes the comments. In `idn_voice::ogg`, `writer` makes a stream of Voice's and
  `packet_samples` gives a `usize`. The files written are the same.
- **`idn_captions::Transcriber` is handed to Voice and to the media library as it is**, in an
  `Arc`: `voice::for_voice`, `library::for_library` and the crate's features `voice` and
  `library` are gone. `Pcm`, `OpenPcm`, `JobState`, `Transcript` and `Transcriber` are one set
  of types (`idn_voice_audio::transcribe`), given again by `idn_voice::transcripts`,
  `idn_library::transcripts` and `idn_captions::transcribe` (its `PcmSource` and `OpenSource`
  are now `Pcm` and `OpenPcm`). `idn_captions::MODEL_PINS` is gone: `idn_captions::model_pin`, or
  `idn_common::speech::MODELS`. `idn_voice::transcripts::TranscriptJob` and `Transcripts` are
  no longer public. The requests and their answers are as before.
- **IDN Voice: the clean-up and administrators' calls no longer hold up sound on a slow store.**
  What is past its expiry or the site's retention is removed on a thread of its own, in small
  writes, and a retention run that fails is logged and tried again an hour later; stopping
  Voice waits up to 5 s for it. The HTTP calls ask the store and the host off the threads that
  carry sound; one whose work fails unexpectedly answers 500. (`Hub::tick` no longer ends what has expired:
  `Voice` does.)
- **The library archives and brings back a file and a recording the same way.** The objects'
  names and what the index keeps of them stay as they were.
- **A marker of an edit list has its colour under `color`**, as a recording's marker has it
  (it was `colour`, no longer read), in the ops `marker_add` and `marker_set`, in `edit_get`
  and in the list's file; its name may have 200 characters (it was 80), a region marker's too.
  A region's own `colour` and its name's 80 characters are as they were.
- **`idn_mixer::record`: the mix versions' and edit lists' files are asked of
  `idn_library::recording::NamedFiles`** (`file`, `names`, `listing`, `move_to`, `remove`) in
  place of `moves::{version_file, versions, listing, move_version, version_name_ok}` and
  `edit::{list_file, undo_file, lists, listing, move_list, delete_list, list_name_ok}`.
- **`idn_mixer::record::track_files` is `idn_library::recording::RecordingFolder::track_files`**,
  with the same answer; a desk reads a `session.json` of at most 1 MB, as the library does.
- **Fewer copies of each picture** on its way in and out. For callers of the low-level parts:
  `frame::Frame::from_parts` (the header, extension header and payload) takes the place of
  `from_wire` and `from_buffer`, and `transport::udp::parse_owned` is gone (`parse_message`
  reads a whole message); `idn_vcam::shm::pack_nv12` writes into a buffer it is given;
  `idn_android::player::VideoOut::frame` takes its access unit by value.
- **MQTT: a machine on the LAN keeps its topic when it is renamed**, as one on the link does;
  its new name is in its report and in `idn/site/machines`. MEDIA-API.md §8.
- **`idn_mqtt::topic` makes and reads every `idn/…` topic** (`status`, `report`, `value`,
  `message`, `act`, …); the topics are as they were. `idn_site_manager::mqtt_site::SiteMqtt`
  is made by the Site Manager only: its `new` and `with_broker` are no longer public.
- **The licence texts are in the release files**: `LICENSE-MIT`, `LICENSE-APACHE` and `NOTICE`
  are in the browser Voice tarball and at the top of both Android libraries (AARs).
- **S3 stores: connections are kept between requests** (up to 4, each for 30 s unused at
  most), so many small files go faster to a distant store. One that ended meanwhile costs
  nothing: the request is sent once more over a new one, except those that must not be made
  twice, which always have a new one.
- **S3 stores: a copy inside the store goes in parts of 128 MiB above 512 MiB** (above 5 GiB
  before). A store that needed longer than a minute for one of a few GiB failed the move of a
  changed large file to `removed`, night after night.
- **`idn_web::httpc`: `open`** sends a body a slice at a time and leaves the answer's to be read
  as it comes, over connections kept in a `Kept` where its caller has one; `download_with` is
  `download_stoppable` under a `Policy`. `idn-s3` uses it for every request; `request_full` is
  gone (`open`, then `Opened::whole`). An answer is taken once it is whole by its own length,
  no longer when the server ends the connection.
- **Browser Voice library: pages come back to a server spread out**: each reconnect wait is up
  to 30 % shorter at random, as the native client's (`backoffMs(failures, random?)`). (After a
  restart of the server all came back in the same instants.)
- **Browser Voice library: the recordings timeline gives up a sound it no longer wants or that
  doesn't come.** `sound(entry, {signal})` gets a signal that aborts at another `load`, at
  `close` and after the new option `fetchTimeoutMs` (60000; 0: no limit), when the clip is
  `failed`. (A few requests that never ended stopped the timeline.) A window with thousands of
  recordings costs less while it plays.
- **`idn-voice-audio` has the Voice programs' messages and connection** (`message`, `feed`,
  behind features of those names); nothing changes on the wire.
- **`scale::Letterbox::fit` takes the step of its sides** (1, or 2 where chroma is packed at
  half) and is the one rule for the switcher's program, its mixes and the virtual cameras;
  `idn_switcher::frame::fit_rect` is gone (`Letterbox::fit(…, 1).rect()`). `scale::fit_within`
  is the one "inside a limit". A picture in a virtual camera is up to two pixels larger where its
  shape gives no whole size: rounded to the nearest, as in the program, not down.
- **Desk: `plugin_failed` says which plugin**: the event, the problem and the state's
  `plugins.errors` have the plugin's `index` on its strip (from 0), `name` and `key` where one
  plugin is known, and `over` has them too. Two plugins failing on one strip are two entries (they
  were one, its texts joined). MEDIA-API.md §2.
- `idn_site_manager::users::Users::verify` returns `io::Result<Option<(String, Role)>>`: an
  error when the users can't be read.
- **`idn_cloud::restore::owed_rules` and `library_skips`, and
  `idn_cloud::backup::BeforeRun`, return an `io::Result`.** `idn_rclone::Place` has
  `remove_all_unless`, with a default.
- **`idn-voice-client`: `Event::Error` has `code` and `channel`** (in its JSON too): the
  server's word for a refusal, and the channel of a refused join. Code that matches or
  builds it without `..` must name them.
- **Voice client libraries: a channel refused as `busy` or `too_many` while it is joined
  again after a reconnect is tried again**, 4 times, waiting longer each time. An
  application's own `join` is not. (Of many clients behind one address that came back at
  once, some stayed out of their channel for good.) VOICE-CLIENT.md §4.3.

### Removed

- **Switcher: `stream_alerts` is gone from the state** (and from `SwitcherState`). A stream
  refused by its platform or stopped for good is in `problems` (`stream_auth_expired`,
  `stream_failed`) and a typed event, as before; one reconnecting, slowed, behind, skipping
  pictures or with nothing to send is `stream_trouble` there, and a recording's disk filling up
  `disk_low`. Past alerts are no longer listed; they still go to the log and the Site Manager.

### Fixed

- **Sound: clocks a few ppm apart no longer make a dip in steady sound every few minutes.**
  A lane whose samples pass through unresampled set a millisecond of built-up offset right
  with a crossfaded cut (or by playing a few ms twice) when the sound had no quiet moment:
  with a sender and a sound card 10 ppm apart, a dip and a phase step about every two
  minutes in a tone. Such an offset, up to 20 ms, is now resampled in; in a quiet moment it
  is cut or padded as before. `through_ended` says `offset` for it (`why_stopped`: `the
  sound moved against the clock`), and the third the same way, each within 5 minutes of
  the last, still ends passing through for `drift`.
- **Sound: an automatic latency comes down no lower than the most it needed in the last 15
  minutes** (`LaneConfig::fall_after_s`, 900 by default; 0 for the last arrivals alone, as
  before). It stepped down 1 ms at a time to what the last 30 s needed, and a late block a
  minute or two later was an underrun: a few in an hour on a busy machine. A stall of 20 ms
  or more doesn't count as need. The cost: after a rough stretch the latency stays up to a
  few ms higher for 15 minutes.
- **Browser Voice library: a late refusal of a replaced talk no longer ends the newer one.**
  `busy` or an error that answers an earlier talk start is taken as that start's.
- **Browser Voice library: the multi-track player gives up a segment that doesn't come.** New
  setting `fetchTimeoutMs` of `RecordingPlayer` (60000; 0: waited for without end), as the
  timeline player's: such a segment is an `error`, plays as silence and frees its place.
- **Browser Voice library: a refused join leaves the joined channels as they were.** A second
  `join` of a channel the session was in, refused (a wrong password, a full channel), no longer
  drops it from the channels joined again after a reconnect, and an earlier join keeps the
  password it got in with.
- **Pictures shown far smaller than they are no longer shimmer.** Below half size every sample
  counts, by how much of it is covered; two of them each way were taken and the rest skipped, so
  text and fine lines came and went. In the switcher's boxes, multiview tiles, mixes and virtual
  shots, title pictures and zooms, on the GPU and the CPU alike, and in streams and recordings a
  GPU encoder scales down. Down to half size pictures are as before. (`scale::bilinear_planes`.)
- **Switcher: a save that fails is told.** A file of what the switcher keeps between runs that
  can't be written (a full disk) is a problem `state_not_saved` (`{file, error}`) until it is
  saved, and is in the log once. (Most were dropped without a word, and lost at the next start.)
- Switcher: loading a setup saved without desk snapshots left their file in a form the next read
  set aside as damaged.
- Switcher: a setup saved just after a filter or another setting of an input was changed always
  has it. (It waited 300 ms and hoped.)
- **A sign-in the server is too busy to check says so.** One that got no turn within 10 s, or
  whose check failed to run, was answered as too many tries (429). It is now 503 with the code
  `busy`, "busy: try again in a moment" and `Retry-After: 1`; a Voice channel's password the
  same in its `error`. It isn't counted against the address or the name. In the library:
  `LoginRefused::Busy` (a `match` on it needs the new arm), `limits::LOGIN_BUSY`.
- **Many right sign-ins at once from one address all get in.** More of them at the same moment
  than the address's limit (5) were refused as too many tries. They now wait for each other,
  within the same 10 s; up to 32 of an address wait (1024 at the MQTT broker), one more is
  `busy`. Wrong passwords count and lock out as before. In the library
  `Logins::check_in_turn` and `check_in_turn_async` take the `PasswordChecks` and do both
  waits; `check_async` and `check_as_async` are gone, and `LoginLimits` has `waiting`.
- **Switcher: a mix that follows the program lets go of the inputs it was made on.** The two on
  program and preview when it was added were received at full size for as long as it was there;
  now its inputs are the program's as they are.
- **Browser viewing: a source's feed that can't be started is refused to its viewer.** On a
  machine out of threads it was a panic that left the list of feeds locked.
- **A decoder moved from the GPU to software lets go of the GPU's memory**: its surfaces and
  their pool, and the GPU's decoder when the GPU can't decode the video. They were kept as
  long as the stream or file played.
- **An empty file arrives between machines.** A fetch, a push or an upload of a file of no
  bytes failed at its end with "not found"; it now arrives as an empty file, checked like any
  other.
- **A file counts as taken only once the receiver has checked it and has it in its place**
  (`Served::Done`, a Node's "sent"). The holder was told before the check, so a file that
  arrived damaged, or that the receiver couldn't keep, showed as sent; it now shows as failed.
  The holder waits up to 10 minutes for that word (a large file takes a while to check),
  without keeping one of its transfers' turns meanwhile. With a receiver of an earlier version
  it is as it was.
- **Library uploads go on after any lost connection**: a push that broke with an error of no
  kind of its own (a QUIC connection closed) ended the upload, though the library kept what
  had arrived and waited for the rest. Whether an upload was cut or failed is now the
  library's to say, in the upload's `state`. A file that is gone or can't be read still ends
  the upload at once.
- **Transcripts: the log says why the GPU wasn't used** when whisper runs in the program's own
  process, as it does for captions.
- **A restored file is held to the size the copy lists**: one that comes shorter is fetched
  again, and if it stays short the restore says so and still owes it. (A place that ended a
  file early without an error left the short file as the restored one.)
- **Replacing a large library with its copy no longer takes longer with the square of its
  files.** What is replaced goes to the library's trash many files at a time, with one write
  of the library's index for each lot and one look at its folder in all. A program that ends
  meanwhile leaves each file at its place or in the trash, listed there when the library is
  opened again. New for programs: `LibraryServer::put_aside_all`, and
  `Host::aside_all` and `Host::putting_aside` of a restore (both with a default).
- **A big file being hashed held up the library's other background work.** New files are read
  for their SHA-256 on a thread of their own, at the same rate: meanwhile the folder is looked
  at again, shares are followed, the trash is emptied, and the facts and thumbnails of files
  already hashed are read. The check of the library's files runs there too.
- **An archived item whose restore had fetched its file and then stopped was fetched whole
  again.** What is there is checked and used; a recording's file left wrong by an earlier try
  is fetched again in the same try.
- **Decoding memory is let go when pictures stop**: the buffers kept for the next picture (up
  to 512 MB of each kind) stayed for the program's life after its last input closed; they go
  within about 10 seconds now.
- **MQTT: each machine's topic is kept in the site's store, for the LAN and the link alike.**
  Two machines of one name on the LAN could swap topics when the Site Manager started again,
  and a machine could get another topic, or one that another machine had, when it first used
  the link. Machines keep the topics they have.
- **Debug lines no longer hold secrets**: the library's configuration and message types (site
  passphrase, tokens, PINs, join codes, passwords, keys) and the switcher's `Command` leave
  them out of `{:?}`.
- **Addresses shown without a secret in a few more cases**: a password typed with `?`, `#` or
  `/` in it, an `@` inside a query value, and an RTMP key in an address written in capitals or
  ending in `/`.
- **Desk: a plugin that couldn't be loaded is tried again by itself**: whenever the plugin host is
  started again, and after 5 s, then up to a minute apart (`ConsoleConfig::plugin_retry`), so one
  whose file is put back plays again without an edit or a restart of the desk. A plugin whose
  loading crashed the host is tried once more, with a later start of the host, never in one that
  runs; after two in a row it waits for a change of the strip's plugins. One that asked to be
  restarted and couldn't be is tried again the same way. HOSTING.md §2.
- Desk: a strip whose plugins failed stays said so while the plugin host can't be started. (It
  was told as over.)
- **A file input that listens (`tcp://…?listen=1`) shows the first sender's clip.** The address was
  opened twice before it played, so the first connection was taken and dropped and only the
  second one's picture came. One saved before, or looped and waiting for its next sender, can also
  be removed while it waits; a first `add_input` answers only when a sender has come. What a
  sender brings isn't passed through as it is (that takes reading ahead): it is decoded.
- **Preview JPEGs have the picture's colours**: the switcher's `scene.jpg`, `input.jpg` and
  `multiview.jpg`, the Android display's snapshot of a keyframe, and the library's thumbnails of
  videos marked BT.709 or BT.2020 stored that Y'CbCr in a JPEG, which viewers read as BT.601 (204, 34,
  34 was shown as 188, 15, 36). `idn_common::jpeg::Planes` has a `matrix`.
- **A database that is gone without a word no longer hangs the Site Manager for a minute.** With
  its packets lost or its server frozen, every call waited about 60 s. It is noticed in about 8 to 11 s
  now: the calls waiting fail together, the ones after them at once, and all work again about a
  second after the database is back. A slow statement on a server that answers is waited for as
  before. The connections' TCP keepalives and user timeout are shorter too (about 10 s; the
  URL's own are kept).
- **`GET /api/health` never waits for the database**: a container's or a proxy's check with a
  limit of a few seconds took the program for dead while only its database was away. What can't be
  read in half a second is given as it was last read.
- Site Manager: machines stay in the lists, connected or not as they are now, while the database
  can't be read. (The lists were empty.)
- **Node.js binding: a missing options object is refused as `bad_request`.** `setFeatures()`,
  `offerUpdate()`, `setUser()`, `markRestored()` and `new Endpoint()` without an argument, or
  with null, a text or a list, give an `IdnError` with the code `bad_request`; so do `store`
  and `openDoor()`'s options when they are given and are no object. (They failed with
  JavaScript's own "Cannot convert undefined or null to object", `setUser()` by throwing
  instead of rejecting, and a text counted as options with nothing set.)
- **`online` and `offline` say when they aren't told**: a machine whose WebSocket link ends
  and that is linked again within a second has neither event. MEDIA-API.md's events and
  the binding's types say so; nothing changed in what is told.
- Desk: loading a set list or a soundcheck no longer stops the sound while the files are
  opened.
- Desk: a settings file that can't be saved is a problem `state_not_saved` (`{file, error}`)
  until it is, logged once.
- Desk: `recorder_failed` says a recording stopped only when it did; an error it goes on
  after is a warning. A header that can't be updated no longer leads to sound being written
  over the recording's start.
- Desk: `recording_rename` refuses names Windows can't hold.
- Desk: the state no longer waits while the plugin host starts (`plugins.running` reads
  false while it starts).
- Desk: a start that fails part way ends the threads it had started.
- Site Manager: a users file or site password file that can't be read for a moment is no
  longer taken for a wrong or a changed password. A sign-in then answers busy (not counted
  towards the lock-out), nobody is signed out (IDN Voice included), and the administrator's
  tokens are not withdrawn. Changing the site password in the panel or the API while its file
  can't be read is refused and changes nothing; `admin-password` and `IDN_SITE_PASSWORD`
  (a host's `Config::password` too) replace the file, and one given at the start withdraws
  the administrator's tokens.
- **Cloud backup: files a restore still owes are no longer taken for deleted ones** when the
  list of them can't be read: the job fails and is tried again, and a restore is refused,
  with the file named. (The next copy moved those files to `removed/`.) A list that is
  damaged is made anew by the job's next restore, the old one set aside; the job isn't copied
  before that.
- **S3: an answer that is no listing, or a listing cut short, is an error.** The location
  test refuses a store that can't list with `ListObjectsV2`, and says so. (A web page on a
  wrong port passed the test and looked like an empty bucket.)
- **S3: a restore, or the program's stop, no longer waits for a large old `removed` day to
  be deleted**; the next run goes on with it.
- **Link: a site that can't be read for a moment no longer empties the outbox.** One failed
  read of the site's certificate, or of its link addresses, was taken for "no active site",
  and everything queued was deleted. The link and the outbox now stay as they are, and the
  site is read again. After a switch to a site that can't be read, the link to the last site
  ends and the outbox is held until the new one reads; what was queued since the switch goes
  to the new site. `SiteStore` has two new methods for this, `active_checked` (default:
  `Ok(self.active())`) and `switched_from` (default: `false`), and `read_slot` returns
  `io::Result<Option<LinkSite>>`.
- **Link: a damaged `link.json` is set aside** (`link.json.bad-…`) and the log says so. A
  machine joined by token then has no link until it joins again by token; what waits in its
  outbox for that site is kept.
- **Link: an outbox that can't say which site its items are for is held**, not sent to the
  site active now.
- **Link: a file offered to the Site Manager survives a restart of the Node.** It was
  deleted at the next start if the Site Manager hadn't fetched it yet. Such a file is kept
  for up to 30 days and counts in `keep_gb`; it goes when the machine changes or leaves its
  site.
- **Joining: a token join still waiting to be admitted ends** when the machine leaves, joins
  by code or is switched to another site by hand (`LinkClient::cancel_waiting`). The machine
  could move to that site hours later.
- **Programs: a request to the Node over 1 MiB is `InvalidInput` at once**, and an oversized
  message is left out. Either ended the program's connection.
- **Hosting: `Handle::stop()` waits at most 5 s for programs' requests** still being worked
  on. It waited without a limit for a long import.
- **Cloud backup: a program's folder with a 39- or 40-character name that another folder has
  already** is no longer forgotten at the next start. It gets a shortened name with a
  number.
- **SQL: a cursor query whose last run still goes when the Node starts again** is tried
  again within 5 s, not a whole period later.
- **Settings: a file that doesn't read is reported by line and column only.** The log could
  quote a password's line.
- **Library: a disk mounted after the library opened keeps its library.** When the media
  folder's own disk came up late, the index begun in the empty folder was written over the
  real one, and ids, sets, titles and facts were lost. The library now writes nothing over
  an index it didn't read, takes in the one on the disk at its next look (followers of the
  changes are told some were missed: read the catalog again), and keeps its items while the
  disk is away.
- **Library: archiving removes a file only once the index is written.** When it can't be
  written, the job fails and the file stays. After a restore, too, the archived copy is
  deleted only once the index is written. An index that couldn't be written is tried again
  every few seconds.
- **Library cache: copies outlive a lost list.** With a `cache.json` that is missing or
  can't be read, the copies in the folder are kept and counted again (they were all
  removed). Pins are to be set again. Such a copy is read against its item's SHA-256, once
  that is known, before it is used again, and fetched anew when it differs.
- **Desk: an edit list's history that can't be read is not lost.** Moving the list between
  the machine and the library is refused instead, and opening it keeps the unread file as
  `.bak`.
- A saved file that can't be read for a moment (a disk error, too many open files) is no
  longer moved away: it stays, and is set aside only before a save would replace it.
- A damaged file that can be copied aside but not removed (open in another program) is no longer
  taken for one that can't be read, and is copied aside once, not at every look.
- The file of trusted devices (`StickyStore::with_file`) is set aside when it isn't text, and a
  new one begun; devices trusted from then on are kept over a restart.
- Storage locations that couldn't be read at the start are followed as soon as they can be: the
  cloud copy looks at its plan again at once (`Locations::on_change` is called).
- Presets, the backup schedule, cloud backup settings, storage locations and remote access
  answer `busy` to a change while their file can't be read.
- DDNS and the tunnel start by themselves once their tokens can be read; `remote_access`
  says why they can't in `tokens_error`.
- A machine no longer loses a remembered site when its record can't be read for a moment, nor
  the settings kept in an older record of the same site.
- A damaged backup schedule is reported with `site_backup_failed`.
- A second start on a running Site Manager's folder with a restore staged is refused
  `in_use`; it could put the restore under the running site.
- A restore whose staging fails part way leaves nothing staged, and one staged before the
  clock was set back is used.
- A site backup made after local time went back is no longer taken for an old one. One made
  while the clock was more than 26 hours ahead no longer gives its time to the later ones, and
  is the first to be removed.
- `copy_settings` from a machine the site doesn't know answers `not_found`.
- Switcher: a list whose item listens for a sender (`tcp://…?listen=1`) can be removed while
  it waits. `remove_input` never answered, and letting go of the switcher in a host program
  hung.
- A looped video without sound no longer stands on its last picture for good after a seek to
  exactly that picture (right after the start, or while its file was away).
- Browser viewing on Windows: one datagram over 2000 bytes, from anyone, no longer ends
  every viewer's session.
- The password page for browser viewing keeps its login as long as `IDN_LOGIN_HOURS` says
  (it was always 12 hours).
- `idn-ffmpeg`: "no video or audio", "no picture" and "no picture decoded" show an address
  without its login or key.
- Display service: a media folder on a share that stopped answering no longer locks the API,
  the state and every command. Screens that run go on; one that stops is started again, and
  changes reach the screens, once the share answers.
- A machine whose join answer was lost can use its token again until it has linked; it was
  told the token was used.
- Events told while the database was away arrive late instead of never; a machine that went
  offline then no longer stays online.
- A failed read of the event journal no longer skips events.
- An event the site's store refuses each time is left out of the journal, with a line in the
  log; it held back every event after it.
- A machine whose new link is refused as it connects is told `offline` only when it was online.
- An approved join that can't be saved is told as `join_cancelled`, and the machine isn't
  listed.
- `joined` is told also when the device left before it got its certificate.
- Joins and links no longer hold up the Site Manager while the database gives no answer.
- An item a machine took is no longer sent again without pause when it can't be removed from
  its queue.
- When the link can't start, the site's MQTT broker works and the audit stays in the store.
- Log lines no longer wait while the status is read.
- **IDN Voice: an in-ear channel's recording follows its `record` setting while its feed
  runs**, within about 5 s. A recording that can't start is tried again after 5 s, then 10 s
  and so on, up to every 10 minutes. (Switched on, nothing was recorded until the feed started again;
  switched off, up to 10 minutes more were.) A recording that couldn't start is tried again.
- **IDN Voice: messages, recordings' entries and SOS alerts left from the last stop are no
  longer lost when their file can't be read.** `waiting.jsonl` is kept as `waiting.unread-…`
  under a name of its own, and the log says so. (The log said it was kept, and it was
  removed.)
- **IDN Voice: a member of a full channel may join it again** (it was refused as full).
- **IDN Voice: `disk_low` is about the disk the recordings are on**, also where `rec` is a
  disk of its own.
- **Browser Voice library: a talk replaced by one that never starts is ended at the server**
  (it kept the channel's floor for some seconds).
- **Browser Voice library: a command pushed out by the joins after a reconnect rejects with
  `not-sent`** (its promise never settled).
- Node.js binding: `putFile` and `addRelease` without a file now reject `bad_request`
  (`putFile` replaced the kept file with an empty one), and a socket or response already
  closed when handed to `handleUpgrade`/`handleRequest` is no longer held until `close()`.
- The Site Manager's log now gets the same event for each strip, sound card part, recording
  and phone user, not only the first in a minute.
- The network port of an Android display is free as soon as it is stopped (it stayed open up
  to 3 s).
- A video download no longer fails, or loses its reason, on a line from yt-dlp that isn't
  UTF-8 (accented titles or folders on Windows).
- A sticky file that can't be read is no longer overwritten with only the newly seen
  devices.
- MQTT broker: while the user store does not answer, a login is answered "server busy", not
  "bad user name or password".
- An address with a login that has no password (a token) is shown as `***@`; it was printed
  in full.
- **A file just put in the site's library can be used at once** in the switcher; it was
  refused for up to 30 s.
- **The switcher plays its copy of a library file while the library can't be reached**, and
  says so once in the log (the copy may be older). Several inputs waiting for the library
  take one wait, not one each.
- **`library:` names work on the machine whose Node serves the library**, by place and by
  id; the file is played from where it is.
- **A slideshow's picture that couldn't be read is read again every 5 s** while it is the
  one to show.
- **Loading a setup takes away a camera control the setup doesn't have.**
- **`setup_save` answers an error when one of the switcher's files can't be read**, and
  keeps the setup saved before; it saved the setup without that part.
- **`file_failed` is there for a list's skipped item too**, with the item's path.
- **`Service::close` saves the mixes and the inputs' settings**: a change made just before
  was lost.

## [v0.4.53-Beta88] — 2026-12-25 (pre-release)

### Added

- **`Library::fetch_until`**: a fetch from the site's library that ends when it is told to;
  the next one goes on from what came.
- **`idn_ffmpeg::player::MediaFile` and `FilePlayer::play`**: a file or address opened first and
  played later, so what holds a lock or an output doesn't wait for a server.
- **App data over HTTP, for an application that reads its endpoint's event stream there**:
  `POST /api/voice/data/{request}/answer` answers a `voice.data` request, `POST /api/voice/data`
  pushes to people's sessions, `GET /api/voice/sessions` lists them; for the API key and
  administrators, with the checks and refusals of `answerData`, `sendData` and
  `voiceSessions`. (Such an application got the requests and had no way to answer, so each
  ended in `timeout`.) MEDIA-API.md §5.
- **App data in the browser Voice library**: `requestData(topic, payload, {id, timeoutMs})` to
  the site's program, `onData()` and the `data` event for its pushes, `features.data`, and long
  messages sent and joined in pieces so sound and SOS go between them. A request whose link was
  lost, or made while not connected, ends with `machine_offline`, as in the native client.
- **Browser library (`@adc-industries/idn-voice-web`): voice and messaging switched on and
  off.** `voice.features`, a `features` event and each channel's `voice` and `messaging` say
  what is on for this person, from `hello` and live. With voice off no sound is made and the
  microphone is never asked for; switched off live, a talk ends and the microphone is let go,
  and the session stays. `capabilities` is a new event.
- **Browser library: awake at once after a sleep.** When the page is seen again or the network
  is back it asks the server, and connects again without an answer within 3 s (`wakePongMs`;
  `wake: false` turns it off).
- **Browser library: refusals carry the server's `code`**, and each command a `ref`, so the
  right one of several waiting commands is refused.
- **IDN Voice: voice and messaging can be switched off, each by itself**: for the site
  (settings `voice_on`, `messaging_on`), a channel (`voice`, `messaging`), a role (settings
  `role_switches`) and a person (`PUT /api/switches/{key}`, or `voice` and `messaging` with a
  driver or a person). All are on by default. A change counts at once and ends what it must
  (`why` `voice switched off`); sessions and places in channels stay, texts are kept. Clients
  are told in `hello.features`, in each channel's `voice` and `messaging`, and by a new
  `features` message. An SOS goes through whatever is off. While a person's settings can't be
  read their session is refused with an `error` (`internal`) in place of `hello`, and clients
  try again. VOICE-CLIENT.md §11, "Switches".
- **The refusal code `turned_off`**: the site has switched this off
  (`idn_common::code::Code::TurnedOff`, `RefusalCode` of the Node.js binding).
- **IDN Voice: errors on the socket and the link have a `code`**, a word of the list HTTP
  answers use, beside `error`; and the command's `ref` (a number or a short text) where it had
  one, so a client knows which command was refused.
- **IDN Voice: app data on Voice's connection**: the site's program and a signed-in person's
  app exchange small texts on the WebSocket or IDN's link: `data` from the app, answered by
  `data_answer` or an `error`, and `data` pushed by the program. Voice reads, keeps and logs none
  of it. In `idn-voice`: `Voice::set_data_host` (`DataHost`, `DataReply`), `Voice::send_data`,
  `Voice::data_sessions`, module `data`. It works with voice and messaging both off and has its
  own site switch `data_on`; limits `data_max_bytes`, `data_per_min`, `data_timeout_s`,
  `data_piece_bytes`. Sound and commands go first: in pieces on a WebSocket, on a second
  stream on the link. `features.data`, `link.data_max_bytes` and `link.data_piece_bytes` in
  `hello`, `data_dropped` in the status. VOICE-CLIENT.md §4.5.
- **`Voice::start_options`** (`idn-voice`): what a program starts Voice with (`voice`,
  `messaging`). Each sets its switch only where it differs from the last start's, so a switch
  changed while Voice ran survives a restart. `Voice::sync_feeds` for a program that changes
  channels or settings on the hub itself.
- **A Site Manager runs IDN Voice with voice, text messages or both**: `messaging` beside
  `voice` in `host::Config`, `SidecarOptions` and the Node.js binding's options (left out: as
  `voice`; alone: messages only), `IDN_MESSAGING` beside `IDN_VOICE`. An option counts at a
  start only where it differs from the last start's. HOSTING.md, "Voice and messaging".
- **Voice and messaging are switched while it runs**: `setFeatures({ voice, messaging, data })` of
  the Node.js binding, `set_voice_features` of `host::Handle` and `SiteManager`. Refused
  (`not_running`) while Voice isn't running.
- **`features: {voice, messaging, data}`**, what is on for the site, in `voiceInfo()`, `GET
  /api/v1/voice`, `GET /api/voice` and the health's `voice`.
- **App data in the native Voice client** (`idn-voice-client`): `Client::request_data` asks the
  site's program and gets its answer (`DataAnswer`) or a `Refusal` with its code;
  `Event::Data` is what the program pushes; `Client::data_on` says whether the site has it on.
  In C: `idn_voice_request_data`, and the events `data` and `data_answer`. At most once: never
  held nor sent again. On QUIC it has a stream of its own, on the WebSocket long messages go in
  pieces, so sound and commands go first.
- **App data on Voice's connection, for the program that embeds a Site Manager**: a signed-in
  person's app asks it something (`voice.data` on the endpoint's event stream, with who asks
  told by the engine), it answers (`answerData`, `SiteManager::answer_data`), and pushes to
  people's connected sessions (`sendData`, `send_data`). `voiceSessions()` and `voice.session`
  notices say who is there. At most once: nothing is stored, journaled, audited, published or
  logged, and the application retries with its own ids. Switched off with
  `setFeatures({ data: false })`. HOSTING.md, "App data on Voice's connection".
- **An example of a Site Manager and a Node in one program**: `hosted_site` in
  `media/idn-node/examples/` starts both in one process, puts the Node in the site with no
  approval, says how both do, and stops them in order; `--restart N` starts them again in the
  same process. Described in `docs/HOSTING.md`, "A Site Manager and a Node in one program".
- **The Site Manager's `host::Config::programs_dir` and `host::Config::log_name`** (new
  fields: a program that builds the struct gives them, `None` for both as before). The first is
  IDN's programs folder, as the Node's `Config` has it, set before Voice looks for `idn-codec`;
  the second names its log lines without the link component too. The example takes
  `--programs DIR`.
- **`idn_common::paths::take_programs_dir`**: sets the programs folder, or says why not.
- **`node::rate::clear_here` and `node::video::clear_here`**, beside `node::clock::clear_here`;
  **`Direct::stop`** in `idn-link` ends a machine's direct links.
- **The Node's endpoint for programs a host's parts run**: `node` in the link server's `Config`
  (the site media gateway) and in `idn_voice::VoiceConfig` (IEM feeds, talk sources, channels
  made a source). They look for a Node on an endpoint of its own there; without it they looked
  only where every program does, and found none or another one.
- **`idn audio recv` counts jumps and streams in its status lines**: `jumps N (last +X ms)`,
  the steps in time put right at once, and `streams N`, the source's changes of rate or
  channel count, for `recv --routable` too.
- **`Storage::removal_failed`** in `idn-storage`: a feature tells a storage location that a
  removal it owes there failed; a refused sign-in is said in the log once.
- **A shader's set-up in one call** (feature `gpu`): `gpu::compute_pipeline` takes a WGSL
  source and the list of what it binds (`gpu::Bind`), and gives its pipeline and bind-group
  layout; `compute_pipelines` for several entry points or a layout there already;
  `bind_layout`, `shader` and `render_pipeline` for drawing. Every shader of these crates is
  set up with it, on the same bindings and formats as before.
- **`gpu::read_planes_kept`**: as `read_planes`, the read-back buffers kept from picture to
  picture in the caller's `gpu::ReadBuffers`. `gpu::map_read` (a buffer mapped for reading
  once its submission is done) is public.
- **`shq::gpu_idct::most_bytes`**: the largest coefficient buffer a device takes, or
  `IDN_SHQ_GPU_MOST_MB`'s where set.
- **`idn_common::entry::guarded`**: the guard for functions a host program or the system
  calls. A panic in one is a log line, once per entry point and fault, and a safe answer.
- **`IDN_LOGIN_HOURS`**: how long a login lasts, 1 to 720 hours, in every program and on
  Voice's page (default 12, as before). `idn_web::login_life()`.
- **Voice says when its recordings' disk is almost full**: a warning in the log under 5 GB or
  5% left, an error under 1 GB, and a line when there is room again. Looked at when a
  recording starts.
- **Shared helpers in `idn-common`**: `epoch::days_from_civil` and `epoch::rfc3339`;
  `fsutil::to_safe_name`, `numbered_name`, `free_name`, `free_folder_name` and `new_folder`;
  `machine::CpuUse`, and `machine::memory()` on Android too. In `idn-web`:
  `problems::disk_level` and `problems::CALM_AFTER`. In `idn-input`: `evdev`, Linux's input
  event numbers.
- **One function makes a source's full name, one splits it**: `discovery::full_name(host, name)`
  gives `HOST (name)`, `discovery::split_full_name` the host and the name. The host ends at the
  first `" ("`; brackets in the name stay in it. `discovery::extra_source_name(program, what)`
  names a program's extra sources. Every program here uses them.
- **`Switcher::own_names`** (`idn-switcher`): the full names that are the switcher's own, its
  preview's, multiview's and monitor's too while they aren't sent.

### Changed

- **Switcher: a saved input that isn't here yet is in the state's `inputs`**, with its id,
  label and place and the `source` `{"waiting": why}` (`Source::Waiting` in the crate), and
  can be renamed and removed. The problem `input_not_restored` has its id as `input`.
- **`idn_voice::model::Features` has the new field `data`**, and `Settings` the five `data_…`
  ones.
- **`host::Config` and `SidecarOptions` have the new field `messaging`**: a program that gives
  every field adds `messaging: None`.
- **Browser library: the sound is made after the first `hello`**, no longer with the client:
  `voice.audio` is null before it, `audioState` starts as `unavailable` (an `audio` event says
  `locked` once there is sound to unlock), and `unlockAudio()` before it is refused
  (`no-audio`).
- **IDN Voice: `idn-voice`'s hub refuses with `idn_common::code::Refusal`** where it said why in
  a text alone: `join`, `talk_start`, `call`, `answer`, `message`, `post`, `history`, `replay`,
  `sos`, `sos_ack`. `set_user_settings` is `set_instant_from`. `Channel`, `Settings`, `Driver`
  and `Who` have new fields: a program that builds a `Channel` gives `voice` and `messaging`.
- **`paths::set_programs_dir`** (`setProgramsDir` of the Node.js binding) answers `true` for the
  folder that is set already; `false` only for another one.
- **`host::on_host_release` may be called again**: the new installer takes the place of the one
  before (it was ignored).
- **Beside a hosted Site Manager a Node runs none of its own**: with `own_site_manager` set,
  `[sitemanager] on` is ignored with a line in the log (it doesn't hold the machine in the site
  it ran before either), and switching it on, its password and a new site made here are refused
  (`conflict`).
- **`idn_storage::Live::this`, `Speed::new` and `Speed::on` are gone**: `Speed::with` takes the
  machine's counter and the `Live` it follows.
- **A machine keeps the name it joined a site by until someone sets its Node's name.** A
  token used later no longer renames a known machine or changes its topic, and the computer's
  name a Node offers for want of a set one is marked as such (`name_default`, in the join,
  the hello and the Node's report) and doesn't take the name's place. A Node without a set
  name takes the one its site gave it at a token join. A name a person set goes to every
  site that gave it none of its own; one a site gave is that site's only, over restarts too,
  and isn't offered to another.
  `name` is in `node.toml` only when it was set, and one there counts as set. In `idn-link`,
  `SiteStore::machine_name` gives a `MachineName {name, set}`, `machine_name_in` the name in
  one site and `machine_name_for` the one offered as a site is joined (both `machine_name`'s
  unless given); `LinkClient::machine_name` the name offered now. With a Node, a change of
  its name is no longer listed in `restart_needed`: it counts at once.
- **A lane that was never locked says so**: `lock.why_stopped` is `it has not been locked
  yet` (it was null, as for one locked from the start), and the status lines of `idn audio
  recv` say `not passed through yet`. Null still means locked and never stopped.
- **The log says a storage location's trouble with deletes owed there as it is**: not in the
  machine's list, taken out of the list with deletes still owed, or in the list and out of
  reach (that one was said not to be on this machine).
- **Node.js binding: smaller.** The link component reads its API's routes from a table of
  their own, so an application that carries only the link component no longer holds the Site
  Manager program's commands and reads, which it can't run. No route, role or answer changed.
- **`idn_shq_gpu`'s `Reconstructor::reconstruct` and `OrCpu::reconstruct` take
  `&Arc<CoefPicture>`** (it was `&CoefPicture`): both ways out, into memory and kept on the
  GPU, now share one upload.
- **`gpu::read_planes` keeps no buffers**: made for one picture and freed after it. Use
  `read_planes_kept` where pictures are read back one after another.
- **Scaling on the GPU by area keeps its tables** for the last sizes used, instead of making
  and uploading them for each picture.
- **The switcher puts pictures up one way** for the program, the scenes and the inputs'
  filters, whether they came as planes, as SpeedHQ coefficients or on the GPU.
- **OBS plugin: the names it shows and saves are in `src/names.rs`** (they were a module in
  `lib.rs`). The Windows loader compiles the same file, so an application renames the plugin
  in one place; the loader had its own copy of the module's name and description.
- **OBS plugin: IDN Routed Audio hands OBS sound as IDN Source does**, one piece of code.
- **Machines come back to a Site Manager spread out**: a device whose link ended tries again
  after 1 to 3 seconds, at random. (All came back at the same moment, after 2 seconds.)
- **A message to all devices goes to several at once**: one slow device no longer holds up a
  new revocation list, directory or site option for the others.
- **A Postgres that can't be reached is not waited for by every call**: after a failed
  connection, calls fail at once for half a second, growing to 5 seconds, then one tries again.
- **The desk's player refuses track names Windows can't store** (`? * < > | "`, a dot or space
  at the end, a device's name like `CON`), as the library does.
- **Names made for recordings, renders and restored files follow one rule**: "NAME (2)" and so
  on for one that is taken; a rendered folder is no longer refused after 1000 of a name.
- **The switcher's extra sources have new names**, in the form the desk's have:
  `HOST (Switcher Preview)`, `HOST (Switcher Multiview)` and `HOST (Switcher Monitor)`. They
  were `HOST (Switcher (Preview))` and so on, brackets inside brackets. Receivers, routes and
  screens set to an old name need the new one. A desk takes a renamed output as a new one, on
  two inputs of its own (`Switcher Monitor L`/`R`). A mix can't be called `<switcher> Preview`,
  `<switcher> Multiview` or `<switcher> Monitor`.
- **The Android display's receiver name has all its letters in capitals**, accented ones too.

### Fixed

- **A flood of sign-ins at one part no longer holds up those at the others.** Password
  checks took turns, four at once, in one queue for the whole process: many tries at Voice
  made sign-ins to the Site Manager's API and the Node's panel in the same program wait
  without limit. Each part has four turns of its own now (the Site Manager's API, Voice, the
  Node's panel, each engine's LAN password, the MQTT broker as before), and a turn is waited
  for 10 s at most: past it the try is refused as too many (429, `too_many`; by the MQTT
  broker as "server busy") and doesn't count as a wrong password. A check that fails to run is
  answered the same way: it counted as a wrong password. In the library
  `PasswordChecks::shared` is gone (keep one with what checks the passwords);
  `run` and `run_blocking` answer `Err(NoCheck)` when nothing was checked or the check
  panicked (`limits::caught` for one made elsewhere).
- **Switcher: the start no longer waits for saved inputs on the network.** One at an address
  that takes the connection and never answers held the start up for 10 s, each, with the API
  not served; a setup's load waited too. Such inputs are opened once the start is done, each
  on its own: a server that never answers, or a long fetch from the site's library, holds up
  no other input, nor a setup loaded or saved meanwhile.
- **Switcher: a saved input that comes in late keeps its id and its place**, and all that
  names it: scenes, global layers, multiview tiles, stingers, luma wipes and the sound. (It
  went to the end of the inputs with a new id at each start, and its multiview tile was left
  out, then lost with the next save of a setup.)
- **IDN Voice: an all-call's recording ends in a channel where its talker may no longer talk.**
  It went on until the all-call ended, though nobody there heard it.
- **A Node stopped and started again in one process has direct paths**: they kept the first
  Node's link, so every later one was refused a path ("the link isn't running"), or had none
  for good when the first had no link. Its paths end with it.
- **A Node beside a hosted Site Manager has its local MQTT endpoint on 127.0.0.1:1885** by
  default, as one that runs the Site Manager itself: both wanted port 1883.
- **A hosted Site Manager may have its folder where the Node's own would be**
  (`site-manager` in the Node's state): the Node set the site's address to 127.0.0.1:5959 and
  deleted the certificate files, and making a new site there set the folder aside.
- **A stopped Node leaves nothing behind in its process**: the machine's rate, its video settings
  and the host as its releases' carrier are cleared, as the site clock was. A start refused
  because another Node answers no longer changes the running one's carrier.
- **A pause of transfers is each part's own.** A Site Manager and a Node in one program, or
  several Site Managers, shared one pause: the last order given held for all, a Node that left
  its site let the Site Manager's transfers go on, and a stopped part's pause held for whatever
  was started next. Each now follows the order of its own state folder.
- **`IDN_AUDIT_PAGE` is read at each start of a Site Manager**, not once in a process.
- **One machine no longer shows under two names in a Site Manager's events and lists**: it
  joined under its token's name and went by its host name from its first hello on; and a
  name set while the link ran, by a person or at the Site Manager, was undone by the name
  read from the settings file at the start. The routing matrix, its presets, the network's
  devices, the updates and the metrics (`machine`) give the machine list's name too.
- **A Node stopped while its link was still starting, and started again at once in the same
  process, has its link**: the new one could find the first one's outbox still open, and ran
  without its link until the next start. The stop now ends the start under way and waits for
  it, 5 s at most.
- **Fewer and plainer log lines**: a removed machine that keeps asking on the QUIC door is
  said once in 10 minutes, as on the WebSocket; a storage location that refuses the sign-in
  while removals are owed there is said when it starts and when it works again, not at each
  try.
- **Settings not understood are said**: `IDN_MEDIA_OPEN_WAIT_S` out of range or unreadable,
  and an on/off setting of the Site Manager (`IDN_VOICE`, `IDN_MQTT_COMMANDS`, …) that is
  neither, are warned of once, and the settings line says that the default is used.
- **A synced picture on a screen of about 240 Hz** was seldom drawn for the next refresh, and
  from 250 Hz up never: the draw had to come 4 ms before it, about as long as such a screen's whole
  period. It has to come half a period before at most now. Screens up to 125 Hz are as before.
- **A looped file that says no duration and whose times don't start at 0** (some streams saved
  as MPEG-TS) paused at every seam for as long as its first time is past 0. The next pass
  follows the last picture by one picture's time.
- **The machine's name on macOS**: a program without a `HOSTNAME` variable (a service, most
  applications) was called "IDN" on the network. The system's host name is used, without
  `.local`.
- **Read-back buffers end with what read them**, or a few seconds after their last use. They
  were kept for the whole program, those of a GPU no longer used too.
- **A picture whose coefficients are too large for the GPU's buffers no longer ends the
  filters on the GPU**: that picture is filtered on the CPU, the next ones on the GPU.
- **A scene that failed on the GPU as it was read back leaves its buffer free** for the next
  one. (It stayed mapped, and the next scene failed as well.)
- **`IDN_SHQ_GPU_MOST_MB` holds everywhere coefficients go up**: the switcher's check before
  a frame and the reconstruction into memory went by the device's own limit.
- **A fault in the OBS plugin no longer ends OBS Studio.** Every callback OBS makes into the
  plugin and its Windows loader keeps a panic inside: one line in OBS's log, and an answer
  that means "nothing". (A panic there ended OBS at once.) An output whose start fails that
  way says so in its `error`.
- **A fault in IDN Camera no longer ends Windows' camera service** and every camera it
  serves: the call fails (`E_UNEXPECTED`), with a line in the debugger's output.
- **The same guard** at the ASIO driver's registration and class functions, the Node's chat
  window, the captions' abort callback and a Windows service's stop.
- **Desk recording started during a touch**: on an offline desk, a recording started while
  mix moves were being written by hand had none of its own moves written; the touch now
  ends first, and one asked for as a recording starts is refused. Two recordings one right
  after the other, and a touch ending as a recording starts, no longer end each other's
  moves either.
- **Desk plugins that change their latency or ports** (look-ahead, oversampling): a
  plugin's request to be restarted is acted on, and the strips line up with its new
  latency; it kept the old one, or its sound was out of line. One that can't be started
  again is said with its strip's errors, and the strip plays on without it.
- **A damaged picture in a stream or a file** costs that picture only when its error comes
  out with the decoded pictures too: it ended a live feed's connection, or a conversion
  near its end.
- **An HDR recording or stream** leaves out a few pictures that come without 16-bit
  planes, and goes back to 10 bits when they come again; one such picture made the rest
  SDR.
- **A looped file that can't be read for a moment** (on a network share that went away)
  keeps its last picture, is opened again until it can be read, and plays on from its
  start, or from the place of the seek that found it gone or came meanwhile; it stopped
  for good. Its status says failed, with the error, until then.
- **The site clock after a change of network**: when the interface it was on goes (a USB
  or docking adapter pulled, Wi-Fi turned off) and it or another is there again, the
  clock starts again on it; it heard no leader any more, and could lead on its own time.
- **A site link's status** lists a source as received while either its video or its sound
  comes in; the first of the two to end took it off the list.
- **Voice, a transcript job after its transcriber was replaced**: a job is stopped with the
  transcriber it was handed to; the stop went to the new one, where the number is another
  job's.
- **Voice, recordings to a bucket**: an upload or removal whose code panics no longer keeps
  its place among those at once; after a few, nothing more was sent until a restart.
- **IDN Node on a machine just started**: the Site Manager's loop no longer ends when the
  service starts within ten seconds of the system.
- A machine that changes its site sends what it queued after the change to the new site only
  (the last site's link, still open for a moment, could take it as delivered).
- A direct link between two machines goes on when a datagram sent on it had nobody at its
  port for a moment (on Windows it ended).
- A direct link that hears nothing more from the other machine ends after its 30 s, also
  while this machine goes on sending into it.
- A cloud backup plan, a storage location, an update offer or a command that a site sent
  just before the machine changed to another site is refused, not taken as the new site's.
- A site's trust connection on which a message couldn't be sent whole is closed and made
  again; the next message no longer goes out joined to half of the last.
- Node.js endpoint: a response of `handleRequest()` whose answer is cut in the middle ends
  too, and `close()` ends those still open, so the application's server can close.
- Switcher: a captions source or data feed that can't be opened is said once in the log and
  tried again after growing waits (1 to 30 s).
- Switcher: an input only the multiview shows is no longer told as another size than the
  program's; `inputs[].small` in the state says that it is received smaller than it is sent.
- Switcher: the saved inputs, mixes, timers, multiview and other settings are each looked at
  and written one save at a time, and a preset shot waiting for its camera stays in the
  saved inputs while it is looked at (a save just then dropped it). `show.json` is always
  the show here: a show saved under a new name keeps it after a restart, and a cue fired
  while a show or a setup is loaded no longer writes the old show over it.
- Mixer: a plugin with more than one audio input or output (a compressor or gate with a
  sidechain) gets every one it declares, the extra inputs silent. It got the main one only,
  and could refuse to run or read a port that wasn't there.
- **A restore that merges a copy into a folder could go on for ever** when the copy also held
  a file "NAME (2)" of a file already there.
- **An unknown `codec.policy` word in the configuration is logged**, and `auto` used. (It was
  passed over in silence.)
- **`idn omt`: the name taken from a source with brackets in its name is whole**:
  `HOST (Camera (wide))` gives `Camera (wide)`; the last bracket was cut off.
- **The network audio pool names its IDN source by the machine's name in the IDN Node**, as the
  source is published. It gave the host's name, so on a machine named otherwise a route through
  the pool found no source.
- **`idn audio send` prints the source's name as it is on the network** (the host's name was
  shown on a machine named otherwise in the IDN Node).
- **The switcher's `network_sources` leaves out only its own sources**: another program's on the
  same machine called `<switcher> (…)` is listed.
- **A Node started again in the same process keeps its links port (29204).** The stopped
  one's listener let go of the port a moment after the stop returned, later still once the
  machine had been announced on the network, and the new Node took another port. The stop
  waits until the port is free.
- **A site that gives a machine no name leaves the Node's name unset.** After a join by a
  token without a name the Node kept its default (the computer's name) as if the site had
  given it: it stopped following the computer's name, and a name a person set later didn't
  reach that site. The join's answer says whether the name is the site's own (`name_given`),
  and only such a name is kept.
- **A switcher's file that can't be read is in its `problems`** (`file_failed`, with the
  input, the path and the error) while it lasts: a looped file opened again and again showed
  only in the log and in its `media` entry.
- **A staged site restore is put in place when one of the host's own services joined after
  it was staged.** The check at the request left this machine's own members out
  (`join_own_site`), the check at the start did not: a service that joined between the
  staging and the restart made the start set the restore aside, and the empty site came
  back with nothing said. Both checks leave them out now. A staged site that isn't used is
  said: a line to the host's log, and `unused` (`{at, reason, kept}`) in the answer of
  `restore/sources`.
- The backups' status no longer shows "no passphrase … give it again" once the passphrase
  was given (it stayed until the next backup was made, beside `passphrase_set: true`).
- **A program finds the machines that were in the site before it started.** The directory
  a program asks its Node for at its start was thrown away when it arrived, and the program
  heard only of machines that came or changed later: a switcher started after the library's
  machine never found the site's library (its `library:` inputs stayed waiting), until that
  machine started again.
- **Loading a switcher setup without scene snapshots no longer sets a file aside.** Each
  such load wrote `scene-snapshots.json` in the wrong shape, and the next read moved it to
  a `.bad-…` file.
- **A switcher's `library:FOLDER/FILE` name works**, as its messages say: only the item's
  id (`library:ID`) was found. Both are taken, an id first.
- **`idn_machine_online` is 1 for a machine connected by its link only.** It went by the
  LAN's reports alone and said 0 for every off-site machine.
- **A link stopped in the first moments of its start lets its outbox go before the stop
  returns**: a call still under way on another thread kept the file open a moment longer, and
  a Node started again at once in the same process ran without its link.
- **An adapting receiver takes a sender's stall for what it is.** A sender that stalls and
  leaves the stalled sound out came late for two seconds running, which reads as a path that
  is late again and again: the latency went up by the whole stall (18 ms to 161 ms after a
  120 ms stall). Such a step in the arrivals is counted once now, in its first block; the
  blocks that stay at its level are set against it. Only a jump from one block to the next
  is a step: a delay that builds up over many blocks counts in full.
- **An underrun from a stall, or before anything was measured, is not remembered.** It
  raises the latency by one step and no more; the level is not held for 10 to 40 minutes
  and the count of repeats is not touched. (A receiver stalled in its first minutes held its
  start guess, about 45 ms too high, for up to 40 minutes.) A shortfall of 8 to 20 ms that
  comes again within ten minutes is the path's after all: made good in full and held.
- **An adapting receiver no longer comes back down to the level it ran dry at.** After the
  hold it came down to its measured need, which on some machines is 1 ms under what they
  hold, and ran dry there every quarter of an hour. The level it ran dry at is kept as too
  low for an hour (two and four hours when it runs dry there again): it comes down to 1 ms
  above it. Dry again at once a step higher, that level is the one kept. A level it played
  at for its sync group's sake, far above its own, is not kept; nor is any of this over a
  return from the site's latency to adapting.

## [v0.4.52-Beta87] — 2026-12-24 (pre-release)

### Added

- **`discovery::Device::new`**: a device of a program's own, for the tests of a panel.
- **A storage location of an embedded Site Manager can be removed though in use**:
  `DELETE /api/storage/{id}?force=true`, and `removeStorageLocation(id, { force: true })` of the
  Node.js binding. The answer's `used_by`, the audit and the log say who still names it; nothing
  in the place itself is touched. Refused (`busy`) while a transfer to or from it is under way.
  `Storage::remove_in_use` in `idn-storage`.
- **A host reads how backups and restores do**: `Handle::backups_status()` gives the
  `backups` and `cloud` parts of the Site Manager's status, `Handle::restore_status()` its
  `cloud.restore`, the same values as `GET /api/v1/status`, with no command run. Refused
  (`not_running`) without the API.

### Changed

- **A storage location with archive objects still to delete counts as in use**: taking it
  out of the list is refused until they are deleted (`force=true` still takes it out).
- **Node.js binding: an option it doesn't know is refused** (`bad_request`, naming it), in the
  options of an endpoint, of its `store`, and of a door. A misspelt one was passed over.
- **The addresses given to machines are checked at the start**: `publicUrls` of the Node.js
  binding (by the constructor), `listen.public_urls` in Rust, `IDN_PUBLIC_URLS` and a tenants
  file's. Each is `idn://HOST:PORT`, `wss://HOST[:PORT]/idn/link` or `ws://…`; any other is
  refused, named. (It was put in the tokens, and machines couldn't connect with it.) A machine
  passes over a Site Manager's list with an `idn://` address without a port in it.
  `idn_link::transport::check_url` is new.
- **IDN Voice: `recordings_cut_short` counts what a kill cut short too**: a recording listed
  `cut_short` at the start, after the program was killed during its talk. It counted only those
  the disk didn't take whole.
- **The Node's operations are in one table** (`media/idn-node/src/server/operations/table.rs`):
  each with its name, its doors (the panel, the local API, the requests of programs) and who may
  ask at each. The panel's commands, the local API's routes and the programs' requests are read
  from it. Nothing changes for a caller.
- **`backup_schedule` with nothing set only reads.** It answers `{ok: true, backups}`, the
  schedule and its status, over HTTP, the push channel and `SiteCommand::BackupSchedule`
  alike. (It answered `{ok: true}` alone, wrote `backup-schedule.json` anew, had backups that
  waited to be sent tried again at once, and left a line in the log and the audit.)

- **Archived objects have a random part in their names**: `LIBRARY/FOLDER/NAME (ID-RANDOM).EXT`,
  a recording's files `LIBRARY/PATH (ID-RANDOM)/FILE`, RANDOM 8 hex digits, new each time an item
  is archived. Items archived before keep their keys. Read an item's key from the library;
  don't build it from its path and id.
- **The rest of the machine link refuses with a code too**, in the same form: the hello and a
  machine's admission, hole punching and direct links, live streams, file offers and fetches,
  the update pieces, the link test, and a command no program took or answered in time. The
  texts are as before, and plain text is still read. An error of `open_stream` carries the
  code the other side gave (`too_many`, `timeout`, `machine_offline`, …; `code::code_of`),
  its `ErrorKind` as before. In Rust, `idn_link::stream::refuse` takes a `Refusal`.
- **The Node's hosting calls refuse with `idn_node::NodeError {code, text}`**, not a `String`:
  `Handle::join_with_code`, `leave_site`, `switch_site`, `forget_site`, `set_settings`,
  `set_name`, `settings`, `set_document`, `offline_desk`, `offline_desk_on`. `to_string()` is
  the text as before.
- **A location id that no storage location has is the state `no_location`**, not `never_used`:
  in `voice_recordings.state` of `GET /api/health` and of the Node.js binding's `health()`, and
  in `Storage::health` (`State::NoLocation`). A program that matched `never_used` for this case
  sees `no_location` now. It ends by itself once a location with that id is added; it is no
  failure and no event is told. A library's archive says `not_here` for it, as before.
- **An adapting lane's latency comes down gradually.** Each 1 ms step moves in at
  `LaneConfig::slew_ppm` (new, default 200 ppm: the 5 s until the next one; 0: at once), and
  so does a margin given back. A lane that resamples goes on resampling until the latency has
  stood still for 15 s. A latency held for a whole group of lanes or receivers moves in the
  same way when it falls by up to 15 ms. Rises, larger falls, a latency set lower and the first
  settling are taken as before.
- **An adapting lane's latency far above its need comes down up to four times as fast**: 1 ms
  every 1.25 s, resampled at 800 ppm at most (four times `slew_ppm`, never over 80 % of
  `max_correction_ppm`), until it is 10 ms above; then 1 ms every 5 s as before. (One stall
  that raised it by 130 ms took 12 minutes to undo; now about 4.)
- **An underrun raises an adapting lane's latency for longer, and by more when it happens
  again.** It isn't brought back below what it was raised to for 10 minutes. Dry again after a
  calm time: 4 ms and 20 minutes, then 8 ms and 40 minutes. When what was missing was measured
  and is up to 8 ms, it is raised by that at once.
- **`LaneStats::card_late_ms`** is new, and `card_late_ms` in the desk's `lanes`: how late the
  consumer's callbacks ran, the latest of the last 30 s.
- **Another user of a storage location needs its own sign-in**: a change of an SMB `user`, S3
  `access_key` or Drive `client_id` without its `pass`, `secret_key` or `client_secret` is
  refused where one is kept. A needed setting given as `null` in a change is refused too; it was
  passed over. `Listed::remote_after` (`idn-storage`) is new.

### Fixed

- **A removal or an archive job on a store that answers an unknown key with `AccessDenied`.**
  Such a store gives a key it doesn't know (or one whose secret is wrong) the code it gives a
  call the key isn't allowed. A removal owed there was given up after its tries and the object
  stayed in the bucket once the key was put right; an archive job ended for good. A removal
  refused that way now asks for the object itself, any other archive call asks the location:
  refused there too, it is the sign-in's refusal, waited out until the location has the right
  key. A store that only won't allow the removal (an object lock, a key that may read but not
  delete) is given up as before.
- **A removal owed because the question to its place was refused** now says why in the
  recordings' status (`last_error` was empty).
- **A machine removed while on the link alone** has a line in the log for the connection that
  ended, as one on the LAN has. One that stays on and keeps asking is said once in ten minutes,
  in plain words, not as an unexpected error at every try. The line for a link that ended no
  longer says "offline": a machine with another connection isn't.
- **A file at a network address whose server takes the connection and never answers** was
  waited for without end: a switcher with such a saved input didn't serve its API after a
  start. Opening one, and reading what it holds, is given up after `IDN_MEDIA_OPEN_WAIT_S`
  (10 s; 1 to 600), and at once when its player is stopped. An address this side listens at
  waits for its caller as before. The start still makes its saved inputs before it answers:
  each silent address holds it up for that long.

- **A machine that changes its connection is not left `offline` in the events.** A machine
  that joined over the link goes from its first connection to QUIC at once; when the old
  connection's end was handled while the new one came in, its `offline` was written after the
  new one's `online`, and the machine stayed `offline` in the journal, online in the health,
  until it connected again. An old connection's end tells nothing while a newer one is there, and a WebSocket's end
  waits up to a second for the machine's next connection: the move itself (some milliseconds
  with no connection) is no `offline` and `online` pair either. A machine left so also got no
  `offline` at its next real disconnect.
- **The archive object of a restored library item is deleted later when the bucket doesn't
  take the delete at once.** It is noted with the other objects no longer needed
  (`delete_waiting`). (One failed try left it in the bucket for good.)
- **Pictures a source skipped are in the Site Manager's metrics**:
  `idn_source_frames_skipped_total`, and `skipped` of each source in the status' `streams`.
  Over the IDN link lost packets are sent again, so a bad network makes the source skip
  pictures and `idn_stream_frames_lost_total` rightly stays at 0; the skipped ones were in no
  metric.
- **`idn_stream_frames_dropped_total`, and `dropped` in the status' `streams`, no longer have the
  lost pictures in them**, which have their own count.
- **A source's count of skipped pictures (`SenderStatus::skipped`, `x-idn-frames-skipped`) no
  longer falls when a receiver leaves**: it is the total since the source started.
- **`idn doctor` names a network card that has an address but no link.** It said that no interface
  had an IPv4 address.
- **A program that has saved nothing yet logs no failed settings copy.** `settings copy in DIR: No
  such file or directory` came every minute until its state folder was there, for an offline desk
  above all; the copy is made once there are settings.
- **IDN Voice: a program killed during a talk loses about 0.2 s of the recording**, not a second:
  frames are written to the file at least every 200 ms. They are not synced, so a power cut can
  still take what the system hadn't put on the disk (seconds; up to about half a minute on
  common Linux settings).
- **The Node's `route` and `receiver_latency` refuse another machine's `fingerprint`** (404
  `not_found`). They answered `ok` and kept the route as this machine's own. A receiver no program
  offers yet is still taken, and listed `offline`.
- **Removing a connected machine at the Site Manager logs one line for its connections**, with
  their number and addresses. Each connection's end was logged as an error of its own.
- **Node.js binding: `close()` with a database that refuses connections says `closed: true`** once
  it is let go of, as with one that doesn't answer. It looked for half a second only and said
  `false`; it now waits up to 3 s, still within 10 s in all. `closed` is about the databases alone:
  the endpoint is closed either way, and `late` says what wasn't sent.
- **A file put by hand at an archived library item's place is taken in.** It had no item, `rescan`
  answered `changed: false`, and `archive_restore` of the archived item was refused, for as long
  as the file was there. It is now an item of its own at that place, and the archived item is
  listed beside it (`NAME (2).EXT`) with its id, title, tags and sets, to be brought back there.
  The same for a folder made at its place. The archived item's own file put back by hand makes
  it an item with its file here again (`restored`), and its object is deleted.
- **A library's archive waits while an S3 store is busy or refuses the sign-in.** A 408 or 429, a
  replaced key or a wrong clock failed the job, and deletes were given up after `delete_tries`,
  their objects left in the bucket. The job and the deletes now go on once the store answers or
  the sign-in is put right; until then `archive_status` says `bucket unreachable: the sign-in is
  refused: …` in `last_error`, and `refused` in `location_state`.
- **The object of an archived library item whose own file was put back by hand is deleted after a
  restart too, and where it is.** What was still to be deleted was kept in memory: with the
  bucket out of reach at a restart the object stayed there for good, and nothing said so. After a
  change of the archive's location the delete went to the new one. Each is now noted in the
  library's index with its location and folder until it is gone; one the bucket refuses to delete
  is tried `delete_tries` times, as any other. New in `archive_status`: `delete_waiting`, how many
  wait.
- **IDN Voice: a recording plays from where it was put after `voice_recordings` changes.** Each
  entry notes the storage location and the folder its sound went to (`place`, `{location,
  folder}`, in `GET /api/recordings`), and playing, replays, waveforms, transcripts and exports
  read it there, whatever the setting says now. (After a change to another location, another
  folder or `database`, every recording made before answered 404: "its sound is gone from the
  bucket".) One whose location isn't in the list any more is answered with 404 and says so.
- **IDN Voice: a removed recording's sound is removed where it was put.** Removing one, by hand
  or by `keep_days`, after the setting had changed asked the location in use now, which had no
  such file and answered as if it were done: the entry was gone and the sound stayed in the
  other location. Look for such files there and remove them by hand. A removal whose location
  can't be reached, or isn't in the list, is now owed and tried until it is done (it was given up
  after `delete_tries`); `delete_waiting` in `voice_recordings` of the health and in `recordings`
  of Voice's status counts them. `delete_tries` counts refusals of the removal
  only. A location that is busy (an S3 store's 408, 429) or refuses the sign-in (a replaced key,
  a wrong clock, an expired Google sign-in) counts as one out of reach, and
  the location's health says `refused` for the second.
  With no place noted, a removal stays owed too when the store in use refuses to say whether
  the file is there; once found, its mark says where, so a stop before it is taken off leaves
  nothing owed for good. In Rust, `idn_voice::store::Store::clip_delete_done`, `set_object`, `clip_deletes` and `prune`
  take or give a `ClipAt`, and `ClipStore::has` has no default: every store writes it.
- **IDN Voice: a recording sent just before the program ended leaves no second file behind.**
  When the location had it but its entry didn't say so yet, and then the setting or the
  channel's name changed, or the recording was removed, before it was sent again, the first file
  stayed in the location for good. Where each is being put is now noted first, and that file is
  removed.
- **`idn_rclone::place::trouble` says `NotReached`, not `Refused`, of an S3 store's 408, 429 and
  `RequestTimeout`**; new: `place::sign_in_refused` (and `rc::sign_in_refused`, for rclone's
  words) tells a refused sign-in from a refused access.
- **IDN Voice: recordings kept in the database stay there after `voice_recordings` changes to a
  location.** With the state folder's files in Postgres, the database's copy of `voice/rec` was
  deleted at the next sync after the change, and a start on an empty state folder came up without
  the recordings made before: their entries were there, their sound was lost. Which files the
  database keeps now follows the recordings: as long as one's sound is in `voice/rec` (made
  before the change, or waiting to be sent) its file is kept and written back into an empty
  folder; removed or sent, its file goes from both. Files in `voice/rec/unlisted` are kept too.
- **IDN Voice: removing many recordings at once no longer stops the state folder's sync.** When
  more than half of the files kept were recordings removed since the last sync, by hand or by
  `keep_days`, the sync took the folder for one that had lost its files and sent nothing more.
- **`idn_store::Store::files_keep_if(folder, keep)`** says file by file what the store keeps of
  one folder; `idn_voice::store::Store::sounds_here()` tells which recordings' sound is on this
  machine. `RecordingsStore::leaves_folder_out` and `RecordingsStore::folders_left_out` are gone
  (`VoiceRecordings::folders_left_out` has the folders).
- **IDN Voice: recordings made before places were noted** are looked for in the location and
  folder in use at each start, and their place is noted once found. If yours lie in two places,
  start once with `voice_recordings` naming each of them. One not found yet has `place` null
  and answers 404, saying what to do.
- **`idn_voice::ClipStore` has `has(key)`**, `ClipsConfig` a `place`, `VoiceConfig` `places` (how
  a host opens the places of before) and `Hub::with_recordings` the same as its last argument.
- **An SMB location changed to another user, `guest` too, no longer keeps the password of the
  user before.** The old password was still stored and used to sign in to that server under the
  new name. A change to `guest` drops it, and `has_sign_in` is false then. Locations changed that
  way before still have it: change them with `"pass": ""`.
- **A setting of a storage location can be taken away**: `null` in a change's `remote` clears an
  optional one (a folder's `mount`, an SMB `domain` or `port`, an S3 `region`, `ca`…); it was
  answered with ok and ignored. A `mount` left out stays while the folder is inside it, and is
  cleared with a `path` elsewhere, which was refused.
- **A share whose password can't be opened on this machine can be changed to `guest` or to
  another kind** without a `pass`.
- **The cloud backup copies the programs' folders of the machine that runs the Site Manager**
  (`recordings-…`, `settings-…`: the desk's, the switcher's, a hosting program's own). (They were
  left out without a word: that machine's Node has no link to its own Site Manager, so it was
  sent no plan.) The Node hands them to that Site Manager, which copies, watches and checks them
  with its own: the status's `cloud.here` lists them. `cloud_backup_restore` restores them there,
  with no `machine` or this one's. A host that sets the Node's `own_site_manager` has nothing
  more to call. New: `node::folders::{hand_over, handed_over, HOST_FOLDERS}`.
- **An input keeps nothing of its last source**: as a session ends, or a route names another
  source, everything kept of the last one goes at once. (Some things stayed, each for the first
  moments of the next source: a picture still waiting to decode, the reference for changed
  regions, the picture on its way to the GPU, the AAC decoder, a link's key not yet checked,
  whether the source was HDR, and the decoding time in the input's first report.) While an
  input is not connected, its monitoring properties say what it last received, as before.
- **Two libraries with the same item no longer archive it under one key.** With one restored
  from the other's copy and both archiving to the same location, both could send an item under
  the same key; bringing it back in one, or its trash running out there, then deleted the only
  copy the other had.
- **A library file edited in place with its size and time kept keeps its item** (id, title,
  tags, data, sets) when the library is checked: it got a new id. Counted in the check's new
  `edited`. Only for an item whose SHA-256 is known to have been read from the file at its place
  (new: `index::Entry::sha_here`); an existing library's items have that after one check that
  finds them right ("Checking a library's items" in `docs/MEDIA-API.md`).
- **`compat_changed` is told for the Site Manager's own update too**: at its first start
  working with other machine versions than when it last ran, once for each machine whose
  compatibility is another by it. (Only a machine's own update was told, so an application
  kept a warning that was over, or never had one.)
- **IDN Voice: every replay ends with one `replay_end`**, also when its session ends or its
  connection is closed by the server (before the `bye`), and after a handset's resume (on the
  new connection). (Such a replay just stopped, and an app waiting for its end waited on.)
- **An item not hashed yet, or a recording, could give its id to another file** of the same
  size and second found in its stead, with its title, tags and sets, and nothing checked it
  later. The library now keeps the SHA-256 of such a file's first and last 64 KiB (a
  recording's: of its `session.json`) until the file has its own, read soon after it is found,
  and a file with other ends is a new item. New: `index::Entry::ends`.
- **A look at a restore from an S3 store took very long for a large copy** when many of its
  files were here already: the store was asked for the SHA-256 of one file after the other. It
  is asked about 16 at a time, while the files here are read; a restore begins sooner by the
  same. As of a past day, `current` and `removed` are listed at the same time, from any
  destination. What a look says is unchanged.
- **An adapting lane counts what a sound card with late callbacks needs.**
  Only the blocks' arrivals were measured: on a busy machine whose card's callbacks ran late the
  latency walked down until the lane ran dry, several times over. The callbacks' lateness is
  measured too and added, with a fifth more, to where the latency stops. It raises no latency
  by itself; an underrun does.
- **An adapting lane that ran dry no longer goes back to nearly the latency it ran dry at.** It
  was brought back to half a millisecond above it after 30 s. And a lane of a group that held
  more than the lane itself needed raised its own need, not the group's latency: nothing
  changed, and it ran dry again.
- **After an underrun, a lane passing its samples through no longer takes the next 1 ms step
  down as a cut in steady sound.** The underrun's own raise was still counted as an offset to
  come and hid the step, which then passed for a fault of the clocks (three such ended with
  "the clocks drifted").
- **The pitch no longer moves by up to 0.1 % while a latency comes down.** A 1 ms step swung the
  drift correction to −700 ppm and more within a second, up to its limit, and was learned as
  drift. The correction is now about the slew's 200 ppm, steady all the way.
- **A saved input the switcher couldn't make is tried again every 30 s**, not only once its
  Node is there: a file or folder that comes later is taken up without a restart. The log says
  why it can't be made when the reason changes, not at each try, and when it is made.
- **A switcher service dropped while a saved input is tried again goes at once.** Its engine,
  outputs and streams ran on until the input's address gave up or its file was fetched, for
  each waiting input in turn. `Service::close` ends the tries too.
- **Saved inputs with the same source and label are each made when tried again.** Once one of
  them was there the others were taken for it: they left the saved inputs, and their scenes'
  layers never came back. Two inputs that both have a uid are the same only by it, so an input
  added again by hand no longer stands in for a saved one that waits: once that one can be
  made there are two.
- **A setup's scenes, global layers and mixes come whole whatever else runs while it is
  loaded.** A saved input tried again just then, or a command that saves the scenes, could
  write the half-loaded ones over the setup's before they were read. No saved input is tried
  again during a load, and none is made twice.
- **A folder renamed only in its letters' case gets its new name in the cloud copy** on a
  location that takes the two names for one (an SMB share; a folder on such a disk or share), as
  a file's does, once the run has sent everything. It kept the old one, and a restore into an
  empty folder brought that back, which the library's index then didn't match. In one step
  where the location moves folders, else file by file; a run cut short leaves every file in one
  place, and the next one finishes it. Where the location can't, the job's `warning` names the
  folder. New: `Place::rename_folder` and `Place::renames_folders`,
  `idn_rclone::place::rename_folder_case`, `folder_by_files` and `folder_on_its_way`.
- **Two files whose names differ only in their letters' case no longer overwrite each other in a
  cloud copy** on such a location, run after run. The first in byte order is copied, the job's
  `warning` names the other; of two such folders the second is left out whole. The check of the
  copies tells a library's items left out so as `not_copied` (`not_copied_files`: `path`,
  `reason`; `CopyCheck::not_copied`), not as missing or changed.
- **`next_retry` of a storage location's health is never a cloud copy's try that has passed**:
  it is `null` while a try runs too (it showed the time just passed, for about 20 s). A job's
  `retry_at` is 0 then.
- **Nor is a machine's shown once it has passed**: `storage.locations` had the time a machine
  said until it was next asked, up to 30 seconds after the try began or the copy had worked. The
  Site Manager shows `null` from that time on, and a job's `retry_at` as 0 (also in
  `cloud_backup_failed`).
- **A machine's cloud copies are shown as they are** in the status's `cloud.machines`: the
  machine tells its Site Manager within about 2 seconds when a try begins and when it ends.
  (`running`, `failed_at` and `retry_at` were as of the last asking, up to 5 minutes before, and a
  short try was never seen.) `running` is true from the look at the location on, also when that
  is away; it was false until the first file.
- **Nor is it a try of the scheduled site backups' sending that has passed**: it is `null` while
  they are sent and when no further try waits, and theirs and the cloud copy's leave each other's
  time alone. The try begins at the time said, no longer up to a minute after it.
- **A library's archive goes on as soon as its location is put right.** After a corrected address
  or sign-in its queued jobs still waited out the time of the last failure, up to 5 minutes.
- **An item archived beside an object that is there already gets a key with a random part**,
  no longer `NAME (ID-2).EXT`.
- **Site link: video the GPU can't decode moves to software there too**, by the same rule as an
  input's: after three keyframes in a row that failed, a picture that decodes but can't be
  converted counted as a failure (it counted as a success, and never left the GPU). Video
  software can't decode either is logged once, stands in the link's status (`refused`) on both
  sides until a picture comes out, and is only counted then: `LinkStatus::video_errors`, a new
  field, also in its JSON. Each failure was logged, and asked for a keyframe that failed too.
- **A file nothing decodes is logged once** (after three keyframes in a row, in software too),
  and one error between two keyframes; each picture's was. A file whose pictures come from the
  GPU but can't be converted goes to software after three keyframes. The errors are counted:
  `PlayerStatus::video_errors`, a new field (add it where you build one), and `video_errors` of
  a file's `media` entry in the switcher's state.

## [v0.4.51-Beta86] — 2026-12-24 (pre-release)

### Added

- **A `code` on every refusal of the Site Manager and the Node**, for a program to act on,
  beside the text: one word of one closed list, `idn_common::code::Code` ("Refusal codes" in
  `docs/MEDIA-API.md`). The Site Manager's LAN API, its push channel and the link API, the
  Node's panel API and its local API answer `{"ok": false, "error", "code"}`; a program request
  of the Node `<error id code text/>` (`node::Code` in the library), a pushed setting's
  `idn_node_set_result` and a refusal over the machine link (`{"error", "code"}`: a join, a
  request, a command) carry it too. The sentences and the HTTP statuses are as before.
- **`idn_common::code`**: `Refusal {code, text}` is the one error with a code
  (`Code::NotFound.why(…)`), inside an `io::Error` with `Code::io`, read back with `code_of`.
- **A command a machine refused** (`POST /api/machines/{fp}/command` of the link API,
  `command()` of the Node.js binding) is answered with its `error` and `code` beside the
  `payload`.
- **The Node's `<site_join>` takes a `token`** (`IDNJ1-…`) as well as a `code`, and
  `<pair_request>` a `host` name as well as an address, as the panel's API does.
- **`site_revoked` ends**: once more with `site`, `server` and `over: true` when the site lets
  the machine in again.
- **One list of what waits for a person's answer**: machines asking to join on the LAN or with
  a waiting enrolment token, and programs asking for a key, each with its `kind`.
  `GET /api/v1/waiting`, the link API's `GET /api/waiting`, `Handle::waiting()`, and
  `waiting()` of the Node.js binding. `approve` and `deny` take a token's id as well.
- **`POST /api/updates/stop`** on the link API stops a staged update; `GET /api/updates` also
  gives the update sent last (`job`). The Site Manager's `GET /api/v1/events/recent` takes
  `after` and `limit`.
- **Methods of the Node.js binding for what only `request()` reached**: `admitMachine`,
  `refuseMachine`, `restartService`, `identify`, `linkTest`, `machineValues`, `chat`,
  `answerRequest`, `sendDown`, `files`, `getFile`, `putFile`, `removeFile`, `offerFile`,
  `screens`, `startScreen`, `monitors`, `stopScreen`, `stopUpdate`, `releaseKeys`,
  `setReleaseKeys`, `setSite`, `users`, `setUser`, `removeUser`, `remoteAccess`,
  `setRemoteAccess`, `reach`; `mintToken` takes `waiting`.
- **A Site Manager's snapshot may leave Voice's recordings out**: `voice_recordings: false` of
  `POST /api/snapshot`, `SiteManager::snapshot_with(path, SnapshotOptions)`,
  `snapshot(dir, { voiceRecordings: false })` of the Node.js binding. They are in it by
  default; `snapshot.json` says which (`voice_recordings`).
- **IDN Voice: a dispatch line**, the channel option `dispatch_line` (a half-duplex
  Walkie-Talkie channel of `auth` access). A driver's talk is heard by the dispatchers in the
  line alone; a dispatcher answers one driver (`{"channel", "user"}`, heard by that driver and
  the other dispatchers) or talks to the whole line (`{"channel"}`). Half duplex holds in each
  driver's conversation, so two drivers can talk to dispatch at once. `talkers`, `members`,
  messages, history, missed talks and replays follow the same rule (the site's MQTT broker
  doesn't: each of its logins reads every conversation's messages), and carry the
  `conversation` (the driver's key) with `conversation_name`; the recordings' list, export,
  transcripts, search and markers filter by `conversation`. A dispatcher's talk to a driver
  who leaves ends with the new reason `driver left`. docs/VOICE-CLIENT.md §4.4.
- **The clients for it**: the browser library's `{channel, user}` target for `startTalk`,
  `sendMessage` and `history`, and `lastDriver(channel)`; `idn-voice-client`'s
  `Target::Driver`, and `Talker`'s new fields `key`, `conversation` and `conversation_name`
  (add them where you build one).
- **How much of each library item a restore has brought back, in bytes, while its files
  come.** An item's `coming.owed_bytes` in the catalog, and the restore state's
  `items.owed_bytes`, fall while a file is on its way (at most about twice a second), not only
  when it is in; `coming.fetching` says which item is being fetched now (`Coming::fetching`, a
  new field). The restore state's `running.now` is the file on its way: `{item, file, bytes,
  of}`. For every kind of destination. The change feed tells none of these steps: ask the
  catalog with `{"coming": true}`, which no longer looks through the library's folder first.
  See "Restore onto a new machine" in `docs/MEDIA-API.md`.
- **A restore counts the copy's archived items**: `archived`, in a look's preview and in
  `done`, is how many of a library's items have their files in the archive, and so not in
  the copy.
  (`idn_cloud::restore::Preview::archived`.)
- **`node::Refused`**: what an error of `Node::request` carries when the Node answered with one
  (its `code` and `text`; `Refused::of(&error)`), apart from a request that got no answer.
- **`Store::files_unread`** (`idn-store`), `Store::sweep_uploads` (`idn-release-file`) and
  `update::sweep_downloads`.

### Changed

- **One event journal in the Site Manager, one name for each event.** The alerts file
  (`alerts.tsv`) is gone: a machine's alerts go into the journal as they arrive, one without
  a name as a `note`, so everything is in `GET /api/v1/events/recent`, the push channel, the
  application's stream, `Handle::events` and `idn/site/events`. `GET /api/v1/reports` has
  crash reports and logs only.

  | Before | Now |
  |---|---|
  | `device_online`, `device_offline`, `device_joined`, `device_left`, `device_revoked` | `online`, `offline`, `joined` (with `kind`), `left`, `revoked` |
  | `version` (at every link of a machine whose version doesn't fit), `version_mismatch` (the event) | `compat_changed`, once per change, with `engine`, `min` and `max` too. The problem `version_mismatch` in the lists stays |
  | `storage_location_working` | `storage_location_failed` with `over: true` |
  | `alerts` in `GET /api/v1/reports` | the events |

  One outage is one entry: a machine on the LAN and on the link is `online` with its first
  connection and `offline` when its last ends, also over a restart of the Site Manager (one
  not back 60 s after it is `offline`; `IDN_EVENTS_BACK_S`), with no `offline` beside its
  `left` or `revoked`; and a clock's `clock_unlocked` is told once, by the machine or by site
  monitoring. A Rust host gets each as its type
  (`SiteEvent::DeviceOnline`, …; the variants' names are unchanged, serialized under the
  short names), never as `Other` beside it, and `name` in them is the machine's name.
  Events about a machine have its `name`; `machine` is as it was. `idn-authority`:
  `Authority::set_alerts` gives the machines' alerts (`MachineAlert`) as they come, one
  machine's in order, several machines' at once;
  `alerts`, `alert_entries`, `add_alert` and `add_event` are gone. In the Node.js binding
  `KnownEvent` names every event and `CompatChangedEvent` has `engine`, `min` and `max`.

- **Breaking: the `code` of a refused program request has other words** (also in brackets at
  the end of `node::Refused`'s text, and `Refused::code` is an enum now). **What a host must
  change**, if it reads them: `denied` is `not_allowed` (`code_wrong` for a wrong panel PIN),
  `approval` is `needs_approval`, `unknown` is `not_found`, `bad` and `bad_value` are
  `bad_request` or the exact code, `state` is `no_site`, `locked` is `site_locked`, `no_panel`
  is `not_running`, `refused` is `machine_offline` or `machine_refused` (`bad_request` for
  `panel_pin`), `failed` is the exact code or `internal`.
- **Breaking: the Node's event `revoked` is gone.** A site that removed this machine is one
  `site_revoked` with `site` and `server`, once a revocation; it came as both. In the status
  its problem is named `site_revoked` too, with the same fields, and a site refusing a machine
  it had before no longer says `join_denied` beside it.
- **Breaking: an answer over the machine link that refuses is JSON**, `{"error", "code"}`, in
  place of the text alone, for everything the Node itself answers there (settings, the cloud
  backup, storage, updates, `sql.*`, `modbus.write`, `action.run`, remote support). A
  program's own answers to commands are passed on as they are. The Site Manager refuses a join
  over the link in the same form.
- **A pairing ticket ends only when the Node no longer has it** or is in no site. Any other
  refusal (the program waits for approval, the Node is busy) leaves it waiting; each ended it.
- **The Site Manager's hosting calls refuse with `SiteError {code, text}`**, not a `String`:
  `Handle::run`, `run_from`, `issue_token`, `issue_token_from`, `verify_token`,
  `approve_key_request`, `deny_key_request`, `withdraw_tokens`. `to_string()` is the text as
  before.
- **Every error of the Node.js binding is an `IdnError` with `code`**; the binding's own (an
  option refused, the endpoint closed) have `status` 0 and were plain `Error`s.
- **A withdrawn enrolment token is remembered until it would have run out**: a machine asking
  with it is refused as `code_revoked`, one with a token that never was as `not_found`.
- **Updates: `to` in place of `scope`, and one machine first by default.** The link API's
  `POST /api/updates` and the binding's `offerUpdate` take `to` (`all`,
  `machine:<fingerprint>`, `tag:<key>=<value>` or a list) and `staged`, `true` unless set, as
  the LAN API's `update`, which takes the same forms of `to`. While one is under way another
  is refused as `busy` (409 on the link API, 400 on the LAN API). A field or option they don't know, `scope` too,
  is refused by its name (`bad_request`). In Rust, `Updates::send` with `updates::To`
  replaces `offer` and `start`, and `SiteCommand::Update.to` is a `To`.
- **The link API's `POST /api/users` takes `name`**, as the LAN API does; it was `username`,
  which is refused now, as any field it doesn't know.
- **IDN Send stamps its sound by the host's clock**: with the time a block's first sample was
  due, counted in samples as the host asks for them, as the ASIO driver does. It was the
  moment of sending, which moved by some milliseconds from block to block, and a receiver
  playing by time took that for the sound's. A host that renders ahead in a burst goes on
  counting: a block is stamped before the one before it ends by at most a hundredth of its
  length, unless the host is a second or more ahead.
- **`audio::RoutedLanes`**: a routable receiver's lanes, one per transmitter, for a program
  that plays what a `Router` brings (`play`, with the receiver's own latency rule as `Follow`
  and what a lane is made with; `gone`, `clear`, `report_to`). The programs here use it. A
  transmitter's name is no longer copied for every block.
- **`node::clock::heard_mapping`**: the site clock's mapping with when it was heard
  (`HeardMapping`: `age_ns`, `within`), for a program with a limit of its own.
  `usable_mapping` (any age) and `site_usable_mapping` (30 s) are as before.

- **Breaking: an offline desk's start is answered at once**, with the new state `starting` (or
  `fetching`): ask again until it is `running` or `failed`. A stop works during the start; the
  same recording asked for meanwhile gets the same answer, another is refused. A start over the
  site was answered only once the desk was up, often after the asker had stopped waiting.
- **Breaking: `NodeCore::start_as(dir, service)`** says from the start whether the Node runs as
  the system's service; `NodeCore::set_service` and `Media::set_dir` are gone.
- **A remembered site whose record was damaged says so**: `RememberedSite::damaged`, `damaged` in
  the Node's list of sites, and the event `site_record_damaged`. The site stays in the list with
  its certificate; its address, passphrase and settings come back once the machine reaches it.
- **IDN Voice: a second export of recordings while one is made has the code `busy`** (it was
  `too_many`), still with the status 429.
- **IDN Voice: `POST /api/sos/{id}/ack` refuses a field it doesn't know** (400,
  `bad_request`). A mistyped `by` was left unread, and the alert acknowledged in the caller's
  own name.
- **`idn_cloud::Runner::forget_restore`** and **`idn_library::recording::growing_in`** are new.

### Fixed

- **Sound playing by the site clock no longer jumps while an adapting receiver's latency comes
  down.** The latency steps down 1 ms every 5 s from a cautious start (a tunnel's 60 ms: for
  minutes). A lane passing its samples through made each step a cut, in steady sound without
  a quiet moment an audible one: a phase jump in a tone every few seconds, and `dropped`
  growing. Such a step still goes into a quiet moment where there is one; without one within
  5 s the lane resamples it in, and passes through again once the latency has stood still
  for 15 s. `through_ended` has a new word, `level` ("the latency held changed").
- **A lane that ran dry with a cut still waiting is no longer cut after it starts again**, 1 or
  2 ms short of its latency.
- **`idn doctor` on a machine with no network no longer blames a firewall.** With no
  interface, one that is down or one with no cable, the checks for sources, for phones and
  TVs and for receiving say that no mDNS query could be sent because the machine is not on a
  network, as the network check does. The system takes such a query without an error, so it
  passed for one that nobody answered. `discovery::service_types` now fails, as `browse`
  does, when its first query can't be sent on any interface.
- **The desk's plugin host ending with no plugin in use is not a failure.** It was told of as
  `plugin_failed` ("started again (restart 1)") though none was started. It is neither an
  event nor counted in `plugins.restarts`, and the next plugin added starts the host at once.
- **`idn mixer --offline` uses the port it is given**, the live desk's own (29214, and 29215
  with `--lan-port`) too: those two were replaced by the offline desk's (29226, 29227)
  without a word. A `--port` that is taken ends the program with an error, as before.
- **A saved input the switcher couldn't make is in the state's `problems`**
  (`input_not_restored`, with its `label`, `uid` and `error`) until it is made; only the log
  said it.
- **A stream's or recording's `size` that encoders can't take is refused** (`bad_request`):
  each side must be even and from 64 to 8192. `"31x17"` was taken, and shown as `live` with
  next to nothing written. `destination_save` checks it too.
- **A Site Manager whose Postgres doesn't answer stops within 10 s.** Its parts (the link,
  Voice, the API, the folder's last changes) share one limit, `host::PARTS_MOST`; the waits
  added up to 13 s. A database that gives no answer within `host::STORE_ANSWER_MOST` (2 s)
  isn't asked again during the stop (`idn_store::Store::closing`, `Store::gave_up`,
  `idn_mqtt::Broker::store_closing`).
- **Voice: a talk running when the Site Manager stops without its database is listed after
  the next start.** Its sound was kept, but moved to `rec/unlisted`. A note of whose
  recording a sound file is lies beside it (`rec/ID.talk`) from the talk's start until its
  entry is in the store; at a start, a file whose entry never got there is listed from it,
  after a crash too (marked `cut_short`). `idn_voice::record::Writer::begin` takes the
  transmissions, not their numbers; `Writer::settle` is new.
- **Voice: a recording set aside stays there once.** With the state folder's files in
  Postgres, a start wrote the file back into `voice/rec` from the database's copy, and it was
  set aside again under another name (`4-2.vfr`, `4-3.vfr`, …) at each start. The move is
  sent to the database at once, and a file that comes back all the same is recognised
  (`record::set_aside` answers `None`).
- **Voice: a new talk never writes over a recording's file** left from before when the store
  couldn't be written at the start: the files' numbers are taken first.
- **A machine the site doesn't know is `not_found`**, with the status 404, for `identify`,
  `restart`, `logs`, `node`, `route` and `receiver_latency` on the Site Manager's LAN API and
  `identify`, `restart`, `logs` and `command` on the link API; they said `machine_offline`,
  which now means a known machine that isn't connected. `relay` on the LAN API said
  `not_found` with the status 400, and is 404 too.
- **A removed or denied machine left switched on is one `join_refused` in the event journal**,
  not one about every 15 s: the next comes after it was cleared, or a day later.
- **Documents**: which status each door of the Site Manager gives a refusal; that a removed
  machine needs `clear` before a join code lets it in; Voice's error form with its `code`,
  and 422 for a missing field.
- **No false "holds no files" as a cloud backup's location is chosen**
  (`cloud_backup {location}`). A machine whose copy was known from before was said to have
  lost its files (`cloud_backup_failed` with `no_files: true`) in the seconds before the plan
  reached it. A machine that says it holds files and makes no copy yet now keeps its copies as
  they were, and so do the Site Manager's own until it has followed a plan it can use. A
  library that was emptied is said as before.
- **`archive_status`'s `last_error` no longer tells of an outage that is over.** `bucket
  unreachable: …` stayed beside `location_state` `ok` until the next archive job went through.
  It is `null` again within a second of the location working again (a test of it, or any
  feature's use on this machine) or getting another address or sign-in.
- **A file renamed only in its letters' case gets its new name in the cloud copy** on a
  location that takes the two names for one (an SMB share; a folder on such a disk or share).
  The copy kept the old name for good, the check of the copies (`cloud_backup_verify`) called
  the new one missing every time, and a restore that merges put the old name back beside the
  new. The file isn't sent again; it is whole there under one name throughout. A folder there
  keeps the letters it was made with, which the check and a merge now take for the same. In a
  folder location on such a disk, the first run after the rename also moved the copy just sent
  to `removed`; no more.
- **Half-sent files of a machine that is gone are removed from a cloud copy reached through
  rclone** (an SMB share, Google Drive) after `leftover_hours`: they stayed for good there. The
  Site Manager does it as a round of its own copy of the site's backups (`site`) begins.
- **A whole file left between two names by a connection lost** in a cloud copy is never thrown
  away: the next run gives it its name or, no longer wanted, keeps it in `removed`. New:
  `idn_rclone::place::rename_case`; `Place::clear_unfinished` works through rclone too.
- **Library items keep their own ids when files of one size, written in the same second, are
  renamed or moved by hand.** A look at the folder gave a file at a new path the id, title,
  tags, sets and SHA-256 of the first item gone with its size and time, which could be another
  file's: most files of such a folder were mixed up when it was renamed, a renamed file could
  become one deleted, and a new file one gone earlier. Size and time now decide only when they
  fit one item and one file; files of a renamed folder go by their names; all others come in
  under a new id and are their old item again once their SHA-256 is worked out. A new id marked
  in use or put in a set by then answers as the old one; a title, tags or data given to it by
  then are the item's.
- **The SHA-256 of an item moved by hand is checked against its file** in the background. A file
  with other content becomes an item of its own, and the item it was taken for waits for its own
  file (24 hours). Until the check, uploads, merges and replacements don't go by that SHA-256,
  nor does the check of a cloud copy. New: `index::Entry::unsettled`.
- **A library whose items carry another file's id can be put right**: `Library::check("start")`,
  `LibraryServer::check_start()` or `idn.library.check {"how": "start"}` reads every file again
  in the background and, once all are read, gives each file its own item back in one step. Run
  it once after updating a library where files of one size may have been renamed or moved
  together ("Checking a library's items" in `docs/MEDIA-API.md`).
- **An item whose file is away for a moment stays in its sets** when a set is changed meanwhile:
  it was dropped from that set for good.
- **An item whose file is away for a moment stays marked in use** when a program gives all its
  marks again meanwhile (`Index::mark` with `set`): the mark was dropped without a word, and
  the item could be deleted once it was back.
- **Renamed library files keep their ids, titles and sets when the library is closed for days
  before they are read.** Their items were let go of after 24 hours, or beyond 10,000, though
  the files that were these items still waited for their SHA-256. An item with a SHA-256 is now
  kept while a file of its size waits (at most 100,000 so).
- **The sound of an archived recording is not deleted from the bucket while a restore brings
  the recording back.** With the same recording in the trash here, the end of the trash's days
  deleted it when that came before the recording's small files did.
- **A restore names the copy's archived items it leaves in the trash here** in its result's
  `left`: they are not brought back beside themselves, and nothing said so.
- **A cloud copy asked for outside its hours goes on while its location fails**
  (`cloud_backup_now`): it was tried again once and then left until the hours began, so a store
  that was back a minute later was still said to be `failing`. It is now tried again with the
  waits of a copy inside the hours (1 minute, doubling to 15) until it works or the next hours
  begin. A copy that fails for a reason of its own is still tried again once.
- **`next_retry` of a storage location's health is no longer a cloud copy's try from before a
  restart**: it is `null` when the copy won't be tried again by itself, and after a restart of
  the program until a feature says it again. While a try runs it can still show the time that
  just passed, for about 20 s.
- **Archived library items come back when a library is restored from its cloud copy onto a new
  machine.** They were missing there, and an archived recording came back as another recording
  with no sound. An archived item is now listed at once, `archived: true`, with its id, title,
  tags, data and sets; an archived recording is itself again with its small files. The new
  machine reads them once its archive is set to the same location and folder. New:
  `index::ExpectedBack::archived`. Where such a recording with no sound is there from an
  earlier restore, running the restore again from the same copy (`merge`) puts it right: the
  archived recording takes its place under its own id, the other id answers as it, and sets
  keep it. A recording there with sound of its own, or one that can't be told, is left and
  named in the result's `left` (`left_count`; `index::ExpectedBack::put_right` and `left`,
  `restore::Done::left`, `restore::Host::left`).
- **A library never deletes or overwrites an archive object that may be another library's.**
  The object of an item taken from a copy stays in the bucket when the item is brought back or
  leaves the trash, and an item is never archived over an object that is there already: it gets
  a key of its own (`NAME (ID-2).EXT`). Some objects may be left in the bucket for it.
- **A library item whose archiving failed or was stopped is archived afresh the next time.**
  The next try asks the bucket again whether something is at the item's place there. (The
  place was kept as the library's own until the program ended, so a later try could send
  over, or remove, what another library sharing the location had put there since.) Only a
  job waiting for a bucket that doesn't answer keeps its place.
- **A restore run again after it was cut off fetches the small files still owed of an archived
  recording.** `idn_cloud::restore::library_skips` takes the file that says what is owed
  (`owed_file`).
- **A desk's plugin host that stops while no plugin is in use is said once** in the log
  ("the plugin host stopped with no plugin in use"), not also as a crash.
- **Voice: `POST /api/sos/{id}/ack` takes an empty body** sent as `application/json` (it
  answered 400). The body stays optional; one that is there and isn't `{"by"}` JSON is
  still refused (400), whatever its `Content-Type`.
- **Voice: a `dispatch` entry with an unknown field, or naming no user and no role, is
  refused** (400 `bad_request`). It was stored as an entry that named nobody. A channel's
  `allow` list is checked the same way when the channel is saved.
- **One damaged keyframe no longer moves a video input from the GPU's decoder to software for
  good.** Three in a row must fail, with no picture between them; video the GPU can't decode
  shows its first picture that much later. The input then opens
  `DecoderFactory::open_software` (new; by default `open`), until the source connects again.
- **Video the GPU can't decode is reported as decoded in software.** FFmpeg decodes a profile
  the GPU lacks (H.264 High 10) in software without an error; the log and the status said the
  GPU did it. The first such picture now logs `… decoder: the GPU can't decode this video
  (High 10, yuv420p10le); software from here on`, and the status says `cpu`. With the decoder
  on `auto`, software was measured against itself there, and either could win; nothing is
  measured any more. A file played in such a format no longer opens its decoder again at each
  keyframe. New: `VideoDecoder::gpu_refused` (by default `false`).
- **Compressed video in 4:2:2, 4:4:4 or 12 bits is shown when decoded in software** (HEVC
  4:4:4 gave `decoded format … not handled` at every keyframe and no picture). It comes out as
  8-bit 4:2:0, like the other compressed video.
- **Video that can't be decoded here is said once**, with the reason, after three keyframes in
  a row failed in software too; the same error came at every keyframe. Its errors are still
  counted (`video_errors`), and the sender is still asked for a keyframe.
- **A picture the GPU can't give back stays the last one, not black** (the switcher: where an
  input's or a mix's samples are needed in memory). It is logged, and for an input there is a
  problem `gpu_read_failed` and the state's `inputs[].read_back_error`.
- **A list edited while it plays goes on with the item it was at**, also when a file is in it
  twice. Items have an `id` in the state, which `list_items` takes back
  (`idn_ffmpeg::player::ListItem::id`, a new field: `None` where you build one;
  `ListPlayer::items`). An item that is another file now starts.
- **The last item of a list that couldn't be played stays told, with why**, while the others
  play: `list.skipped` in the switcher's state, `ListStatus::skipped`.
- **Remote control has the keys it lacked**: the one beside the left Shift on ISO keyboards
  (`IntlBackslash`), Print Screen, Pause, F13 to F24, the keypad's `=` and `,`, and those of
  Japanese, Korean and Brazilian keyboards. A key not known is said once in the log.
- **A Windows machine set to encode on the CPU does so for a GPU switcher's recordings and
  streams too**; they were encoded on the GPU all the same.
- **Two offline desks asked for at the same moment**: one starts; the other's request no longer
  ends it, or leaves a desk process nobody knows of.
- **A Node that runs as the system's service opens its media library in the service's folder
  only.** It first opened the one of a Node run by hand, and made its index and archive there.
- **Another site is told everything anew by the link**: module values, the update's result and a
  restart still needed were held back as already told, to the site left. The settings files the
  site before had pushed go with it.
- **A device outage is told to the site also when the link's queue was full as it began** (Modbus
  and HTTP polling), and its end only when the outage was told.
- **A program that falls behind the Node's messages is sent the identity, the clock and the
  site's options again**, and goes on; it went without what it had missed.
- **A site restored on the Site Manager's own machine is joined with the certificate that comes
  with it**, which is deleted only once it was taken in, and never written over another
  remembered site's.
- **A recording a program is making in its own folder is left out of the cloud backup until it
  is whole**, and a restore meanwhile leaves it where it is.
- **What the last restore did is forgotten with the site it was for.**
- **A file still arriving stays in the media library's list of incoming files** when many others
  end meanwhile.
- **The Node's status shows a new update being fetched, not the result of the one before.**
- **A module's settings file written while its modules are switched on or off isn't put back to
  what it was**; and it is readable by the Node's account only, a pushed one too.
- **Removing the virtual screen keeps its files while the boot loader still names them**, when
  its settings can't be written: the machine might not have started.
- **A Site Manager's snapshot no longer holds its own scheduled backups, nor crash reports and
  the machines' logs**, which could make it many times the size of the site. A restore of a
  snapshot over a folder (`replace`) leaves the backups lying there.
- **A snapshot no longer fails because a file went while it was made** (a recording removed or
  sent, a log turned over). One of the site authority's own files gone still fails it.
- **A staged update can be stopped while the rest of its machines are sent it**: those whose
  turn hasn't come aren't. Meanwhile no other rollout starts and its release can't be removed.
  `Updates::stop` says whether there was one to stop; the command `update/stop` answers 409
  when there was none.
- **A command held for a machine waits while the site's store can't be read**; it was given up,
  with no answer to its caller.
- **An application's refusal of an item finds the item it means**: that of the machine it came
  from, when another's has the same id, and one handed over twice, when the older copy is gone.
- **Voice's recordings waiting to be sent to a storage location aren't copied by the cloud
  backup too**; those from before the location was set still are. With none of these, the job
  `recordings-voice` says there is nothing to copy, and is not reported as failing.
- **Why Voice's recordings can't be restored from the cloud copy** now says how to put them
  back by hand: a site backup holds their list, not their sound.
- **Turning the metrics off answers 500 with the reason when their token can't be removed**; it
  answered that they were off, and the token went on working.
- **A body that isn't JSON is refused as that** (400 `bad JSON: …`) by `POST /api/v1/backup`,
  `POST /api/v1/restore` and the link component's `POST /api/token`; it was
  taken for an empty one, and the answer was about a missing passphrase or file.
- **The Node.js binding's `close()` says what it had to cut**: `late` (`engine`, `server`) in its
  answer, and a line in the log, when one ran past its 4 seconds.
- **Pictures and sound lost on the way are counted.** `InputStats` has `video_lost` and
  `audio_lost`: messages UDP or multicast lost for good, and those that came but couldn't be
  read. They are in the report to the source (`v_lost`, `a_lost`) and in
  `x-idn-frames-lost`, so a sender that adapts its quality now lowers it for SpeedHQ lost
  over UDP too; only NDI|HX pictures held back were counted. The quality, and file transfers
  with that device, react only above a share of a second's messages:
  `OutputConfig::loss_pct` and `SenderConfig::loss_pct` (0.5 %), the site option
  `adapt.loss_pct`, `idn send --loss-pct`; one message alone in a second never counts.
  `ReceiverReport::v_held` (new) says how many of `v_lost` are NDI|HX pictures held back,
  which count as before. Several messages lost whole in a row count as at least one.
  `UdpUnicast::start` and `start_multicast` take one more argument, `lost`.
- **An output lets go of a receiver that vanished without a word after about 6 s** (Linux).
  With its media on UDP it stayed counted, and was sent pictures, for about 15 minutes.
- **An input on an output of the same program (`InputConfig::local`) comes back when that
  output does**, with `reconnect`. It stayed lost for good. When another program's source
  answers at the address, that one is received over the network.
- **An input that goes on to another source starts with a new decoder.** One a few pictures
  behind handed the old source's last pictures over as the new one's.
- **A source's late pictures no longer raise the delay of the sync group for the next
  source** of the same input.
- **A receiver of a sync group that doesn't read no longer holds up the group's delay** for
  the others, for up to 5 s each time.
- **An output whose source went over from compressed pictures to plain ones no longer offers
  the old codec** to its receivers, one this machine may have no encoder for.
- **One encoder on the CPU, or one the GPU fails for, no longer takes the output's other
  encoders off the GPU.**
- **`Output::needs_pictures` is false while its only taps are idle ones of `tap_while`.** An
  idle recorder kept a file player decoding.
- **A block of sound dropped from a receiver's queue counts in `audio_dropped`**, not as a
  skipped picture, which lowered that receiver's quality.
- **A GPU upload buffer that fails to map is replaced.** After three of them every later
  upload failed.
- **The switcher uses an IDN Node that starts after it** for what is opened from then on: the
  site's encryption, tokens (the network port opens for them), library, media folder and alerts.
  Saved inputs that couldn't be made without it are tried again and come back in their
  layers' places. What runs is left alone. `Service::attach_node` takes `self: &Arc<Self>`;
  new: `Service::token_check_to_come`.
- **An error in one of the switcher's threads no longer ends it for good**: triggers and tally,
  the list of sources and desks, filters, titles and title data are started again, as the frame
  clock is; the list of sources is tried again when the network isn't up yet.
- **A looped slideshow of one picture no longer keeps a CPU core busy.**
- **A title's picture replaced under the same name is shown** within a few seconds
  (`SwitcherConfig::title_pictures_check`, 2 s; `Switcher::set_title_picture_stamp` for a
  program with its own picture loader).
- **Solo on a scene, a shot or a preset input is heard**: the sound of what it shows. It was silence.
- **Undo of a removed scene with a layer of a removed input brings the scene back**, once; each
  try added an empty scene. `scene_items` takes such a layer when the scene has it already.
- **The switcher reports `gone` for the last source on the network too.** With no source
  listed at all, nothing was reported.
- **A switcher recording that can't start leaves no empty file**, and `.MKV` in capitals makes a
  Matroska file, not an MP4 one.
- **`go_live` doesn't start a destination that runs already**: `already running` in `errors`.
- **`stream_auth_expired` is only for a key, token or login that expired**, not for any error
  with "expired" in it, such as a timer's.
- **Switcher triggers that put each other's scenes on air stop 8 deep**, said in the log; they
  went on for ever.
- **A stream's change between two long polls of the switcher's state is answered at once**, not
  up to 20 s later.
- **An edit made while another client undoes a step can be undone too**; its step back was lost.
- **A restore run again as a merge waits for a destination that goes away while files are
  compared**, as it does while they are fetched (up to 5 minutes), and says once that it is
  gone. Each file that had come in beside one here was named in `failed`.
- **Closing a program with a cloud backup no longer waits up to 20 seconds** when the stop
  came just as the backup began to rest.
- **IEM phones on `auto` stay on multicast after a desk restart or a Wi-Fi gap.** They went to
  unicast at every reconnect and stayed there, which with many phones loaded the desk and the
  Wi-Fi.
- **IEM phones on `auto` that went to unicast while the desk was away go back to multicast when
  it is back.** A desk started again, or one with another multicast group, is tried afresh, as
  a phone that just connected does it (a `transport` event says so); with no multicast
  audio within `multicast_wait_ms` the phone is on unicast again. They stayed on unicast until
  the app connected anew.
- **IEM phone library: a desk that is busy until the time to connect is over is told as
  `Busy`** (`IDN_IEM_BUSY`), no longer as `Timeout`.
- **A recording's local mix versions and edit lists are its own, not its name's.** A
  recording's `session.json` has an `id`, and the desk keeps them by it
  (`versions/ID/`): a later recording of the same name got the old one's. A recording without
  an `id` still goes by its folder's name. `record::moves::local_dir` takes the recording's
  folder; `record::id_of` reads the id.
- **A new recording's name is free in both places**, the library and the desk's folder.
  With one of that name in the other place, markers and other commands went to that one.
  (`record::Setup` has `others`.)
- **A recording isn't moved, renamed or deleted while an export of it runs or waits**: refused
  with the export's number and name. The export failed midway or found nothing.
- **An export cancelled as it begins is cancelled**, and a desk closed at that moment no
  longer waits for the whole export.
- **A desk closed while it records keeps its settings at the end with the recording**
  (`desk-end.json`), as a stop does.
- **A recording that can't be started leaves no empty recording in the list**, and a very long
  channel name no longer keeps one from starting: it is cut in the track's file name.
- **A recording can be deleted when an earlier one of its name couldn't be removed wholly.**
- **An edit, undo or redo that can't be saved (a full disk) isn't done at all.** What was
  heard, shown and saved differed, and the next undo undid another step.
- **A pairing relayed through the IDN Node ends when the Node no longer knows its ticket**:
  `key_answer` and `key_status` give it as answered and refused, with the Node's reason. They
  said "waiting" for good. Calls through the Node also keep the error kind they have without
  one (`PermissionDenied`, `AlreadyExists`, ...).
- **A file offered to a machine stays offered when the machine's own disk refuses it** (a
  folder's permissions, a missing part file). The offer was dropped as if the Site Manager had
  taken the file back.
- **A push channel given a newer token goes on past the first one's end.** It was closed when
  the token it was opened with ran out.
- **MQTT: a message the broker could not store is handed to nobody**, and comes once when the
  client sends it again. The program and the clients connected had it at each try.
- **The encoder probe of a desktop session is spaced out when it keeps failing**: 3 seconds
  up to 10 minutes between tries. It opened every encoder each 3 seconds.
- **A link to a Site Manager whose name has several addresses tries them all over QUIC**, those
  this machine has a route to first. An IPv6 address on a network without IPv6 left the link
  on the WebSocket.
- **State kept in Postgres: a file's changed mode is kept**, and restored with it; a file that
  can't be read is named in the log and by `Store::files_unread`, not passed over silently.
- **State kept in Postgres: reading goes on after the server started again.** The first read on
  an idle connection failed.
- **A program's own certificate is no longer replaced because its key could not be read.** The
  port stays off the network until it can, with the reason in the log; a damaged key is set
  aside and a new certificate made (pin it again).
- **File transfers no longer stay slowed after the computer's clock was set back.**
- **`idn doctor` says when it could not send mDNS queries**, in the sources and the media
  checks. It said "no sources found" and to look at the cameras.
- **Port mapping: a router without an outside address is left with no forward.** The one it
  made stayed open there until its lease ended, and nothing knew of it.
- **A network port that can't start is tried less often, up to once a minute, and each reason
  is logged once**, where the port follows the site's network (the displays').
- **Release files and packages left by a crash or a failed install are removed at the next
  start**, of the Site Manager's uploads and of the Node's downloads.
- **Settings that a Site Manager sends while the Node starts are no longer missed** until the
  next change.
- **IDN Voice: a talk into a call ends with the call for its talker too.** The server sends
  `talking` off with the new reason `call ended` (`idn_voice_audio::reason::talk::CALL_ENDED`)
  and publishes `talk_end`; the clients' microphone stayed on until the button was let go.
- **IDN Voice: a replay stops when who hears it changes.** It ends at once, with its
  `replay_end`, when the session becomes another person's (a handset given another driver) or
  may no longer hear the recording (a channel left, the dispatch permission lost); it played
  on to its end.
- **IDN Voice: a site user named like a handset's or a person's key** (`driver:7`) no longer
  gets that one's direct messages, missed talks and replays, nor may write in their name.
- **IDN Voice: `missed` no longer carries a recording's `peaks`, `object`, `object_bytes` and
  `protected_by`**, which are the administrators' (the recordings API has them). Many long
  talks made an answer past 4 MiB, which ended the session at every reconnect.
- **IDN Voice: recordings the bucket keeps refusing hold up no newer ones.** Each waits by
  itself between its tries. The status' `last_error` also clears once a removal works.
- **IDN Voice: a recording sent to the bucket at the moment it is played or replayed** is
  found there; it could answer "no such recording".
- **IDN Voice: an export whose client is gone stops**, and the next one can start; it was
  made to its end first. `idn_voice::export::write` takes a stop flag for it.
- **IDN Voice: transcripts asked for a range say `more`** at a `transcript_bulk_max` of 1000
  too.
- **Browser Voice library: a followed timeline shows a long talk that ends after shorter,
  later ones.** It came only at the next `load`. New options `followLookBackMs` (660000, as
  long as a talk may be) and `followLookBackEveryMs` (10000). A clip whose sound moves to the
  bucket is no longer fetched again.
- **Data feeds: a `>` inside a quoted XML attribute** no longer ends its tag (`title="a > b"`
  gave wrong rows).
- **MQTT: a subscription of a persistent session that can't be saved is refused** (reason
  0x80), and the log says once that sessions can't be saved. It was answered as done, and was
  gone after the broker's next start.
- **`join_own_site` no longer forgets the host's other services when their list can't be
  read**: it gives the error. Those counted as joined machines then, which stops a restore.
- **Virtual screens on Windows: the driver's settings are written whole or not at all**, and
  an error says when they couldn't be put back as they were. A file cut short by a crash or a
  full disk kept screens from being added or removed.
- **A yt-dlp update fails when IDN Data can't note that no older release is to be taken after
  it**; the program there stays in use. The note was missing without a word.
- **Site link: a source this machine can't decode says so**, on both sides: the log once, and
  the link's status (`LinkStatus::refused`, a new field; `refused: [{source, why}]` in its
  JSON), as a source the far side won't send does. The `refused` message says which of the
  two it is (`cant_decode`; `Control::Refused` has the field). The decoder is tried again
  every 30 s; it was opened, and its failure logged, for every picture and sound packet.
- **`media::convert` leaves the caller's thread at its priority.** The low-priority work has
  a thread of its own; `progress` is still called on the caller's. On Linux the caller's
  stayed at nice 10 for good.
- **`media::convert` removes `OUTPUT.part` when it can't be renamed** (on Windows, the output
  open in another program).
- **Display: a TV's power is asked 2 s after a `tv` command.** It was asked at once when the
  last time was longer ago, and the panel showed a TV just turned on as off for up to 10 s.
- **`idn-display --kms` goes on after a draw that failed**, and draws it again; it ends once no
  draw has worked for 10 s. One missed frame could end it.
- **Display: failed draws are logged once, then once a minute with their count**, not for every
  picture.
- **Display: `routed_to` is null once the connection is lost**; it went on naming the last
  source. When a routing source sends the screen to the same source again after that, there is a
  `routed` event again.
- **OBS plugin: an output that can't start says why**, in the panel's `error` and as OBS's last
  error of the output, not only "see OBS's log".
- **`Capture::ended()` says why at every call** once the capture is over, not only at the first.
- **A Site Manager on Postgres that stops has its state folder's files in the store as they are
  then.** An embedded one (the Node.js binding, a sidecar, a tenant) sent nothing at its stop:
  what was written since the last sync, up to 30 s before, was missing for a start on an empty
  folder, or there as it was half written, as a Voice recording made just before was. Its stop
  now ends the talks going on, finishes Voice's recordings, and then sends what changed, by 3.5 s
  from its beginning. When that fails or takes too long, the log says so,
  `SiteManager::shutdown()` answers `false` (it had no answer) and `close()` of the binding has
  `files` in `late`. A `Handle`'s stop does the same with its own limit. New:
  `idn_store::Store::files_sync_last`, `idn_voice::hub::Hub::finish_recordings`.
- **A state file written again in the moment it was sent to Postgres is sent again**, also when
  sending it took over 2 s: the second write could be taken for no change, for good.

## [v0.4.50-Beta85] — 2026-12-23 (pre-release)

### Added

- **The longest gap a desk's recording fills with silence** is the desk setting
  `record_gap_max_s` (1 to 3600 s, 60 by default; `Settings`, `Command::Desk`,
  `record::Setup::gap_max_s`). A longer one, as after the machine slept, ends the recording
  with its files finished; `record.error` and `recorder_failed` say why. It could have
  filled the disk with hours of silence.
- **`PlayerConfig::read_ahead_mb`** (256 MB by default): the most memory a file player's
  pictures waiting for their time take, two pictures at least. A 2160p60 file of 10 bits
  held three times what one of 8 bits does.
- **File player: files with 10-bit pictures are played out as 10-bit (12-bit as 10-bit); a
  setting keeps 8-bit.** The setting is `ten_bit` of `PlayerConfig` and `ListConfig` (on by
  default), `idn-codec play --8-bit`, or `IDN_PLAYER_10BIT=0` for a whole program. Pictures
  with alpha and RGB ones still go out as 8-bit. The switcher's own files are played in
  10-bit into an HDR program only: an SDR program's inputs take 8 bits.
- **`Output::send_planes_precise`**: ready planes above 8 bits (4:2:2 or 4:2:0), with their
  8-bit rounding beside them.
- **The cloud backup clears what runs cut short left behind.** At the start of a round,
  half-sent files in a destination folder and unfinished uploads in an S3 store that nothing
  came to for 24 hours are removed, only in the backup's own folders. The hours are the new
  setting `leftover_hours` (1 to 8760; `Rules`, `Plan`, `SiteCommand::CloudBackup`).
- **The switcher's recordings folder can be set**: `--recordings DIR`, or
  `ServiceConfig::recordings` (a new field: add `recordings: None` where you build one). The
  default is still `Videos/IDN Recordings` in the user's home. The cloud backup is told the
  folder in use. Refused at start: a folder on another computer, and the switcher's own
  folder or one around it.
- **Storage locations**: the places files are kept in (a folder, an S3 store, an SMB share, a
  Google Drive, any rclone remote), each set up once under a name. The site has one list,
  each sign-in sealed and never shown; a machine is sent only the ones it uses (its own, the
  cloud backup's where there is something to copy, and those its features name, within about
  40 seconds), and loses one it no longer uses. New commands
  `storage.locations`, `storage.location_add`, `_change`, `_remove` and `_test`,
  `storage.recovery_export` (every sign-in in one file, encrypted with a passphrase) and
  `storage.live` (transfers paused or slowed while the site is live, lifting by itself after
  6 hours unless set otherwise); the status's `storage`; the events
  `storage_location_failed` and `storage_location_working`; `/storage/…` on the Node's local
  API for a machine in no site; `/api/storage` on the link server of an embedded Site Manager
  and `storageLocations`, `addStorageLocation`, `changeStorageLocation`,
  `removeStorageLocation`, `testStorageLocation` in the Node.js binding. docs/MEDIA-API.md,
  "Storage locations".
- **A restore from the recovery file alone**: the `restore/…` calls take `{recovery,
  passphrase, name | id}` or `{location}` beside `{remote}`. `restore/take_place` with one
  leaves nothing to type in again.
- **`idn-storage`**, the crate under it: `Storage`, `Locations`, `Opened` (one kind of place to
  use whatever the location is), `Health`, the recovery file. `Sealed`, `Speed` and `machine`
  moved there from `idn-cloud`, which still has `Sealed` under its old name. `Speed::new`,
  `on` and `with` and `Machine::count` take the location's id first: the programs of a machine
  count their transfers for each location by itself.
- `idn-rclone`: `Place::space` (the room used, free and in all, where the place can tell),
  `RclonePlace::shared`, `FolderPlace::under`, `Remote::under`, and `path_style` and `ca` in
  `Remote::S3` (new fields: add `path_style: None, ca: None` where you build one).
  `place::Calls` now asks for `Send` too.
- `idn-s3`: `put_file_with_sum` and `Head::sha256`, `list_uploads`, `last_part` and
  `abort_upload`. `idn-rclone`: `PutAs::sum`, `Place::kept_sha256` and
  `Place::clear_unfinished`.

- **Restore onto a new machine.** From a backup's destination and its sign-in alone, given
  with the call and not kept (docs/MEDIA-API.md, "Restore onto a new machine"):
  - `restore/sources` lists the copies a destination holds, before any site is set up;
    `restore/preview` says what one would bring and whether it fits;
  - `restore/take_place` fetches a lost Site Manager's newest backup and stages it on a new one: a job,
    answered within 2 seconds and then asked with `GET /api/v1/restore/sources` (`take_place:
    {running, last}`; `last.restart` once it is staged, `last.error` why not);
  - `restore/adopt_machine` gives a new machine the lost one's folder in the destination;
  - a restore takes another machine's copy (`from`), and on the machine itself (the Node's new
    `restore` request, `Node::restore`) a folder for a program that has not run there yet (`to`).
- **A library being restored lists every item at once**, with what is still owed of it
  (`Item::coming`), and `restore/first` says which come next while it runs. The restore's
  status counts the items.
- **A restore counts the items it can't bring back**: `archived`, in a look's preview and in
  `done`, is how many of a library's items have their files in the archive. They are not in
  the copy, so they don't come onto a new machine, and nothing said so. Show it before
  `restore/adopt_machine`: from then on the old index is kept for `keep_days` days only.
  (`idn_cloud::restore::Preview::archived`.)
- **IDN Data's library list says what a restore still brings**: `coming` (`{of, here, coming,
  owed_bytes}`) in `GET /api/v1/library`, while there is any. The list itself holds the items
  whose files are here.
- **A restore that can't fit is refused before it changes anything**; 2 GiB stay free unless
  `keep_free` says otherwise. A look answers the room there is.
- **Voice: the most channels of a site is a setting**, `max_channels` (100 as before, 1 to
  2000). An assignment (a driver's, a person's) may name as many. `Driver::check` and
  `check_as` take it, and `model::MAX_CHANNELS` is gone.
- **Voice: a dispatcher need not cut another dispatcher off.** With the new setting
  `dispatch_waits_for_dispatch` (off by default), a half-duplex channel where a dispatcher
  talks is `busy` for the others, and an all-call goes on without it: its `talking` lists
  the channel in `left_out`.
- **Voice: who has the dispatch permission is told.** Each of `presence`'s `people` and
  `handsets` has `dispatch`, and `members` has `who`, `{name, key, dispatch}` for each of its
  names. Both are sent again when the permission changes.
- **Voice: a person the site's program signed in can raise an SOS**, and clear their own
  with `sos_ack`. In the browser library: `sos()` and `ackSos()`.
- `idn_open_protocol::state_table`: one list of what lies in a state folder and in a library's,
  and what of it is backed up, sent on, or stays on its machine.
- **Voice: recordings named by their ids exported as one file.** `POST
  /api/recordings/export` takes `ids` (1 to 1000: the new `VoiceConfig::export_max_ids`,
  `EXPORT_MAX_IDS`) in place of `since_ms` and `until_ms`. The range's 4 hours don't apply,
  the 2 hours of sound do; an unknown id is a 404 that names it. A body with neither ids nor
  a whole range is now a 400 (was 422).
- **Browser Voice library: each worklet as one file.** `dist/worklet.bundle.js` and
  `dist/timeline-worklet.bundle.js` in the package (`…/worklet.bundle.js`,
  `…/timeline-worklet.bundle.js`), for `audioOptions.workletUrl` and `workletUrl`. The
  defaults are as before.
- **Browser Voice library: `recordingsQuery(q)` and `markersQuery(q)`** write what `list` and
  `markers` were asked as the recordings API's query (`since_ms`, `until_ms`, `limit`,
  `before_id`).

### Changed

- **Breaking: `/api/storage` of an endpoint takes no folder and no raw rclone remote by itself**
  (403), whoever calls: its admins may be a tenant's. **What a host must change:** name the
  folders locations may lie in (`storage_folders` in the link server's `Config`, `storageFolders`
  in the Node.js binding, `IDN_STORAGE_FOLDERS`, `storage_folders` of a tenant), and turn
  `storage_raw_rclone` (`storageRawRclone`, `IDN_STORAGE_RAW_RCLONE`) on if rclone remotes are to be
  taken. The binding's `addStorageLocation` and `changeStorageLocation` go on taking any.
- **Breaking: `SiteCommand`'s secrets have types of their own**: `Passphrase` (`BackupSchedule`,
  `StorageRecoveryExport`), `Secret` (passwords, `CopySettings::pin`, a Drive's `client_secret` and
  `url`, `CopiesAt::recovery`), `SignIn` (a location's `remote`) and `Settings` (`Node`, `Apply`,
  `Template`). Wrap the values; the JSON is as before. `StorageLocationChange`,
  `StorageLocationRemove` and `StorageDriveFinish` have new fields (`force`, `moved`).
- **Breaking: a Voice SOS names a handset or a person.** An alert (the `sos` message, `GET
  /api/sos`, the `sos`, `sos_realert` and `sos_ack` events) has `person` `{id, name, key}`
  beside `handset`, and the one it isn't is null: read `handset` only where it is there, or
  show `from`. A marker of kind `sos` has `person` and `person_id` in the same way. In Rust,
  `SosRecord` has `raised` (`SosFrom`) in place of `handset_id`, `handset` and `driver`;
  alerts kept before are read as they are.
- **Voice: a person whose assignment changes is told `access changed`** (in `left`, a talk's
  end and a call's end), no longer a handset's `driver changed`.
- **A receiver on the same machine that does not ask for more than 8 bits gets a
  high-precision source's pictures through shared memory, as it gets 8-bit ones.** One that
  asks (`InputConfig::precise`) gets the 16-bit planes through shared memory too. Both were
  encoded and sent over the connection. In `machine`, `Parts` and `Shared` have `precise` and
  `high_precision`, and `get_picture` takes whether the 16-bit planes are wanted.
- **Breaking: everything that keeps files names a storage location** (its id, and a folder in
  it) in place of a destination, sign-in and speed limit of its own: the cloud backup, the
  scheduled site backups, the media library's archive tier and Voice's recordings. One location
  used by several has one limit on each machine, of which transfers to other locations take
  nothing, and one event for an outage; one changed is
  followed with no restart; one in use is not removed unless forced. Settings of before are not taken
  over; the default folders are as before, so copies made before go on being used. **What a
  host must change:** add each place once (`storage.location_add`, or for a Drive
  `storage.drive_start` and `storage.drive_finish`), then set `cloud_backup {location}` and,
  again, `backup_schedule {passphrase}`: until then, though both stay on, nothing is copied to
  the cloud and no site backup is made. `cloud_backup_failed` (with an empty `job`: the whole
  backup) and `site_backup_failed` say so at the first start. If the schedule had a `folder` of its
  own, first move its `site-backup-*.idnsite` files into `backups` in the Site Manager's state
  folder: else the first run of the cloud copy moves the old backups at the destination aside,
  or is held back when ten or more are gone at once. What else changes:

  | Before | Now |
  |---|---|
  | `cloud_backup {remote, limit}` | `cloud_backup {location}`; the limit is the location's. `SiteCommand::CloudBackup` alike |
  | `cloud_drive_start`, `cloud_drive_finish` | `storage.drive_start`, `storage.drive_finish` (they make or change a location) |
  | the status's `cloud.remote`, `cloud.limit`, `cloud.sign_in_error` | `cloud.location`, `cloud.location_error`; the rest in `storage` |
  | the event `cloud_backup_sign_in_failed` | gone: `storage_location_failed` |
  | `cloud_backup_failed` for a destination that can't be reached | `storage_location_failed`, once (`location_failed` in the job) |
  | `backup_schedule {folder}`, a folder on the machine | made in the state folder's `backups`; `{location, folder}` sends them on (a folder of your own: a location of kind `folder`). Status: `location`, `folder`, `sent_at`, `unsent`, `made_in` |
  | `RecordingsStore::Folder`, `S3(S3Settings)`, `Remote(RemoteSettings)` | `RecordingsStore::Location(RecordingsLocation { location, folder, .. })` |
  | `voiceRecordings: { store: 'folder' \| 's3' \| 'remote', s3, remote }` | `{ store: 'location', location, folder, … }`, the location added with `addStorageLocation` |
  | the health's `voice_recordings.store` `folder`, `s3`, `remote` | `location`, with `location` and `state` |
  | `IDN_VOICE_REC_S3_*`, `IDN_VOICE_REC_REMOTE*` | `IDN_VOICE_REC_STORE=location`, `IDN_VOICE_REC_LOCATION`, `_FOLDER`, `_SITE`, `_UPLOADS`, `_RETRY_MIN_S`, `_RETRY_MAX_S`, `_TIMEOUT_S`, `_DELETE_TRIES` |
  | `set_archive(Some(ArchiveSettings { store, prefix, timeout, rate, .. }))` | `set_archive(ArchiveSettings { location, folder, .. }, &storage)` |
  | `set_archive(None)` | `clear_archive()` |
  | `archive_status()`'s `bucket`, `store`, `store_state` | `location`, `folder`, `location_state` |
  | `IDN_LIBRARY_ARCHIVE_STORE`, `_REMOTE`, `_BUCKET`, `_RATE`, `IDN_LIBRARY_S3_*` | `IDN_LIBRARY_ARCHIVE_LOCATION`, `_FOLDER`, `_NAME` |

  To go on reading files kept before, `folder` is where their names began: `""` (in the
  environment `/`) for an archive or recordings in an S3 bucket, the old `bucket` for those in a
  remote. An old `prefix` is part of the names kept with them and goes on working; new files go
  without it.
- **Breaking:** `idn_cloud::Plan` has a `Location` in place of a `Remote`, `Rules` has no
  `limit`, and `Where::parse` takes the machine's `Storage`. `idn_library::Bucket` has `owe` and
  `busy`; `ArchiveStore` and `idn_rclone::ServeS3` are gone, and `FolderPlace::bucket` is
  `FolderPlace::under`.
- **A raw rclone remote (`{"kind": "rclone", "fs"}`) is checked.** One that names a folder of
  the machine, starts a program (`ssh`, an option that ends in `command`) or sets rclone's own
  options is refused, and the Node's `restore` request takes none at all. An S3 `region` has
  letters, digits, `-`, `_` and `.` only. `idn_rclone::Allowed` with `Remote::allowed`,
  `Remote::from_json_allowed`, `Locations::change_allowed` and `Where::parse_allowed`: which
  places a caller may name.
- **A storage location moved to another server needs its sign-in given again**: a new SMB `host`
  or `port`, or S3 `endpoint`, in the same change as the password or the keys.
- **A machine's own storage location is never replaced by a site's with the same id**: the
  machine's answer names it in `clashes`. A recovery file's `keep` is refused by a Node in a
  site. `Locations::take_site` returns `Taken`.
- **Breaking:** `idn_site_manager::BACKUP_SKIP` and `idn_cloud::LIBRARY_EXCLUDE` are functions
  now (`backup_skip()`, `library_exclude()`); `idn_cloud::restore::LIBRARY_SKIP` is gone.
  `SiteCommand::CloudBackupRestore` has more fields, `idn_cloud::Timing` has `keep_free`, and
  `idn_library::Item` has `coming`.
- **The scheduled backups' passphrase is kept sealed with a key of the machine** and is in no
  backup any more; it was in the schedule's file as text. Give it again
  (`backup_schedule {passphrase}`) after this update, and after a restore onto another machine
  without a recovery file.
- **Work files of one machine stay on it**: the cloud copy's work folders and this machine's
  own certificates are no longer in snapshots nor in the copy of the state folder kept in
  Postgres. The key the sign-ins are sealed with (`cloud.key`) and the sealed backup
  passphrase stay in both, as before, so a container made again from its database has its
  storage locations' sign-ins; they are in no site backup.
- **A backup job held back by a restore says so.** Its status has `"held": true` and
  `"running": false`; it said `running` though nothing was being copied.
- **A program's folder that is gone leaves the backup's list** once the folder isn't there
  and no program has named it for 14 days. Its copy in the destination stays, and the folder
  is back in the list as soon as it is there or named again.
- **IDN Data's `problems` names each FFmpeg program that is missing**, one
  `ffmpeg_not_found` for `ffmpeg` and one for `ffprobe`; with both missing it named only
  `ffprobe`.
- **Builds name their sources `/idn`, `/cargo` and `/rustup`** instead of the build
  machine's folders, in panic messages and debug lines. The Android build fails when a
  library still carries the home folder's path.
- `idn_rclone::Place` has `replace`, `tidy`, `at_once` and `ignores_case`, each with a default;
  `RclonePlace` now puts, moves and removes files.
- **Voice: a transcript asked for one recording goes before those of a call for many**, and
  moves that recording's job up when such a call has it waiting. A call for many leaves a
  tenth of `transcript_queue` free for them. The jobs are listed in the order they run.
  `Transcripts::enqueue` takes one more argument, `single`.

### Fixed

- **A storage location whose sign-in or address was corrected is no longer shown as `refused`**
  (or failing in another way) until something uses it: the change drops the old failure, in
  the site's list and on every machine that takes it, and the state is `never_used` until the
  next use or test. `storage_location_working` still comes when it works, not at the change.
- **The check of the cloud copies no longer calls archived items missing.** Their files are in
  the archive, not in the copy; a library with one was reported as not whole.
- **A restore asked for just after a machine joined** waits up to 5 s for its link, instead of
  being refused with "isn't connected" while the status said it is online.
- **An item of the Site Manager's under way as a machine leaves its site** no longer puts the
  site's storage locations, or its pause of transfers, back on the machine.
- **Two libraries of the same name on one storage location**: closing one no longer lets the
  location be removed while the other uses it; nor does setting an archive anew, for a moment.
- A location's speed shared between programs could hang the thread that counts transfers when
  its last use ended at that moment.
- **A desk no longer records and exports at once**: `render` is refused while the desk
  records, `record_start` while an export runs or waits. The recording missed the time the
  export took, unmarked.
- **Sound lost just before a recording's stop is written as silence** and counted in
  `record.silence_s`; the files ended short by it.
- **A plugin host that stops with no plugin in use is let go of**; the log said again and
  again that it was being started.
- **Voice: a guest is told a channel's members and talkers by name alone.** For a guest,
  each `who` in `members` has `key: null` and no `dispatch` (`Member.dispatch` is optional
  in the web library's types), and each talker in `talkers` has `key: null`; the
  site's own programs get both as before. They gave the accounts' keys, which the presence
  list keeps from guests.
- **A send that is slow, paused or hung no longer holds up scheduled site backups.** Making
  and sending have a thread each. While transfers are paused no backup is begun to be sent; one
  sent to a location or folder that is no longer the schedule's is ended.
- **The site's old backups are pruned after its host name changed.** The newest `keep` are
  counted by the site's id in the names, not by the host's, here and in the storage location.
  Another site's in the same folder are never touched.
- **A restore of a site keeps the storage locations entered on the new machine**, before or
  after it was staged, with `POST /api/v1/restore`, `Handle::stage_restore` and
  `restore/take_place` alike. A `take_place` that fails leaves none of the recovery file's
  behind.
- **A folder location without a `mount` is told from the empty mount point its share leaves
  behind**, by a file `.idn-place` the first write leaves at its top: `not_mounted`, instead of
  filling the machine's own disk.
- **A storage location in use isn't removed while the machine that uses it is away**, nor after a
  restart of the Site Manager: what each machine last said it uses is kept. A machine of the site
  that never said is named too; `storage.location_remove {force: true}` removes it all the same.
- **A storage location isn't taken from who uses it by a change**: another `scope` or `machine`
  is refused when a machine using it would lose it (`force`), and another place in `remote` while
  anything uses it (`moved`: the files are there, or may be left behind). A new sign-in is taken
  as before.
- **A pause of transfers holds when a container is made again**: `storage.live`'s orders are kept
  in the state folder, no longer among its work files. They lift at the same time as before.
- **A Site Manager just started names no location to a machine that never said it uses any.**
- **No command's `Debug` form shows a secret**: the recovery file's and the backups' passphrase,
  passwords, PINs, a location's sign-in, and a Drive's client secret and pasted address.
- **A desk's recording stays in time after a hiccup.** Blocks the desk's clock skipped after
  a stall, and blocks the recorder had to drop, are written as silence where they were lost
  (`record.silence_s` in the state says how much); they were left out, and everything after
  sat too early against pictures and other recordings. A recording's `start_site_ns` is the
  moment its first block was due, no longer later by the clock's lateness.
- **The desk's state no longer holds up its clock.** The state was made with the recorder
  held (every marker copied and turned into JSON meanwhile), which the clock takes every
  block; the moves' playback read its place by building the soundcheck's whole status; and
  the channel count for the next start was read from disk each time. A fader's step no longer
  turns the whole desk into JSON to write or play its move, and a change that touches no
  plugin no longer hashes every plugin's saved state.
- **The Site Manager's audit hides a password given as `pass`** (an SMB share's), as it does
  other secrets.
- **A restore from an S3 store sees files of the same size with other content.** Uploads
  now note the file's SHA-256 with the object, and a restore without a date compares it
  with the file here (which it reads for that). Objects uploaded before have none and are
  compared as before, until they are sent again.
- **The cloud backup's clearing leaves a file another machine is just finishing alone.** A
  file written whole was given its source's old time before it was flushed to the disk, and
  looked left behind meanwhile. It gets that time last now, and how old a half-sent file is
  goes by when anything of it last changed.
- **The cloud backup keeps your own files named `….partial`**: they were deleted from the copy
  and sent again at every run, and a restore and a check passed them over. Only names a copy
  gives its half-sent files (`NAME.XXXXXXXX.partial`) are those now
  (`idn_rclone::place::on_its_way`).
- **An S3 store: a replaced file's old version stays in `removed` when the answer to the
  upload was lost.** It was deleted at any error, also when the new file had taken its place.
- **An S3 store: a large file changed while it is sent fails the upload** (nothing is left of
  it), instead of being kept with the SHA-256 of other content.
- **rclone remotes that can neither move nor copy a file**: a new file cut short by an error or
  a stop is removed again, not left under its real name.
- **A thumbnail missing for want of FFmpeg says so**: IDN Data's `thumb` answers its `404`
  with `"code": "ffmpeg_not_found"`, and `idn.library.thumb` names the missing program.
- Cloud backup to SMB, Google Drive and other services reached through rclone: a stopped run
  no longer leaves the newest copy without files the run before had; the same copy order as
  for folders and S3 stores. For those too, a changed file's old version now stays in
  `current` until the new one is whole there; it was moved to `removed` first.
- **Browser Voice library: the timeline's example asked the API with names it doesn't
  know**, so the list gave the newest recordings whatever the range, and the API's markers
  never showed. The example is right now, markers are taken as the API writes them (`at_ms`, `end_ms`) as well as with
  `atMs`, `endMs`, and one without a time is told (`error` `marker-ignored`, once a load)
  instead of dropped silently.

## [v0.4.49-Beta84] — 2026-12-23 (pre-release)

### Added

- **`ffmpeg_not_found`: a clear answer when the FFmpeg programs are missing.** What runs
  `ffmpeg` or `ffprobe` (the library's previews and thumbnails, the mixer's mix-downs, IDN
  Data's downloads) says which program is missing and that it was looked for in IDN's
  programs folder and on the PATH, with `"code": "ffmpeg_not_found"` beside the `error`.
  IDN Data's state lists it under `problems`. The programs are found in one place now
  (`idn_common::ffmpeg`); `have_ffmpeg` and `NO_FFMPEG` of the library's previews (now
  `ffmpeg_here`) and `idn_data::ytdlp::ffmpeg_program` are gone.
- **`Output::set_bits`**: changes the bits a sample an output's pictures are described with;
  connected receivers are told.

### Changed

- **Tests say when they skip themselves.** A test that can't run on this machine (no GPU, no
  ffmpeg, no database to test in) prints `SKIPPED(need): its name`, and
  `IDN_TEST_REQUIRE=postgres,gpu` (or `all`) makes that a failure. It takes the place of
  `IDN_REQUIRE_FFMPEG`, which is gone (`IDN_TEST_REQUIRE=ffmpeg`).
- **One set of rules for media over plain QUIC, secure QUIC and the IDN link.** The three
  share their connection limits, the rule for skipping, the stream writer and the message
  reader. What is on the wire is unchanged. What differs from before:
  - Pictures waiting on a slow path leave the room to the sound on all three, not only over
    secure QUIC: the sound no longer waits behind them.
  - Over plain QUIC the sound's stream is sent ahead of the pictures' too.
  - Over plain QUIC, waiting sound no longer makes the sender skip pictures.
  - Over secure QUIC and the link, waiting sound is limited by its size (2 MB), no longer
    also to 8 messages: small sound packets were dropped after some tens of milliseconds.
  - A message with a wrong length is reported as an input error with its own text
    (`FrameError::BadLength`) on all three. Secure QUIC only logged it.
  - A sender whose media path took over 100 ms to open goes on from the newest picture
    whatever the path, instead of sending the sound queued meanwhile as a burst.
- **One way to every place files go (`idn_rclone::Place`).** The cloud backup, its restore, its
  check and the media library's archive now reach a folder, an S3 store and a remote behind
  rclone through one interface (`FolderPlace`, `S3Place`, `RclonePlace`), with one writer of
  a folder, one walk of one and one set of rules for paths (`idn_rclone::path`). It takes the
  place of `idn_rclone::FolderStore` (`FolderPlace::bucket`), of `idn_library::Bucket`'s own
  calls (`Bucket` is now a `Place` with `start`, `halt` and `state`) and of
  `idn_cloud::verify::{Calls, verify_with}`. An error says what kind of trouble it is
  (`idn_rclone::place::trouble`: not mounted, not reached, refused, not there, not a path).
  What copies look like at a destination is unchanged. What is different:
  - A file brought back through rclone is written once, beside its place, with its progress
    told as it comes, not first whole into a temporary folder.
  - Every restore path is checked before it is joined to a folder here; a file of the copy
    whose name this system can't hold (`C:`, `CON` or `a?b` on Windows) is named in the
    restore's `failed` and stays owed, the others come back. The library refuses a part that
    begins as a drive anywhere in a path on Windows, not only at its start.
  - A file whose name no copy can hold (not UTF-8, a `\` in it) is passed over by every
    listing and said in the log, and is no longer put aside by a restore that replaces.
  - What is on its way into a folder is named `NAME.RANDOM.partial`, for Voice's recordings
    and the archive too.
  - `ArchiveSettings::prefix` is refused when it isn't a path (`a//b`, `..`).
- **One runner of the cloud backup, in the Node and the Site Manager alike
  (`idn_cloud::Runner`).** The copy, its restores and its checks are run by one object that a
  program makes for itself, with one thread that looks at what is wanted and nothing shared
  between two in one process. A program says what it wants copied and which folders it has
  (`idn_cloud::Program`); the settings' defaults and ranges are in one place
  (`idn_cloud::Rules`, `Parts`). It takes the place of `Backup::start_with` and
  `Backup::start_sharing`, and of the Node's and the Site Manager's own threads and checks.
  What a copy looks like at a destination is unchanged. What is different:
  - **Fixed: recordings ticked in the cloud backup's settings were not copied** when the desk
    or the switcher kept them anywhere but where the Node looked for them. The programs now
    say where their folders are themselves (`idn_open_protocol::node::folders`: `<folders>`
    on the Node's IPC, from an approved program), and the Node keeps that and copies them
    also while the program doesn't run. A machine none has told says so in its status (a job
    with a `note`), and restoring a program's folder needs the program run there once.
  - New setting `settings` (off by default) for the daily copies the desk, the switcher and
    the display service keep of their settings: jobs `settings-desk`, `settings-switcher`,
    `settings-display`; a machine's `has.settings` says it holds some.
  - A setting given wrong (a number out of its range or not a number, a tick that isn't true
    or false, a `limit` rclone wouldn't read) is refused, also while the backup is off, and
    nothing of that change is taken.
  - One look, restore or check at a time in each program. While a restore runs its copies
    are held, one under way ending first: a restore is no longer refused because its folder
    is being copied.
  - A program started again within the backup's hours doesn't copy again what the night
    already has, and a job's `last_ok` outlives a restart. A copy asked for now after the
    night's no longer has the night run again.
  - A plan the Node keeps but can't read is said (`plan_error` in its answer) and doesn't stop
    the copy running. A folder that can't be read fails its copy with the reason.
  - A restore's `days` is an empty list when there are none, not `null`.
  - The Site Manager asks several machines at once how their copies do
    (`IDN_UPDATE_SENDS`, 16 by default), so a slow one no longer delays the others.
- **Scheduled site backups are made on a thread of their own, and tried again when they
  fail.** A slow folder no longer stops the Site Manager's monitoring. After a failure the
  next try comes after a minute, then after a wait doubled each time (at most 15 minutes),
  not a whole period later, and the event `site_backup_failed` is emitted once until a backup
  is made again. A change of the schedule and the end of a backup no longer overwrite each
  other in `backup-schedule.json`.

### Fixed

- **A check of the cloud backup no longer calls a recording kept in a library missing.**
  Such an item is a folder; the check looked for it as one file, failed, and sent
  `cloud_backup_verify_failed` with every file in the copy. Each of its files is looked
  for now.
- **A cloud backup turned off or stopped also ends a large file's move inside an S3
  store.** A file over 5 GiB changed or deleted is moved to `removed` by the store part
  by part, for minutes; that went on after the stop. It ends between two parts now, and
  the parts copied are withdrawn.
- **Sound in time over plain QUIC and the IDN link on a path too slow for the pictures.**
  Both senders asked the system for a send buffer of 8 MB. Behind a slow hop near the
  sending machine, seconds of media waited in it, where the sender's own limits no longer
  saw them: the sound, whole, came seconds late and in bursts. They keep the system's own
  buffer now, as secure QUIC does.
- **Sound stays whole over the IDN link on a path too slow for the pictures.** Pictures
  on per-frame streams went ahead of waiting sound, and sound was left out once the path's
  delay passed half a second: on a narrow path the sound had gaps of seconds. Sound now
  goes ahead of every picture and is left out only at its own backlog's limit, as over
  secure QUIC.
- **A program's first settings are in its daily copy within a minute.** A program started
  with nothing set looked again only an hour later, so its settings copy (and the cloud
  backup's `settings` jobs) had nothing until then.
- **A cloud backup speed limit that is no speed is refused.** A word (`fast`, `1G:fast`)
  was kept as the limit, and the copy then ran with no limit and no error. A limit is a
  number with a unit (`5M`, `500k`, `5Mi`), `off`, or two of them as `UP:DOWN`.
- **A restore as of a past day from an S3 store has the whole copy of that day.** When the
  copy was made and then changed within one day, a restore as of the day before saw only
  the files the later run had moved to `removed`; the files sent before that run, and
  still in the copy, were left out (a replace then put the rest of the library aside).
  They now belong to the day. And a file changed since that day without a change of size
  was taken for the same as its version of the day and left at its newer content: it is
  now fetched. Folders and SMB shares were not affected. (A limit stays: a file made and
  deleted after the day comes back from a store, which keeps no file times.)
- **A restore outlives a short outage of the destination.** A fetch that is cut is tried
  again, and a destination that goes away is waited for (up to 5 minutes). One that stays
  away ends the restore with one line in `failed`, the rest kept as owed, instead of a
  failure for each file left.
- **A replace brings back files that went with an item put aside.** A subtitle or side file
  that was the same as the copy's went to the trash with the item it was attached to and
  was not fetched again.
- **A restore and a check go by the download's side of an `up:down` speed limit** when the
  copies are in a folder or an S3 store. They were held to the upload's.
- **Files over 78 GiB go to an S3 store.** The parts of a large upload grow with the file, up
  to the 5 TiB a store takes, instead of the file being refused for needing too many.
- **A set changed during a restore keeps the items still on their way.** Any change to the
  set dropped the ids of items whose files weren't back yet.
- **An archived item opened twice at once is fetched once**, not twice into the same file;
  the second open waits for the first.
- **A free name for a file such as `.notes` is `.notes (2)`** everywhere in the library, not
  ` (2).notes`.
- **A Site Manager stops in time when something it uses doesn't answer.** A database, a
  store held by a backup, or Voice's store could hold the stop for over a minute. The parts
  stop together, within 10 s (`host::PARTS_MOST`) before they are left behind and named in
  the log; the cloud copies' and the links' stops share one limit too. A stop signal that
  comes while it is still starting is acted on once it has started: it was lost (and, as a
  container's first process, ignored).
- **A recording's sound starts with its pictures.** Sound that began up to a second after
  the first picture (an input recorded on its own) left a hole of that length at the start
  of the sound track, and a source without sound a hole of a second: silence fills it now.
  Sound from before an input's first picture no longer goes with that picture.
- **Files and playlist items are described in their pictures' colours.** They come from the
  file's pixel format and, where the container leaves something out, from its first decoded
  picture, for every item: a BT.601 item could be described as `bt_709`. `bits` stays 8, of
  a 10-bit file too: the player sends 8-bit pictures. Inputs of the same process are told
  an output's bits.

## [v0.4.48-Beta83] — 2026-12-22 (pre-release)

### Added

- **Site Manager: how much of a cloud copy a run may move away.** `cloud_backup` takes
  `hold_back_percent` (0–100, default 50). It is sent to every machine, and the status
  shows it (`cloud.hold_back_percent`). The rule is under "Fixed".
- **`Store::set_files_hold_back`.** The share of the state files that may be missing before
  a Postgres store refuses to sync them (default 50; it counts from 10 files kept).
- **Site Manager: Voice's own state in the health.** `GET /api/health` and the Node.js
  binding's `health()` have `voice` (null while Voice isn't running): `store` (`waiting`,
  `failing_since_ms`, `lost`), `settings_unread`, `set_aside` (`files`, `bytes`, `moved`),
  `recordings_cut_short` and `problems` (`[{problem, level, text}]`: `voice_store_failing`,
  `voice_entries_lost`, `voice_settings_unread`, `voice_files_set_aside`). It holds no
  error's text; Voice's `GET /api/status` has it. The voice client's types have
  `cut_short` on a recording.
- **Offline desk: unsent work is told.** Every answer may carry `"unsent": [{"recording",
  "folder", "files"}]`, and the Node emits the event `offline_desk_unsent`.
- **Offline desk: unsent work can be discarded.** `{"discard": FOLDER}` (a `folder` from
  `unsent`) or `{"discard": "all"}`, asked as a start or stop is, removes it for good. The
  answer adds `"discarded"`, and the Node emits the event `offline_desk_discarded`.
- **Gateway: settings for a slow disk.** `StreamSettings::file_buffer_mb`
  (`gateway.file_buffer_mb`, default 256) and `StreamSettings::file_finish`
  (`gateway.file_finish_s`, default 60 s); the site's options are checked as numbers.
  `DestinationStatus::disk_cuts` and `Gateway::finishing()` are new.
- **`shutdown::allow(time)`.** A program that finishes files in its stop hooks can ask for
  more than the 2 s every program has after Ctrl+C or a service stop. The switcher asks
  for 6 s. A second signal still ends the process at once.
- **Display: sound card and background states.** `stats.sound_card` (`open`, `lost`,
  `missing`), the problem `card_lost`, the state `hidden` and the events `hidden` and
  `shown`.
- **`Output::set_color` and `Output::set_interlaced`.** `set_color` changes the colours the
  next pictures are described with. `set_interlaced` says that the pictures of
  `send_planes` are whole frames of two woven fields; receivers on the network get them
  field by field.
- **`InputConfig::raw_fields`, `VideoHeader::interlaced()`, `InputStats::fields_unpaired`.**
  See "Changed".
- **Switcher: `address_whole` answers a masked address whole**, for example the stream key
  of the switcher's own RTMP listener. Give `input`, `destination`, `stream`, `cue` or
  `template`, and `at` where that has several addresses; the answer is `address`. Only this
  machine, the hosting program and a login with the switcher's password may ask. A site
  token is refused (403) and a cue can't run it. The audit says who asked, not the address.

### Changed

- **Errors name a web address by its scheme and host only** (`403 from https://host/…`),
  so a failed download or update no longer says which file.
- **Switcher: addresses are shown without their secrets.** The state, errors and logs show
  `user:***@`, `token=***` and, for RTMP and RTMPS, `***` as the last part of the path.
  This includes the switcher's own `rtmp://0.0.0.0/…` listener, so a panel can't show that
  key from the state (`address_whole`, under "Added", answers it). An address sent back as
  shown through `title`, `filters`, `list_items`, `title_template`, `show_set` or a cue
  command is made whole again. Sent to `add_input` it stays masked, so send that the whole
  address.
- **`idn ingest` and `idn-codec ingest` take the address from `IDN_CODEC_INGEST_URL`**, not
  the command line. Set the variable; an address given as an argument is refused.
- **Cloud backup: a job's `warning` can be set after a run that finished**, and a run can
  now fail because files are missing (see "Fixed"). Show both.
- **Archived objects have new names**: `PREFIX/LIBRARY/FOLDER/NAME (ID).EXT`, a
  recording's files `PREFIX/LIBRARY/PATH (ID)/FILE`. Items archived before keep their
  names. Read an item's key from the library; don't build it from its path.
- **Restore results have more in them.** `done` has `side_files`, and `owed` also counts
  those not fetched yet. A trashed item counts as expected, and its trash entry gets a new
  id when the copy's item takes its id back.
- **Voice: status and settings say when the store fails.** `GET /api/status` has `store`,
  `set_aside`, `recordings_cut_short` and `settings_error`. While the store fails a message
  can be refused, and removing or protecting a recording answers 500. `POST /api/settings`
  answers 409 over settings it can't read, unless `keep_days` and `listened_keep_days` are
  both given.
- **Voice: a talk source's talk can be ended with `no sound`**, as any other talk. Only an
  IEM channel's feed goes on through silence.
- **Node: a program can get an empty options document (version 0) and an empty directory**
  just after joining or switching site, until the site sends its own. Take them as "nothing
  yet".
- **Site Manager: calls that could not read the store say so** (`down_open`, `retry_dead`,
  `revoke_machine`, the update and rollback offers), where they said "no such machine".
- **New fields in structs a program builds**: `idn_cloud::backup::Plan::hold_back_percent`,
  and `VoiceConfig::writes` and `VoiceConfig::settings_retry`.
- **Switcher: inputs may share a label**, and what is saved for an input is kept by its own
  id, not its label. Saved layouts, filters, cameras, delays and setups from before this are
  not read by label: set them again and save setups again. A command by label takes the
  first match.
- **Switcher: program settings are kept between runs.** After the switcher restarts itself
  for a new `format`, program and preview come back. Any other start, also a restart your
  program makes after `restart_needed`, starts black.
- **Switcher: new `SwitcherConfig` fields** `data_timeout` (10 s) and `restart_within`
  (60 s), and `SiteCommand::CloudBackup` has `hold_back_percent`. Use
  `..Default::default()` or add the fields.
- **Switcher: `camera.preset` can become null by itself**, and a removed recording can come
  back in `streams` as `failed` until it is removed again.
- **Sound desk: changes are refused while an export runs** (HTTP 409): desk settings, and
  the edit lists of the recording being exported. Wait for `render_done`, or stop it with
  `render_cancel`.
- **Gateway: the text of `State::Retrying` for a lost encoder is `"no encoder"`**, no
  longer `"no encoder: …"`. A live destination can now go to it and back. `StreamSettings`
  and `DestinationStatus` have new fields.
- **Display: `status.state` has a new value, `hidden`.** Handle it.
- **An interlaced source is received as whole frames.** An input weaves the two fields and
  hands over one frame with the first field's times, colours and metadata,
  `header.interlaced()` true (`header.field_id` 3). Before, each field came as a picture of
  half the height. Code that matches `field_id` 1 and 2 needs `InputConfig { raw_fields:
  true, .. }`. A field whose other one was lost is left out.
- `InputStats::video` counts an interlaced frame once, and `max_picture` limits the whole
  frame. `idn recv` prints an interlaced source's frame size and `fields 1+2`.
- **`Output::color_info` returns a value, not a reference.** A playlist's colour
  description now changes from item to item: read it per picture.

### Fixed

- **A remote session still opening when remote support is turned off is refused** ("remote
  support is off on this machine"), with unattended support on too.
- **A withdrawal of the administrator's tokens that fails after a password reset is tried
  again** every few seconds while the panel runs, not only at the next start.
- **The HTTP client's errors name an address by its scheme and host only**
  (`403 from https://host/…`): a feed's error, sent to every receiver, held the whole
  address with any key in it. The same for a data feed's and a title source's errors.
- **Switcher: passwords and keys in addresses are no longer shown** in the state, the
  show's cues, errors, logs or labels made from an address, and a stream input's address is
  no longer on its program's command line. Files that hold such addresses can be read only by the user
  the switcher runs as.
- **`idn ingest`: the stream's address, with its login and key, could be read by every user
  of the machine**, was printed and was used in the source's name.
- **A restored site's options reach machines that hold newer ones.** A restore raises the
  options' version to at least the time in milliseconds (`options_version` jumps to a
  13-digit number). Before, machines passed over the restored site's options until its
  version caught up with the one they held, API keys and logins switched off among them.
- **After a site switch, programs get the new site's options and directory whatever their
  version**, an empty directory too, and an empty one when the site is left.
- **A backup to the cloud is held back when most of a folder's files are gone at once.**
  When the copy has 10 files or more and none of them is there, or more than
  `hold_back_percent` (default 50) are missing, the run fails, sends nothing and moves
  nothing away, so a disk that isn't mounted is not taken for deleted files. This holds for
  rclone destinations too. Files moved to other folders don't count. With 0, or a copy of
  fewer than 10 files, only a folder with no files at all is held back.
- **One odd file name no longer stops a backup.** A file whose name a copy can't keep (not
  UTF-8, or with a `\`) is passed over and named in the job's `warning`.
- **Store on Postgres: a state folder that lost all or most of its files no longer removes
  them from the database.** The sync refuses and says so. A folder with none of the kept
  files is refused at any number; the share gone counts from 10 files kept.
- **Site Manager: a message in the inbox is no longer lost when the store can't be read**
  at that moment. Delivery waits and goes on from the same message.
- **Site Manager: a site restored without its cloud key no longer takes the machines'
  backup plans back.** The status (`cloud.sign_in_error`) and the event
  `cloud_backup_sign_in_failed` ask for the remote to be set again.
- **A machine with no backup plan can restore its copy.** The sign-in goes with the restore
  request, is used for that restore only and is not kept. A folder that isn't there yet can
  be restored.
- **S3 listings with numeric XML entities are read right** (`Pastor&#39;s mix.wav`).
- **An archived item never overwrites another's object.**
- **A deleted item comes back from a restore as itself**, with its id, title, tags,
  programs' data and sets; so does a moved one when replacing. What was in the trash stays
  there under another id.
- **Recordings come back from a restore as themselves**, and items with their transcripts,
  thumbnails, preview copies and facts.
- **Voice: a message, recording entry or SOS record that the store can't take is kept and
  tried again**, over a restart too.
- **Voice: a recording file without an entry is set aside, not deleted** (`rec/unlisted/`,
  removed `keep_days` after that day).
- **Voice: settings that can't be read no longer let the defaults remove recordings.**
  Nothing is removed by itself until they are read.
- **Voice: a full disk keeps a recording up to its last whole frame**, marked `cut_short`.
- **Switcher: the site's `gateway.*` options reach its streams and recordings.** They
  were read only by programs using the gateway library themselves; the switcher now
  takes them (codec, bit rates, keyframes, `gateway.file_buffer_mb`,
  `gateway.file_finish_s`) at each stream or recording started, its own values over them.
- **Switcher, mixer: the state answers while a recording's disk is stalled.** The disk's
  free space is asked on a thread of its own and the last answer shown meanwhile (a
  network share that stopped answering held up every read of the state, and the
  switcher's watch of its streams, for as long as it did).
- **Offline desk: an edit list the library took without its answer reaching this machine
  is no longer kept as a second list.** The edit made after it was refused as changed in
  the library and kept as `NAME-kept`, though only this machine had changed it. The Node
  now looks at the library's copy: its own (by content) is sent over.
- **A store file that had a disk error (a full disk) opens again by itself.** The database
  takes nothing more after one, so the file is closed and opened again at the next read
  or write, without a restart of the program; what was committed is all there.
- **Voice: SOS alerts not acknowledged before a restart are open again** (last pressed
  within `sos_restore_h`, default 24; 0: none), and alert ids go on after the highest one.
- **Voice: a talk source that stops sending, its desk switched off or unplugged, no longer
  holds its channel.** The talk ends after 0.6 s, and the server ends it after
  `talk_silence_s` whatever the client does.
- **Switcher: a saved filter whose file isn't there is kept** and tried again, with the
  problem `setting_not_restored`, instead of being dropped.
- **Switcher: two inputs with one label, or two inputs of one source, keep their own
  settings** over a restart, a setup load and undo.
- **Switcher: a stop finishes every recording and stream**, ISO, mix and multi-track ones
  too.
- **Switcher: a PTZ preset the camera refused, didn't answer or lost with its connection is
  sent again** at the next cut to it.
- **Switcher: a slow data address no longer holds up other titles' data or closed
  captions.** A source with no answer in `data_timeout` says so.
- **Switcher: with the compositor on the GPU, a mix that follows the program showed a
  virtual shot blurred and jerky.** It now crops the shot from the camera's own picture
  every frame, as the program does.
- **Switcher: a recording without an encoder says "Retrying (no encoder)"**, a warning shows
  while the disk can't keep up, and a recording whose file couldn't be finished is reported
  as failed after it was stopped.
- **Sound desk: mix versions and edit lists made while the site's library was away are no
  longer deleted** when another recording is opened. They are sent first; if that can't be
  done they stay on the machine without the sound. A desk started with the library away
  sends its work once the library is back.
- **Sound desk: a fetched recording is known by its library item, not its name**, so another
  recording of the same name never continues from the old one's sound.
- **Sound desk: a recording moved between the folder and the library is in its new place
  whole or not at all.** A move cut short by a crash leaves it where it was, can be done
  again, and its leftovers are cleared at the next start. A failed move no longer removes a
  folder that came to be in the new place meanwhile.
- **Sound desk: exports allow for the delay of plugins and noise suppression.** Mixes, stems
  and tracks line up to the sample, and the end is no longer cut off.
- **Sound desk: an export keeps the desk's own saved settings**, not the export's, and one
  cut short by a crash is told at the next start (`render_failed` with `interrupted: true`
  and the `folder` of what was written).
- **Recordings split into parts never write over an existing file**: a part takes the next
  free number. Don't work out part names by counting.
- **Gateway: a stream or recording whose video encoder is lost no longer stays `Live`.**
  The encoder is opened again once a second, and the sound goes on. The reason is in the
  log.
- **Gateway: a recording whose file can't be finished (a full disk, a share gone) is
  `State::Failed`, not `Done`**, and stays in `Gateway::status()` after `remove` or `close`
  until removed again. `idn-codec record` exits with 3 then.
- **Gateway: a recording waits for a slow or stalled disk in memory** instead of dropping
  packets after under 2 s. Past `file_buffer_mb` it goes on in a new file. A write that takes
  over 10 s no longer ends it.
- **Player: a file or list item that isn't looped is shown to its last picture and heard to
  its last sound.**
- **Playlists: each item goes out described in its own colours** (HDR, BT.601, JPEG
  stills); all were shown as BT.709 SDR.
- **Browser viewing and site links: BT.601 and HDR sources are converted to BT.709 SDR**
  (HDR tone-mapped). They were only labelled so, and showed wrong colours.
- **Media reader: seeking back or restarting a clip just as it reaches its end no longer
  leaves it stopped**; a seek also clears an earlier error.
- **Display: a sound card that isn't there at the start (HDMI, USB) or goes away is opened
  again by itself.**
- **Android display: an app in the background is no longer taken for a slow decoder.**
- **Virtual camera: BT.601, full-range and HDR sources are shown in the right colours.**
- **`idn omt send` sends an interlaced source as whole interlaced frames** (each field went
  as a progressive picture of half the height), and `idn omt recv` passes an interlaced OMT
  source on as interlaced.
- **`idn omt send` marks each picture with its own colour matrix**, BT.709 unless the source
  says otherwise (pictures under 720 lines were marked BT.601 and showed wrong colours).
- **Encrypted QUIC media: sound waiting on a slow path no longer keeps pictures skipped**,
  and sound is sent ahead of pictures. Sound is now dropped at 2 MB waiting, not 16 MB.
- **Encrypted QUIC media: on a path too slow for the pictures the sound stays whole.** The
  pictures waiting filled the connection's send window, so the sound waited behind them
  for room and most of it was dropped. A stream's window at the receiver is now 2 MB (was
  16 MB) and the sender's window for the connection twice that: the pictures' backlog
  always leaves room for the sound, which goes ahead of them.
- **An output changing from 16-bit to 8-bit pictures, with changed regions on, showed a mix
  of two pictures** for up to 2 s.
- `input::weave_fields` gives two 4:2:0 fields of odd height the frame's own plane sizes,
  and weaves the `precise` planes too.

## [v0.4.47-Beta82] — 2026-12-22 (pre-release)

### Added

- **A folder destination can be made when it isn't there.** `Remote::Folder` has
  `create` (`{"kind": "folder", "path", "mount", "create": true}`; left out or `false`:
  as before, a folder that isn't there is an error and nothing is written). Set, the
  folder is made at the first write: the first object put in the library's archive tier
  or Voice's remote recordings store (`idn_rclone::FolderStore`), or when a cloud backup
  copy starts. It is made only once its `mount`, when one is named, was found mounted,
  never on the disk under a share that isn't. A read, a listing or a cloud backup verify
  never makes it: until it is made it holds nothing (no object, no copy found). It is in
  the destination's public form (it is no secret) and in the Node.js binding's Voice
  recordings destination.
- **Google Drive: a service account instead of a person's sign-in.** A Drive destination
  takes `service_account`, the text of a Google service account's JSON key file (its
  `type` `service_account`, with a `client_email` and a `private_key`; the key as a JSON
  object is taken too). One of `token` and `service_account` is given, never both; a key
  that isn't one is refused naming what is missing, never repeating the key. It needs no
  sign-in flow: it is set in the destination's JSON (`cloud_backup`'s `remote`, the
  archive tier's `Remote`, Voice's `remote.to`). rclone is given it as the Drive's
  `service_account_credentials` (in the connection string, quoted as the token is, and in
  a served store's environment), with scope `drive` (a service account sees only what is
  shared with it), no token and no client; a person's sign-in keeps scope `drive.file`.
  `shared_drive` works with both. The key is a secret as the token is: sealed with the
  settings, hidden in errors (whole and its private key alone), never in `Debug`, logs,
  the API audit (a `service_account` field is left out of it as a `token` is) or the
  status; the public form says `"service_account": true` and the key's
  `client_email` (a person's sign-in: `false` and an empty `client_email`). The Node.js
  binding's Voice recordings destination has `service_account` too, `token` now
  optional there.
- **A copy of the media library can be put back into the open library with its items'
  ids.** `LibraryServer` has `expect_back(readable, files)`: given a copy's index in its
  readable form (`.library/index-readable.json`) and the files coming, each as (its path
  in the copy, its path here), each item of the copy whose id isn't used here (an item,
  one in the trash, a merged id) is expected back. When its file appears at that place
  with the item's size and time (`ExpectedBack::times` gives them; give the file that time
  before renaming it into place) it comes back as that item: its id, title, tags, kind,
  programs' data, SHA-256, its sets. Items expected are kept in the index's files for
  24 hours and are not counted among the 10,000 items kept aside; archived items and
  recordings of the copy are not expected (counted as skipped). `free_place_for(path)`
  gives a free "NAME (2).EXT" beside a path (never an archived item's place).
  `put_aside(path, by)` moves the file of the item at `path` into the trash as an entry of
  its own and keeps the item aside, so the copy's item expected at that place takes it
  over with its id. `take_sets(readable, replace)` takes the copy's sets: those not here
  added, and with `replace` those here too put in place of the ones here (each kept as a
  version); sets only here stay; members kept as the copy has them. `sidecars_changed()`
  takes in the prober's facts (`facts.json`) and transcripts copied into `.library/`
  while the library is open. The transcripts of an item kept aside (its file away a
  while) are no longer removed by the hourly tidy.
- **A cloud copy can be restored from the Site Manager.** `cloud_backup_restore {do,
  job, machine?, mode?, as_of?}` (admins; `SiteCommand::CloudBackupRestore`): `do`
  "look" says what a restore would do (`preview`: `copy_files`, `here_files`, `same`,
  `missing`, `differing`, `only_here`, with bytes) and the days it can be restored as
  of, changing nothing; "start" restores, `mode` "merge" (what is missing comes in; a
  file that differs comes in beside the one here as "NAME (2).EXT") or "replace" (what
  differs or isn't in the copy is put aside first, never deleted); "stop" stops it.
  `as_of` (`YYYY-MM-DD`): the copy as it was at the end of that day. Job `site`, the
  Site Manager's own backups, is restored here into the scheduled backups' folder (a
  site restore then applies one); a machine's library or recordings are restored by
  that machine, the library served with the Site Manager (`library` with no `machine`)
  here, the library's items back with their ids, titles, tags and sets. The
  status's `cloud.restore` follows each; `cloud_backup_restored` or
  `cloud_backup_restore_failed` is emitted when one ends. Voice's recordings are not
  restored this way (they come back with a restore of the site). The site's backups'
  copy and a library's now leave out `.replaced/`. A restore that was stopped, or left
  files unfetched (`done.owed`), can be started again: until one ends with nothing
  owed, the backup of that folder leaves those files as they are in the copy. A
  recording being made is left alone, a replace is refused when the copy holds no
  files (as of the day asked for), a file made here while a restore runs is never
  written over, and a merge run again doesn't bring the same file in twice. A machine
  whose copy is held for a restore isn't said to hold no files.

### Fixed

- **A machine's cloud copy no longer vanishes when its files do.** A machine holding
  nothing is sent no backup plan, so a library or recordings folder gone from it (a disk
  not attached, a folder emptied) made its copy drop out of the Site Manager's
  `cloud.copies` within seconds, its watch record let go of and nothing said; when the
  files came back the copy started over with no last finished run. A copy that finished
  before and that its machine no longer makes while the settings still copy it now stays
  in `cloud.copies` with its `last_ok` and `since`, failing (`last_error` "MACHINE holds
  no files for JOB now (its copy has some): a disk not attached, or the folder
  emptied?"), with a new field `no_files: true`; `cloud_backup_failed` is emitted once
  (its fields carry `no_files: true`), it goes overdue like any other, and both end when
  the files are back and a run finishes. The record file keeps it across a restart of
  the Site Manager or the machine. It is let go of when the machine leaves the site, the
  backup or its job is turned off, the plan's `folder` changes, or 90 days after it was
  last made (`gone`). A copy that never finished, and a machine that never had a copy,
  are handled as before. No plan is sent to a machine holding nothing, as before.

## [v0.4.46-Beta81] — 2026-12-21 (pre-release)

### Added

- **Google Drive: shared drives.** A Drive destination takes `shared_drive`, the ID of a
  shared drive its folder is in (empty or left out: the signed-in person's own Drive; only
  letters, digits, `-` and `_`). It is kept in the destination's JSON, shown in its public
  form (it is no secret), given to rclone as `team_drive` in the connection string and in
  the environment of a served store, and taken by `cloud_drive_finish` (and the typed
  `SiteCommand::CloudDriveFinish`). The Node.js binding's Voice recordings destination has
  `shared_drive` too.
- **`idn_rclone::FolderStore`.** A folder destination as an object store, by IDN's own
  code: the calls of `idn_s3::Client` (`put`, `put_file`, `get`, `get_range`, `head`,
  `get_to_file`, `delete`), the files at `<path>/<bucket>/<key>` as before, each written
  under a `.part` name, flushed and renamed when whole, emptied folders removed with the
  last object in them, and the folder's mount (and the folder itself) asked for before
  every call.
- **`idn_s3::Client`: listing, copying and reading as it comes.** `list_all` (every
  object under a prefix, page after page), `list_folders` (the names of the folders
  directly under a prefix), `head_object` (an object's size, last-modified time and
  ETag), `copy` (a copy made by the store itself, in parts above 5 GiB) and `get_stream`
  (an object handed over piece by piece, never held whole); `Object` carries `modified`
  and `etag`. `put_file` and `get_to_file` send and fetch in 64 KiB slices and tell a
  progress callback as they go, which may wait (a speed limit) or stop them;
  `get_to_file` is one ranged GET with `If-Match`, so an object replaced meanwhile is
  never mixed with the one before. Keys are percent-encoded once, the same way in every
  call (spaces, `+`, `#`, `?`, `%`, non-ASCII letters…).

### Changed

- **Cloud backups to a folder or an S3 store need no rclone program.** A folder
  destination (`{"kind": "folder"}`) and an S3 destination (`{"kind": "s3"}`) are copied
  to, and read back by a restore rehearsal (`cloud_backup_verify`), by IDN's own code;
  Google Drive, an SMB share and a raw rclone remote (`{"kind": "rclone"}`) still go
  through rclone. What is left there is laid out as before
  (`FOLDER/JOB/MACHINE/current/…`, `…/removed/YYYY-MM-DD/HHMMSS/…`), so a copy begun by
  rclone is carried on by the new code, and the other way round. A file is sent when the
  destination has none of its name, or one of another size or time (over 1 s apart); a
  folder's file is written under `NAME.partial`, flushed, given its time and renamed (a
  `.partial` left by a run cut short goes at the next). An S3 store keeps no file
  times: the machine remembers what it sent (`sent/` in the backup's work folder), and a
  file it doesn't remember counts as sent when the store's copy has its size and was put
  there no earlier than the file last changed. An S3 destination with no address goes to
  AWS S3's own for its region (`us-east-1` when none), the bucket in the host name; one
  with an address goes there as given (`https://` added when it names no scheme), the
  bucket in the path; `provider` is kept but no longer used. A job's exclude rules keep
  rclone's meaning; links and special files are not copied. A folder destination's
  `path` must now be there as a folder and is no longer made (a folder that is gone may
  be a drive taken out); what is under it is made as needed. The hours, retries, speed
  limit (shared and changed while a copy runs, as before), `keep_days` and the status are
  unchanged; with a limit of a few KiB/s a store may close an S3 upload that pauses too
  long, and that copy fails and is tried again. A file that can't be sent doesn't end
  the copy: the others are sent, then the job fails with the first error and how many
  more failed, and that run moves no file deleted here into `removed`. The rehearsal
  reads each file of a folder or S3 copy whole and works out its SHA-256 here; the
  comparison with a hash the destination keeps is made only through rclone.
- **A folder destination needs no rclone program.** The library's archive tier and Voice's
  `remote` recordings store write a folder destination directly (`FolderStore`) instead
  of starting rclone as an S3 server on loopback; a Google Drive and an SMB share are still
  reached through rclone. Files already there are found where they are. A folder whose
  mount isn't mounted, or whose `path` isn't there, is waited for as a bucket that doesn't
  answer (nothing is made at `path` itself any more); in the archive, a folder the system
  refuses to read or write fails the job as a bucket's refusal does. `ServeS3` no longer
  serves a folder.

### Fixed

- **A Node run as the system's service could move its library's whole cloud copy into
  `removed` at start-up and send all of it again.** The backup began before the Node had
  said it runs as the service, so a copy that started in that moment took the one-user
  media folder (`media` in the state folder, empty on a service) for the library. The
  backup now starts knowing which it is (`Supervisor::start_as`).
- **A folder with no files never moves its whole copy away.** A copy to a folder or an S3
  store whose source has no files of its own (those in a hidden folder at its top, such
  as a library's index, are not counted), while the destination has some, fails with
  "has no files while its copy has N" and moves nothing into `removed` (the wrong folder,
  or a disk that isn't there, far more often than a folder someone emptied). Put a file
  in the folder if it is meant to be empty.
- The Node.js binding left a socket handed over with `handleUpgrade()` open for up to
  10 s after `close()` when its client did not close its own side: the application's HTTP
  server then waited that long to close. `close()` now ends each such socket, writes what
  was still buffered for its client (1 s at most) and destroys it before it resolves.

## [v0.4.45-Beta80] — 2026-12-21 (pre-release)

### Fixed

- The Node.js binding's `close()` could resolve `{closed: true}` while a database in the
  data dir was still open (most often with Voice's WebSocket sessions still connected),
  so an endpoint opened on the same data dir right after failed with "Database already
  open". `closed: true` now means the Site Manager's store, its broker's and Voice's are
  all closed, and the data dir can be opened again at once; Voice's publishing thread
  lets go of what it holds before Voice's stop returns.

## [v0.4.44-Beta79] — 2026-12-21 (pre-release)

### Added

- **A thread count for transcripts of Voice's recordings**:
  `voice_recordings.transcripts.threads` (the binding's
  `voiceRecordings.transcripts.threads`; `IDN_VOICE_TRANSCRIPT_THREADS` for a Site
  Manager program, the binding takes its options only): the CPU threads one job uses, in
  the worker or in this process. Default 0: all but two of the CPUs the process may use
  (a container's CPU limit counts), as before.

### Fixed

- With the Postgres store, the transcripts' models folder (`models` in the state folder,
  or one set inside it) is left out of the store's copy of the state folder: a model
  under 256 MB was copied into the database.
- A channel test looked for a TCP listener by a port number another program could hold
  at that moment, and failed by chance.

## [v0.4.43-Beta78] — 2026-12-21 (pre-release)

### Added
- **Transcripts of the media library's sound, on request only.** `idn.library.transcribe`, `transcript`, `transcript_remove`, `transcript_jobs`, `transcript_cancel` and `transcript_search` (`Library::transcribe` …): a sound item's (WAV or Ogg Opus), a desk recording's mix or one of its tracks, written out with segment times by the transcriber the host hands the library (`LibraryServer::set_transcriber`, `idn_library::Transcriber`); a bounded job queue with `transcript` events on the changes feed; kept in `.library/transcripts/` and a recording's `Transcripts/`, gone with their subject and given only while their subject's sound is what they were made of (an item's bytes; a recording's mixdown or summed tracks, a track's files); each item's `transcripts` languages in the catalog. Nothing is ever transcribed by itself.
- `idn-captions`: feature `library`, `library::for_library`, whisper as the library's transcriber. `idn-node`: feature `transcripts` (off by default) hands the Node's library whisper's with the models in `<state>/models`; `NodeCore::set_library_transcriber` and `host::Handle::set_library_transcriber` for a host's own.
- **Voice's transcripts at the Site Manager.** Built with its `transcripts` feature (the
  `idn` program and the Node.js binding are), the Site Manager hands Voice a transcriber:
  whisper on this machine, from models put in a folder beforehand. Settings
  `voice_recordings.transcripts` (`models_dir`, `worker`, `in_process`; the binding's
  `voiceRecordings.transcripts: { modelsDir, worker, inProcess }`), and
  `IDN_VOICE_TRANSCRIPT_MODELS`, `_WORKER`, `_IN_PROCESS`. The health and Voice's status
  name a served destination's store `remote`; the Site Manager's own backup leaves
  rclone's work folder for it out.
- **A machine's SQL queries at the Site Manager.** Each machine in the machines list has `sql`: by query, its `state`, `error`, `last_run_ms`, `last_ok_ms`, `rows` and `time_ms`. The Node sends a third value per query, `sql/<query>/run`, with the figures: at once on a change of state, otherwise at most every `[sql] status_every_s` seconds (default 60, 5 to 3600).
- **Voice recordings in a Google Drive, on an SMB share or in a folder.** A fourth store, `remote`, beside `database`, `folder` and `s3`: the rclone shipped with IDN serves the destination as a bucket on the machine itself (`127.0.0.1`, keys made for each run, every sign-in in rclone's environment and never on a command line), and recordings lie there as plain `.opus` files under their names. A folder may name the mounted share it is on (`mount`): while that share isn't mounted nothing is written or read, so no recording lands on the disk under it.
- **`idn-rclone`: every use of rclone in one crate.** The pinned program and its check, its remote-control client, the Drive sign-in, the list of destinations and a destination served as an S3 store (`ServeS3`) moved out of `idn-cloud`, which keeps the backup, the restore rehearsal, the sealed sign-ins and the shared speed.
- **Backups to an SMB share.** A destination `{"kind": "smb", "host", "user", "pass", "share", "path"}` beside `folder`, `s3`, `drive` and `rclone`; rclone reaches the share itself, nothing is mounted.
- **A folder destination can name its mount.** `{"kind": "folder", "path", "mount"}`: a backup run, a restore rehearsal and a served store refuse while the share isn't mounted, and a copy under way is stopped at its next look (every 5 s) when the share drops.
- **`idn-s3`: a small client for S3-compatible stores** (signature version 4, path-style or host-style addresses, ranged reads, multipart uploads that are aborted when they fail, an authority file of your own), used by Voice's recordings and the library's archive.
- **A library's recordings play in a web browser.** `idn.library.recording_play` (`Library::recording_play`) describes a finished recording for `RecordingPlayer.load` (length, tracks, mix, markers, waveform links) with links on the library's own links server: each track and the mix cut on one fixed grid (10 s by default) into segments that are each a self-contained Ogg Opus stream decoding to exactly their stretch (80 ms pre-roll, end trimmed by the granule position, resampled sample-exactly to 48 kHz), and each track's waveform at the density asked. The mix is the newest whole-length mixdown of the recording stored in the library, else every track summed. Segments are coded once on low-priority threads and kept in a size- and age-bounded cache (`PlaySettings`, `LibraryServer::set_play_settings`; a Node's own library: `IDN_LIBRARY_PLAY_*`); an archived recording plays from the bucket; one still being made is refused. `idn.library.recording_peaks` gives a waveform alone.
- `idn-voice-audio`: `ogg`, a small Ogg Opus writer and reader (`ogg::stream`, `ogg::read`), and `EncoderConfig::music` (the Opus audio mode at a given bitrate).

- `@adc-industries/idn-voice-web`: `RecordingTimeline`, a recordings timeline player with no user interface (real and packed time, scrubbing, speed 0.5–2× with the pitch kept by the library's own time-stretcher, mute and solo, level matching, waveforms, markers, live follow, a listened-to hook), fed by the page's own `list` and `sound` functions.
- `@adc-industries/idn-voice-web`: `RecordingPlayer`, a multi-track recording player with no user interface: one mix stream (mono or stereo) or every track at once (built for 32–64, mono or stereo) with gain, mute, solo and pan per track and a master gain, seek, speed 0.5–2× after the track sum, per-track waveforms from given peaks, markers; sound comes through the page's `sound(trackId, fromMs, toMs, {signal})` in independently decodable segments on a fixed whole-millisecond grid (10 s by default), held decoded only in a window around the playhead under a memory cap, fetched ahead and cancelled on a seek; all tracks run on one clock and wait together (`buffering`) for a track still loading. The time-stretcher takes several channels with one shared search, and both recording players share one engine core and worklet.
- `@adc-industries/idn-voice-web`: `RecordingTimeline` level matching uses an entry's `loudness_db` (the server's integrated loudness, LUFS) when present, falling back to its own measurement, and follows a `loudness_db` that comes later.
- `@adc-industries/idn-voice-web`: `RecordingTimeline` mute and solo by channel match an entry's `channel_name` as well as its `channel` id, so a selection may mix names and ids.
- **Where Voice's recordings are kept is a host setting.** `database` (the default, as
  before: the recording files copied into the store with the other state files),
  `folder` (the files in the state folder only, left out of the store's copy) or `s3`
  (an S3-compatible bucket such as Garage or AWS S3: each recording sent as an Ogg Opus
  file once its talk ended, its file removed once the bucket confirmed it, kept waiting
  and tried again while the bucket can't be reached, read back from the bucket by
  `/sound`, `format=raw` and message replay, its object removed with its entry, a
  removal the bucket refuses tried a few times and then left there and counted). The
  link `Config`'s `voice_recordings`, `IDN_VOICE_REC_STORE` and `IDN_VOICE_REC_S3_*`, and
  the Node.js binding's `voiceRecordings` option; `GET /api/health` and Voice's
  `/api/status` say how sending goes (`voice_recordings`, `recordings`). The store keeps
  a folder left out of its copy of the state folder (`Store::files_skip`). The bucket
  is reached with IDN's own S3 client (`idn-s3`).
- **The media library's archive tier.** Items' bytes can be moved into an S3-compatible
  bucket (`LibraryServer::set_archive`, `ArchiveSettings`; a Node's own library:
  `IDN_LIBRARY_S3_*`) with the catalog entry kept (`archived`, `archived_at`; size and
  SHA-256 unchanged) and the thumbnail, preview copy and facts beside it. An archived
  item plays from the bucket through the library (play links, ranged reads with a small
  read-ahead cache) and fetches over the file channel (a copy fetched first); what needs
  the file itself is refused with `archived` until `archive_restore` brings it back
  (resumable, checked by size and SHA-256). Calls `archive`, `archive_folder`,
  `archive_restore`, `archive_restore_folder`, `archive_stop`, `archive_status`
  (`idn.library.archive*`), an optional rule (`after_days`, off by default; `min_bytes`),
  pins (`pin` / `unpin`), events `archived`, `restored`, `archive_progress`,
  `restore_progress`, `archive_failed`, and `space()`'s `archive`. Sends are checked
  against the index's SHA-256 before and the object's size after; one job at a time, a
  bounded queue, an optional speed limit; a bucket that doesn't answer is said
  (`bucket unreachable`) and waited for. Deleting an archived item deletes its object
  once the trash's days are up (a refused delete tried a few times, then left and
  counted). The secret key is never shown.
- **Protected items.** `Library::protect` / `unprotect` (`idn.library.protect`,
  `idn.library.unprotect`): a protected item (`protected: {by, at}`) can't be deleted,
  replaced, merged away or removed by a rule until an administrator, or whoever
  protected it, unprotects it.
- **The library's listened-to log**, off by default (`LibraryServer::set_listened`; a
  Node's own library: `IDN_LIBRARY_LISTENED`): each play link and fetch with who, when,
  which item and how, kept `keep_days` (365); read per item and time range a page at a
  time (`Library::listened`, `idn.library.listened`, administrators only).
- The catalog request takes `archived`, `protected` and `pinned` filters.
- A Node's `media_send` of an archived library item is refused with error code
  `archived`.
- **Voice: a waveform and a loudness for each recording.** Once a talk's recording is
  written, the server decodes it on a thread of its own and keeps `peaks` (`{per_s,
  pairs}`, base64 of signed (lowest, highest) byte pairs; the site's `peaks_per_s`, 50,
  fewer for a long talk so one stays under 200 kB) and `loudness_db` (integrated, gated;
  `null` for silence) in its entry. `GET /api/recordings` gives `loudness_db` always and
  `peaks` with `peaks=1`; `POST /api/recordings/{id}/analyse` makes them for a recording
  from before.
- **Voice: protected recordings.** `POST` / `DELETE /api/recordings/{id}/protect`
  (audited): kept whatever the retention, `DELETE /api/recordings/{id}` answers 409
  while protected; `?protected=1` lists them.
- **Voice: who listened to what.** `POST /api/recordings/{id}/listened` (`who`, `ms`) and
  `GET /api/recordings/listened` (newest first, by recording, person and time), kept for
  the site's `listened_keep_days` (365), after the recording too.
- **Voice: the recordings' timeline markers.** `GET /api/markers`: SOS alerts (now kept,
  raised and acknowledged, for `keep_days`, across restarts), messages and the program's
  own notes (`POST /api/markers`, `DELETE /api/markers/{id}`, audited), by time, channel,
  handset and kind.
- **Voice: a time range exported as one file.** `POST /api/recordings/export` (audited):
  the talks of a range (one channel's, talker's or handset's) mixed as they happened or
  packed, each brought toward the site's `export_target_db` (−20 LUFS, `export_range_db`
  12 dB at most) under a limiter at `export_ceiling_db` (−1 dBFS), as a 16-bit WAV with a
  cue point and label for each talk or Ogg Opus with chapter comments. Written to a file
  in Voice's folder and removed once sent; at most 4 hours of range and 2 hours of sound
  (`VoiceConfig::export_max_range`, `export_max_sound`: 413), one at a time (429).
- Voice's recordings and messages carry `handset_id`, the handset's id beside its name;
  `?handset=` on recordings matches it too.
- `idn_voice::ogg`: `Writer::with_tags` and `opus_tags_with` (comments in `OpusTags`,
  over as many pages as they take) and `tag_comments` to read them back.
- `idn_common::wav::WavWriter::end_with` (chunks after the sound data, the RIFF size
  taking them in).
- **The library's archive in a Google Drive, on an SMB share or in a folder.** `ArchiveSettings::store` is `ArchiveStore::S3 { .. }` (an S3-compatible store reached directly) or `ArchiveStore::Remote { remote, bucket }` (an `idn_rclone::Remote`: a Google Drive, an SMB share or a folder that may name its mount, served by the rclone shipped with IDN on the archive's thread, kept while the library has the bucket and stopped with it); the files land there as plain files under their paths. A Node's own library: `IDN_LIBRARY_ARCHIVE_STORE`, `IDN_LIBRARY_ARCHIVE_REMOTE` (the destination's JSON), `IDN_LIBRARY_ARCHIVE_BUCKET`. Until rclone answers, or while the folder's share isn't mounted, jobs wait as for a bucket that doesn't answer, the reason in `archive_status()`'s `last_error` and `store_state`. No sign-in is shown in `Debug`, the settings as said, the status or an error.
- **Recordings in the library's archive.** A recording's sound files go to the bucket under `PREFIX/LIBRARY/PATH/FILE` while its manifest, markers, waveforms, edit lists and mix versions stay in its folder, so it still lists (`idn.library.recording` answers its facts as they were and its archived files with `"archived": true`) and its tracks play from the bucket; it is restored, moved, trashed and deleted after the trash's days as an item is. A recording being made or fetched, with an edit list open, or read within `recording_idle` (10 min) is left, by hand or by the rule, with why. The rule takes recordings only by `recordings_after_days` (`IDN_LIBRARY_ARCHIVE_RECORDINGS_AFTER_DAYS`, 0 by default: never). Progress counts bytes over all its files.
- **Archived items come back on open.** A fetch over the file channel of an archived item, or of an archived recording's track, queues its restore first and is refused meanwhile with `restoring: DONE of TOTAL bytes …` (`idn_library::RESTORING`, `restoring_progress`); above `restore_on_open_max_mb` (0 by default: no limit) it is refused with `archived` for the application to ask first. `restore_on_open` (on by default; `IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN`, `_RESTORE_ON_OPEN_MAX_MB`); off, a fetch is served from a copy fetched from the bucket as before.
- **The file channel says why a fetch is refused.** `idn_open_protocol::channel::Handler::file` returns `Result<Option<PathBuf>, String>`: `Err(why)` is answered as an error carrying the reason (a library's `bucket unreachable`, `restoring`, `archived`) instead of "no such file".
- **Archived objects carry their type.** Each object the library's archive sends is typed by its name (`video/mp4`, `audio/wav`, …; `Bucket::put_file` takes the content type), so a plain read of the bucket plays in a browser.
- **The listened-to log reads from near where it is asked.** A small index in memory (where every 512th entry starts) lets a page after an entry, or a time range, start near its first entry instead of reading the whole file.
- **Transcripts on request (`idn_captions::transcribe`).** A job engine for whole recordings: `Transcriber::start(TranscribeConfig)`, `submit` (a sound source opened when the job's turn comes, the language or `auto`, an installed model or the default), progress with the text so far, `cancel`, `status` and `jobs`. whisper runs in the captions worker process at the lowest priority, one job at a time by default, the model kept loaded a minute between jobs; the sound is read 30 s at a time (memory bounded whatever its length) and the segments carry their times from the recording's start. A language or model not installed is refused with the installed models listed; a worker that ends fails its job with the reason and the next one runs. Settings with ranges: `jobs_at_once` (1, at most 8), `queue` (256), `window`, `keep_loaded`, `finished_kept`. The worker protocol is 3: a pass may ask for segment times (`"timestamps"`) and the language heard (`"auto"`). With the feature `voice`, `idn_captions::voice::for_voice` hands it to IDN Voice.
- **Voice: transcripts of recordings, on request.** `POST /api/recordings/{id}/transcript` (`language`, `model`, `again`: 200 with the one kept, else 202 with its job), `GET` and `DELETE …/transcript`, `POST /api/recordings/transcripts` (by ids or a time range with the list's filters), `GET /api/recordings/transcripts/jobs`, `DELETE …/jobs/{job}` and `GET /api/recordings/search?text=…` (any case, whole words optional, the list's filters; the segments that match with their times). Kept with the recording (one per language; gone with it, kept while protected), listed in its entry's `transcripts`; progress and ends as `transcript` events (`voice.transcript` on an endpoint's stream); audited. The host hands Voice a transcriber (`Voice::set_transcriber`, the `idn_voice::Transcriber` trait); without one the calls that make transcripts answer 501. Site settings `transcript_language` (`en`), `transcript_model`, `transcript_queue` (200), `transcript_jobs` (1) and `transcript_bulk_max` (100).

### Fixed

- **A library link asked without a `Range` gave only the first 8 MiB** (as a `206`), so
  a plain download of a larger item saved a cut file. It now answers `200` with the
  whole file, sent a piece at a time (an archived item's read from the bucket as it
  goes); a request with a `Range` is answered as before. The same for IDN Data's
  `proxy?id=` and a recording's files. `idn_web::Response::then` is the call behind it.
- **Library links say each file's own content type**: `.opus`/`.ogg` as `audio/ogg`
  (they were `audio/mpeg`), FLAC, M4A, PNG (it was `image/jpeg`), GIF, WebP, WebM, MOV
  and MKV too.

- **A backup to an SMB share failed at once** ("parameter to --backup-dir has to be on
  the same remote as destination"): the share's sign-in now reads the same for every
  place in it.
- **An application's endpoint lists its machines' values.** The Node.js binding's
  `machines()` and the sidecar's `GET /api/machines` gave empty `health` and
  `node_values` for a machine on the link alone (the inbox goes to the application,
  and the list read the site's broker); the endpoint now keeps each machine's newest
  `health/`, `node/` and `sql/` values itself. The application still gets every value
  in its inbox.
- The library's `archive_status` kept its `last_error` after the job went through.
- An answer of IDN's web server that says itself how it may be kept (`Cache-Control`)
  no longer carries `no-store` beside it: a browser kept none of a recording's
  segments, the library's preview copies or the like.
- A recording's play link given before the recording was archived answered `500` for
  a segment not made yet; it answers `410` (describe the recording again), as for any
  recording that changed.
- **Voice's waveforms, loudness, transcripts and range exports read a talk's packets
  back to back.** Each packet was placed at the millisecond it arrived, so the
  network's jitter left holes of a millisecond or two inside a talk (a range export
  clicked) and a talk came out a little long. Only a pause of 100 ms or more in the
  packets' times is silence now, as a player plays the recording's file, and the
  decoder's first 6.5 ms (the file's pre-skip) are dropped as a player drops them.
- A cloud backup to a folder on a share checks the mount before every copy: a copy
  tried again after the share dropped wrote onto the disk under the mount point.

### Changed

- **The Site Manager now builds libopus (CMake).** `idn-voice` has an `opus` feature, on
  by default, that decodes recordings for the waveforms, loudness and exports; the Site
  Manager, its sidecar and the Node.js binding take it, so their builds need CMake (added
  to the Site Manager's Docker images). Without it those calls answer 501.
- The desk's loudness meter, its export's limiter and chapter comments, and its tracks'
  waveform pairs moved to `idn-dsp` (`idn_dsp::loudness`, `idn_dsp::finish`,
  `idn_dsp::peaks`), shared with Voice; `idn_mixer::dsp::{Loudness, k_weight}` and
  `idn_mixer::render::finish::Chapter` are re-exports. `WavCue` and the cue chunks moved
  to `idn_common::wav` (`idn_mixer::record::markers::WavCue` re-exports it). `idn-dsp`'s
  noise suppression is its `denoise` feature (on by default).

## [v0.4.42-Beta77] — 2026-12-20 (pre-release)

### Fixed

- **A closed endpoint on Postgres leaves no thread behind.** The thread that copies the
  state folder's files to the database now ends at once with its store, not at its next
  30 s pass (`close()` in the Node.js binding).
- **More of a named Site Manager's log lines carry its name**: the dynamic DNS state, the
  files index, the moved state files and a site token that can't be checked now.

### Changed

- The Node.js binding's tests take the newer of the workspace's release and debug builds
  of the fake machine (an old build in one of them failed tests misleadingly).
- Lint cleanup across the workspace; no behaviour change.
- **Every log line a Site Manager writes for one link server carries that server's name**
  (`link::server::Config::log_name`), so these public calls take it, `None` for none:
  `users::Users::new(dir, log_name)`, `journal::Journal::open(store, log_name)` and
  `Journal::open_with(store, kept, page, log_name)`, `updates::Updates::new(dir,
  authority, store, log_name)`, `mqtt_site::SiteMqtt::new(dir, log_name)` and
  `SiteMqtt::with_broker(dir, broker, log_name)`, `site_lists::SiteLists::open(store,
  dir, log_name)`, `watch::Watch::start(ds_port, events, log_name)`,
  `site_settings::SiteSettings::modules_for(fp, tags, log_name)`, `link::api_key(dir,
  log_name)`, `link::kept_api_key(dir, log_name)`, `link::private_volume(data,
  log_name)` and `link::server::sidecar::renew_after_restore_store(store, log_name)`. A
  full Site Manager (`host::start`) names its own lines after its link component's
  `log_name`. The store's own lines on Postgres carry it too (`PgConfig::log_name`,
  `Backend::log_name`; `idn_store::snapshot::copy_dir(from, to, skip, log_name)` takes it
  for the files a copy leaves out).

## [v0.4.41-Beta76] — 2026-12-20 (pre-release)

### Changed

- Voice's log lines start with the endpoint's name (`[name] voice: …`) when the Site Manager has one, as the Site Manager's own do (`VoiceConfig::log_name`); the answer to a pushed module file also names an SQL connection in it as ignored (`warnings`; `putModule` resolves to `{ warnings }`).
- `link::server::Config` is grouped: `door` (`Door::Own(addr)` or `Door::None`), `listen`,
  `off_site`, `link`, `inbox`, `files` and `store`, each its own type with its own
  `Default`, beside `data_dir`, `log_name`, `endpoint` and `snapshot_dirs`. A Rust host
  that builds one changes its field names when it moves over (a compile-time change; the
  environment variables and the saved files are unchanged). `authority`, `store` (an
  opened store), `users`, `journal` and `updates` are no longer settings. Two sizes are
  now in MiB, not bytes. Old → new (`docs/HOSTING.md` has the same table):

  | Old | New |
  |---|---|
  | `quic` | `door` |
  | `public_urls`, `mqtt`, `mqtt_commands`, `http`, `discovery` | `listen.<same>` |
  | `quic_public`, `stun`, `portmap`, `portmap_gateway`, `ddns`, `tunnel`, `cloudflared` | `off_site.<same>` |
  | `link` | `link.timings` |
  | `links_per_address`, `link_ipv6_block`, `link_sample` | `link.per_address`, `link.ipv6_block`, `link.sample` |
  | `link_test_bytes` (bytes) | `link.test_mb` (MiB) |
  | `link_test_time`, `link_test_busy_kbps` | `link.test_time`, `link.test_busy_kbps` |
  | `services`, `stream_max`, `stream_idle` | `link.<same>` |
  | `inbox_max_items`, `inbox_max_bytes` (bytes) | `inbox.max_items`, `inbox.max_mb` (MiB) |
  | `dead_max_per_machine`, `dead_max_age`, `downlink_retry`, `downlink_tries`, `tokens_kept` | `inbox.<same>` |
  | `file_max_gb`, `files_max_gb` | `files.max_gb`, `files.store_max_gb` |
  | `file_rate`, `file_fetches` | `files.rate`, `files.fetches` |
  | `file_index_still`, `file_index_rewalk`, `file_index_names`, `file_index_changed`, `file_index_watch` | `files.index_<same>` |
  | `store_at`, `store_schema` | `store.at`, `store.schema` |
  | `sidecar` | `endpoint` |

- Every range of the link settings is checked each time a Site Manager starts, whoever
  set the value (the environment, a host, an application's options, a tenants file): one
  out of range is refused, and the error names the field (`inbox.max_items: 0: items, 1
  to …`).
- Every QUIC connection of a machine, a Site Manager's link or a site-to-site link now
  carries the site's name as its TLS server name: `<32 hex>.site.idn`, from the first 16
  bytes of the SHA-256 of the site CA's public key (`idn_link::tls::site_name`). A Site
  Manager on a port of its own takes any name, as before.
- A QUIC connection is told "admitted" a moment after its handshake (twice the round
  trip plus 100 ms, at most 1 s) before the link is used: a door that is full closes it
  in that time with `busy: try again` (close code `0x11`), and the client tries again
  after 1–5 s, then 2–10 s, five times in all (`idn_link::busy`), before it falls back.
- `files.rate: 0` is refused (it used to mean "no cap"): leave the key out for the default.
- Voice: `GET /api/recordings` returns 200 entries unless `limit` says otherwise (at most
  1000), and each entry also has `duration_ms` and `bytes`. The talk events
  (`talk_start`, `talk_end`) also carry the talker's `key` and the `channel_id`.
- Voice (Rust hosts): a driver's `channels` are grants (`"Name"` or
  `{"name": …, "talk": false}`), no longer plain names: a compile-time change.
- Voice (Rust hosts): `Voice::serve_link` takes the TLS server name handsets are told
  and whether the door picks Voice by it (`idn_voice::LinkName`: `None`, `Told(name)` on
  a door of the site's own, `Routed(name)` on a door several sites share): a
  compile-time change.

### Added

- `@adc-industries/idn-site-manager` and the tenants file: an endpoint takes the objects
  `inbox` (`max_items`, `max_mb`, `dead_max_per_machine`, `dead_max_days`,
  `downlink_retry_s`, `downlink_tries`, `tokens_kept_days`), `files` (`max_gb`,
  `store_max_gb`, `rate`, `fetches`) and, for the machine links' limits, `link`
  (`per_address`, `ipv6_block`, `sample_s`, `test_mb`, `test_ms`, `test_busy_kbps`,
  `stream_max`, `stream_idle_s`; the Node.js option is `linkLimits`, as `link` is the
  loopback address there). Keys left out keep their defaults; a key that isn't listed is
  refused when the endpoint is made.
- One UDP port for many Site Managers in one process (the shared door): each endpoint is
  reached by its site's name on the same port. `SharedDoor::open(addr, off_site,
  DoorOptions)` with `Door::Shared(door)` in a Site Manager's settings; in a tenants file
  the top-level `quic` and `quic_public` with `"quic": "shared"` in a tenant; in
  `@adc-industries/idn-site-manager` `openDoor(addr, opts)`, `closeDoor()` and an
  endpoint's `quic: 'shared'`. The door holds the port's address learning (STUN), its
  port mapping and its public addresses once for all of them. At most 64 handshakes run
  at a time, 16 for one site (`IDN_DOOR_HANDSHAKES`, `IDN_DOOR_HANDSHAKES_PER_SITE`, or
  the door's options): more are told `busy: try again` and come back by themselves. A
  machine older than this release can't name its site: on a shared door it is turned
  away and uses the WebSocket link. Voice's QUIC is on the shared door too, for its
  site's name only: `voice: true` with `quic: 'shared'` is taken.
- Voice tells handsets the TLS server name to send on IDN's link (the site's name,
  `<32 hex>.site.idn`): `link.server_name` in the Site Manager's `GET /api/v1/voice`
  (`voiceInfo()`), `link_server_name` in the enrolment answer, `server_name` in `hello`'s
  `link.quic`; told on a door of the site's own too, where any name is still taken.
  `idn-voice-client` sends it (its configuration's `link_server_name`, else `hello`'s); a
  client of your own must send it to reach Voice on a shared door
  (docs/VOICE-CLIENT.md §12).
- `idn-voice-client`: a QUIC connection the port closes as busy (code `0x11`) or refuses
  is tried again soon, at random (1–5 s, then 2–10 s, up to 5 in a row:
  `link_busy_first_ms`, `link_busy_then_ms`, `link_busy_tries`), not counted as QUIC
  failing; only past those tries does it go to the WebSocket. While on the WebSocket a
  busy QUIC try is tried again as soon, not at the next `link_retry_s`.
- The Site Manager's health (`/health`, the endpoint's `health()`) has `door`: `shared`,
  `addr`, `public`, `learned` and `turned_away` (`busy`, `unknown_site`).
- `@adc-industries/idn-site-manager`: `requestRaw()`, a request to the endpoint's HTTP API
  whose answer comes back as bytes (a recording's sound).
- Voice: people the host program signs in. `POST /voice/api/person` (name, role, channel
  grants, `ttl_s`; 12 hours unless set, `person_ttl_s` / `person_ttl_max_s` in the
  settings) answers a credential `idnp1.…` for one browser session; `DELETE
  /api/person/{id}` ends it, `GET /api/people` lists them, `"credential": "keep"` renews
  one without a new credential. A browser opens `GET /ws?auth=first` and sends
  `{"t":"auth","credential":…}` as its first message within 10 s (never in the address);
  at most 64 such sockets wait at a time, 8 from one address (`auth_waiting`,
  `auth_waiting_per_address`). Presence lists them (`presence.people`).
- Voice: what a person or a driver may do is the host's to set: a channel grant with
  `"talk": false` (listen only), `talk_default` (the channel a handset's talk key opens
  on; in `hello.me` and `channels`), and `direct` (`instant_from`, `talk_to`, `call_to`:
  `anyone`, `dispatch` or `nobody`) with `instant_fixed`. Answering back to someone who
  just talked to you directly is always allowed for 10 s.
- Voice's notices on the endpoint's stream: `{"msg":"voice","type":…,"body":…}` for
  `voice.sos`, `voice.sos_realert`, `voice.sos_ack`, `voice.talk_start`,
  `voice.talk_end`, `voice.message` and `voice.presence`. Not kept and not replayed: at
  most `inbox.voice_notices` wait for a slow reader (1024; `IDN_STREAM_VOICE_NOTICES`),
  the oldest dropped and counted in health (`voice_notices_dropped`).
- Voice recordings: `GET /api/recordings` filters (`since_ms`, `until_ms`, `channel`,
  `from_id`, `handset`, `limit`, `before_id`, `order`), and `GET
  /api/recordings/{id}/sound` answers the sound as an Ogg Opus file (`?format=raw` for
  the packets as kept). Lost packets aren't filled in; no byte ranges.
- `@adc-industries/idn-voice-web` (`media/idn-voice-web`): Voice for a browser as a
  JavaScript library with no user interface and no dependencies (`VoiceClient`: sign-in
  by credential, as a guest or by cookie; channels, talk, direct talk, calls, messages,
  SOS, presence; Opus by WebCodecs, playback by an AudioWorklet, reconnecting by
  itself). Its README lists the browser checks to do by hand.

### Fixed

- The push channel (`GET /api/v1/events`) of the desk, the switcher, the display service
  and the Node's and Site Manager's panels no longer drops a healthy listener when the
  program's process is stopped and continued (a debugger, a paused machine): a socket
  call cut short by the stop is made again, and after a gap in its own running the
  channel gives its client a whole quiet limit again and pings it at once. HTTP requests
  are no longer cut by such a stop either, and the desk no longer drops its IEM phones
  as quiet after one.
- `@adc-industries/idn-site-manager`: `close()` gives the memory the endpoint freed back
  to the system (Linux with glibc), and a closed endpoint's object no longer holds its
  runtime's scheduler and I/O driver until it is collected.
- The desk, playing a recording in a section loop: a change to the loop (its ends or its
  speed) while it plays no longer skips one block of sound now and then (a few
  milliseconds, when the change came while the next block was being made).

## [v0.4.40-Beta75] — 2026-12-20 (pre-release)

### Changed
- Two public STUN servers are asked by default (`stun.cloudflare.com:3478`, then
  `stun.l.google.com:19302`), so one being unreachable doesn't stop the public address
  being learned.
- Dependencies: wgpu 31 and ashpd 0.14 (with zbus 6). A device opened by an IDN program
  asks for no DMA-BUF feature any more: wgpu turns the import on wherever the driver has
  it, and `idn_open_protocol::gpu::imports_dmabuf(&device)` says whether it is. An
  application that hands its own wgpu device in must be on wgpu 31 too.
- Dependencies: jni 0.22 in the two Android libraries. Their Kotlin APIs are unchanged.
- Dependencies: windows-sys 0.101 and wasapi 0.28. The `windows` crate stays at 0.62,
  the version wgpu 31 and wasapi 0.28 are built on: its Direct3D types must be theirs.
- More of a named Site Manager's log lines start with its name (`[name] …`): the inbox's
  delivery, dead letters, what is sent down to machines, update offers, remote access
  (the DDNS updater and the tunnel included), the audit, settings sent to machines, site
  media, the library's streams, port mapping, hole punching, files, streams and
  snapshots.
- Site Manager: the public QUIC address is a list of up to 8 `host:port` addresses (a
  forwarded port, a VPN address …), offered to machines in order and tried one after
  another: `quic_public` in `Config`, `RemoteAccess`, `/api/remote-access`, the tenants
  file and `idn-doctor`'s facts, `public` in `/api/reach`, `quicPublic: string[]` in the
  Node.js binding, `IDN_QUIC_PUBLIC` comma separated. A setting saved as one address still
  loads, as a list of one. `SiteManager::quic_addresses()` gives what machines are told.
- Voice's QUIC on the Site Manager's door no longer needs Voice's HTTPS port: it is served
  with the same certificate (made once in Voice's folder) whenever the door is open, with
  `IDN_VOICE_HTTPS=off` too (the site's `link` setting turns it off). The link's
  addresses told to handsets (`link`, the QR link's `link=`, `hello`'s `link.quic`) carry
  the door's outside addresses as machines are told them, a configured host named there
  told at its forwarded port; `idn_voice::Host::link_addrs` gives them to Voice.

### Added
- Site Manager: a public QUIC address entry `*:port` follows the address STUN learns,
  for a port forwarded by hand on an address that changes; machines are told when it
  changes.
- Node.js binding: an endpoint's `voice` option runs IDN Voice for its site at `/voice` on
  the link's loopback port (no HTTPS port of its own), its QUIC (`idn-voice/1`) on the
  endpoint's `quic` port when set (`voiceInfo().link`: the port, the addresses handsets
  dial, the certificate to pin), its API in process (`request('GET', '/voice/api/…')`),
  `voiceInfo()`, `handleRequest(req, res)` to forward `/voice/…`, and
  `setProgramsDir(dir)` for `idn-codec`.
- Node: the `status` any connected program reads (no token, no approval) carries the link's
  outbox on `<site_link>` (`queued`, `queued_bytes`, `dropped`, `limit_bytes`) and the SQL
  module's queries in `<sql>` (`<query name state last_run_ms last_ok_ms rows/>`; no
  error text, SQL or connection), read with `node::status::{SiteLink, SqlQuery}`.
- Node, SQL module: the command `sql.run` runs one read and answers with its rows, column
  names and types; nothing is sent as messages and no cursor moves. `{"query": name}`
  tries a query of the settings (a cursor query from where its cursor stands);
  `{"connection", "sql", "params"}` runs SQL the command brings, only on a connection
  whose settings say `allow_run = true` (connections come only from the machine's own
  files, so a pushed file can't turn it on). Same guards as every query (one SELECT or
  WITH, rolled back, lock timeout, the connection's identity); `max_rows` (100, at most
  1,000), `timeout_s` (30, at most 120), an answer of 1 MiB at most (`cut` says when rows
  were left out), and at most `run_per_minute` (6) a minute on a connection. Each run is
  told to the Site Manager as an `audit.sql` item with the SQL, without the rows.
- `scripts/build-node-windows.sh [OUT]`: builds `idn-node.exe` alone for Windows x64
  (release, no features, cross-built with MinGW) for an installer that carries only the
  Node as a service, and prints its SHA-256 (docs/WINDOWS-COMPONENTS.md, section 16).
- docs/ANDROID-OUTBOX.md: what an Android device's outbox keeps while offline, what the
  display library does with it and what an app sees of it (`state().site.link`), its
  limits, and what isn't there yet.
- Android display library: an app queues its own items in the device's outbox,
  `IdnDisplay.queueMessage`, `queueValues` (`IdnValue`) and `queueFile`, each returning
  the item's id, and sets the outbox's limit with `IdnConfig.outboxMaxMb` (16 to 1024 MB;
  64 by default). In Rust: `Display::queue_message`, `queue_values`, `queue_file`.
- Node.js binding: `markRestored(store)` marks an endpoint's store in Postgres restored
  after its database was put back from a backup, instead of the hand-written SQL; refused
  while an endpoint runs on that schema. In Rust: `idn_store::Store::mark_restored`.
- Node.js binding: a `compat_changed` event on the stream when a machine's version
  compatibility (`machines()`'s `compat.status`) changes at its link, with the status
  before and after (`from`, `to`). Told once per change, never at a link whose status is
  the same.
- Node.js binding: `trustProxy` per endpoint, the proxies in front of the application
  whose forwarded-address headers its link believes (unless set, `IDN_TRUST_PROXY` as
  before), and `name`, which the endpoint's log lines start with (`[name] …`; unless set,
  its schema in Postgres, else its state folder's name). `info()` gives `name`.
  `link::server::Config::log_name` names a Site Manager's log lines in Rust.
- `health()` (`GET /api/health`) gives the inbox's depth: `inbox_oldest_age_ms` (the oldest
  item's age) and `inbox_by_machine` (items waiting, their bytes and the oldest's age for
  each machine with any).
- The desk reports its clock: the state's `samples_run` (the sample frames its clock has
  run since it started, at its rate) and `behind {now, count, worst_ms, last_ms, total_ms,
  threshold_ms}`, how often and how far it fell behind real time (a block whose
  processing starts more than the new desk setting `behind_ms`, 5 ms by default, after
  the followed clock reached its first frame; blocks behind one after another count
  once). The event `behind` says it when it starts and when it stops (after 1 s within the threshold), nothing between. Typed:
  `idn_mixer::engine::BehindState` in `DeskState`, `Command::Desk { behind_ms, .. }`.
- `api_key_rename {id, name}` (`SiteCommand::ApiKeyRename`): renames a named API key in
  the Site Manager's list (trimmed, 1 to 60 characters, as at its making). Refused for a
  key not listed, revoked or ended; the key goes on working.

### Removed
- Media library: sync between sites, with all of its parts. Gone: the requests
  `idn.library.sync`, `sync_place`, `sync_now`, `sync_left`, `sync_let_go`, `fetch`,
  `pins` and `choose`, and `set_entry_choose`; the `local` ops of the same names; the
  client's sync calls (`Library::sync_status`, `sync_set`, `sync_options`, `sync_place`,
  `sync_now`, `sync_let_go`, `pins`, `pinned`, `fetch_here`, `choose`,
  `set_entry_choose`, `set_sync_max_mb`) and `LibraryServer`'s (`sync_*`,
  `set_sync_place`, `syncs_anything`, `item_state`, `pins`, `fetch_here`, `choose`);
  the module `idn_library::sync` (`Place`, `FolderPlace`, `SetSync`); the size limit
  `sync_max_mb` (`idn.library.settings`, `space`) and IDN Data's `lib_sync_max_mb`;
  `everywhere` on deletes and on `set_items`, the `deleted_elsewhere` event, `gone_at`,
  and the `{"what": "synced"}` and `chosen` set events; a set entry's `conflict_of`,
  `conflict_by` and `chosen_at`, and the `conflicts` of entries events; `by:
  {"campus", "name"}` in a layout's `replaced`; an item's `state` (`not_local`), `away`
  and `too_big` (`Item::away`, `Item::too_big`). The refusals that kept synced sets in
  their tree on a move go with it. `idn_cloud::{SyncPlace, SyncKeeper, Place, Entry}` and
  the modules `idn_cloud::place` and `idn_cloud::sync_place`; the cloud backup's `has`
  answer no longer says `sync`, and the plan goes only to a machine with files to copy.
  Cloud backup, its check, sets, merges, recordings, exports, the shared index and a
  show box's `Cache` (with its own pins) stay as they were; so does `local_only`.
  On disk: at its first start the library deletes `.library/sync.json` and
  `.library/sync-incoming/` (one log line), and drops from its index the items whose
  files were never on its machine (one log line with the count). An index written
  before still loads: the fields that went are read past, and an entry kept twice stays
  as two plain entries. The `sync` folder in the cloud remote is left as it is, and the
  backup check passes over it. A Site Manager's site backups leave out an old
  `sync-rclone` folder.

### Fixed
- Node.js binding: `handleUpgrade` joins the client to the engine only once the engine
  has switched protocols; a refused upgrade's answer is passed on and the connection
  ended. (A refused upgrade left the connection joined, so later requests on it reached
  the engine's loopback port past the application's server.)
- Node.js binding: `machines()` right after `setTags()` showed the old tags for up to a
  second; it shows the new ones at once (also after a revoke or a machine's new record).
- A Postgres store's errors carry the server's own words (its message, detail, hint and
  SQLSTATE) instead of "db error", e.g. a role that may not create the schema at
  `migrate`; a failed connection says why. Never the connection URL.
- A start on a store whose files are sealed, with no key given, says a key is needed
  rather than "sealed under another key" (kept for a wrong key).
- The usage of `idn-node update carrier` shows `--state DIR`. (As with `run` and the
  other setup commands, `IDN_STATE_DIR` names the state folder only with `--user`;
  without `--user` or `--state` the command speaks to the service's Node.)
- A library request that carries a field it doesn't know is refused, naming the field
  (`merge: unknown field "ids"`), instead of being answered as if the field were absent.
  Checked for `duplicates`, `merge`, `restore`, `replaced` and `replaced_restore`.
- The Node's log file no longer shows the time twice on every line after the first.

## [v0.4.39-Beta74] — 2026-12-19 (pre-release)

### Added
- Node.js binding (`@adc-industries/idn-site-manager`): an endpoint's store in Postgres.
  `new Endpoint({ …, store: { url, schema?, ca?, migrate? } })` keeps that endpoint's
  tables in the application's database (`schema` defaults to `idn`; one per endpoint)
  instead of the database file in `dataDir`. The addon is now built with the Postgres
  store. Without `store`, nothing changes.
  The package carries the store's SQL (`migrations/postgres/`) for an application that
  runs the migrations itself.
- The state folder's files kept in Postgres (the site CA's private keys among them) can
  be sealed under a key the application gives, so a copy of the database alone doesn't
  give them away: `store: { …, key, keyOld? }` in the Node.js binding (32 bytes as 64 hex
  digits), `idn_store::PgConfig::files_key` in Rust. Rows already there are sealed at the
  next start; a new key beside the old seals them again; the old key alone opens them
  for good. Without the key they were sealed under, the start fails saying so. The
  store's other tables are kept as before. A Site Manager that takes its store from the
  environment has the same in `IDN_STORE_KEY` and `IDN_STORE_KEY_OLD`.
- `idn_store::PgConfig::ca`: the root CA file named by the program (after the URL's
  `sslrootcert`, before `IDN_STORE_CA`); `idn_store::is_postgres_conn` is public.
- `link::server::Config::store_at`: a Site Manager's store named by the program instead of
  the environment.

### Changed
- Dependencies brought up to date: every crate to its newest compatible version, and
  redb 5, str0m 0.26, toml 1.2, x509-parser 0.18, yamux 0.14, x11rb 0.14, bindgen 0.73,
  napi 3.17 (napi-derive 3.8), openpgp-card 0.7.4, rpassword 7.5.5. Site files written by
  earlier versions open as before (redb 5 changes the encoding of table types IDN doesn't
  use). wgpu stays at 30, ashpd at 0.13 and the Windows crates at 0.62/0.61 for now.
- The TLS provider is made in one place (`idn_pin::crypto_provider`).

### Fixed

- Node.js binding: an endpoint closed after an event stream had been opened on it kept
  its database open for as long as the application held the stream object (until it was
  collected), so the same folder could not be opened again in the process. A stream's
  handle no longer keeps its Site Manager running; `ack` and `reject` on a stream whose
  endpoint has closed fail saying the Site Manager has stopped.
- Node.js binding: `restoreSnapshot` is refused for a folder an endpoint in the process
  runs on, whatever its store, and for a folder whose state was moved into Postgres
  (restore the database instead).
- A Site Manager started on a store it opens itself (the binding, a sidecar, a tenant)
  sends the writes of users, machines, tokens and keys to a Postgres store at once, as
  the full Site Manager does, not at the next 30-second sync.
- Two Site Managers in one process no longer share the remembered network-audio pool
  routes or the 200 ms cache of the levels answer.

## [v0.4.38-Beta73] — 2026-12-18 (pre-release)

Crates 0.4.38. Built on v0.4.37-Beta72. One fix for synced sets: a media item taken out
of a set at one campus only now says who took it out and when.

### Fixed

- **A media item taken out of a set here only said nobody did it.** Its `sync_left` row
  had `by` null and the time of the sync pass as `at`; it now carries the caller and
  the time of the `set_items` call. The docs say that `sync_left` lists a thing from
  the pass after its delete.

## [v0.4.37-Beta72] — 2026-12-18 (pre-release)

Crates 0.4.37. Built on v0.4.36-Beta71. IDN is embedded-only: it serves no web pages, and
one executable can carry every helper program but the codec, the Node itself included.
A viewer off-site asks the gateway for a smaller picture or fewer pictures. For synced
sets: when an entry changed and who deleted what, an item taken out of a set at one
campus only, pins by entry kind, and a sync on request. Fixes: a delete for every campus
that could stay local, `gone_at` after a restart, an edit list that came back.

### Removed

- **The last pages.** IDN now serves no web pages at all:
  - The network login form (`/` and `/ui/…` on the switcher's, desk's, IDN Data's and
    display service's network ports) is gone. Log in with `POST /api/v1/login` as
    before; a GET of `/` now answers as any unknown path does. The `idn_web::ui`
    module, `PasswordGate::has_password`, `idn_web::open_browser`,
    `idn_web::open_existing` and `idn_common::html` are gone too; `idn_web::lan::front`
    takes no `login` argument.
  - The Site Manager's screen viewer (`GET /screen`) is gone. `POST
    /api/machines/{fp}/screen` now answers `ws` (the session's WebSocket path with its
    one-time ticket) instead of `url`; the application draws the screen itself. The
    WebSocket's messages are written down in idn-site-manager.md §SM.10.8 and
    docs/MEDIA-API.md.
  - The OBS plugin's settings page and its *Tools → IDN Output…* menu entry are gone.
    The program and preview outputs, their saved settings and the local JSON API on
    127.0.0.1 (`GET /api/v1/state`, `POST /api/v1/settings`) stay; the state's `url`
    is now `api`. The plugin's own UI can call `panel::state()` and
    `panel::change_settings()` from Rust.

### Fixed

- **`gone_at` was empty after a restart** until something of the sync changed. What the
  sync kept is now told to the library at its first pass.
- **A delete for every campus could stay local** when a sync pass ran during or right
  after it. The mark is now made with the delete, and a pass forgets only what it sent.
- **`everywhere` was ignored** on `{"op": "delete", "everywhere": true}` through `local`
  and on `set_entry_delete` with `with_items`.
- **Site media that can't start says why.** A gateway that ended at every start (a Site
  Manager's machine with no site identity, for one) showed no error in the remote-access
  status between its starts. The error now stays until the gateway is up, and carries
  the gateway's own last line.
- **An edit list deleted on a mirror just before the Node stopped came back.** The
  library was not told before the stop, and the next mirror in the folder took the list
  from the library again. A list taken away here is now remembered across the stop: it
  is not taken back, and the library is told at the first chance.
- **A local edit list made just after another machine made one of that name in the
  library.** `edit_open {name, store}` on a recording mirrored from the site's library
  made its list from what this machine knew, which could be up to 10 s old: a list of
  the same name made on another machine in that time got a twin. The desk now asks
  first (through its IDN Node, which asks the library's machine at once): the list is
  found when the library has it, the open is refused with "the edit list NAME is open
  on MACHINE" when another machine has it open, and the name is held for this machine
  when nobody has (for 2 s, unless it is open by then), so two machines making one
  name in the same moment make one list.
  A list opened, made or let go is told to the library within 50 ms (was up to 1 s),
  and a list just made is sent at once (was within 10 s). An open with no `store` asks
  too, so a list made elsewhere a moment ago opens without a wait. No answer from
  the Node in 5 s: refused ("the library was not asked in time …; try again").
- **The cloud speed cap is the machine's, whatever programs send.** A Site Manager's
  backup and a Node's backup and library sync in two programs on one machine each took
  the plan's whole limit, and a check of the copies ("verify") took it once more: up to
  twice or three times the cap. The programs now tell each other how many transfers
  they have under way (loopback TCP 29228) and each takes its part, the check too;
  `IDN_CLOUD_SPEED_SHARE=off` keeps a program to itself. `idn_cloud::machine::Machine`,
  `Speed::on(limit, machine)`.
- The desk's usage text named `idn-mixer --offline`; it is `idn mixer --offline`.
- **`edit_open` with `store: "local"` for a library list another machine has open**
  said where it is stored; it says "the edit list NAME is open on MACHINE".

### Added

- **A viewer off-site asks the gateway for less.** On the site's media over the link a
  viewer can ask for a source no larger than a size and with one picture in N (`want`,
  idn-link.md §L.4.7; `site_media::Viewer::ask`, answered by `ViewerEvent::Serving`).
  The gateway asks the real source for no more, scales a larger picture down and drops
  the other pictures before its encoder. A source that crosses as it came (NDI|HX) can't
  be changed, and the answer says so (`fixed`). The hello says who answers (`want`); an
  older gateway is never asked. The Android display asks off-site as it does on the
  site's network: no more than its screen, and its decode limit's steps
  (`Offsite::watch` takes what to ask for from the first picture).
- **Two examples.** `media/idn-cli/examples/helper_host.rs`: one program that carries
  the helpers and runs a Node (docs/HOSTING.md §6). `core/idn-link/examples/site_viewer.rs`:
  a machine off-site that joins by token, receives one of the site's sources over the
  link and asks for it smaller or with fewer pictures.

- **Helpers as calls: one executable can carry them all.** Every helper program but
  `idn-codec` has its whole program as a library call, and a host program can have IDN
  start them from its own executable: `idn_common::paths::set_helper_program(program,
  before)` makes every helper start as `program before… NAME arguments…`, and the host
  runs the call for `NAME`: `idn_plugin_host::main_with`, `idn_node::session_program::
  main_with`, `idn_switcher::program::main_with`, `idn_display::main_with`,
  `idn_aoip::main_with` (arguments without the program's name) and `idn_cli::main_at(n)`
  for `idn`. A helper is still a process of its own (a plugin that crashes takes down
  the plugin host, never the desk); the helpers hand the setting on to those they start
  (`IDN_HELPER_PROGRAM`, `IDN_HELPER_ARGS`). With nothing set, the programs are found by
  name as before. `idn-display`, `idn-aoip` and `idn` (crate `idn-cli`) are now a
  library and a thin program each. docs/HOSTING.md section 6.
- **The Node program is a call too.** `idn_node::program::main_at(before)` is the whole
  `idn-node` program (its service with `run` or `service`, its commands, the SQL
  module's worker, the polkit check), and `idn-node` joins `paths::HOSTED`. With a
  helper program set, `service install` registers the host program as the machine's
  service (Linux unit and Windows service), the per-user Node is started from it, and
  the SQL module starts its workers from it. The Linux unit's `ExecStart=` now also
  escapes `$`.
- **The captions worker from the host program.** With a helper program set, the captions
  engine starts its worker from that program first (then as before). The host calls
  `idn_captions::worker::serve_if_asked()` first thing in `main`.
- **A machine's monitors.** `GET /api/machines/{fp}/monitors` on the Site Manager
  (`SiteManager::machine_monitors`) lists the monitors of a machine's desktop
  (`index`, `id`, `name`, `width`, `height`, `primary`), for choosing one before a
  screen session. A machine whose Node can list none answers one stand-in marked
  `"placeholder": true`.
- **When an entry changed, and who deleted what.** Set entries carry `changed`, the
  time they were last made or changed; a pair's `conflict_by` gains `at`. `gone_at`
  says who deleted a thing, whether the delete was for every campus, and why it is
  kept here (`kept`). `sync_left` entries gain `by` and `everywhere`, and its answer
  gains `deleted`: what sync deleted here, the last 500, kept through a restart
  (`LibraryServer::sync_deleted`). Delete records sent between campuses carry `by` and
  `at`.
- **Pins by entry kind.** `idn.library.pins` takes `"kinds": {SET: [kinds]}` to keep
  only the files of a set's entries of those kinds (in the sets under it too), not its
  media items. `{"holder", "how": "list"}` reads a holder's pins (`Library::pinned`,
  `LibraryServer::pinned`). `pins(...)` gains a `kinds` argument.
- **Sync now, and what is still to send.** `idn.library.sync_now {"wait_s"?}`
  (`Library::sync_now`, `LibraryServer::sync_now`, local op `sync_now`) runs an index
  pass and a files pass at once and answers the sync's state after them. `sync {}`
  gains per set `passes`, `to_send` and `pending`.
- **An entry with a file from a path, for the library's host program.**
  `LibraryServer::set_entry_make_from(request, path)` and `set_entry_change_from(request,
  path)`: a set entry made or changed with the file at a path on the library's machine
  as its content, of any size, in one call and one journal record (it took
  `import` then `set_entry_make`). The file is copied in and stays where it is.
- `OfflineConfig::mirror` and `idn mixer --offline DIR --mirror` (the IDN Node starts
  its offline desk so on a mirror): the recording's folder is a mirror a Node keeps.
  `idn_library::recording::{ask, ask_waiting, ask_done, asked}` and `edit.NAME.ask`,
  the desk's question to that Node (never listed, sent, synced or backed up).

### Changed

- **Programs a host doesn't carry stay programs.** With a helper program set
  (`set_helper_program`), `idn-codec` was started through the host too, which doesn't
  know it. `paths::helper` now gives the host only for the helpers in `paths::HOSTED`;
  only `idn-codec` stays a program of its own. docs/WINDOWS-COMPONENTS.md says what an
  integrator builds, signs and installs.
- **The same change made to an entry at two campuses is no longer a pair.**
- **`everywhere` marks only the synced sets that hold the thing.** On a thing in no
  synced set it is accepted and does nothing.
- **Moving synced sets.** A set moved at two campuses at once ends up listed under one
  parent at both. `set_change` refuses to move a synced top-level set under another
  set, or a set of a synced tree out of that tree.
- **Taking a media item out of a synced set stays at its campus where deletes do.** On a
  set whose deletes stay local, `set_items` with `"how": "remove"` (or a `set` that
  leaves an item out) used to take the item out of the set at every campus. It is now
  out at this campus only: the others keep it in the set where it stands, and the item
  itself stays shared. `"everywhere": true` on the call takes it out at every campus
  as before. `sync_left` lists it (`"what": "set_item"`, with `"set"` and `"item"`),
  and `rejoin` with that id, or adding the item to the set again, ends it.

## [v0.4.36-Beta71] — 2026-12-17 (pre-release)

Crates 0.4.36. Built on v0.4.35-Beta70. A release now carries the libraries only: the
programs are built by the application that carries them. A Node's settings and report
over the link, and the host's own calls for them. Android displays ask for no more than
the screen and step down when the decoder falls behind; a receiver can ask for one
picture in N as a proper stream. For synced sets: when sync last happened, files let go
on request, a stalled upload resumed, a set changed elsewhere told as what changed.
Fixes: a merge of duplicates now reaches the other campuses, a choice made at once
settles at both, and the cloud speed cap holds for transfers under way and is shared.

### Added

- **Let go of local copies on request.** On an on-demand library,
  `idn.library.sync_let_go {"ids"?, "set"?}` (`Library::sync_let_go`,
  `LibraryServer::sync_let_go`, local op `sync_let_go`) deletes this machine's files of
  those synced items (neither given: every synced item); each stays listed as
  `not_local` and comes back when pinned or fetched. Pinned, asked-for, held, arriving
  items and those the shared place hasn't got are kept. Answers `{"files", "bytes",
  "kept"}`; refused to a viewer and on a library that keeps a full copy.
- **When sync last happened.** `sync {}` gives each synced set `last_pass` (when this
  campus last finished a pass of it) and each other campus `last_news` (when something
  new from it was last read here) and `last_seen` (when it was last at the shared place,
  by its own clock, written at most every 15 minutes). Unix ms; `last_news` is kept
  through a restart, the others are not.
- **Stem file names.** Each stem in the track player's `tracks` answer and in the
  player's state carries `file`, its WAV in the track's folder.
- **A TV's sound from its sound bar or receiver.** `idn_cec::audio`, `mute` and
  `Tv::watch` ask the Audio System (logical address 5) too where the TV refuses or
  doesn't answer; a `Tv` asks whichever answered last first. `Audio` gains `from: Tv |
  AudioSystem` (`AudioFrom`). Two asks not answered hold about two seconds.

- **A machine's settings over the link.** `GET machine_settings` and `copy_settings` read
  a machine on the link alone (link request `idn.node_report`, answered with its
  report; 5 s); `Authority::node_report_now`.
- **The host reads and writes its Node's settings.** `Handle::settings()` and
  `Handle::set_document(json)`: the Node's keys of `node.toml`, secrets left out, as
  `GET /settings` / `PUT /settings/node`.
- **Own Site Manager at start.** `host::Config::own_site_manager`;
  `host::device_spki_hex(&place)` and `Handle::device_spki_hex()`.
- **Stream class answered.** A class change on a stream's WebSocket is answered
  `{"class", "at"}`; another text message `{"error": "class: realtime, normal or bulk"}`.
- **Whose change the second of a pair holds.** The second of two set entries kept twice
  answers `"conflict_by": {"campus", "name"}` (also in the feed's `conflicts`): the
  campus whose change it holds, the same at every campus. A pair made before has none.
- **The picture rate changes live.** `Input::set_picture_every(Some(n))` (`None`: every
  picture) asks an IDN source for one picture in N without reconnecting
  (`<x_idn_every n="…"/>`, §E.16.2), as `set_max_size` does for the size.
- **Android display: the decoder kept within what it manages.** The sender is asked for
  no more than the screen's size; under `IdnConfig.decodeLimit` `auto` (default) a device
  that can't keep up steps down 2160p60 → 2160p30 → 1080p60 → 1080p30, remembered per
  decoder and codec in `stateDir/decode.json` until a system update or
  `IdnDisplay.resetDecodeLimit()`. `none` or a fixed limit (`2160p30`) instead; the
  screen's `decode_limit` setting, when the site sets one, wins. Status:
  `stats.decode_limit {limit, why, since}`. docs/ANDROID.md, "Keeping up".

### Changed

- **A release carries libraries.** Its assets are the napi tarball, the two Android
  libraries and `SHA256SUMS`: the zips of built programs are no longer attached. An
  application builds the programs it carries from the tagged source
  (docs/WINDOWS-COMPONENTS.md, docs/LINUX-COMPONENTS.md).
- `device_health`'s `update_managed_by` for a machine on the link alone: its link
  record's carrier.
- **`sync_place` names the campuses.** Each set's `campuses` is now a list `[{"id",
  "name", "here"?}]` (this campus marked `"here": true`; `name` `null` until a campus has
  said it) instead of a count.
- **A set changed by another campus says what changed.** Before its `{"what":
  "synced"}`, the feed now carries the same `entries` (`added`, `removed`, `changed`,
  `conflicts`) and `layout` (`moved`, `ordered`, `folders`) events a change made here
  does, so a program keeping a large set by the events need not read it whole again. A
  set new here still says `{"what": "made"}` alone.
- **`set_entry_choose` takes `"first"` or `"second"`.** The first of a pair holds the
  change of the campus with the lower id, the second the other's; `"theirs"` and
  `"mine"` are still taken, as the first and the second.
- **`replaced.by` from another campus names it.** A list's order dropped by another
  campus's newer one says `"by": {"campus", "name"}` (the campus's id, and its name or
  `null`) instead of the name alone.
- **One picture in N from a shared encoder is a proper stream.** A receiver of H.264,
  HEVC or AV1 asking for one picture in N (`x_idn_every`) gets an encoder running at that
  rate, shared by receivers asking the same, the pictures between dropped before it
  (§E.18.3); it used to get every picture. Receivers that ask for nothing are unchanged.
  A size asked for that doesn't make the picture smaller shares the full picture's
  encoder instead of starting one of its own.
- **Opening an edit list no longer makes one.** `edit_open {name}` with no `store` opens
  the list where it is kept, and a name the recording hasn't is refused ("name: the
  recording has no edit list NAME (give store to make one)"); `edit_open {name, store:
  "local" | "library"}` makes one. A name another machine has open is refused with
  `"store": "local"` too, and a local list of a name stored with the recording is
  refused as before, so a list another machine made a moment ago, not yet in this
  machine's mirror, is never shadowed by an empty one of its name. The answer and event
  `edit_opened` carry `"made": true` when the list was made. `Console::edit_open` opens
  only; `edit_open_in` with a store makes, and says whether it did.
  `OfflineConfig::edit` / `--edit NAME` opens one and makes none: on a name the recording
  hasn't, the desk starts with no list open and says so in its log.
- **A TV muted to a wanted state when nothing says its sound.** Where neither the TV nor
  its Audio System says the sound, `idn_cec::mute(Some(true | false))` presses the
  remote's Mute Function or Restore Volume Function key (which set the state) instead of
  refusing; where the sound is said, the mute key goes to whoever said it.

- **A set entry that arrives kept twice is told as the others.** The event for an entry
  arriving from another campus as the second of two gave `added` and `conflicts` as
  bare ids; they are `[{"id", "rev"}]` and `[{"id", "conflict_of"}]` as in every
  entries event.
- **A Node beside its host's Site Manager stays with it.** With a Site Manager the host
  runs beside the Node, leaving, switching, the auto-switch and token joins are refused
  while its site is active, and no site found on the network is joined meanwhile.
- **A choice made at once settles the pair at both campuses.** Choosing between two set
  entries kept twice before the pair had reached the other campus left the second at
  both; the choice now holds, also where deletes stay local.
- **A merge reaches the other campuses.** An item merged into another in a synced set
  stayed an item at the other campuses (the merge was passed over there); it now goes
  into their trash and its id answers as the kept item's.
- **Two campuses choosing an item's version at once end the same.** Each keeping its own
  (or each taking the other's) left the two campuses swapped and unflagged; the choice of
  the campus with the lower id now holds at both, told there as `chosen` with `"by"`. A
  choice keeping this campus's version also settles the choice waiting at the other.
- **A Node program's request or answer over 1 MiB is answered.** The Node used to close
  the program's connection without a word; it now answers `<error code="bad"
  text="request over 1 MiB"/>` or `<error code="failed" text="answer over 1 MiB"/>` for
  that request, logs it, and goes on. An event over the limit is left out and logged.
- **An upload whose push stalled goes on.** Uploading the same file into the same folder
  again from the same machine within 15 minutes now goes on from the bytes the library
  holds after a push that stalled (no byte for a minute), as it already did after a cut.
  When `Library::upload` gives up, its error says so.
- **The cloud backup's speed cap holds for what is under way, and is shared.** A change
  of the plan's `limit` is given to the running rclones at once (`core/bwlimit`), a file
  on its way included, instead of the library's sync starting a new rclone beside the
  old one (which went on at the old speed) and the copy starting again. On each machine
  the copy and the library's sync share the cap: while both send or fetch, each takes
  half. A new remote or folder for the sync stops the old rclone with what it was
  sending. `idn_cloud::Speed`, `Backup::start_sharing`, `SyncKeeper::speed`,
  `Rclone::set_limit` / `halt`, `backup::start_key`.
- **A library's cloud copy leaves out its uploads folder.** `.library/uploads/` (a
  file put there for an import, still being written) is no longer copied; the copy used
  to fail on a file gone by the time it was read.

## [v0.4.35-Beta70] — 2026-12-17 (pre-release)

Crates 0.4.35. Built on v0.4.34-Beta69. Sets between campuses: deletes stay at their
campus unless asked for every campus, sets merge by the thing, a large set goes in
parts and a change to it as what changed, and is saved by what changed. New bytes for a
library item. An edit list open on one machine is that machine's while it is open. One
fix for sets over about 10 000 entries, which did not reach the other campuses.

### Added

- **New bytes for a library item.** `idn.library.replace` (`Library::replace`,
  `replace_bytes`) gives an item new bytes, inline up to 4 MB or pushed as an upload,
  keeping its id, name, place, title, tags, sets, entries and data; a stale `rev` is
  refused as `changed_elsewhere`. The old bytes stay as a version for the trash's days
  (`replaced`, `replaced_restore`).
- **A set entry and its file in one call.** `set_entry_make` and `set_entry_change` take
  `"content"` (inline base64, written with the entry as one record, or a size to push);
  a pushed entry appears only once its file is in. `set_entry_delete {"with_items":
  true}` also trashes the items no other entry or set holds.
- **Set entries by id.** `set_entries {"ids"}` (up to 1 000, of any sets) answers each
  with its set and folder, and the ids not found or not visible as `missing`
  (`Library::set_entries_by_id`).
- **Sets in brief.** `sets {"brief": true}` answers sets without what they hold, with
  `counts` of items, entries, folders and entries by kind (`Library::sets_brief`,
  `set_brief`).
- **Folder data.** A set's folder carries a program's JSON `data` (as an entry's limits);
  `set_folder_make` and `set_folder_change` take it, `null` removes it.
- **An entry kept twice, settled.** `set_entry_choose {"set", "id", "take": "theirs" |
  "mine"}` keeps one content under the first entry's id, removes the second, and keeps
  the other content as a version that `replaced_restore` gives back. On the feed as
  `chosen`.
- **Deletes that stay at their campus.** `idn.library.sync {"set", "deletes":
  "local"|"travel"}`, `local` for a set newly synced: an item, a set under the synced
  one or a set entry deleted at another campus stays here, and one deleted here is
  deleted nowhere else (either campus having `local` is enough). What stays answers
  `gone_at` (which campuses no longer have it); bytes that were only at the campus that
  deleted them show as `unavailable`, not `failed`. What a campus deleted does not come
  back by itself: restoring it from the trash or `sync {"rejoin": [ids]}` takes it
  again, and `idn.library.sync_left` lists it. `sync {}` says `deletes`, `left`,
  `gone_elsewhere`, `unavailable` per set.
- **A folder deleted stays at the other campuses** when deletes stay local: with what it
  holds there, what it held a level up here; `rejoin` brings it back, `sync_left` lists
  it.
- **A delete for every campus.** `"everywhere": true` on `delete`, `set_delete`,
  `set_entry_delete` and `set_folder_delete` makes that one delete travel whatever the
  campus's `deletes`. Per synced set a campus accepts those (into its trash; the
  default) or refuses them: `sync {"set", "everywhere": "accept"|"refuse"}`. Event
  `deleted_elsewhere` names the campus a delete came from. An item changed or held in
  use where it arrives stays there, and so does an entry whose item is held in use
  there, with the folders it is in.
- **A large set between campuses goes by what changed**: one entry's change in a set of
  50,000 is a few hundred bytes in the place, not the whole set again.
- **A set under a synced set left out.** `sync {"set": CHILD, "mode": "off"|"with"}`:
  nothing of that set, or of the sets under it, is sent or taken at this campus.
- **Catching up on sets.** `set_changes {"since", "set"?}` gives the sets' events since a
  place (the last 20 000 kept in memory), or `reset` when some are gone
  (`Library::set_changes`).
- **Times in a set's layout.** Each entry, folder and media item keeps when it was put in
  its list, each list when its order was given, each folder when it changed;
  `layout_at` is the newest of them. A set kept by an earlier release loads with its
  `layout_at` for all of them.
- **Moving an entry.** `set_entry_change` takes `"folder"` and `"at"`; a move alone does
  not raise the entry's `rev`.

### Changed

- **Sets between campuses merge by the thing.** Which folder an entry, folder or media
  item is in is no longer part of a layout that holds whole: each is where it was put
  last, at whichever campus, and each list's order is the one given last. A move into a
  folder at one campus holds through a newer order from another. `replaced` on the
  `layout` event names the one list (`folder`) whose order was dropped.
- **New bytes between campuses keep the old.** An item's new bytes arriving from another
  campus keep the bytes it had here as a version, as a replace made here does.
- **Set events.** Every `set_changed` names its `set`, `rev` and `seq`. Entries events
  give `added` and `changed` as `[{"id", "rev"}]` and `conflicts` as `[{"id",
  "conflict_of"}]`; layout events give `moved`, `ordered`, `folders` (`added`,
  `changed`, `removed`) and `replaced`. More than 1 000 ids are split over several
  events, all but the last with `"more": true`.
- **A change to a large set is saved by what changed.** One entry made, changed, moved
  or deleted writes that entry and the lists it touched, not the set: about 1 ms for a
  set of 50 000 entries (it was about 270 ms). An index saved by an older build loads
  as before.
- **Synced sets as agreed are not looked through at every step.** A large set with
  nothing changed since it was last agreed costs a comparison, not a full pass.
- **A campus's sync state holds a large set once.** The earlier states it keeps of a
  set are written as what differs from the agreed one: 9 MB for a set of 50 000 entries,
  where it was 27 MB. A state file of before is read as it is.
- **Folders answer `gone_at`.** A folder another campus deleted and this one keeps
  answers `gone_at`, as an item, set or entry does.
- **Layout replaced.** `set_layout`'s `replaced` names the list (`folder`) whose newer
  order it replaced; a move alone replaces nothing.
- **Entries name their folder.** Set entries are answered with the `folder` they are in.
- **Folder change.** `set_folder_change` no longer needs a name;
  `Library::set_folder_change(set, id, change)` takes `{"name"?, "data"?, "holder"?}`.

### Fixed

- **A set of very many entries syncs.** A set whose record was over 1 MiB (about 10,000
  entries) was never sent to the other campuses, with one line in the log and the
  sending campus taking it as sent. Such a record now goes in parts and is put together
  where it is read; a set of 50,000 entries in 2,000 folders arrives whole.
- **No dropout when a lane's level is set right in steady sound.** A lane playing early
  by a millisecond or more with no quiet stretch to use got that much silence put in
  front of its sound after 5 s: a short gap on every channel of that sender, counted
  nowhere. The front is now played twice, crossfaded, so steady sound stays sound.
- **A library edit list is one machine's while it is open.** A list kept with a recording
  in the library could be opened on two machines at once, and the last one to send its
  copy won without a word. The library now keeps who has each list open
  (`idn.library.recording_hold`); on every other machine `edit_open`, `edit_rename`,
  `edit_delete` and `edit_store` of it are refused ("the edit list NAME is open on
  MACHINE") and nothing of it is sent. Two machines opening one at the same moment: the
  later one's is closed again (event `edit_opened` with `closed` and `held_by`). A list
  not open on a machine follows the library's copy. A copy made from an older one than
  the library has is refused by the library (`"was"` on `recording_put`) and kept on its
  machine as a list of its own, `NAME-kept`, never written over the newer one.
- **No access key in the log from rclone's own lines.** The lines the cloud backup's
  rclone (and the library sync's) writes to its error output, and the last line kept
  for an error, are hidden like its answers: an access key ID or secret it was given,
  or one inline in a connection string, shows as `***` in the Node's log file
  (`ChildSpec::mask`).
- **Clip editing and mix versions.** A control being touched while a ripple moves the
  timeline moves with it, as the moves already written do. An export made without an
  edit list, or through another list than the one open, reads the recorded moves through
  the list it names. A mix version made on a list that is then deleted names no list
  (`edit_delete` answers `{"versions": n}`, how many). An undo of a step that closed a
  gap puts the mix versions' lines back where they were, not at the cut.
- **Docs.** A time-stretched region plays (the API notes and the mixer's README still
  said it was silent).
- **No click at the edges of a time-stretched region.** Its stretcher started cold on the
  region's first sample and was fed silence past its last, so the sound came out late at
  one edge (a few ms of near silence, then a step) and stopped short at the other, by an
  amount that went with the speed, and the fades missed it. The stretcher now starts a
  little ahead, its first output dropped, and is fed past the region's edges the
  region's own first and last samples repeated (a track's region and a span stretched on
  every lane alike; never the recording around it, so nothing cut away comes back): the
  region's sound runs from its first sample to its last, its fades heard in full.
- **`edit_open {name, store: "library"}` makes a new list with the recording.** `store`
  was not read and a new list was always made on this machine; it now says where a new
  list is made (`"local"`, the default, or `"library"`), as `mix_open`'s does. For a list
  that exists, a `store` that isn't where it is kept is refused (`edit_store` moves it).
  `Command::EditOpen` has `store`; `Console::edit_open_in` takes it.
- **The push channel no longer drops a client that only listens.** `GET /api/v1/events`
  pinged only after 15 s with nothing else sent, so a busy desk never pinged, a client
  that sends nothing had nothing to answer, and the channel was closed after 45 s. The
  server now pings every 15 s on its own clock (`web::events`); a client need send
  nothing but its pongs, and one that answers nothing for 45 s is let go.

## [v0.4.34-Beta69] — 2026-12-17 (pre-release)

Crates 0.4.34. Built on v0.4.33-Beta68. Clip editing: an offline desk keeps edit lists of
a recording (the recorded files never changed) with undo through restarts, plays, draws
and exports through them, stretches time with the pitch kept, and stores them on its
machine or in the library. A desk lists who is on its OSC port. A TV over HDMI-CEC is a
library crate of its own, with volume and mute. Library sets hold a program's entries
and folders. One security fix: a cloud backup's error could show a remote's access key.

### Security

- **A cloud backup's error could show the remote's access key ID** (never its secret
  key): a store's answer that repeats it ("access key … is not allowed to create
  buckets", for a missing bucket) went as it was into a copy's `last_error`, the
  `cloud_backup_failed` event, a check of the backup and the log. Every error that
  comes back from rclone now has the keys of the remotes rclone was given replaced by
  `***` wherever they stand, and the value after any name that names a key, secret,
  token or password in a repeated connection string or sign-in.

### Added

- **Clip editing:** an offline desk keeps an edit list of the loaded
  recording (`edit.NAME.json`: which part of which track plays where, the recorded files
  never changed), with its history through restarts. Commands `edit {ops, description?,
  rev?, gesture?}` (split, trim, slip, stretch, move, delete, duplicate, insert, set,
  crossfade, timeline and region markers; all done or none; a stale `rev` refused; a
  drag sent as it moves is one undo step), `edit_open`, `edit_get`, `edit_undo`,
  `edit_redo`, `edit_history`, `edit_copy`, `edit_rename`, `edit_delete`
  (`Console::edit_ops`, `edit_open`, …; `Command::Edit`, `EditOpen`, …). A new list is
  kept on this machine only, beside the local mix versions; one kept with the recording
  opens there. The state's `edit`, events `edit_changed` and `edit_opened`, each
  recording's `"edits"` in `GET /api/v1/recordings`, `OfflineConfig::edit` and `idn mixer
  --offline DIR --edit NAME`, and the desk setting `edit_history_max` (500 steps by
  default).
- **Clip editing heard and exported:** with a list open the soundcheck plays its timeline
  (place, length, locate and loops on it), a cut edge with no fade of its own played with
  a short fade (desk setting `edit_cut_fade_ms`, 5 ms by default, 0 to 50). `render`
  exports through the list open (`"edit": false`: as recorded; `"edit": "NAME"`: another
  list), taken as it is when asked for; `from`, `to` and the chapters on the timeline
  (recorded markers where they show, the list's timeline markers, `{"marker": "mN"}`),
  `tracks` each lane as edited; the answer and `export.json` say `edit` and `edit_rev`.
  `GET /api/v1/peaks?…&edit=NAME` (`Console::peaks`' new `edit` argument) answers the
  timeline's waveform data from the recorded peaks, nothing written. Recorded mix moves follow the sound (a channel's
  controls with its track's regions, the others with the cut lane's); a mix version made
  with a list open is on that list's timeline.
- **Time stretch:** `{"op": "stretch", "region", "speed" | "length" | "end"}`, speed 0.5
  to 1.5 with the pitch kept (IDN's own stretcher). A track's stretched region plays
  through a stretcher of its own; one of the cut lane stretches every track through one
  stretcher, so the tracks stay in step. Gains and fades come after the stretcher; a
  stretched region is at least 43 ms long.
- **Edit lists stored in the library or locally:** `edit_store {name, to: "library" |
  "local", replace?}` (`Console::edit_store`, `Command::EditStore`) moves a list with its
  history between this machine and the recording, as `mix_store` moves a mix version
  (refused over one of that name there unless `replace`, the one replaced kept as
  `.bak`); the one open goes on from its new place. Event `edit_stored {recording, name,
  store}`. Nothing goes to the library by itself.
- **One desk edits a list:** a list open is held by its desk (an advisory lock on
  `edit.NAME.lock` beside it, let go with the list or the desk; a desk killed holds
  nothing); another desk of the machine is refused `edit_open`, `edit_rename`,
  `edit_delete` and `edit_store` of it meanwhile.
- **Edit lists on another machine's offline desk:** the Node's mirror of a library
  recording takes its library-stored lists and their histories, and sends back those made,
  changed or taken away there, as it does mix versions; `idn.library.recording_put` takes
  `edit.NAME.json` and `edit.NAME.undo.jsonl` (`recording::edit_file`); a list's lock is
  never listed, read, taken or sent (`recording::edit_lock`). A history over what a
  recording takes (16 MB) is sent as its newest steps that fit; the whole of it stays on
  the machine that made it. A desk's hold on an open list (`edit.NAME.lock`) is left out
  of cloud backups. A renamed list's mix versions follow it.
- **Who is on a desk's OSC port:** `osc_clients {}` (hosted: `Console::osc_clients()`)
  lists each sender the desk listens to (address, port, first and last heard, messages,
  its last address, subscriber, meters, what is left of its subscription, held) and the
  16 refused senders heard last; the desk's state gains `osc {port, clients,
  subscribers}`; event `osc_client` (`joined`, `left`, `subscribed`, `unsubscribed`); desk
  setting `osc_client_keep_s` (300 by default, 10–86 400).
- **`idn-cec`, a library crate** (`core/idn-cec`): a TV over HDMI-CEC for a host program
  as for the display. `adapters()`, `Tv::open` / `open_as`, `on`, `standby`, `power`,
  `volume_up` / `volume_down` (the remote's key, 1–20 steps), `mute` (true, false or the
  other of what it is), `audio`, `watch`. Linux's CEC framework; elsewhere every call
  answers "no HDMI-CEC on this machine". The display's own code moved into it.
- **TV volume on the display service:** the `tv` command takes `volume: "up" | "down"`
  with `steps` (1–20) and `mute: true | false | "toggle"`, beside or without `power` and
  `input`; a screen's `tv` in the state shows `volume` and `muted` where the TV says
  them, and the `tv` event their changes. HDMI-CEC sets no volume to a number, and many
  TVs don't say their volume or mute.
- **Mix versions ripple with the list:** after each step, undo and redo, a ripple moves
  the lines of the mix versions on that list's timeline, in both places they are kept
  (every line from its place on for a ripple of every lane, the lines in a span it closes
  to the cut; a channel's own controls only for a ripple of its track's lane).
- A list opened while its recording was being made has its open-ended regions closed at
  what was recorded when the recording finishes (saved; no step of the history).

- **Sets hold entries and folders** (a program's presentations, playlists): an entry is
  `{id, kind, name, item?, data?, rev}` (`kind` and `data` the program's own; `item` the
  library item that is its content), folders belong to their set (8 deep, 2 000), and a
  layout keeps one ordered list per folder and one for the top, of entries, folders and
  media items alike. `idn.library.set_entries`, `set_entry_make` / `change` / `delete`,
  `set_folder_make` / `change` / `delete`, `set_layout` (`move`, or a list's whole
  `order`); `set_items` takes `folder`; `sets {"kinds"}` filters entries; typed on
  `Library` under the same names. Merges, the trash and kept versions carry them. Feed:
  `set_changed` `entries` (with `conflicts`) and `layout` (with `replaced {at, by}` when
  a newer layout from elsewhere was replaced, or held over this campus's own). Between
  campuses: an entry changed at both is kept twice (`conflict_of`) until either is
  changed or deleted; the newest layout holds whole, and what the other campus made
  meanwhile is put at the end of its folder. A set of media items alone syncs as before.
- A cloud backup that can't reach its remote says so ("no answer within … s (the remote
  can't be reached: check its address and the network)") in place of the system's bare
  error.

### Changed

- `render {"library": …}`, a field no longer read and until now passed over in silence,
  is refused ("library: use store"): `store` says where an export goes.

## [v0.4.33-Beta68] — 2026-12-16 (pre-release)

Crates 0.4.33. Built on v0.4.32-Beta67. An offline desk follows a recording while it is
still being made, on the same machine or another, and keeps its own mix as a version,
stored on its machine or in the library as the operator chooses; a mixdown is written
locally or straight into the library; a Node starts an offline desk before its recording is fetched.
A program serving its own library drives its sync. Two security fixes: a cloud backup's
keys were written into the audit, and a phone went on hearing its in-ear mix for up to
30 s after its token was withdrawn. **If a real storage remote was set on an earlier
build, change its keys.**

### Added

- **Following a recording being made:** an offline desk opens a recording another desk
  is still making (it was refused): it plays and mixes what is there so far, about 1–2 s
  behind, waits at the end of it (`soundcheck.waiting`) and goes on as more arrives,
  reads the recording desk's markers as they change, exports ranges already recorded,
  and carries on as an ordinary offline desk when the recording stops (event
  `recording_finished {recording, seconds}`; nothing is reloaded). The state's
  `soundcheck.following`; `Console::following`. Its mix is kept as a mix version
  (`follow` when none is named, on this machine until it is stored in the library),
  never in the recording desk's files.
- **An offline desk on another machine starts before its recording is fetched:** the Node
  keeps a mirror of the recording (every track in step, by byte ranges) and starts the
  desk once each track has 10 s; the answer's `"mirror": {"done", "size", "following"}`
  tells how far it is. A recording still being made at the library is mirrored as it
  grows and followed. While a finished recording is still being fetched, the desk knows
  its whole length (`soundcheck.seconds_whole`): a locate past what has arrived is taken
  and playing waits there until the fetch reaches it. Mix versions stored in the library
  on the mirror are sent back to the library's copy (`idn.library.recording_put`,
  `Library::recording_put`: only `mix.NAME.jsonl` files, at most 16 MB), and one taken
  away there (stored locally, or deleted) is taken out of it (`"remove": true`,
  `Library::recording_take_out`) and not fetched again; one taken away at the library
  from another machine is removed on the mirror too (kept, and sent back, when it was
  changed there since it was last sent). `idn.library.recording`'s files say `mtime_ms`.

- **Mix versions:** a recording has any number of mixes over its recorded moves, each a
  file `mix.NAME.jsonl` (sets as moves, and `release` lines that give controls back to
  the recorded moves). An offline desk opens one (`mix_open {name, store?}`,
  `OfflineConfig::mix`, `idn mixer --offline DIR --mix NAME`): played over the recorded
  moves, in mixdowns too, and where its touch is written; the recorded moves' file is
  not written for it. `moves` and `moves_set` take `version`; `mix_delete`; the state's
  `moves.version`. Hosted: `Console::{mix_open, mix_version, mix_delete}`; typed:
  `Command::{MixOpen, MixDelete}`; `record::moves::{Version, VersionLine, versions}`.
- **A version is stored locally or in the library, as the operator chooses.** Local: on
  this machine only, in the machine's versions folder (`versions/RECORDING/`;
  `ConsoleConfig::versions`, `OfflineConfig::versions`, the program's state folder by
  default), never in the recording's folder, never sent anywhere. Library: with the
  recording, in its folder (the library's copy, also from a mirror on another machine).
  A new version starts local, and nothing goes to the library by itself. `mix_store
  {recording?, name, to: "library" | "local", replace?}` moves one (`Console::mix_store`,
  `Command::MixStore`; event `mix_stored`), refused over a version of that name already
  there unless `replace` (the one replaced is kept as its `.bak`). The state's
  `moves.store`; `"mixes": [{"name", "store"}]` in `GET /api/v1/recordings`;
  `record::moves::{Store, listing, move_version}`.

- **A library a program serves itself makes its own preview copies:**
  `LibraryServer::make_previews(true)` makes the same copies, by the same rules and
  settings, as IDN Data does for a Node's library: one at a time, stopped when the
  library closes. `ffmpeg` and `ffprobe` come from IDN's programs folder, else the PATH;
  when one is missing the call says which, `preview_maker()` and `space()`'s `previews`
  (`made_here`, `error`) go on saying so, and nothing is attempted until it is there.
  `preview_file(id)` is the copy to serve (with `proxy::file_answer`); `idn.library.proxy`
  from such a library answers `{state, size, height}` (with a link once the host serves links, below). Another machine
  of the site fetches a copy with `Library::proxy_fetch(id, to, progress)` (file id
  `libproxy:<id>`), from any library.
- **A token that joins as waiting:** an enrolment token is an approval: the machine
  that joins with it is a machine of the site at once, with a site certificate, and is
  sent what any machine is (settings, addresses, the cloud backup's plan and sign-in
  when it says it holds something to copy). For a machine not yet trusted, mint the
  token with `"waiting": true` (`POST /api/tokens`; `SiteManager::mint_token_waiting`):
  its join is then only a request. It gets no certificate and nothing else until an
  administrator admits it (`POST /api/tokens/{id}/admit`, `admit_waiting`) or refuses
  it (`…/refuse`, `refuse_waiting`); it asks again every 10 s and joins by itself once
  admitted. `GET /api/tokens` lists `waiting` and `asked`; `SiteManager::waiting()`;
  the machine's link status has `waiting` and `waiting_error`; audit
  `machine.waiting`, `machine.admit`, `machine.refuse`. The site's events tell each
  request once, `join_waiting {token, fingerprint, machine, tags}`, and its end,
  `join_waiting_ended {token, fingerprint, machine, admitted}` (typed:
  `SiteEvent::JoinWaiting`, `SiteEvent::JoinWaitingEnded`; `events`, `events_wait` and
  the push channel), so a host prompts for approval without polling.
- **A mixdown stored locally or in the library:** `render {"store": "local" |
  "library"}` (typed: `Command::Render { store }`; `render::Store`). Local (the default):
  a new folder of the desk's exports folder, on this machine only. Library: a new folder
  of the media library's `Exports/`, written there once (while it is made, in a hidden
  folder the library passes over; nothing is left of a failed or cancelled one), where
  the files are items of their kind. The end says `store`, and for the library
  `library: {folder, items: [{what, file, path}]}`. The desk needs the library's folder
  for it: `ConsoleConfig::library`, `OfflineConfig::library`, `--library DIR` on an
  offline desk too; the Node gives it to its offline desk when the media folder is the
  site's library. Refused at once: `"library"` without one, and `"local"` when the
  exports folder lies inside the library. `Console::library_root()`.
- **What is in the library's `Exports/` stays at its campus**, as recordings do: never
  synced, fetched or pinned elsewhere, whatever set it is in. The catalog's items say
  `local_only` (`Item::local_only`, `Entry::local_only()`, `index::{EXPORTS,
  in_exports}`). A synced set named `Exports` arrives at another campus in
  `Exports (synced)`. A copy that may travel is never merged into one in `Exports/`.
- **A program serving its own library drives its sync:** `LibraryServer::sync_status`,
  `sync_set`, `sync_options`, `sync_in_place`, `pins`, `fetch_here`, `choose` and
  `item_state`, and the `local` ops `sync`, `sync_place`, `pins`, `fetch` and `choose`
  (the same answers and refusals as the site's requests; a set or the sync's options
  only for an administrator). Until now only a request over the site reached them.

- **A recording in the desk's own folder renamed and deleted:** `recording_rename
  {recording, name}` and `recording_delete {recording}` (`Console::recording_rename`,
  `recording_delete`; `Command::RecordingRename`, `RecordingDelete`), refused while it is
  being made, loaded in the soundcheck, moved or having its peaks made. One in the
  library stays the library's to rename and delete.
- **The recordings list says more:** each entry of `GET /api/v1/recordings`
  (`Console::recordings`) has `growing`, `channels` (each track's desk channel, the
  number `peaks` takes, with its name, input, files and size), `bytes`, `format` and
  `start`; the recording being made is listed too.

- **A library a program serves itself makes its own thumbnails:**
  `LibraryServer::make_thumbnails(true)` makes the same thumbnails IDN Data makes for a
  Node's library (a JPEG 320 pixels wide of each video, picture and sound file with a
  cover, in `.library/thumbs/`), one at a time once an item's facts are read, and again
  when its file changes. `idn.library.thumb` from such a library answers it;
  `thumbnail_file(id)` is the file. A missing `ffmpeg` (or `ffprobe`, without a prober)
  is named by the call, by `thumbnail_maker()` and by `space()`'s `thumbnails`
  (`made_here`, `error`); nothing is attempted until it is there.
- **Play links from a library a program serves itself:**
  `LibraryServer::serve_links(listener, base_url)` serves links on a listener the host
  binds, as the IDN Node does for its library: `idn.library.link`,
  `idn.library.recording_link` and `idn.library.proxy` then answer `{url, expires}`
  (`size` too for a recording's file and a preview copy), a 128-bit token good for 12 h,
  `GET` and `HEAD` with byte ranges. It stops when the library closes.
- **An item by its path:** `idn.library.item {"path"}` (`Library::item_at(path)`,
  `LibraryServer::id_at(path)`) answers the item of a file, looking at the folder first
  when the file was put there since the library's last look: how a program gets the
  ids of a mixdown just stored in the library.
- **A recording with a track that never came** opens with that track silent on its
  input (`soundcheck.missing`); a desk following it takes the file in when it comes.
  Exports leave it out and say `missing`.
- A preview copy being made says how far it is: its `proxy` has `size`, the bytes made
  so far.

### Changed (breaking)

- IDN Data's maker of preview copies is `idn_library::proxy::make` (`Copies`,
  `CopyStore`, `make_copy`, `probe`, `can_make`); `make_copy` and `CopyMaker` take a stop
  flag, and `server::room_for` is the room check for uploads and copies. A missing ffmpeg
  is told as "no ffmpeg in IDN's programs folder (…) or on the PATH".
- Files in a library's top-level `Exports/` are no longer synced between campuses, and a
  synced set named `Exports` arrives in `Exports (synced)`.
- `Console::moves` and `Console::moves_set` take a last argument, the mix version
  (`None`: the recorded moves, as before); `Command::Moves` and `Command::MovesSet` have
  the field `version`; `MoveChange` has the field `release` (and its `set` may be absent).
- IDN Data's `library::thumbnail` moved into the library as
  `idn_library::proxy::make::thumbnail(path, kind, duration, to, stop)`, with a stop
  flag. IDN Data's thumbnails are unchanged.
- A Node's offline desk writes its local mixdowns in the Node's state folder
  (`offline-desk/exports`), no longer in the media folder's `Exports`.
- A desk following a recording takes it as ended once its mark is gone or nothing of it
  changed for 10 s (`record::GONE_AFTER`; it was a minute). The Node's mirror does the
  same with the library's listing, and keeps its own mark fresh every 2 s.

### Fixed

- **Security: a cloud backup's sign-in was written in plain into the audit.** Setting the
  backup's remote (`cloud_backup`, `SiteCommand::CloudBackup`, over HTTP or typed) wrote
  an S3 remote's `access_key` and `secret_key`, or an rclone remote's connection string,
  into the Site Manager's audit, and so into its store and the site's backups. Audits
  now leave out every field named as a key or a secret (`*_key`, `*_key_id`, anything
  with `secret`), a storage's connection string (`fs`), and any text with a sign-in
  among its options. The remote itself was always kept sealed. **Lines already written
  stay in the audit:** change the storage's keys if a real remote was set on an earlier
  build.
- **Security: a phone went on hearing its in-ear mix for up to 30 s after its token was
  withdrawn.** The desk checked a listening phone's token again only every 30 s. It is
  now checked at each of the phone's keepalives and every 2 s: a phone whose token is
  withdrawn, revoked or expired stops getting the flow within about 1 s (2.1 s at most),
  leaves the state's `iem.phones`, and is told at once (TOKEN_REFUSED); its keepalives
  get the same answer. `iem_phone_dropped` has the field `error` (why, for `reason`
  `token`). The in-ear receiver (Android too) then says `session: false` with the
  error, empties its buffer and plays nothing, a multicast copy included, until a fresh
  token is taken (`set_token`). The docs' "at most 16" in-ear mixes is 64, as built.
- **A token issued right after a withdrawal was refused for its whole life.** A user's
  tokens are withdrawn up to a whole second, and a token issued in that same second was
  stamped before it. A token issued within 2 s after a withdrawal is now stamped at the
  withdrawal's second, so it holds.
- **Talkback's in-ear mixes are given whole.** `talkback {iem_mixes}` merged a given list
  into the one before, entry by entry, so a shorter or empty list changed little or
  nothing. The list given now replaces the one before; an empty list, or `"all"`, is
  every mix. The typed `Command::Talkback` takes `"all"` too.
- A soundcheck of the recording the desk is still making answered "failed to fill whole
  buffer"; it now says the recording is still being recorded by this desk.
- A preview copy being made is stopped at once when IDN Data or the library stops (it
  ran on), and made again at the next start.
- **On Windows a Node that was killed left its offline desk running,** holding its
  ports. The desk is now in the Node's job and ends with it however the Node ends.
- **A library's links named the machine's own loopback address on a network with no
  default route** (a closed network), so another machine asking for a link
  (`idn.library.link`, a recording's files, a preview copy) connected to itself. With no
  route out, a link now names the machine's first network that is up; the Node's
  `interface` setting still decides when it is set.
- The library's sync status (`idn.library.sync`, `LibraryServer::sync_status`) says
  `on_demand`.
- **A font added by import, upload or sync had no names.** Its family, style and weight
  were only read for a font found in the folder; `idn.library.fonts` and the item's
  `font` stayed empty for one added with `LibraryServer::import`, an upload, or a fetch
  from another campus. They are read at once now, and a font added on an earlier build gets
  them shortly after the library opens.
- An offline desk no longer leaves a TCP port of IDN's media range open to the network:
  its own output, which is announced nowhere and never sent to, now listens on the
  loopback address only. For a program's own such outputs: `PublisherConfig::local_only`
  (`Sender::start_on`).
- A desk following a recording whose desk was killed did not play the last second or
  so, nor did exports made later: the final lengths now come from the files' sizes.
- An offline desk on another machine never started when the recording named a track
  that never reached the library: such a track is waited for 20 s at most once the
  others are ready (not at all for a finished recording), then the desk starts without
  it, and the answer's `missing` names it.
- An offline desk on another machine started in the first seconds of the fetch did not
  know the recording's whole length for up to 20 s, so a place past what was fetched
  was not waited at.
- A library a program serves itself kept a video whose `ffprobe` ran out of time as an
  item without details for good: it is now probed again after 20 s, then after longer
  waits up to 10 minutes.
- An `ffmpeg` making a preview copy outlived a host killed mid-copy. Every `ffmpeg` and
  `ffprobe` the library starts now ends with the program that started it.
- **A recording whose desk was killed is put right where it lies.** Once nothing of it
  changed for a minute, each track's WAV header is rewritten to what the file holds and
  the mark that it is being made is removed (`idn_library::recording::finish_abandoned`):
  by the library for its `Recordings/`, and by a live desk when it opens one of its own.
  Copies made after that are read right by any program.
- `idn-node join --token` with a waiting token says that it waits, not that it joined.
- A preview copy deleted or cut short while its library was closed stayed listed as
  ready and was never made again (a Node's library and one a program serves itself).
  Copies are now checked at start and every 20 s, and when one is asked for: one that
  is gone is no longer listed as ready, and is made again.
- `idn-node status` shows a token join that waits for an administrator to admit the
  machine, and why it ended when refused (the status has `<join_wait state error
  site/>`); the Node's log says once when the wait starts, when the machine is
  admitted, and when it is refused.
- `idn-node status` said "authority not reachable right now" for a site joined by token
  and reached over the site link; it now says the authority is reached over the link.
- A library a program serves without play links answered a request for one as if it
  were no library; it now refuses with "this library serves no play links"
  (`server::NO_LINKS`, `LibraryServer::answer`).
- An offline desk asked for on another machine (`<offline_desk to="…"/>`) was refused
  when the machine named was the one asked; it now starts its own.

## [v0.4.32-Beta67] — 2026-12-15 (pre-release)

Crates 0.4.32. Built on v0.4.31-Beta66: recording and studio work on the sound desk.
Recordings keep markers, the desk's settings, waveform data and every desk change made
while they were recorded (mix moves), and are items of the media library. A track player
plays set lists of stems. An offline desk plays a recording through the desk again, on
this machine or one a Node starts it on, and exports mixes, stems and tracks faster than
real time as WAV, MP3, Opus or FLAC to a loudness target. The soundcheck loops a section
at another speed with the pitch kept. The OBS plugin's host-neutral parts are a crate
(`idn-plugin-kit`) with `idn-obs` as the example on it. The library's sync between
campuses leaves files over a size limit to be fetched when asked for.

### Added

- **Soundcheck section loop:** `soundcheck_loop {from, to, speed, on}` loops a section of
  the soundcheck's recording (seconds or `{"marker": id}`) at 0.5–1.5× with the pitch
  kept, every track through one time-stretcher on one timeline. Turns are sample-exact
  in recording time with a 5 ms crossfade; at 1× the recording passes bit-exact; the same
  section sent again changes the speed, `on: false` lets it go (on at 1× past its end),
  each heard within about 50 ms. The state's `soundcheck.position` stays in recording
  time and `soundcheck.section` shows the loop. Hosted: `Console::soundcheck_loop`,
  `Transport::Section` / `Transport::Release`; typed: `Command::SoundcheckLoop`.
- **An offline desk on a chosen machine.** A Node starts the offline desk on a recording
  as its own process and gives its address and a key for its API: `Handle::offline_desk`
  / `Handle::offline_desk_on(machine, …)`, the Node request `<offline_desk json="…"
  [to="MACHINE"]/>`, and `idn.desk.offline` between the site's machines. A recording the
  machine doesn't hold is fetched from the site's library first. One per machine; ports
  29226 (loopback) and 29227 (network). `idn mixer --offline` now keeps its own state
  folder (`offline` in the desk's, or `--state DIR`) and, in a site, takes the site's
  tokens on its network port.
- **Offline desk:** a second desk that plays a recording through its channels on the
  settings saved with it, for mixing a service again and for exports
  (`Console::start_offline`, `idn mixer --offline <recording>`). At the recording's own
  rate (each desk now has its own). It has no in-ear flow and no output of its own on
  the network; endpoints are added to it on purpose, on the main mix or a mix bus
  (`endpoint_add {name, bus}`), and nothing takes them in by itself.
- **Exports:** `render` on an offline desk runs a range of a recording through the desk
  faster than real time and writes the main mix, mix buses, stems and the tracks in one
  pass, as WAV (float or 24-bit), MP3, Opus or FLAC, with a loudness target (one gain,
  a limiter only where the true peak needs it), fades, tags and the markers as chapters.
  `GET /api/v1/render`, `render_cancel`, events `render_done` / `render_failed`.
- **Mix moves:** every change of the desk's settings while it records is written beside
  the recording in `moves.jsonl` (one JSON merge patch a line, at its sample; at most one
  line a control in 10 ms; synced about once a second). An offline desk plays them back
  as the soundcheck plays and in exports (`moves_play`), leaves channels or controls to
  the hand (`moves_ignore`), and writes changes made by hand into them (`moves_record`,
  "touch"). `moves` reads them, `moves_set` adds or replaces them; the state's `moves`,
  `GET /api/v1/recordings`' `"moves"`, event `moves_failed`. Hosted: `Console::{moves,
  moves_set, moves_play, moves_record, moves_ignore, moves_state}`; typed:
  `Command::{Moves, MovesSet, MovesPlay, MovesRecord, MovesIgnore}`; `record::moves`.
- **Endpoints by bus:** `endpoint_add` / `endpoint` take `bus: "main" | n` in place of
  `outputs`.

- `media/idn-plugin-kit` (MIT OR Apache-2.0): the framework under a host application's
  IDN plugin, with no host's API in it: `SourceSide` (receive a source, hand its pictures
  and sound to the host's `SourceSink`, tally back), `OutputSide` (send what the host
  renders, its clock mapped to IDN timestamps), `RoutedSide` (a routable receiver on the
  IDN Node), the settings with their keys and defaults, and the network setup.
  `media/idn-obs` is now a thin example on it (only libobs's calls, registration,
  properties and OBS's structs turned into the kit's), which an application renames
  (`names` in its `src/lib.rs`) and ships as its own. The IDN Source's HDR setting
  that hands HDR frames to OBS is now saved as `host` (was `obs`).
- Media library: a size limit on the sync between campuses, `sync_max_mb` (default
  1024 MB, `0` no limit; administrators: `idn.library.settings`,
  `Library::set_sync_max_mb`, IDN Data's `lib_sync_max_mb`; shown in `space`). A file
  over it travels as an entry only: listed `not_local` with `too_big: true`
  (`Item::too_big`) at the other campuses, and fetched there only when pinned or asked
  for. Each campus applies its own limit to what it fetches by itself; the campus that
  has such a file puts it in the shared place only when another campus asks for it
  (idn-extensions.md §E.12.11.4).
- Media library: a desk's multitrack recording in `Recordings/` (a folder with a
  `session.json`) is one item of kind `recording`, its facts in `Item::recording` (rate,
  tracks, length, size, format, markers, start, whether it is still being made); its
  files are not items. Other machines of the campus read it with `Library::recording`,
  `recording_files`, `recording_link` and `recording_fetch` (`idn.library.recording`,
  `idn.library.recording_link`), never a path outside its folder. It is never synced
  between campuses; it goes into the trash and back whole; while being made
  (`idn_library::recording::mark_growing`, `recording.lock`) it can't be deleted or moved
  and the cloud backup leaves it out of that copy (idn-extensions.md §E.12.11.5).
- Sound desk: markers in multitrack recordings (idn-mixer.md §M.13). `record_marker`
  places one while recording, exact to the sample (`ago_ms` for a late press);
  `marker_add`, `marker_set` and `marker_delete` edit any recording's. Each marker has an
  id that is never reused, a name, colour, kind, up to 1 KB of the caller's JSON and who
  placed it. They are kept in `markers.json` (synced at each change) and written into the
  track WAVs' `cue `/`labl` chunks, listed with `recordings` and the state's `record`, and
  announced as `marker_added`/`marker_changed`/`marker_deleted` events. Hosted:
  `Console::record_marker`, `marker_add`, `marker_set`, `marker_delete`, `markers`; typed:
  `Command::RecordMarker` and the rest. Recordings also give `start_site_ns`, the site time
  of their first sample.
- Sound desk: a track player (idn-mixer.md §M.32). It plays a set list of tracks (a
  folder of WAV stems and `track.json` with tempo, time signature and sections, in
  `--tracks DIR`; another rate converted on load) onto the channels `player_patch` gives
  each stem role, in place of their inputs: `player_load`, `player_play`, `player_pause`,
  `player_stop`, `player_next` (no gap), `player_jump` (at the bar line or at once),
  `player_loop` (sample-exact) and `player_count_in` (the desk's click). The state's
  `player`, the push channel's `player` topic and the `player_track`, `player_section`,
  `player_ended` and `player_failed` events follow it; `GET /api/v1/tracks` lists the
  tracks. A channel's new `iem_only` feeds the IEM mixes only, never the main, groups,
  auxes, effects, stream, matrix or a recording. The player and a soundcheck are one at a
  time. Hosted: `Console::player_load` and the rest; typed: `Command::PlayerLoad` and the
  rest.
- Sound desk: recordings keep more (idn-mixer.md §M.34). The desk's settings as a
  recording started and stopped are saved with it (`desk.json`, `desk-end.json`, as a
  snapshot holds them): `recording_desk` reads them, `snapshot_from_recording` saves them
  as a snapshot. Each track gets waveform data as it records (a `.peaks` file: min/max of
  every 256 samples), read with `GET /api/v1/peaks` or `Console::peaks`; `peaks_make`
  makes it for a recording without (`peaks_done`/`peaks_failed` events). Recordings can go
  in the media library's `Recordings/` (`ConsoleConfig::library`, `--library DIR`, else the
  Node's media folder when it is the site's library; `Console::use_library`), marked
  growing while they record; `GET /api/v1/recordings` lists the library's and the desk
  folder's, each with `place` and `peaks`, and `recording_move` moves a finished one
  between them (`recording_moved`/`recording_move_failed`). Typed:
  `Command::RecordingDesk`, `SnapshotFromRecording`, `PeaksMake`, `RecordingMove`.

### Changed (breaking)

- **Sound desk: the sample rate is each desk's own** (an offline desk runs at its
  recording's rate beside a live desk at another). The crate's free functions `rate()`,
  `rate_hz()` and `set_rate()` are gone: `Desk::rate()` / `rate_hz()`, and
  `ConsoleConfig::rate` to choose it. For code that builds a `Desk` itself:
  `Desk::with_block_rate`, `Loudness::at(rate)`, `Plugins::with_rate`; `NetAudio::new`
  takes the rate, its `tick` and `write` no longer do.
- **Media library: files over `sync_max_mb` (default 1024 MB) are no longer copied
  between campuses by themselves** (see Added).
- **Sound desk: `Transport` has the variants `Section` and `Release`, and `Command` the
  new commands' variants:** a `match` on either needs a `_` arm.

### Changed

- Sound desk: the recorder's track format is the desk setting `record_format`,
  `"float32"` (as before, the default) or `"pcm24"`; `session.json` says it.
- Sound desk: new recordings go in the media library's `Recordings/` by default when the
  desk knows a library (`recordings_place`: `"library"`, or `"folder"` for the desk's
  recordings folder as before); without a library, the folder as before.

- `scripts/package.sh --sidecar` is now `--napi` and builds only the napi tarball; the
  sidecar image is no longer built by packaging.

## [v0.4.31-Beta66] — 2026-12-15 (pre-release)

Crates 0.4.31. Built on v0.4.30-Beta65: the sound desk detects feedback on its buses
and can notch it; the media library makes small preview copies of videos for scrubbing;
the display service turns TVs on and off and switches their input over HDMI-CEC; the
site link estimates each machine's bandwidth and can test it; Voice handsets get a talk
switch, reinstating and expiry, with lasting talker ids; in-ear monitoring comes to
Android phones; cloud backup tells people when a copy fails or is overdue and can verify
its copies. Also in this release: the Linux zip ships FFmpeg's programs, and fixes from
the lab checks.

### Added

- Media library: a preview copy of each video item, for scrubbing in a library view
  (idn-extensions.md §E.12.11.1, idn-data.md §D.8). IDN Data makes it on a thread of its
  own, one at a time, at low priority (two threads; `nice` 19, below-normal on Windows):
  H.264 + AAC in MP4 with `faststart`, at most 540 lines (aspect kept, never scaled up),
  about 1500 kbit/s, a keyframe every second, the first sound track as stereo AAC
  128 kbit/s, within 5 minutes + 3 s per second of video. Kept at
  `.library/proxies/HASH.mp4` (the thumbnail's name: it goes with a moved item), made
  again when the file or the settings change, removed with the item. A video no higher
  than a copy and at most about twice its bit rate needs none; pictures and sound get
  none. The catalog's items say `proxy`: `{state: making | ready | failed | none, size,
  height, error}` (`Item::proxy`); an ffmpeg refusal is kept and not tried again until
  the file changes, a time limit or no room tried again after 1 h, doubling to 24 h.
  Served by IDN Data at `GET /api/v1/proxy?id=` and over the site by
  `idn.library.proxy` → a play link (`Library::proxy_link`), both with byte ranges.
  Settings, the library's own: `idn.library.settings {"previews": {"on", "height",
  "kbps"}}` (`Library::set_previews`, administrators; IDN Data's `lib_previews`),
  defaults on, 540, 1500; shown in `space` as `previews`. Library:
  `idn_library::proxy`, `idn_common::cmd::gently`.
- Sound desk: feedback detection on the buses (spec idn-mixer.md §M.31). Each bus strip's
  `feedback` is `off`, `detect` or `notch` (default `detect` on the aux buses, `off`
  elsewhere). A ring (a narrow peak above its neighbours and the spectrum's average, with
  no harmonic family, at one frequency for `persist_ms` and growing) is a `feedback` event
  `{bus, strip, name, hz, level_db, notch_db}` ("feedback at 2.5 kHz on Monitor 2"), the
  same with level `ok` and `over: true` when it ends, and is listed in the state's
  `feedback` and `GET /api/v1/feedback`. In `notch` mode a narrow notch (up to six a bus,
  apart from the bus's EQ) is placed at it and deepened while the ring grows;
  `feedback_clear {bus?|group?|matrix?|fx?}` lifts them. The thresholds and notch depth,
  width and hold are the desk's `feedback` settings (`desk {"feedback": {…}}`), kept with
  the desk, not snapshots; notches are never saved. Analysed off the clock thread.
  Library: `Console::feedback`, `Console::clear_feedback`, `Command::FeedbackClear`,
  `FeedbackPatch`, module `idn_mixer::feedback`.
- Site link: a bandwidth estimate per machine (idn-link.md §L.4.9). The machine list's
  `link.online.bandwidth` has the traffic the link carried up and down over the last
  sample (`up_kbps`, `down_kbps`, kbit/s; up is what the machine sends), its loss each way
  on QUIC (`up_loss_pct`, `down_loss_pct`, %), and `slow` with its reasons (`rtt`,
  `loss`, `test_up`, `test_down`) beside `rtt_ms`; sampled every `IDN_LINK_SAMPLE_S`
  (10 s). A link test on demand (`/api/v1/link_test {fingerprint, need_up_kbps?,
  need_down_kbps?}`, `POST /api/machines/{fp}/link-test`, operators) answers at once and
  sends a bounded burst each way at bulk priority (`IDN_LINK_TEST_MB`, 16 MiB;
  `IDN_LINK_TEST_MS`, 5000 ms), its result in `bandwidth.test` (each way `kbps`,
  `bytes`, `ms`, `limited_by`; `enough`) and a `site_link_tested` event; refused while
  one runs for the machine, two run on the site, or the link carries more than
  `IDN_LINK_TEST_BUSY_KBPS` (2000 kbit/s). What the site needs of a link (`link_need`:
  `up_kbps`, `down_kbps`, `rtt_ms` 500, `loss_pct` 5) is set by `/api/v1/link_need` or
  `PUT /api/site`; a link under it tells `site_link_slow` as it starts and ends, and the
  machine's `attention` lists `site_link_slow`. Library: `idn_link::Link::stats()`,
  module `idn_link::bandwidth`.
- A test site in one call, for a product's own tests: crate `idn-test-site` (take it as a
  `[dev-dependencies]` path dependency). `TestSite::builder(name)` with `nodes(n)`,
  `library(on)`, `library_file`, `https_api(on)`, `http_api(on)`, `node_settings`,
  `site_config`, `ready_within`, then `start()`: a Site Manager, Nodes joined to it and
  the media library in the test's process, every listener on a port the system picks, in
  a folder of the site's own; returned once every Node is in the site, connected and
  reporting and the library answers (polled, no fixed sleeps). The Nodes join only that
  Site Manager (site address set before they start, `auto_site`, the site clock and
  auto-switch off); nothing on mDNS; the environment unchanged. It gives the Discovery
  Server's address, the HTTPS API's address and certificate, the administrator's
  password and tokens (`admin_token`, `token`, `token_for`), each Node's endpoint and
  fingerprint, memberships of the test's own (`member`) and the library (`library`).
  Dropped or `stop()`ped, everything stops in order and the folder is removed. See
  `media/idn-test-site/README.md` and docs/MEDIA-API.md, "A test site in one call".
- Voice: a talk switch per handset (`POST /api/handsets/{handset}/talk {"channel", "on"}`).
  Off, the handset listens only in that channel: a talk of it there ends at once (`why`
  `talk switched off`) and it stays a member; on, it talks there again. Kept with the
  handset (`talk_off` in the handset list); audited `voice.handset.talk`.
- Voice: reinstate a revoked handset (`POST /api/handsets/{handset}/reinstate`). It is
  active again with the credential it had, no new enrolment; refused where it isn't
  revoked, was never enrolled (give it a new code) or its expiry has passed. Audited
  `voice.handset.reinstate`.
- Voice: a handset may expire (`expires_ms`, Unix ms, and `at_expiry`: `revoke` by default
  or `delete`), set when it is made (`POST /api/handsets`) or changed and cleared with
  `PUT /api/handsets/{handset}` (`null` clears; `name` now optional there). At its expiry
  it is revoked or removed and its sessions end (`bye` `this handset expired`); its
  credential is refused from that moment. Shown in the handset list; audited
  `voice.handset.expiry` and `voice.handset.expired`.
- Lasting talker ids: Voice's `talkers` messages give each talker's `key` (a site user's
  name, a handset's `handset:<id>` or `driver:<id>`; null for guests and programs),
  `idn-codec voice-out` sends it as an optional `id` on each `<talker>` of its
  `<idn_talkers>` metadata (receivers reading only `name` are unaffected), and the mixer
  gives the ids in `input_sources[].talkers_ids` beside `talkers` (same order, null where
  the sender gave none): a talker is matched through a rename, and two of one name are
  told apart.
- Desk talkback to chosen IEM mixes, over the musician's own mix: `talkback.iem_mixes`
  (mix ids; `[]` or `"all"`: every mix), `iem_db` (its level on those phones, default 0)
  and `iem_dim_db` (the rest of their mix down while it is heard, default −10). The flow
  flags the talkback lane (`"talkback": true`), a reached mix's state says
  `"talkback": {"on": true, "level_db", "dim_db"}`, and `idn_iem`'s receiver plays the
  lane at that level whatever the musician set for that channel (its level, mute, solos,
  master). `Console::set_talkback_to_mixes`.
- One IEM token for several mixes, `iem:<mix>,<mix>,…` (at most 64): its holder changes
  each of them, and the phone switches between them without reconnecting
  (`Receiver::mixes`/`set_mix`, `idn_iem_mixes_json`/`idn_iem_set_mix`). The token's
  state lists them (`mixes`). The phone tells the desk which mix it plays (`iem_playing
  {"client", "mix"}`), so a mix's `who`, `iem.phones[].mix` and `iem_phone_dropped`
  name the mix played.
- In-ear monitoring for Android phones: `idn-iem-VER-TAG.aar` (crate
  `idn-iem-android`) with the Kotlin API `org.idn.iem.IdnIem` (connect, play with
  AAudio in its low-latency mode or `render()` to the app's own output, the mix and its
  changes, switching mixes, meters, events) and `org.idn.iem.IdnIemTalkback`
  (push-to-talk through IDN Voice with the phone's microphone, or the app's own
  samples), and a test app. Guide: `docs/ANDROID-IEM.md`.
- Cloud backup that tells people: the Site Manager emits `cloud_backup_failed` (level
  `error`, with the reason) once when a copy (a job of a machine) fails after its last
  finished run, and `cloud_backup_overdue` (`warning`) once when a copy hasn't finished
  for `overdue_days` (a new `cloud_backup` setting: default 2, 0 turns it off); each ends
  with the same event, level `ok` and `over: true`, when the copy next finishes. What each
  copy last did is kept through restarts and shown in the status's `cloud.copies`; each
  job's status gains `failed_at` (`idn_cloud::backup::JobState::failed_at`).
- Restore rehearsal: `cloud_backup_verify {job?, machine?}` reads the cloud backup's copies
  back without restoring them: every file read whole, and a library's copy checked against
  the index it carries (each item there, of its size and SHA-256). Nothing is written in
  the remote. The result (files checked, missing, mismatched, unreadable, bytes, time
  taken) is in the status's `cloud.verify`, and a finished check emits
  `cloud_backup_verified` or `cloud_backup_verify_failed`. In the library:
  `idn_cloud::verify::{verify, verify_with, Calls, Only, Report, CopyCheck}`.
- TVs over HDMI-CEC from the display service (Linux, with a CEC adapter): command
  `tv {screen, power?: on|standby, input?: true}` (on, switched to this computer's input,
  or standby), the screen setting `cec` (`auto`, `off` or `/dev/cecN`), each screen's
  `tv: {power, error?}` in the state (asked every 10 s), events `tv` and `tv_asked`. In
  the library: `Driver::tv` and `Driver::tv_power` (default: no HDMI-CEC), `TvAt`,
  `TvAsk`, `TvPower`, `TvView`, and `Settings::cec` in `idn-display-proto`.

### Changed

- The release no longer carries an OBS plugin (the Windows zip's `obs\` folder, the
  handoff's `libidn_obs.so`): an application that offers one builds it on `media/idn-obs`
  and ships it under its own name (it is GPL, as it links OBS).
- The release no longer carries the Site Manager sidecar's container image: build it from
  `installer/docker/site-manager-sidecar/Dockerfile`. The napi tarball stays.
- A desk keeps up to 64 IEM mixes (was 16): a mix is saved levels, the phones mix.
- `Scope::Iem` holds a list of mixes (`Vec<String>`, never empty); `Console::iem_token_state`
  takes them as a slice.

### Fixed

- A program hosting the Site Manager can set up and read its cloud backup: typed
  `SiteCommand::{CloudBackup, CloudBackupNow, CloudBackupVerify, CloudDriveStart,
  CloudDriveFinish}` for `Handle::run` / `run_from` (they were only on the HTTP API, which
  needs a sign-in the host doesn't hold), and `Handle::cloud_status()` for the status's
  `cloud` part.
- The Linux zip ships FFmpeg's `ffmpeg` and `ffprobe` programs in `bin/` (Windows had
  them): without them a library on a machine with no system FFmpeg listed its files
  without details, thumbnails or preview copies. Files looked at without the programs
  are looked at again once they are there (before, only when the file changed), and a
  video whose preview copy can't be made says `failed` with why instead of nothing.
- Preview copies are made with OpenH264 when ffmpeg has no libx264 (FFmpeg's LGPL
  builds, as IDN ships on Linux and Windows, have only OpenH264: every copy failed).
- A HEAD of `/api/v1/proxy` answers with the copy's length (200 and its Content-Length
  without a range; 206 with the range's), not a Content-Length of 0.
- A library's cloud copy leaves out files still being written anywhere in it (`.part`,
  `.part.version`, `.tmp`, `.crdownload`, `.ytdl`; nor lists them as items): a file arriving from another machine made the copy
  fail with "source file is being updated".

## [v0.4.30-Beta65] — 2026-12-14 (pre-release)

Crates 0.4.30. Built on v0.4.29-Beta64: the media library can keep its index on a share
for several servers at once, sync chosen sets between campuses through a shared place
(a cloud remote, an on-site S3 or a plain folder) with the same ids everywhere, keep
other campuses' items on demand and fetch them when pinned or asked for, and keep what
an overwrite replaced. Cloud backup also copies the hosting program's library and
Voice's recordings, gives the plan only to machines that copy something, and stops with
the machine or when it leaves the site. Also in this release: fixes from a code review
of the newest work.

### Added

- Media library: a shared index on a share. With an indexed folder's `shared_index`
  switch on (`roots {share, shared_index: true}`), the share's part of the index is kept
  in the share's own `.library/`, so several servers indexing it see the same ids,
  trash, aliases and marks. Writes take a lock file on the share; each server follows
  the others' changes every 2 s. Not every NAS makes a file "only if missing"
  dependably: on such a share two servers writing at once can both take the lock.
- Media library: sync of chosen top-level sets between campuses through a shared place
  (a cloud remote, an on-site S3 or a plain folder): `idn.library.sync`, `sync_place`,
  `choose`. Sets under the top set, their items and attachments, titles, tags, kinds,
  data, merges, deletes and in-use marks travel; ids are the same everywhere. An item
  changed at two campuses waits for a choice (`needs_choice`); sets changed at both are
  merged. Client: `Library::sync_status`, `choose`; host: `LibraryServer::set_sync_place`,
  `syncs_anything`, with the `Place` trait and `FolderPlace` public in `idn_library::sync`.
  Where cloud backup is set up, sets chosen for sync go through the site's remote
  (`<folder>/sync`) in its hours and at its cap (`idn_cloud::{SyncPlace, SyncKeeper}`).
- Media library: on-demand. A library with `on_demand` on takes other campuses' items as
  entries (`not_local`) and fetches a file when pinned (`idn.library.pins`,
  `Library::pins`) or asked for (`idn.library.fetch`, `Library::fetch_here`). When its
  disk needs room (2 GB kept free), files no one pins, asks for, holds in use or used
  within the trash's days are let go of, least recently used first; they stay listed
  and are fetched again when needed. `space` gains `sync`.
- Media library: an `overwrite` keeps what it replaced as a version for the trash's days:
  `idn.library.replaced` lists them, `replaced_restore` gives one back (`Library::replaced`,
  `replaced_restore`).
- Media library: each item says when it was last fetched or played (`used`, kept to the
  hour; also in `duplicates`) and whether its file is here (`state`: `local` or
  `not_local`; on a synced library's `item` answer also `fetching`, `failed`,
  `needs_choice`).
- Media library: `Library::catalog_of(kinds)` and `changes_of(since, wait, kinds)` filter
  by kind; `attach`, `detach`, `item_data` and `set_kind` take a `Rev`.
- `idn-node library dump FOLDER` prints a library's (or a share's) index as readable
  JSON. Before each library copy, cloud backup writes it as
  `.library/index-readable.json` for the copy to carry.
- Show-box cache: pins per holder (`Cache::pins(holder, how, ids)`, at most 10,000 per
  holder and 64 holders; `pin(ids)` is holder `""`), `pin_kinds(holder, kinds)` (every
  item of those kinds, new ones too), `space()` / `space_of(holder)`, and
  `ItemState::to_json`. An id merged into another answers as the kept item's copy.
- Cloud backup: the Site Manager also copies the library its hosting program serves
  (`serve_library`; job `library`) and Voice's recordings (job `recordings-voice`).
  The status gains `machine`, `now_at`, `machines.{fp}.folder` and, per job, `folder`,
  `retry_at` and `warning`.

### Changed

- Media library: the index is kept as `.library/index.cbor` (a snapshot) plus
  `.library/index.log` (a journal), CBOR with numbered field names, each record framed
  with its length and a CRC-32; unknown fields are kept. An index kept as `index.json` /
  `index.journal` is read once and written in the new form at the next save; the old file
  is kept as `index.json.old`.
- Media library: an attached item is restored with its main item only when it was
  deleted together with it (same `by`, within 2 s); one deleted on its own stays in the
  trash.
- Show-box cache: `cache::ItemState::Cached` is now `Local`, `NotKept` is now `NotLocal`.
  `cache.json` keeps pins by holder; an older file reads as holder `""`.
- Cloud backup: each machine copies into a folder of its own,
  `<folder>/<job>/<machine>/current` (`<machine>`: its name and the start of its
  fingerprint, given once by the Site Manager and kept in `cloud-backup.json`, so a
  renamed machine keeps its folder). Removed and replaced files go to
  `…/removed/<date>/<HHMMSS>`, a folder per run. Copies made by the previous release
  under `<job>/current` stay and can be deleted by hand.
- Cloud backup: a failed copy is tried again 1, 2, 4, 8, then every 15 minutes while the
  hours last (one from `cloud_backup_now` once). A "now" reaches each online machine
  within seconds, and a machine that comes online within 5 minutes after; machines are
  asked how they do 15 s later, then every 30 s while one copies. A "now" or a changed
  plan retries a backup program that failed to start.

### Fixed

- Media library: a restore onto a share with its write switch off is refused, instead
  of going to the library's own folder.
- Media library: the client's `changes` carries the site token.
- Media library: the journal no longer writes two records for one change.
- Show-box cache: a merge no longer adds a duplicate entry to the cache's catalog.
- Cloud backup: machines no longer overwrite each other's copies (each has its own
  folder).
- Cloud backup: a job cut off by the end of its hours goes last the next night, so one
  large library no longer keeps the recordings from running; a file too large for the
  hours at the cap is reported in the job's `warning`; a wrong S3 secret or a withdrawn
  sign-in is reported as the remote's own error (no job starts) instead of a misleading
  one; the S3 access key is masked in the status.
- Media library, shared index: a server's lock on the share is written again every
  10 s while held, so a write longer than 30 s isn't taken over by another server. A
  share whose folder is empty (not mounted) is taken as out of reach: its items are
  kept, and nothing is written onto the disk under the mount point.
- Media library, sync: a copy of a library (restored or copied from another campus,
  its sync state with it) notices that its campus id is in use, takes a new one and
  reads the other copy's changes from where the two parted. Changes from the place
  reach only what the synced set holds (an alias, a set change or a set delete for
  anything else is passed over), and a set over the set size or depth limits isn't
  taken in. A plain-folder place stops a transfer under way when the library closes
  (`Place::cancel`). An item deleted at another campus stays here while this campus uses
  it: held in use, in a set of its own outside the synced one, or with a file of its own
  attached. A download that can't be put in place isn't kept in `sync-incoming`.
- Cloud backup: a sign-in the remote refuses is said as that when rclone first answers
  that the remote's folder is a file.
- Media library, sets: `admin`, `operator` and `viewer` in a set's rights name the role
  only, never a user of that name.
- Cloud backup: the plan, sign-in included, goes only to a machine that holds something
  it copies or syncs (its answer says what: `has {library, recordings, sync}`); a machine
  with nothing to copy is told no plan, and one not known yet is only asked how it does.
  rclone is sent nothing until it says it serves on its port. Machines are asked how
  their copies did shortly after the plan's hours end.
- Cloud backup: the status's `machines` leaves out machines revoked or removed from the
  site, and says whether each is `online` (an offline one's answer is its last). The
  library's sync through the cloud says a sign-in the remote refuses as that, not as
  "is a file not a directory".
- The Site Manager run from the console stops at once: it no longer waited 15 s for its
  database, held by the console's own handle to the site.
- Cloud backup: a copy under way sees a stop within a tenth of a second (it looked only
  every 5 s, so a Node or Site Manager stopped mid-copy waited 5 s for it), and a stop
  that comes just as the runner goes to rest is no longer missed for up to 20 s.
- The desk takes a switcher's output by its name in any case (as the network finds it):
  a route typed in another case is parked with it, not placed as an ordinary input.
- Link: a Node leaving its site is answered before the Site Manager closes its link (it
  logged "its Site Manager not told: unexpected end of file" though the Site Manager had
  taken the leave).
- Link: a Node's settings sent over the link of a site it has since switched away from
  are refused, not kept as the new site's.
- The switcher asks a Node that refused it again every 60 s (not every 5 s), and says
  the refusal once.
- Cloud backup: a machine that leaves its site, is revoked by it or moves to another
  site deletes the site's plan and stops its copy and its library's sync through the
  site's remote (rotate the remote's keys after revoking a machine).
- Cloud backup: stopping a hosted Node or Site Manager stops its copy, its library's
  sync and their rclones. A copy being replaced is no longer waited for by the caller
  (`idn_cloud::Backup::start_after`, `stop_soon`, `backup::Stopping`), and the library's
  sync place is started on a thread of its own (`SyncKeeper::follow_soon`; `stop`, and
  a dropped keeper takes its place back from the library).
- Cloud backup: the `site` job no longer fails every night where there are no site
  backups to copy (none made yet, or the state in Postgres): its status entry says
  `note: "nothing to copy: …"`. A site backup still being written (`*.part`) is left
  out, and so are the library sync's files still arriving (`.library/sync-incoming`).
- Cloud backup: a "now" that never reached a machine is sent again while it lasts; a
  Google Drive sign-in not finished in 15 minutes stops rclone's sign-in; a church's own
  Google client secret goes to rclone in its environment, not on its command line; a
  plan sealed with another machine's key is logged once, not every minute; an S3 key
  limited to a prefix, refused at the bucket's top, is checked at the plan's folder.

## [v0.4.29-Beta64] — 2026-12-14 (pre-release)

Crates 0.4.29. Built on v0.4.28-Beta63: the media library gets sets (ordered, nested
lists of items with rights), copies found and merged (a merged id answers as the kept
item for ever), every file kind with attachments, programs' own data and font names,
revisions with a "changed elsewhere" answer, and a write switch for indexed folders. The
library's index is now a snapshot plus a journal of changes. Backup to the cloud through
rclone (shipped beside the programs): the site's backups, each machine's media library
and its recordings, nightly, to a folder, S3, Google Drive or any rclone remote. Also
in this release: rotated screens on the Android library, stream classes on the Node's
local API, and the hosted Node's name, settings and own-machine Site Manager.

### Added

- Media library: sets. Named, ordered lists of items in a tree (`sets`, `set_make`,
  `set_change`, `set_items`, `set_delete`); an item may be in any number, and no file is
  copied. A top-level set's rights (`see`, `edit`) hold for the sets under it; a set
  may belong to one program (`holder`). Changes on the feed as `set_changed`, only to
  callers who may see the set.
- Media library: copies and merging. `duplicates` lists items with the same SHA-256;
  `merge {keep, drop}` keeps one, and each dropped id answers as the kept item for ever
  (its sets, marks, tags, data and attachments move over). A merged copy restored from
  the trash comes back as a new item or unmerged (`restore {id, as}`).
- Media library: every file kind in the library's own folder (`kind`: video, picture,
  sound, font, subtitle, document, package, other; `kinds` filters on the catalog and
  the feed), items attached to others (`attach`, `detach`), programs' own data on items
  (`item_data`, up to 8 KB per program), font names read from font files (`fonts`).
- Media library: revisions. Items and sets carry `rev`; a change sent with an older
  `rev` is refused as `changed_elsewhere` with the current state, unless sent with
  `overwrite`.
- Media library: switches per indexed folder (`roots {share, write, all_files}`). With
  `write` on, moves, deletes, merges, restores and uploads work there as in the
  library's own folder; with `all_files` on, every file there is an item.
- Cloud backup through rclone (new crate `idn-cloud`; rclone v1.76.1 ships beside the
  programs and only that exact file runs). Set up once on the Site Manager
  (`cloud_backup`, `cloud_backup_now`, Google Drive sign-in with `cloud_drive_start` and
  `cloud_drive_finish`): a folder on site, S3, Google Drive or any rclone remote. Each
  night, inside the hours set, the Site Manager copies its scheduled site backups and
  each machine copies its media library and recordings. Copies are plain files; replaced
  and removed files are kept in dated folders for `keep_days`. Sign-ins are sealed with
  a key file on the machine.
- Android library: a screen turned on its side. The site's rotation (90, 180, 270) is
  given to the hardware decoder, which draws the picture turned; `place` gives the
  turned picture's rectangle, and `show` carries the turn for what the app draws itself
  (the logo, slides, the test pattern). A new turn takes effect at the feed's next
  keyframe.
- Link streams: a class (priority) for streams opened through the Node's local API,
  `GET /streams/{service}?class=realtime|normal|bulk`, as on the Site Manager's route.
  On either route a text message `{"class": "realtime"|"normal"|"bulk"}` changes the
  class of the bytes sent after it; the stream's bytes keep their order.
  `LinkStream::set_class` documents the same.
- Node host API: `Handle::set_name(name)` and `Handle::set_settings(json)` change the
  hosted Node's own name and settings, as an administrator does in its panel.
- Node host API: `Handle::set_own_site_manager(Some((dir, server)))` tells a hosted Node
  which Site Manager the same program runs beside it. With the Site Manager's
  `Config::host` naming this machine, the Node is in that site with no join code or
  approval, never counts against a restore, and after a restore it is in the restored
  site at the next start, with the same key.

### Changed

- Media library: the index is kept as a snapshot plus a journal of changes
  (`.library/index.journal`), so a change writes a line, not the whole index. A torn last
  line after a crash is ignored.
- Media library: hidden, system, temp and lock files are never taken as items (also in
  folders indexed in place).
- Site Manager: `Config::host` (this machine) also gets its certificate at a start where
  the site never had that machine, not only after a restore (`host-issued*.der` in the
  folder, for its Node; left out of backups). A machine that left the site or was
  revoked is not given one again.
- Source comments no longer carry dated working notes. No change in behaviour.

### Fixed

- Site Manager: a Node's settings, its name among them, reach a machine connected on the
  link alone (the `Node` command answered "that machine isn't online, or doesn't run an
  IDN Node"). They go on the trust connection, else on the link (`idn.node_set`). The
  typed device list (`device_health()`) gives such a machine's build, when it was last
  seen and its services (the Node now sends them on the link as `node/services`), and
  its name as soon as it changes (`node/name`), not only after its next restart. The
  `Node` command takes `audio_rate` and refuses a key that is no setting of it; before,
  such a key was dropped and the answer said done.
- Hosted Node: `set_own_site_manager` takes the address it is given at every start, so
  a Site Manager on another port this time is reached there (the Node kept the old
  address and never reconnected).
- Link video on per-frame streams: two frames that finished at the same moment could be
  shown in the wrong order (an older picture after a newer one).
- Node panel: a clock domain or priority over 255 is refused with the reason (it was
  dropped without a word).
- Media library: a file that goes away and comes back (moved out by hand and back, a
  sync tool, an editor that saves by renaming) keeps its item id. An item whose file a
  look finds gone is kept aside for 24 hours (`Index::set_gone_kept_s`); a file that
  appears meanwhile with its size and time, or later with its SHA-256, is that item
  again. Before, any look while the file was away (a `catalog()` call, `rescan()`, the
  background rescan) gave it a new id.
- Media library: an upload cut part way goes on from the bytes the library already holds
  instead of starting again. `Library::upload` pushes again after a short wait (5 times
  by default, `set_upload_retries`), and an upload of the same file, folder and size from
  the same machine within 15 minutes takes up the one that was cut. A refused upload
  (no room, a file that isn't the one offered) is not retried.
- Android library: the 64-bit native libraries are aligned for 16 KB memory pages
  (Android 15 devices; Google Play's rule from `targetSdk` 35); the build checks it. The
  AAR's and the demo app's manifests mark Wi-Fi as optional, so devices on Ethernet
  alone aren't filtered out. `docs/ANDROID.md` gives the release asset's name, the events' fields, `state()`,
  the rest of the API, what happens when the Surface goes, and what isn't there yet
  (the site's name, listing sources).
- Site Manager: a restore (`Handle::stage_restore`, `POST /api/v1/restore`) is no longer
  refused when the only members are this machine's own. Services the host joined with
  `Handle::join_own_site` don't count, nor does the machine named by `Config::host`. The
  check used to read only `IDN_SITE_HOST_SPKI` and ignored `Config::host`. Both are
  noted in the Site Manager's folder (`this-machine.txt`, `own-services.txt`); these
  files are left out of backups.

## [v0.4.28-Beta63] — 2026-12-14 (pre-release)

Crates 0.4.28. Built on v0.4.27-Beta62: the Site Manager and the Node stop and start
again at once inside a program that hosts them (a start right after a stop failed for up
to two minutes on Beta62, and a hosted Node restarted without its link), a stopped
hosted Node is freed, the host's backup and staged restore, the media library over the
machine link, the mixer's FX returns into the aux buses, loudness per bus and typed
routing and meters, and a guide for hosts (docs/HOSTING.md). One behaviour changed: a
machine joining its site again with another token keeps its tags (see Changed).
Lab-run on Linux; the Windows zip is not lab-checked.

### Fixed

- **A Node that reaches its site by the link only warned "the Site Manager hasn't
  answered for 15 s" while its link was connected.** The warning watched the trust
  connection on the LAN, which such a Node doesn't have. It now counts the link: the
  warning comes only while the link is down too.
- **The typed device list (`device_health()`) named a machine by its token's name.** A
  machine that joined with a token carrying a name was listed under that label there,
  and under its own name everywhere else. It is now named by the same rule as every
  other machine list: its Node's report, else its link record, else as enrolled.
- **A Node stopped by the program hosting it stayed in memory.** The link client, the
  modules and the Node's core held each other, so each stop and start of a hosted Node
  left the old one behind for the life of the process. They now let go of each other at
  the stop, and the stopped Node is freed.
- **A restore staged by a program that hosts the Site Manager was never used.**
  `backup::stage` on a Site Manager's folder held the site's machine list against a file
  the Site Manager no longer keeps (the list is in its database), so the staged restore
  was set aside as "not used" at every start. A host now stages through the running
  Site Manager: `host::Handle::stage_restore(backup, passphrase, keep_api_keys,
  keep_login_tokens)`, with the panel's rules. `backup::stage` says it is not for a Site
  Manager's folder.
- **A Site Manager stopped within 10 s of a join approved under a new name kept its
  database open.** Naming the machine's Node afterwards ran on a thread that held the
  site open for its ten tries (a machine with no Node never answers), so `host::start`
  on the same folder failed with "Database already open" until they ended. The thread
  no longer keeps the site open. (`idn_authority::Authority::downgrade` is new.)
- **A machine with no Node approved under a new name was asked for its Node ten times.**
  The Site Manager now gives up after three tries when the machine is online without a
  Node.
- **A stopped Site Manager could keep its files open for the length of a wait for a
  machine.** A request waiting for a machine's Node to answer (naming it, telling it the
  link's addresses, a log collection, an update being sent, a remote-control request)
  waited out its whole time after the stop, up to two minutes for some, and a start on
  the same folder meanwhile failed. The stop now ends every such wait at once
  (`idn_authority::Authority::close`); the panel's long poll and the update rollout end
  with it, and the thread that tells a newly approved machine the link's addresses no
  longer keeps the site open.
- **A hosted Node started again in the same process ran without its link.** A task of
  the stopped Node kept its link client, and with it the link's outbox open, for the
  life of the process; the second start could not open the outbox and went on without
  the link, said only in the log. The stopped Node's modules were never stopped either,
  and its local MQTT endpoint kept its port and its database: all end with the Node now.
- **A Site Manager started again in one program tidied the network audio pools at
  once.** The three minutes it leaves the machines to reconnect were counted from the
  program's start, not from its own.
- `host::Handle::stop` also waits for IDN Voice's own database to close, and a scheduled
  backup is not begun once the stop has.
- **idn-mixer: `output` took a source that names nothing on the desk** (`bus:9999`, a
  channel or desk input out of range) and kept it in the output patch: refused now, with
  the range in the reason.
- **`host::Handle::stop` returns with the database closed.** Anything still ending is
  waited for (15 s at most; said in the log, with the process's threads, when it took
  over a second).

### Changed

- **A machine that joins its site again with another token keeps its tags.** The new
  token's tags are added to the ones the machine has (the new one wins where both have
  a key); before, they replaced them. A token with no tags takes none away. Tags are
  removed with a tag change (`PUT /api/machines/{fp}/tags`, `set_tags`). A machine that
  was revoked or had left starts with the token's tags, as before.

### Added

- **`host::Handle::backup(passphrase)`**: a backup of the running site, with a consistent
  copy of its open database. `backup::make` over a running Site Manager's folder copies
  the database file as it is written and is not a sound backup; use this (or
  `POST /api/v1/backup`, or `backup_stopped` while it is stopped).
- **`link::server::Config::cloudflared`**: where `cloudflared` is, said by a program that
  hosts the Site Manager without an environment variable; used for every tunnel it runs
  (set through the API, saved, or from the start settings). A program given in the start
  settings' `tunnel::Settings` is now also used once the tunnel's settings are saved (it
  was dropped then). Where it is looked for otherwise is now written down: `PATH`, and
  on Windows `cloudflared\cloudflared.exe` under `%ProgramFiles(x86)%` and
  `%ProgramFiles%`.
- **The media library over the machine link.** A machine that reaches its site by the
  link alone can now use the site's library: the program hosting the Site Manager serves
  it (`SiteManager::serve_library`), a hosted Node's program reaches it with
  `LinkHandle::library(timeout)`. The same `Library` calls and `Cache`; file transfers
  resume and are checked, and go behind everything else on the link.
  `Library::over` takes any streams (`idn_library::stream`). A library on another machine
  than the Site Manager's is reached the same way: that machine serves it on its link
  (`LinkHandle::serve_library`) and the Site Manager points the site's library there
  (`SiteManager::serve_library_on`; `relay_streams` for any service).
- **idn-mixer: an FX return into the aux buses.** An FX bus has `aux_sends` (16 places of
  `{on, level}`), taken after its fader: a reverb or a delay in a monitor mix without a
  matrix mix in between.
- **idn-mixer: loudness per bus.** Any bus strip with `loudness` on is metered as the main
  mix is; `meters.bus_lufs` has one place per bus strip (`[M, S, I]` or `null`).
- **idn-mixer: typed routing and meters.** `Console::routing_view()` (`RoutingView`) and
  `Console::meters_view()` (`MetersView`) for a program that holds the desk in its
  process.
- **docs/HOSTING.md**: a guide for programs that run the Site Manager, the desk or the
  Node in their own process: start and stop, backup and restore, remote access, the
  calls that block.
- **idn-mixer docs**: the shape of `Console::routing()` and the names and channel counts a
  `route` takes; plugins on every bus strip (`{"fx": N}` and the others); `to_main` on FX
  buses; the meters' `late` and `bus_late`; the stream bus's loudness.

## [v0.4.27-Beta62] — 2026-12-13 (pre-release)

Crates 0.4.27. Built on v0.4.26-Beta61-PraisingPanda: the known issue of that release
(mixer lanes on 10 ms blocks wandering) is fixed at its cause, sound stamps counted in
samples, and a mixer lane's latency settles lower and moves less. Lab-run on Linux; the
Windows zip, the ASIO driver's and the OBS output's stamps are not lab-checked. Two
library calls changed shape (see Changed): `idn_audio::Capture::start`'s sink and
`audio::LaneConfig`.

### Fixed

- **Mixer lanes passing through:** an offset nothing explains is set right only once it
  has stood still for 8 s (within 0.3 ms), and of an offset larger than the lane's own
  level change explains, only the level's part is set right at once. A sender that lost
  a few milliseconds of its capture and brought its sound back over the next half
  minute had the lane correct it all at once and then undo it in 1 ms steps (the known
  issue of v0.4.26-Beta61-PraisingPanda).
- **`idn audio send` stamps by the count of samples:** a block's timestamp was the
  moment it was sent, so when the sound device began to deliver a few milliseconds
  later (nothing lost), every stamp moved by that and a mixer lane playing by site time
  moved its sound with it, then back while the sender's drift servo recovered. The
  stamp is now the first sample's time on the line the servo holds the samples to.
- **Mixer lanes by time count a block's age:** a block stamped with its first
  sample's time is a block old when it arrives, so that much of the target was not
  buffer. The lane measures the least age of arriving blocks (up to the block's
  length) and adds it to what the target needs. Without it the first settling went a
  block too low, ran dry and took the start guess back.
- **Mixer lanes by time leave room for a late block on long blocks:** a sixth of the
  block, 4 ms at most (1.8 ms on 10.7 ms blocks; lanes on blocks of 3 ms or less keep
  their 0.5 ms). A fifth over the worst lateness of the last half minute left a lane
  on 10.7 ms blocks about 1 ms, and one block 2 ms later than usual ran it dry.
- **The ASIO driver and the OBS output stamp sound by its own time too:** the ASIO
  driver with the time its buffer was due on the clock that cuts the buffers, the OBS
  output with OBS's time for the block (as its pictures). Both stamped the moment of
  sending.
- **`idn audio send`'s progress line comes on time:** it came up to 100 ms late, later
  each time, then on time again, so about one 10 s interval in fifteen counted 95 ms
  fewer frames. No sound was lost; only the count's moment moved.

### Changed

- **A mixer lane's latency no longer grows for one late second alone:** lateness must
  be seen in two seconds of the last 30 (`LaneConfig::rise_after`, default 2; 1 is the
  old behaviour). An underrun still grows it at once. One stumble of a sender's sound
  device raised every lane of the group by 2 ms and brought it down half a minute
  later, a pad and a cut each time.
- **`idn audio send --block-ms N` sends the device's own period nearest N** (512 frames
  for 10 ms, 128 for 2 ms), each as it comes; the length itself only with
  `--device-buffer` too. Blocks of 480 cut from periods of 512 left up to a block
  waiting for the next, which every receiver held as buffer.
- **`IDN_NET_PATH`** (`wired`, `wi-fi`, `tunnel`) says what the path to other machines
  is when the system can't tell: a container's virtual link reads as a tunnel (60 ms
  start, sound joined into 5 ms packets) on a wired network underneath.
- **`idn_audio::Capture::start`: the sink gets a third value**, how long ago the
  block's first sample was taken (`Duration`), for
  `AudioOptions::timestamp: Some(api::timestamp_ago(age))`. Sinks that don't send can
  ignore it.

## [v0.4.26-Beta61-PraisingPanda] — 2026-12-12 (pre-release)

Crates 0.4.26. Built on v0.4.10-Beta51: the site clock (modules sample-locked to the
site's time, sound lanes passing through untouched when both ends follow it, per-input
picture and sound delays in the switcher), the switcher's frame synchroniser, the Site
Manager's delivery (LAN and link as fallbacks of each other), tags and events, a
workspace-wide code review, and two bug-fix runs. Lab-run on Linux; the Windows zip is
not lab-checked.

Known issue: a sound lane on 10 ms blocks that passes through (both ends on the site
clock) may, about once in ten minutes, set itself right by about 2 ms more than a change
of its own level called for, and take two or three 1 ms corrections over the next half
minute to settle. It keeps passing through; lanes on 6 ms blocks are not affected.

### Changed (breaking)

- **Crates split out of `idn-open-protocol`** (no behaviour change; import paths change):
  `idn_open_protocol::web` → `idn_web` (the features `http-client` and `axum` move to
  `idn-web`), `::library` → `idn_library`, `::doctor` → `idn_doctor`,
  `::trust::{Authority, AuthorityConfig, AuthorityEvent, EnrolledDevice, JoinRequest,
  KeyRequest, NodeReport, NodeTraffic, AlertEntry, ALERTS}` → `idn_authority`,
  `::node::bridges` and `::node::session` → `idn_node_support`. `release` is the crate
  `idn-release-file`, re-exported at the old path; `KeyGrant` / `KeyStatus` stay in
  `trust`. A Discovery Server with an authority is started with
  `authority.discovery_server(port)`, without one `DiscoveryServer::start(port)`.
  `RouterSet::apply` takes `&[(String, String)]` (router, source).
- **Admin code and admin certificate removed:** `Authority::admin_code`,
  `idn_admin_claim`, `EnrollmentConfig.admin_code`, the Node's `admin_code` setting, the
  CLI's `--admin-code`, `urn:idn:role:admin`, `CertInfo.admin`, and the `admin` flag on
  `channel::Peer`, `DirEntry`, `EnrolledDevice`, the Site Manager's machine list and the
  Node's site list (`RememberedSite.role`) are gone, as are `idn_admin` requests over the
  trust connection. Changing the media library's folders or settings on another machine
  takes a site token for engine `node` with `control` (`Library::set_admin_token`,
  `LibraryServer::set_admin_check`). `devices.tsv` keeps its fourth column (always 0).
- **Sound blocks are shared, not copied:** `AudioBlock.channels`, `MediaFrame.audio` and
  `TappedFrame.audio` are `Vec<Samples>` (read-only, shared buffers), not
  `Vec<Vec<f32>>`. Build blocks with `AudioBlock::new(rate, channels)`;
  `AudioBlock::shared` and `SamplePool` send one block to several outputs with no copy
  and no allocation per block. A received `AudioIn` gives its buffers back to the input
  when dropped: move channels out with `take_channels()`, pass them on with
  `share_channels()`; `AudioIn::new` for blocks built by hand.
- **One `Output::send_audio(block, AudioOptions { timecode, timestamp, coded,
  paced_by_site })`** replaces `send_audio`, `send_audio_at`, `send_audio_coded` and
  `send_audio_coded_at`. `VideoFrame`'s pixels are one enum (`Pixels::{Rgba, P216,
  P016}`); the constructors `rgba` / `bgra` / `p216` / `p016` are unchanged.
- **Library:** `token::verify` takes the site's options whole (it checks a user's
  not-before and a token's own revocation mark). `idn_ffmpeg`'s `Muxer::finish` returns
  a `Result`: a file that could not be finished is an error. `idn_link::lf` gains
  `final_answer` / `is_final_answer`.
- **Joining a site (wire change):** a joining device signs a key proof (`sig` on
  `<idn_nonce>` and on `<idn_code_confirm>`), checked before anyone is asked, and only
  one commitment is taken per join. Devices on earlier builds can't join a site on this
  one, nor the other way round: update every machine together.
- **Switcher lip sync:** the command `audio_offset` is replaced by `input_delay {id,
  picture_ms?, sound_ms?}` (picture 0–2000 ms, its own sound going with it; sound −500
  to 2000 ms, below zero the picture waits instead); state `inputs[].audio_offset_ms`
  is replaced by `inputs[].delay {picture_ms, sound_ms, held, held_mb, held_mb_most,
  hold_ms, reached_ms, cut_short}`. Library: `input_audio_offset` →
  `input_delays(id, picture_ms, sound_ms)` and `input_delays_now`. `audio {delay_ms}`
  (0–2000) now holds only sound that comes without pictures (a desk's mix, a card, routed
  sound), the same whichever input shows. Saved numbers load as sound delays. What a
  delay holds back now counts in the sound's timestamps, so recordings and receivers
  that play by timestamps keep it (they undid it before).
- **Site Manager events:** one outage of a machine is one `offline` and one `online`
  event: the link's for a machine with a link record, the trust connection's for the
  rest (a machine reached both ways logged each change twice). The roll-up's
  "isn't reporting" is no longer an event of its own; it stays in the status's
  `attention` list. The end of a roll-up problem names the machine and how long it lasted.
  `device_online` / `device_offline` are unchanged. `GET /api/events` takes `after` and
  `limit` only: any other parameter is refused with 400, naming it.
- **Site Manager API:** `GET /api/modules` lists the scopes in the order they apply
  (site, tags, machines), then by name. A remote address may hold at most
  `IDN_LINK_PER_ADDRESS` machine links at once (default 128, 0 for no limit; IPv6
  counted per `/IDN_LINK_IPV6_BLOCK`, default 64; loopback not counted), counted from
  the WebSocket upgrade: one more is answered 429 "too many links from this address".
  A body route without a key is 401 (was 415/422); bad input 400 and a refusal 403 where
  they were 500.
- **Update offers:** a machine that gives no answer on the LAN within 10 s is sent the
  release over its link when that is connected. `POST /api/updates` answers `{machines,
  via: {name: "lan" | "link"}, held, unanswered, refused}` (`held`: gone to the link
  while it doesn't reach the machine, delivered when it connects; `unanswered`: sent
  with no answer, not refused; settled by the machine's next report); a rollout job's `sent` entries
  carry `via` and may be `state: "unanswered"` (`ok: false`). Audit: `update.offer`
  before anything is sent, then `update.delivery` per machine. A tag offer reaches
  machines on the LAN only too.
- **Remote access:** the start settings' DDNS updater and tunnel (`IDN_DDNS…`,
  `IDN_TUNNEL…`) are copied into the saved settings once, at the first start that has
  either while no remote access is saved (tokens into the private tokens file). From
  then on the API owns them: `GET /api/remote-access` shows them, a saved `null` is off,
  and the environment is no longer read for them.
- **Restore:** switches off the backup's named API keys (`revoked_by: "restore"`) and
  every person's login tokens unless kept (`--keep-api-keys` / `"keep_api_keys": true`,
  `--keep-login-tokens` / `"keep_login_tokens": true`, or the terminal's prompt). The
  link key, machines and paired devices are untouched. A restore leaves
  `restore-pending.renew` in the state folder until the next start has renewed; a site
  CA missing beside its machine list stops the start instead of making a new one.
- **Backups:** scheduled files are `site-backup-HOST-SITEID-YYYYMMDD-HHMMSS.idnsite`
  (`-2`, `-3`… for a second one within the same second); only that exact pattern is
  pruned. Snapshot folders are mode 0700.
- **Desk:** `bus:J` numbers the buses in processing order (saved routes using the old
  numbers point at other buses). A switcher output the desk brings in by itself goes on
  no channel: the channels on its two inputs not yet placed are parked, and a pair whose
  channel is on the desk already is not taken (it went to main at 0 dB, and with the
  switcher taking the desk's mix the sound fed back). The same for a route from a
  switcher output that is there already (kept from before, or made in the matrix); such
  an output is not given a second pair of inputs.
- **MQTT:** the retained `idn/site/dead-letters` is `{"open": n, "dropped": total}`;
  dead letters are kept 30 days from the last refusal and 1 000 per machine
  (`IDN_DEAD_MAX_DAYS`, `IDN_DEAD_MAX_PER_MACHINE`). A session holds at most 1 000 topic
  filters; a message over the client's Maximum Packet Size is dropped; a 3.1.1 QoS 1
  publish the broker couldn't keep closes the connection unacknowledged.
- **Programs:** `idn audio speaker` no longer takes `--app` (use `idn audio send --app`);
  on Linux `idn audio mic` with no `--device` always makes its own microphone. Programs
  may not send `audit.*` messages.
- **Site Manager command line:** `admin-password` keeps the administrator's tokens unless
  asked (`--remove-tokens`, `--revoke-tokens ID,…`, `--keep-tokens`); a password changed
  in the panel or the API withdraws them as before. A bad flag on `admin-password`,
  `backup`, `restore` or `restore-snapshot` prints the usage.

### Added

- **Site clock, automatic protocol:** `clock-protocol=auto` (the default): the machine
  running the Site Manager, or one with network audio on, bridges to equipment whose
  leader speaks PTP v1 (AES67 off), and goes back to v2 after `IDN_CLOCK_AUTO_BACK_S`
  (300, 4–86400) without one. `<clock>` adds `speaks="v2|both"` and the grandmaster's
  priority1. `ClockInfo::rate_ppm()`; `idn-node status` prints the clock map's rate
  ("rate +12.3 ppm") and the panel's status carries `clock.rate_ppm`.
- **Modules on the site's time:** the switcher's frame clock (`clock {follow: auto |
  own}`, state `clock`, `clock_source`; `IDN_SWITCHER_CLOCK=own`), captured sound fitted
  to site time, captured pictures stamped at their moment of capture
  (`api::timestamp_at`, `timestamp_ago`), the media player, HLS ingest and screen share
  paced by `audio::pace::SiteRate` (status `paced_by`), output timecodes from site time
  when the caller gives none, stream ingest following the sender's clock. Pictures (and
  sound sent with them) carry the site clock's tag; a sender paced by it says
  `<x_idn_clock gm paced="site"/>` (`AudioOptions::paced_by_site`), and a lane by time on
  a site-paced consumer passes such a source through after two steady seconds.
  Timestamps don't step when the site clock goes.
- **Lane reports:** `LaneStats::lock_state()` ("locked", "correcting N ppm", "no sound"
  after 2 s without a block: `LaneStats::source_stopped`) and `LaneStats::cost`; in the
  desk's state (`lanes[].lock`, `lanes[].cost`, feeds and cards), per route in the
  Node's and the Site Manager's status (`routes[].lock`, `routes[].cost`, attribute
  `lock_stopped="1"`), a screen's `stats.sound.cost`, and every routable receiver
  (switcher, OBS, the ASIO driver, the network audio bridge, the plugins host).
  `LaneConfig::extra_ms`: a delay held on top of the level an adapting lane needs.
  `Mixer::fill_planar_at` and `audio::block_due` for a consumer that knows when its
  block is due.
- **Switcher frame synchroniser:** an input on the site clock at the program's rate has
  each picture placed by its site time on the frame grid and shown a fixed whole number
  of frames later, so none is shown twice or passed over. On by default; `clock
  {frame_sync: false}` turns it off (kept in `clock.json`); state `frame_sync` and
  `inputs[].frame_sync_ms`. Such inputs' pictures may show up to about a frame and a
  half later than before.
- **Switcher, more:** a source faster than the program is picked by the site's grid
  (`inputs[].grid_skipped`; `IDN_SWITCHER_GRID_PICK=off`), one at twice the rate or more
  thinned by the pictures' own times (`inputs[].thinned`); delayed pictures' memory capped
  (`IDN_SWITCHER_HELD_MB`, 2048 MiB, GPU included; a `delay_short` problem while a hold
  is cut short); `audio.lane` and `audio.routed_lanes` (`{from, by_time, lock}`);
  `inputs[].decode` names the decoder (`cpu`, `gpu`, `gpu-reconstruct`, `vaapi`,
  `vaapi (downloaded)`, `nvdec`, `d3d11va`, `d3d12va`); `stream_add` (and `go_live`, a
  saved destination's `body`) refuses an unknown field, naming the right one. A
  switcher started before its Node finds it within 5 s.
- **4:2:0 to receivers:** `InputConfig::accept_420` (on by default) tells a sender this
  receiver takes 4:2:0 (`x_idn_420`): pictures from an IDN switcher composing in 4:2:0
  can arrive as SHQ0. `idn recv --no-420`. An HDR program in 4:2:0 goes out at high
  precision (`VideoFrame::p016`).
- **Display:** a screen on the site's grandmaster plays sound by time (status `sound
  {by_time, latency_ms, late_ms, lock}`); a wall's pictures on directly driven screens
  are shown at the refresh nearest their moment (status `pictures {by_time, refresh_ms,
  early, on_time, late, skipped, mean_ms, worst_ms}`; `IDN_DISPLAY_BY_TIME=0` turns it
  off).
- **Site Manager:** any machine of the machine list can be tagged, one on the LAN only
  too (kept by fingerprint until its link record is made; a fingerprint that is no
  machine of the site is 404); the machine list carries `tags`. Settings a machine
  hasn't taken are owed and sent again every `IDN_SETTINGS_RETRY_S` (15) while it is
  reached either way; the audit's `module.put` carries `via` (`{fingerprint: "link" |
  "lan" | "pending" | "refused"}`). A trust connection with no report for
  `IDN_NODE_SILENT_S` (75) no longer counts as reaching the machine (the machine list
  leaves its `trust` out). `update.delivery` audit entries carry `via`, `result`
  (`sent`, `held for the link`, `unanswered`, `refused`), `why`, and later `settled`.
  `GET /api/machines/{fp}/to` and `DELETE
  /api/machines/{fp}/to/{id}` list and drop what waits to go down to a machine
  (`IDN_DOWNLINK_TRIES`, 10). Per-machine inbox limits (`IDN_INBOX_MAX_ITEMS`,
  `IDN_INBOX_MAX_MB`; past them `inbox_full` dead letters). Login tokens revoked one by
  one with the Site Manager stopped (`tokens [--user NAME]`, `revoke-token ID…`; on
  Postgres a running Site Manager follows them within 5 s; `IDN_TOKENS_PER_USER`, 200).
  The file store's room from an index in memory (`IDN_FILE_INDEX_WATCH`,
  `IDN_FILE_INDEX_STILL_MS`, `_REWALK_S`, `_NAMES`, `_CHANGED`).
- **Site link:** sources on a remote end whose campus has no Discovery Server (mDNS
  only) are offered to the main site and served when asked for.
- **Gateway:** `StreamSettings::cut_stops` (site option `gateway.cut_stops`, default on):
  a stop of the output where sound had been coming is cut out of a recording or stream,
  and a forward jump of the clock never leaves a hole.
- **Receivers writing files:** `InputConfig::keep_media` never drops sound or compressed
  frames from the queue (only decoded pictures count against it). `idn recv --out` uses
  it and fills sound lost on the way (half a block to 5 s) with silence, said in its
  summary. `SenderReport::shq_encodes` (`x-idn-shq-encodes`): a sender's SpeedHQ
  encodes so far; `idn send` and `idn recv` print "encodes N", and `idn recv` prints
  "encode – (multicast)" for a multicast receiver. `VideoIn::decoder` and
  `VideoDecoder::decoding()` say what decoded a picture. A multicast receiver's report
  carries `group_q`.
- **Audio capture:** a device that delivers faster than its rate (no clock, such as
  ALSA's `null`) is paced to its rate and reported (the device's health `Failing`, the
  desk's and the switcher's card `error`, `CaptureStats::problem`). Linux desktop sound
  is recorded through a `parec` child, started again if it ends.
- **Environment switches:** `IDN_CLOCK_AUTO_BACK_S`, `IDN_DEAD_MAX_DAYS`,
  `IDN_DEAD_MAX_PER_MACHINE`, `IDN_DISPLAY_BY_TIME`, `IDN_DOWNLINK_TRIES`,
  `IDN_FILE_INDEX_*`, `IDN_INBOX_MAX_ITEMS`, `IDN_INBOX_MAX_MB`, `IDN_INPUT_OPEN_RETRY_S`
  (display, OBS plugin, 30), `IDN_LINK_IPV6_BLOCK`, `IDN_LINK_PER_ADDRESS`,
  `IDN_MACHINE_NUMBERS` (1024), `IDN_NODE_SILENT_S`, `IDN_OSC_PUSH_MS` (desk, 50),
  `IDN_SETTINGS_RETRY_S`, `IDN_SWITCHER_CLOCK`, `IDN_SWITCHER_GRID_PICK`,
  `IDN_SWITCHER_HELD_MB`, `IDN_TEMP_LEFTOVER_S` (3600: a program clears its own
  leftover `.tmp` files at start), `IDN_TOKENS_KEPT_DAYS` (30), `IDN_TOKENS_PER_USER`,
  `IDN_UPDATE_SENDS` (16).
- **napi `index.d.ts`:** held to the engine's types by tests; `LinkRecord` gains
  `fingerprint`, `name`, `revoked`, `online.rtt_ms`, `left` is optional; `Machine.tags`;
  `waitingDown(fp)`, `dropDown(fp, id)`.

### Changed

- **Mixer lanes:** an adapting lane by time counts a device block, a resampler chunk and
  the filter's delay in its need, so its first settling is one step that holds; the
  level's own change is neither a jump nor drift; a second's move beyond any correction
  is not learned as drift; drift is measured while passing through, small changes of
  the level taken out of it. Passing through ends for drift at the third correction the
  same way within 5 minutes of the last (it was the second, whichever way). The second
  a lane's level changed in is not judged while passing through (half of a 2 to 4 ms
  change was taken for the clocks').
- **Switcher:** the program-sound delay on routed sound is held on top of the buffer the
  lane adapted to, so the sound is later by the full value asked (it added only the
  difference before). The CPU's HDR copy runs on the shared worker pool and counts in
  the frame's parts.
- **Recordings:** when a recording's sound stops while its pictures go on, the second
  before the silence starts is filled with silence (it was dropped, putting the sound
  ahead of the pictures for the rest of the file).
- **Secure QUIC and the site link:** a sender's address is proven with a QUIC Retry
  before it takes one of the address's places; the site link does the same for
  unproven addresses once half its handshake places are taken.
- **WebRTC:** only a STUN request with a valid MESSAGE-INTEGRITY routes to its session;
  viewing and listening sessions share one UDP media port. A remote screen viewer who
  joins starts at the next keyframe.
- **OMT receiver:** a quiet video connection stays; a source gone is noticed by TCP
  keepalive (about 25 s).
- **RTMP inputs** listen in rounds of 60 s, so a pusher that hung while connecting no
  longer blocks the input.
- **Same-machine receivers:** a receiver that can take the rings is not joined until
  they were offered and answered, sound-only ones too; multicast receivers' figures are
  what the stream really sent, and a picture is encoded once for the group.
- **Screen capture** sends packed RGB opaque (SHQ2) whatever the pixel format says.
- **Other behaviour changes:** display thumbnails one a second per screen (503 until
  one is kept); IDN Data uploads keep 2 GB free and drop partial uploads after 24 h;
  library uploads end after 15 min without a byte; an output endpoint may not be named
  "IEM"; a stinger's input is taken by id or label, an unknown one an error; Voice's
  session cookie is `Secure` over HTTPS and HTTPS connections idle out after 60 s; an
  all-call reaches only the channels it started in; a failed multicast join falls back
  to unicast.

### Fixed

- **Switcher:** a program recording or stream started through the service got nothing; GPU zoom and stinger bars as on the CPU; the multiview's mix tile; track
  sound carried, not dropped; virtual shots' small picture; a disconnected input's held
  pictures; moving filters redraw the picture shown; a shortened delay in force at once;
  every receiver of a thinned source keeps the same pictures; a late Node, and the
  Node's stand-in clock taken for the site's; HDR copy counted; a scene layer's rect
  bounded.
- **Desk and sound:** a lost output card opened again in place; cards opened at the
  desk's rate and block; VST3 process context, state and failures; a plugin crash
  blamed on the one plugin; a receiver's first connection no longer waits for the disk
  (up to 1.6 s of lost sound); a lane's target change read as −200 ppm of drift; a
  stopped source's lane read "locked"; the network outputs and the switcher's monitor
  stamped by the block's due time; carried sound's timestamp up to a second late.
- **Site Manager:** the store moved into Postgres before anything writes; revoked API
  keys stopped at every start; only the machine's final answer drops a file offer; a
  refused downlink item is a dead letter at once; rollouts kept across restarts; a
  backup's copy of the store in one commit (it took about 40 s); a link-only start
  switches off login tokens after a restore; a stored rename kept for a machine that
  stops reporting; a punch refusal names both addresses and says the link stays.
- **Trust and link:** a denied join no longer ends an enrolled machine's membership; a
  revocation list from the link closes sessions; a Node switching sites closes the old
  site's sessions; notices and pairing requests counted per device; a typed code tried
  once; the key memory has one writer and keeps at most 512 names.
- **Node:** route state text capped; a full SQL link page holds back its last group; a
  one-time link ended only while it is still one; `idn-node join` takes its options in
  any order and offers the name set before the join; the MQTT port message suggests a
  free port.
- **Core, media I/O and apps:** a conversion not finished leaves nothing in place; split
  recordings keep picture and sound; HDR never skips the tone map on GPU encode; input
  open retried with back-off; a stopped captions draft taken down; the Wayland
  screen-capture session closed; router names compared in any case; a QUIC-only Voice
  client keeps trying QUIC; an IEM OK counts only as the answer to its own SUBSCRIBE;
  Voice channel numbers past 32 bits are no channel; the MQTT 5 DISCONNECT's stray byte.
- **Fewer copies and allocations** on the media paths: shared picture planes in the
  switcher, one frame copy per send in the gateway, pooled sound buffers on the sending
  and receiving sides, no allocation on the desk's audio thread, OSC pushes batched.

## [v0.4.10-Beta51] — 2026-12-09 (pre-release)

Crates 0.4.10. Built on v0.4.9-Beta50: the Android display library, HDR tone mapping on
the GPU, an automatic 4:2:0 compositor in the switcher, and the Site Manager's one API,
one event log, one update manager and one settings store. Not lab-run: lab 658–679, the
Windows zip.

### Changed (breaking)

- **Site Manager events (one journal):** every reader (`/api/events`, `/api/stream`,
  the LAN API's push channel and `/api/v1/events/recent`, the host's `Handle::events`,
  MQTT `idn/site/events`) reads the same entries. Each carries `msg: "event"`, its own
  `id` (an id the event came with is now `ref`, a string or a number), `time_ms`, and
  `type: "event"`, `level`, `text`, `at`. A machine request's kind is `item_type` (it
  was `type`). A caller below Operator gets a request's payload left out
  (`payload_hidden: true`) on every reader, the LAN push channel included; an event's
  `text` is kept. A push channel more than a page behind gets
  `{"msg": "events_missed", "type": "events_missed"}` before the page.
  `IDN_EVENTS_KEPT` (100 000) and `IDN_EVENTS_PAGE` (500).
- **Site Manager API (one operation, both APIs):** `/api/v1` and `/api` answer the same
  statuses and messages: a missing user, machine or release is 404 on `/api/v1` too;
  revoke is a command (audited); `/api/v1/audit` takes `?after=&n=`; `/api/users`
  `password` and `role` are optional; `/api/audit` returns up to `IDN_AUDIT_PAGE`
  (5000). Rollback and release delete answer 503 (not reached), 504 (no answer in time)
  and 500 (a failure here) as well as 400 and 404.
- **Updates:** one manager over the LAN and the link. A machine reached both ways is
  sent a release on the LAN and an offer held for its link is withdrawn (also after a
  rollback); a tag-scoped offer reaches it by its link record's tags. The same release
  offered again while it is being fetched is held anew. Release `platforms` is a list of
  objects; an offer a machine refuses is listed in `refused`, not a 400.
- **Settings (one store):** site options, module files and templates live in one
  `settings` table of the site store (redb or Postgres), machine over tag over site.
  `PUT/DELETE /api/modules/site/{name}` (new `site` scope); `GET /api/modules` is
  ordered by scope, then name. Options can't be set at a tag. A template name with a
  tab or line break is refused, as is an option at an output or input with no name.
  Folders from before keep no options, module files or templates (no migration):
  set them again.
- **Machine commands:** `POST /api/machines/{fp}/identify {"seconds"?}` (operators,
  1–60 s, default 10) and `POST /api/machines/{fp}/restart {"service"}` (admins), both
  answer `{}`. `POST /api/machines/{fp}/logs` also reaches machines only on the LAN
  (answer `via: "lan"|"link"`, `snapshot` on the LAN); a machine's refusal is 400 (was
  502), not reached 503, no answer in time 504. `/api/v1`'s restart, identify and logs
  reach machines on the link too. Waits: `IDN_COMMAND_WAIT_S` (5), `IDN_LOGS_WAIT_S`
  (20).
- **Library:** `trust::{OptionsStore, OptionsFile}`, `Authority::open_with_options`,
  `keep_options_in`, `command_node`; `SiteOptions::{from_entries, name_devices}`;
  `node::command::Command`; `node::report` (one `<idn_node_report>` type);
  `TrustState::{NAMES, name, from_name}`; `paths::runtime_dir()`; ports
  `NODE_LOOPBACK_API`, `NODE_LAN_API`, `SITE_MANAGER_HTTP`, `MQTT`,
  `NODE_MQTT_LOOPBACK`, `MULTICAST`, `is_idn_multicast()`. Moved: the machine link
  client to `idn_link::machine` (the Node re-exports it), direct links to
  `idn_link::direct`, the display service's engine to the `idn-display-service` crate,
  the screen protocol to `idn-display-proto`, the site.media layouts to
  `idn_open_protocol::link::site_media`. `CompressedVideo` carries
  `present_at`/`present_site_us` with sync/1.
- **Codecs:** a receiver that can't take SpeedHQ says `x_idn_codec_use="only"`; where
  the sender has no hardware encoder for its codecs, a CPU encoder encodes for it
  (unless the machine is set to the GPU only). `EncoderFactory` gains `cpu_codecs` /
  `open_cpu`.

### Added

- **Android display library** (`media/idn-android`, Android 14 / API 34 and up): the
  site agent and the display service on the device, MediaCodec to the app's Surface,
  AAudio timed to the picture, a Kotlin API (`org.idn.android.IdnDisplay`, AAR asset),
  joining by code, token or approval, and off site: the site.media viewer through the
  gateway and direct paths. The Site Manager forwards a machine's display API over the
  link (`ANY /api/machines/{fp}/display/{*path}`, operators). Guide: docs/ANDROID.md.
- **HDR on the GPU:** the desktop display tone-maps PQ and HLG pictures on the GPU
  (1080p 7.3 → 1.6 ms, 2160p 25 → 4.0 ms on a Radeon 680M), CPU-decoded ones too; the
  CPU's tables are finer. `IDN_DISPLAY_GPU_TONEMAP=0` keeps the CPU.
- **Switcher 4:2:0 compositor** (§S.2a): with every live input 4:2:0, the compositor
  works in 4:2:0 and converts up only where an output needs 4:2:2. Command
  `compositor_chroma {setting: auto|422|420, graphics_422, hold_s}`; state `chroma`
  `{mode, why, switches, program_out}` and each input's chroma.
- **Site link:** NDI|HX sound crosses as AAC where the far end takes it.

### Fixed

- Fewer picture and sound conversions (4:2:0 inputs to 4:2:2 by whole rows, I420 in one
  pass, sound encoded once per way, no filter on matching card rates).
- Switcher: scenes after a GPU failure, odd-sized GPU pictures, a gone 4:2:2 input
  holding the compositor in 4:2:2, one wrong-chroma frame when a receiver joins.

## [v0.4.9-Beta50] — 2026-12-08 (pre-release)

Crates 0.4.9. Built on v0.4.9-Beta48: one internet port per site, direct links between
machines on different networks, and a consolidation pass across the workspace. Not
lab-run: lab 651–657, the Windows zip.

### Changed (breaking)

- **One internet port per site:** the door, UDP 29206 (IPv6, IPv4 too; `IDN_QUIC`
  defaults to `[::]:29206`), carries the machine link, Voice's link and site media.
  Ports 29205 (site link) and 29207 (Voice WebRTC) are gone: drop them from firewall
  and compose files.
- **Site link:** `sitelink.mode` is `off` or `remote`; `sitelink.address`,
  `sitelink.port`, `idn link serve --port` and `idn link connect HOST` are gone (the
  remote end reaches the site through its Node's relay). Removed from the library:
  `link::{SiteListener, site_connect, relay_trust_to, site_ca_via}`; added:
  `SiteConn::over` / `over_tcp` and `Handoff` (with `read_async`).
- **Site Manager API:** remote access is one setting, `GET/PUT /api/remote-access`
  (`quic_public`, `stun`, `portmap`, `ddns`, `tunnel`, `site_media`); tokens are never
  given out (`token_set`), a token left out of a PUT is kept, and settings saved through
  the API win over the environment. `GET /api/site` no longer carries `public_urls`,
  `ddns`, `tunnel` or `reach`: read them from `/api/reach` (which gains `services` and
  `site_media`) or `/api/remote-access`.
- **MQTT logins:** one command, `POST /api/v1/mqtt_user {username, password}` or
  `{username, remove: true}`; the `/api/mqtt-users` paths are gone; the status's
  `mqtt.users` is shown to administrators only.
- **Audit:** `/api/…` lines carry `at`, `peer` and `client`; user changes are action
  `user` with `detail.action`; failures are recorded with `ok: false` and `error`.
- **Tokens:** the API key's caller is `key:link` (was `api`); a host-issued control
  token for a name that isn't a site user is an operator everywhere, never an
  administrator; `host::Handle::verify_token` returns `SiteToken { claims, role }`.
- **Programs:** the old program names (`idn-send`, `idn-recv` …) are gone, only
  `idn send` etc.; helper programs no longer inherit `IDN_*` secrets.
- **Switcher:** its screens go through the display service (which must be running),
  named by the service's screen number or name.
- **Voice:** WebRTC is gone (the hello has no `media`); a channel's `latency`,
  `store_forward_s` and `jitter_*` set to `null` take its own value off;
  `IDN_VOICE_HTTPS` defaults to `[::]:29203` and a bad value stops the start; public URLs
  come live from the Site Manager (`IDN_PUBLIC_URLS` is no longer read by Voice).
- **Files over the link:** a fetch of a changed version is answered status 4 with the
  new version's bytes from 0 (§E.12.5), not an error.

### Added

- **Direct links:** sources on a far site come straight from their machine at full
  quality when the path is fast enough (`sitelink.direct`, Mbit/s, default 100, or
  `off`), falling back to the link's copy. New Node request `<direct_path/>`, link
  messages `idn.direct.ask` / `offer` / `stun`.
- **napi:** the event stream's hello carries `compat`.
- **Doctor:** an `off_site` group; `Options.site` takes a `SiteSource`;
  `idn-doctor --site-manager URL`.
- **Shared code:** `idn_open_protocol::web::axum` (feature `axum`), `idn_common::paths`,
  `idn_common::runtime`, `net::accept_or_wait`, `Backoff::set_max`, `mux::priority`.

### Fixed

- The Site Manager's store closes when the Site Manager stops (it stayed open).
- DDNS and tunnel tokens survive a restart (kept in a private file).
- Voice's QUIC on the door honours `idle_timeout_s`.
- Windows mDNS announces on every network card.
- Remote-control consent reads the unattended setting once, not on every input.

### Also in this release (left out of the first notes)

- **IEM talkback moved to IDN Voice.** Wire `VERSION` 2: SUBSCRIBE without the mix byte,
  no TALK packets (`Kind::Talk`, `wire::Talk`, `WANT_TALK`, `TALK_LAST`, `MAX_MIX_ID`
  gone). `Receiver::talk_*`, `idn_iem_talk_*`, the `"talk"` key, `MAX_TALK_SAMPLES` and
  `idn iem listen --talk` removed. New `idn_iem::talkback` (feature `talkback`, default)
  and `idn_iem_talkback_*`. *(breaking)*
- **the desk's 16 talkback inputs removed.** `IemMix.talkback`, `TALKBACK_INPUTS`, the
  state's `iem.talkback_inputs`, the mixes' `talkback_input` / `talking`, `who[].talking`,
  `talkback` in `GET /api/v1/iem` and `input_sources` kind `talkback` are gone. Phones
  talk into a Voice talkback channel whose source the desk routes. *(breaking)*
- Voice `talkback` channels. `voice-out`'s `<idn_talkers>` metadata (§E.30). The desk's
  `input_sources[n].talkers`, with input names showing who is talking.
  `RouterEvent::Metadata`.
- Voice latency modes. Site `latency` (`standard` / `low` / `datagram`) and
  `low_jitter_start_ms`, channel `latency`, `hello` / channel `latency` and `frame_ms`,
  `talk` `n`, QUIC datagrams, a site-wide `settings` message, `datagrams_dropped`.
- Voice sign-in with site tokens (`app:voice`, `aud.machine` `*`): `read` is a viewer,
  `control` keeps the user's own role, and a host-issued name is at most an operator. Site
  Manager `GET /api/v1/voice` (link `GET /api/voice`), link `POST /api/token`,
  `host::Handle::voice_info()`.
- token rules. Host token names are checked (no `key:` / `handset:` / `driver:` prefixes,
  no Voice suffixes). A re-made user's old tokens are withdrawn. The link `/api/token`
  never issues `app:site-manager` and caps `exp`. API-person and machine-bound tokens no
  longer sign in to Voice.
- Voice's QUIC presents Voice's HTTPS certificate (`link_cert_sha256` = `cert_sha256`).
  `hello.slots`, `slot`, `rtc_*`, `webrtc` in settings, `IDN_VOICE_UDP` and
  `IDN_VOICE_PUBLIC` are gone. *(breaking)*
- idn-voice-client `listen`, `allow_plain`, `Config::from_voice_info`,
  `Client::channel_id`, `idn_voice_channel_id`, `idn_voice_stats_json`, any microphone
  rate, re-joined channels. New crate `idn-voice-audio`.
- Node local API. `POST /enrol` is replaced by `POST /join {token|code}` and `POST
  /leave`. `GET /status` is the one `NodeStatus` (with `link`, `tags`, `sql`; `version` is
  now `node_version`). `NodeStatus.link` added. *(breaking)*
- link stream classes. `open_stream(…, class)` and `serve_streams(name, class, …)` on the
  Node and the Site Manager, `"class"` in `OP_STREAM`, `?class=` on the streams WebSocket,
  the yamux priority writer. *(breaking)*
- library. `library::scan` and `item_path` are removed. `read_catalog`,
  `Library::set_info` (`idn.library.set`) and `Library::move_item` (`idn.library.move`)
  are added. Items require `path`, and the catalog `version` is the index's place. IDN
  Data's library uses the Node's index (lasting ids; `lib_delete` to the trash with
  `confirm` / `reason`; `lib_move` answers `{id, path}`). *(breaking)*
- remote-support monitors in the capture's order (Desktop Duplication / xrandr), every
  monitor listed on Linux, `Monitor.id` added.
- network video decoding GPU first, by measuring (`idn_open_protocol::choose`).
  `IDN_GPU_IDCT` replaces `IDN_OBS_IDCT`, `IDN_SWITCHER_IDCT` and `IDN_DISPLAY_IDCT`.
- `host::Handle::remote_access`, `set_remote_access` and `reach`.

## [v0.4.9-Beta48] — 2026-12-07 (pre-release)

Crates 0.4.9. Built on 0.4.8: looser dependency pins for embedders, the desk saved when
its `Console` is dropped, and a wide bug run's fixes across the workspace. Not lab-run:
lab 642–650, the Windows zip.

### Changed

- **No exact version pins in library crates.** Dependencies such as `x11rb`, `fundsp`,
  `clack-host`/`clack-extensions`, `vst3`, `wgpu`, `windows` and `winit` now take
  compatible releases (`"0.13.1"`, not `"=0.13.1"`), so an embedder's lock can hold a
  newer patch (an embedder's x11rb 0.13.2 through winit). Still exact: `opusic-c`
  (its bundled libopus is part of the IEM/Voice wire format) and the napi crate's
  `napi` crates (a Node addon, never a dependency).
- **`idn_mixer::Console` saves on drop.** Dropping it now finishes a recording and saves
  the plugins' states and the desk, as the SIGINT/SIGTERM hook did. It never installs
  signal handlers itself (only the `idn-mixer` program calls
  `idn_open_protocol::shutdown::install`); an embedder keeps its own shutdown handling
  and either drops the console or calls `shutdown::run_hooks`.

### Fixed

- **Remote sites:** a remote site's machines all come through its one public address;
  the gateway counted each live trust relay against the 8-per-address handshake limit,
  so a campus's ninth machine went offline. Live relays now have their own limit (48).
- **Secure QUIC media:** the receiver's endpoint now refuses past 16 connections, 4 from
  one address, before the handshake (idn-extensions.md §E.8.4).
- **Node remote control:** keys and mouse buttons a viewer held down are released however
  the session ends (link lost, write failed, remote control turned off), not only on stop.
- **Node:** turning "approve programs" on, or adding/blocking a program rule, ends every
  loopback API session within a second (they kept full rights for up to 12 h; §N.8.1).
  Programs still allowed ask for a new token.
- **MQTT broker:** a session's owner is checked in the same step as the take-over (two
  logins racing on one client id could take another's session).
- **Site links:** an answer's buffer grows as bytes arrive, not to its claimed size.
- **Site Manager:** backups leave out the link's large-file store (`files/`; backups failed
  past 512 MB); restore accepts the largest allowed backup (§SM.8); an enrolment token's
  used mark is committed before the machine is enrolled; a revoked API key can't return
  after a failed save; expired update download tokens are dropped.
- **Mixer:** at most 256 snapshots/presets, names at most 64 characters (§M.4); OSC
  answers are rate-limited per address (§M.16); an IEM phone session can't be taken over
  by another user's token, and a move to a new address is audited (idn-iem.md §I.5);
  plugin "stuck" marks no longer outlive a host restart or the chain; the output thread
  is joined before the publisher goes.
- **IDN Voice:** talk recordings are finished and indexed off the hub lock (a slow disk
  held up every talker's sound); a recording whose file couldn't be made is never
  listed; call/answer audits written with the lock released; at most 30 calls a minute
  a session (idn-voice.md §V.2, §V.12).
- **Switcher:** a PTZ preset input moves the camera again after it was driven, zoomed,
  focused, stopped or sent home (§S.21); VISCA cameras at IPv6 addresses (`[v6]:port` or
  bare) are reached.
- **OBS plugin:** the tally sent back no longer keeps an old preview flag.
- **IDN Camera (Windows):** a picture being written shows the last one, not black; a
  display service killed mid-picture no longer leaves the camera black until every app
  closes it; ARM64 memory ordering on the reader.
- **AES67 receiver:** a gap longer than a second starts the blocks over at the next
  packet's own timestamp (they stayed stamped early for good).
- **idn-aoip:** the IDN source is stamped with the latency its flows actually play at
  (the largest in use), not the device's minimum.

### Known

- `idn-audio send --loopback` (Linux) still sets the PipeWire/Pulse environment
  variables while other threads run; a fix that opens the device without them needs a
  lab check first.

## [v0.4.8-Beta47] — 2026-12-07 (pre-release)

Crates 0.4.8. Built on 0.4.7: a desk clock that follows a named device, identify/1,
receivers' kinds, per-channel meters for IEM phones, and two bug runs' fixes. Not
lab-run: lab 642–646, the Windows zip.

### Added

- **The desk's clock from a named device** (idn-mixer.md §M.22, §M.28): `desk {"clock":
  "device", "clock_device": "HOST (name)"}` follows an IDN audio transmitter the desk
  receives, its rate measured from its sound's arrivals (`pace::Arrivals`, the same 30 s
  least-squares fit as the card's, used once it spans 20 s; a card's after 5 s). Gaps
  are filled from the stream's timecode: lost or dropped blocks still count as time
  passed, while a sender's timecode re-sync or a jump in its timeline doesn't. A step
  in the device's rate clears the readings and keeps the last good rate until new ones
  settle. Desks on site time share exact block edges. Refused without a name;
  clearing the name while `"device"` is chosen is refused; both kept with the desk, not
  taken from snapshots (a saved `"device"` without a name loads as `"auto"`). Not
  received or stopped: the automatic choice stands in and the problem
  `clock_device_missing` (warning, `device`) is raised after 6 s. The state's `clock` is
  `{source, chosen, device, ppm}`. Library: `pace::Pacer::set_device` and
  `pace::Pacer::device`.
- **`identify/1`** (idn-extensions.md §E.29), both ways on the control connection: a
  receiver asks its source, a source asks its receivers, to show where it is for 1–60 s
  (default 10), with three beeps only when the tone is asked for and the device plays
  sound. Library: `ext::Identify`, `ext::IdentifyError`; `Output::identify_receivers`,
  `Output::take_identify`; `Input::identify`, `Input::take_identify`;
  `Router::identify` and `RouterEvent::Identify { tx, identify }`;
  `idn_common::screens::identify` (the machine's screens through the local display
  service). **Opt-in:** a program announces `identify/1` only when its
  `InputConfig::identify`, `OutputConfig::identify` or `RouterConfig::identify` is set
  (default false); idn-audio (`send`, `recv`, `recv --routable`, and `mic` without a
  tone) and idn-display set it, every other program answers "doesn't support
  identify". A router passes on at most one request per transmitter a second.
- Desk (idn-mixer.md §M.30): commands `identify_input {input, seconds?, tone?}` and
  `identify_receiver {output?, receiver?, seconds?, tone?}` (errors in words; `output`
  `"desk"` or `""` is the desk's own output; taken while the desk is locked, but a tone
  is refused then; with a tone `identify_receiver` must name one receiver);
  `Console::identify_input`, `Console::identify_receiver`.
- idn-audio: `send` and `recv` (also `recv --routable`) take `--identify-led NAME` (Linux
  `/sys/class/leds/NAME`) and `--identify-blink-ms` (default 125); asked, they log, blink
  the LED and show the machine on its screens; `recv` beeps only when the tone is asked
  for; `send` and `mic` never beep.
- **Receivers' kind** (idn-extensions.md §E.5): `x_idn_stats` carries `kind` (`program`,
  `sound_card`, `asio_driver`, `network_device`, `desk`, `switcher`, `other`), filled
  from `InputConfig::kind` (a `Router` sets it on its inputs from its receiver's kind;
  idn-audio's `recv` says `sound_card`). `Output::listeners()` gives each
  connected receiver as `api::Listener {name, kind, transport}` (`other` when not said, a
  kind this version doesn't know, or in its first second).
- Desk state `listeners` (`{"desk": [...], "<endpoint id>": [...]}`, each `{name, kind,
  transport}`) and `Console::listeners()`.
- **Meters for IEM phones** (idn-iem.md §I.7.1, idn-mixer.md §M.26): the desk's push
  channel topic `iem_meters` (`{"type": "iem_meters", "seq", "ch": {"<id>": [peak_db,
  rms_db]}}`, each flow channel after its processing, before its fader), measured only
  while a channel reads them; the rate is the desk setting `iem_meter_hz` (0, 1, 2, 4,
  5, 10 or 20 a second; default 10; 0 none to any phone). idn-iem: `Receiver::set_meters`
  and `Receiver::meters` (C `idn_iem_set_meters`, `idn_iem_meters_json`). A push channel
  topic's rate is asked again each time it is due (`web::Engine::topic_every`), and a
  topic message of null sends nothing that time. The rates are exact whatever else the
  phone sends; a subscribe list carries on past a refused topic; the phone's meters
  show a refusal; an output's meter falls away when its rendering stops; the rules for
  `idn_iem_free` are stated in its doc.

### Changed (may break)

- The desk state's `clock.card_ppm` is now `clock.ppm` (the followed card's or device's
  rate against its label); `clock` gains `device`.
- `RouterEvent` gains `Identify` and is now `#[non_exhaustive]`: a `match` on it needs a
  `_` arm.
- `InputConfig`, `OutputConfig` and `RouterConfig` gain `identify: bool` (default
  false). `identify/1` is announced only when it is set: a program that relied on
  identify being announced for it must now set the flag. `RouterConfig` is built with
  `..Default::default()`.
- Desk endpoint ids are normalised on load to unique `eN` ids (a saved file with
  duplicate or odd ids gets new ones); endpoints are kept with the desk, not taken from
  snapshots (recalling one doesn't mark it changed).
- `audio::pace::Source` gains `Device`.
- `ext::ReceiverReport` gains `kind` and is `#[non_exhaustive]`: read its fields, don't
  build or destructure it exhaustively. `api::Listener` is new and `#[non_exhaustive]`.
- `InputConfig` gains `kind` (default none); build it from `InputConfig::new(name)` with
  `..`.
- Typed desk commands: `Command::Desk` gains `clock`, `clock_device`, `iem_control` and
  `iem_meter_hz`; `Command` gains `IdentifyInput` and `IdentifyReceiver`.
- The extension list a peer announces includes `identify/1` when identify is set (see
  above).

### Fixed

- `ConsoleConfig::block`'s doc lists the block sizes the desk takes (32, 64, 128, 256).
- Desk: `latency_test` works while the desk is locked.
- An input's `stop_using_gpu` (after a GPU loss) never reconnected it; now it does.
- A failed link upgrade left the input stuck; it now recovers.
- Session cleanup could stall every receiver for 5 s.
- Extension elements a peer didn't announce are ignored.
- idn-audio: plain `recv` reopens its device after it is unplugged and plugged back.
- idn-audio: `mic` registers as a program.

## [v0.4.7-Beta46] — 2026-12-05 (pre-release)

Crates 0.4.7. Built on 0.4.0; additions and fixes below. Not lab-run: off-site addresses,
DDNS and the tunnel (lab 640), the switcher items (lab 641), the Windows zip.

### Added

- Switcher: `SwitcherConfig::publish_program` (default on); off, the program runs,
  records and streams without being announced until `Switcher::publish_program(true)`
  (command `publish_program {"on"}`; state `published`). `OutputConfig::listed` and
  `Output::set_listed` / `listed` for any output.
- Switcher PTZ manual focus: `ptz {"move": "focus", "speed": −1 near … 1 far, 0 stops}`
  (`ptz::Move::Focus`); VISCA puts the camera in manual focus first, NDI/IDN cameras get
  `ntk_ptz_focus_speed`.
- Switcher VISCA camera replies: ACK, completion and error read as they come and shown in
  the state's `inputs[].camera` as `reply` (`{state: ack|done|error|none, error, ms}`)
  and `answering` (false after a command unanswered for the control's
  `reply_timeout_ms`, default 1000); a silent camera raises `camera_unreachable`.
  `ptz::Control::Visca` gains `reply_timeout_ms`, `ptz::ViscaLink::new` a reply timeout.
- Switcher streams and recordings fall back to the CPU's encoder (OpenH264, else
  libx264; Kvazaar, SVT-AV1) where the machine has no GPU encoder for the codec or it
  won't open; not on a machine set to `processor = gpu`.
- `web::httpc::get_with_up_to(url, timeout, limit, &policy)`: a body limit together with
  a `Policy`; an answer over it is refused while it is read, the error naming the limit
  (now exact: the body checked once read, no 64 KiB slack).
- Off site (idn-link.md §L.4.5, idn-site-manager.md §SM.17): the Site Manager's hello
  carries its addresses (`IDN_PUBLIC_URLS`); a machine joined by token keeps the newest
  list for its next connections (the link in use stays up), so a laptop taken off site,
  or a Site Manager whose address changed, is reached without a new token. The Site
  Manager's own DDNS updater: `IDN_DDNS=dyndns2|cloudflare|duckdns`, `IDN_DDNS_HOST`,
  `IDN_DDNS_TOKEN` (secret), `IDN_DDNS_SERVER` / `IDN_DDNS_USER` (dyndns2),
  `IDN_DDNS_CHECK_S`; the public IPv4 address from STUN, updated only on a change (or a
  DNS answer that stays wrong, at most daily), its state in `GET /api/site` as `ddns`.
  `IDN_DDNS_IPV6=on` keeps the names' `AAAA` too. A Cloudflare Tunnel run by the Site
  Manager: `IDN_TUNNEL=token` (`IDN_TUNNEL_TOKEN`, handed to cloudflared in its
  environment only; `IDN_TUNNEL_HOST`) or `quick` (a `trycloudflare.com` name), cloudflared
  installed separately (`IDN_CLOUDFLARED`), kept running, its address given to machines
  (pushed at once when it changes), its state in `GET /api/site` as `tunnel`.
  The Site Manager's README: reaching it from off site (DNS name, router DDNS, ddclient,
  tunnels for carrier-grade NAT).
- Site Manager: each online machine's `rtt_ms`, the link's round trip measured every
  10 s (N32). `idn channel --keep-going` carries on after a failed call, and each request
  line shows the transport (quic/tcp).
- `idn-node` host: `Config::link` (the link and modules) and `Config::local_api` (the
  local API's loopback address, or none) are separate (was one `link: Option<SocketAddr>`).
  `Config::hosted` runs the link with no local API, so nothing on the machine can enrol it
  through a port; `Handle::link()` gives the link in-process: `status`, `enrol`, `leave`,
  `send_message`, `send_values`, `request`, `next_command` (idn-link.md §L.9.1).
- Live streams over the link (idn-link.md §L.9.3, `OP_STREAM`): the site's services
  (`IDN_LINK_SERVICES`: a TCP target, another machine's service relayed, or
  `SiteManager::serve_streams`; limited by tags), a machine's services (`[[service]]` in
  `node.toml`, `Handle::link().serve_streams`) opened by the application
  (`SiteManager::open_stream`, the WebSocket `GET /api/machines/{fp}/streams/{service}`),
  `[[forward]]` loopback listeners, the local API's WebSocket `GET /streams/{service}` and
  `Handle::link().open_stream`. At most 64 streams per link (`IDN_LINK_STREAMS`,
  `[streams] max`), ended after 30 idle minutes (`IDN_STREAM_IDLE_S`); `stream.open` /
  `stream.refused` audited once a minute per machine and service.
- Large files over the link (idn-link.md §L.9.2, `OP_FETCH`): resumable, SHA-256 checked,
  both ways. A machine's file over 64 KiB (local API `POST /files`, now streamed to disk,
  or `Handle::link().send_file` / `send_file_path`) is offered and fetched by the Site
  Manager, whose `idn.file` event (with `download`) follows only once it is whole. The
  application uploads (`PUT /api/files/{id}`), lists, reads with ranges and deletes
  files and offers them to machines (`POST /api/machines/{fp}/files`); the Node fetches
  them into `files/in/` (local API `GET|DELETE /files/{id}`, MQTT `idn/local/file`,
  `Handle::link().files()`). Limits: `IDN_FILE_MAX_GB` / `[files] max_gb` (16),
  `IDN_FILES_MAX_GB` (100) / `[files] keep_gb` (50), `IDN_FILE_RATE` / `[files]
  max_rate`, `IDN_FILE_FETCHES` (4); file streams lowest priority on QUIC.
- channel/1 over TCP where UDP is blocked (idn-extensions.md §E.12.8): each endpoint
  also listens on TCP with its UDP port's number (TLS 1.3, same certificates and checks,
  yamux) and announces it (`tcp="1"`); QUIC first, TCP after 3 s. While on TCP, QUIC is
  tried in the background every 60 s (`IDN_CHANNEL_TCP_RETRY_S`,
  `ChannelConfig::tcp_retry`) and takes over once it answers; the TCP connection closes
  when the streams on it are done. `ChannelConfig::tcp = false` turns it off.

### Fixed

- Switcher streams and recordings on a machine with no GPU encoder for the codec were
  refused before the CPU fallback could run; a codec either side has is now taken. An
  output on the CPU stays there (logged once; new sizes and adaptive rates reopen the
  CPU's), a GPU encoder that fails three pictures in a row is replaced by the CPU's, a
  machine set to `processor = cpu` uses the CPU's first, and an encoder that won't open
  shows its outputs as `error` ("no encoder: …") after three tries instead of "ok".
  Kvazaar (HEVC on the CPU) keeps the keyframe interval.
- `web::httpc::request`: a caller's own `User-Agent` replaces the default one (two were
  sent; DDNS providers answer `badagent`).
- Update rollouts: each `sent` entry of a job carries `held: true` and `state` (`sent`,
  `held for the link`, `refused`) (idn-site-manager.md §SM.9.2).
- Live streams: a `machine:NAME` target shared by two machines is refused ("use its
  fingerprint"); the relay waits 10 s less than the opener; a half-closed stream still
  ends at the idle limit (idn-link.md §L.9.3).
- Large files: a file counts as taken only once the fetcher has checked and kept it;
  transfers reserve their bytes against the limits (uploads their `Content-Length`);
  `IDN_FILE_RATE` is at least 65536 and shared by a link's transfers each way; a busy
  holder queues a fetch up to 25 s; invalid `Range` headers get the whole file; a
  replaced file is never served with the other's description; a Node's copies of offers
  dropped (over `max_mb`, or with the outbox on a site change) are deleted, and leftovers
  swept at start (idn-link.md §L.9.2).
- Link: the Site Manager sends at most 16 addresses (the tunnel's included); a site
  change no longer counts as a failed connection (no error shown, no backoff); a connect
  attempt over a long address list is cut short by a site change or stop; a QUIC link is
  reused only for the same certificate; settings are pushed to 8 machines at once; a Node
  with `sites.max` sites checks for room before it uses a token.
- Remote screens: a start whose browser went away while the person was asked still
  finishes, and ends after 30 s with no viewer (the capture ran on unwatched); a failed
  start sends the machine a stop.
- Large files: a holder that can't read a file for a moment answers an error (retried),
  not "no such file" (which deleted the offer on both sides). channel/1 sends, fetches
  and serves give up after a stall (`ChannelConfig::stall`, 60 s) instead of waiting for
  ever; the holder's first answer may take up to 600 s (it hashes the file). The file
  limits are checked without walking the store under a lock; per-machine entries are
  dropped when a link ends; a channel/1 TCP connection that can't be identified is
  closed; opening a downlink or stream counts against its timeout.
- Trust: revoking a machine that had left the site now puts it on the site CA's deny
  list (it could join again with the passphrase or a token); a trust session is checked
  for revocation again as it goes online; a join code is used once even when two
  machines type it at once; a revoke or leave whose save fails still updates the CRL and
  closes sessions, then reports the error; a join withdrawn after approval marks the
  machine's record left again; pairing codes are compared in constant time.
- Site Manager API: an access token is refused when the users file can't be read (it was
  taken at its scope's role); token tags are checked when minted (400); a sidecar refuses
  a revoked machine's token before using it up; `GET /api/v1/api_keys` is for admins.
- channel/1: a request with no answer in time checks its connection (a 2 s ping the
  peer's channel answers itself); a dead one (a cable pulled) is closed, so the next call
  connects afresh instead of waiting on it until the 30 s idle timeout (lab F8).
- channel/1 over TCP: two devices connecting to each other at once (one fetching from the
  other while it makes calls back) could leave the fetch waiting for ever on the connection
  the duplicate rule closed. A TCP connection's streams now end with it, and a fetch cut so
  resumes over the device's other connection (lab F9). The duplicate of two TCP
  connections opened at once is retired rather than closed (served until its streams are
  done), and a request whose connection closed before it went out is sent again over the
  other (lab N35).
- `[files] max_rate` is bytes per second: documented in the Node's README with `[streams]`,
  `[[service]]` and `[[forward]]`, and a value below 64 KiB/s is warned of in the log
  (N34). `hosted_link --help` prints its usage instead of making a state folder (N33).
- Link updates: the Node's log line for a refused offer gives the version (the offer now
  carries it, N27); the Site Manager logs where a file fetch resumes (N29);
  `PUT /settings/node` with a table of the link's (`files`, `streams`, …) says to use
  `PUT /settings/files/node` (N30).

- `idn-site-manager` (sidecar): an `IDN_SITE_PASSWORD` that is too short is logged
  ("site password not taken: …") and the sidecar keeps running, as the full Site Manager
  does; it exited before.
- Releases: an offer signed with another key is refused with "signed with a key that isn't
  a trusted carrier key"; the Node logs every refused offer, over the trust connection
  and over the link.
- docs/MEDIA-API.md no longer says a release may be signed with IDN's own key.

### Changed

- Remote support: several sessions to one machine may run at once (each asked and audited
  on its own); written into idn-node.md §N.48.1 and idn-site-manager.md §SM.10.7.
- Updates: one rollout reaches every machine however it is connected (idn-site-manager.md
  §SM.9.2, lab N28). `POST /api/v1/update` (the panel) sends a machine that doesn't
  report on the LAN over the link (held until it connects; a staged rollout's first
  machine there followed by its `node/update`); `POST /api/updates` sends each machine
  that reports on the LAN there (with `all` also those not on the link), the rest over the
  link. Before, each reached only its own kind of machine. Its answer adds `refused`
  (`{machine, why}`: another carrier, the track, an install under way, a refusal on the
  LAN), the same for both kinds (N37), and names machines as the machine list does
  (N36). A refusal for an install under way no longer says "update: update:".

## [v0.4.0-Beta39] — 2026-12-04 (pre-release)

**0.4.0 is the baseline of the one product** (one IDN Node, one IDN Site Manager; the
editions are retired, below). It breaks the 0.3 API and the link: a 0.3 machine is
`too_old` at a 0.4 Site Manager. Start an integration from this release; the 0.3
entries further down are history.

### Added

- `idn-store`: one storage layer for every IDN server's state, redb (the default, files
  unchanged) or an application's Postgres (cargo feature `postgres`; `IDN_STORE`,
  `IDN_STORE_SCHEMA`, `IDN_STORE_MIGRATE`). `idn-site-manager` with its Voice and
  MQTT broker, `idn-node`'s outbox, Voice and the MQTT broker are on it.
  `Voice::start_with_store`, `Broker::open_store` / `open_store_as` take a store from the
  program. On Postgres the state folder's files are kept in the database too, a restore
  is marked in `meta`, and a folder that ran on redb is moved in at its first start.
- `idn-nat`: STUN, hole punching and port mapping (PCP, NAT-PMP, UPnP IGD) shared by any
  IDN program. `idn-site-manager` maps its QUIC port with `IDN_PORTMAP=on`
  (`IDN_PORTMAP_GATEWAY`); `GET /api/site` has `reach`.
- `idn-site-manager`: several tenants in one process (`IDN_TENANTS`, a JSON file, reloaded on
  SIGHUP), each with its own state, host name and trusted proxies.
- `idn-site-manager`: each machine's version status against the Site Manager's (shown, never
  acted on).
- `idn-site-manager-napi`: a Node.js binding of `idn-site-manager` for an
  application's own process (built by `scripts/build-napi.sh`; never published).
- `idn-store`: Postgres over TLS, as the URL's `sslmode` asks (`disable`, `prefer`,
  `require`, `verify-ca`, `verify-full`), with rustls and ring. The roots are the
  certificates in the PEM file the URL's `sslrootcert` or the new switch `IDN_STORE_CA`
  names — those alone, as libpq; with no file named, the public authorities. `sslmode` is
  ignored where there is no host name to check (a Unix socket, as libpq; an address in
  `hostaddr` alone under `prefer`). The default is libpq's `prefer`, so a store that
  connected over plain TCP now offers TLS first and falls back; `sslmode=disable` keeps
  it plain.
- `idn_mqtt::topic`: how IDN writes a name as one topic level (`level`), a machine's
  name as its own (`machine_level`) and a machine's level told apart from the machines a
  site already has (`unique_machine_level`), in one place for Voice, the Site Manager
  and the link. The broker is now the crate's `broker` feature, on by default; a crate
  that only names topics depends on `idn-mqtt` with `default-features = false` and takes
  none of the broker's network dependencies (`idn-voice` does).
- `idn-site-manager`: `POST /api/machines/{fp}/to {"topic", "payload", "retain", "qos"}`
  (operators; audited `machine.publish`) publishes on a machine's own broker — what
  `idn/<machine>/to/<topic>` does, over the API. It waits in the machine's queue while
  the machine is away.
- `Broker::set_commands` / `Broker::commands`: whether the broker hands over what a
  client publishes to a command topic. Off until a program says otherwise.
- `Store::set_files_cap`: the largest file the Postgres store keeps a copy of (256 MB by
  default).
- Remote support (screen, input, chat, the question first, the notice, the audit) to a
  machine that joined on the LAN and has no link, over its trust connection: `remote.*`
  requests as `<remote>` in `idn_node_set`, the machine's audit as `idn_node_message`,
  the screen on a dedicated trust stream (`<idn_starttls stream="true"/>`, then
  `<idn_screen session/>`), the same picture records. The link is used when a machine has
  both; `GET /api/screens` and `session.start` say which (`via`). New:
  `Authority::set_node_traffic` / `NodeTraffic`, `Authority::remote_node`,
  `Authority::node_online`, `SiteManager::remote_command` / `remote_via`,
  `link::remote::Uplink` and `Remote::handle_request` / `serve_trust`.

### Changed

- The trusted-proxy list is the library's (`web::headers::TrustedProxies`), JSON log
  lines the library's logger (`log::Format`), the version rule `idn_common::compat`.
- MQTT broker store errors read "database: …".
- `idn-site-manager` on Postgres: the tenants file's `schema` (each tenant its own, required);
  `backup` / `restore` / `restore-snapshot` refuse (back up the database instead); a
  moved redb file is renamed `NAME.moved`; Voice's and the broker's schemas are
  `SCHEMA__voice` / `SCHEMA__mqtt`.
- `idn-store`: `Store::restored()` + `clear_restored()` (cleared after the program's
  renewal); 4 reader connections.
- napi: `link` must be a loopback address; a second `close()` waits for the first; a
  `close()` during `open()` waits for the start and stops it. (All three now tested.)
- Trusted proxies match IPv4-mapped IPv6 peers; forwarded hops may carry a port.
- Switcher: its MQTT (connection, retained state, commands, triggers, the `mqtt` and
  `voice` cue actions) is removed; outside software reads the site broker and calls the
  API. `GET /api/v1/state` has no `mqtt` field and the schema no `mqtt_set`; a saved show
  holding an `mqtt` or `voice` action loads with it left out and named (`left_out`). Gone
  from the library with it: `web::auth::Via::Mqtt` and `Who::mqtt()`,
  `idn_switcher::show::{Action::Mqtt, Action::Voice, set_mqtt_publisher}`,
  `service::typed::MqttTriggerSpec`, and `idn_site_manager::mqtt_site::topic_name` (use
  `idn_mqtt::topic::machine_level`).
- MQTT broker: a store call made from a task tells the runtime it is about to block
  (`block_in_place`), so the worker's other tasks move to another thread instead of
  waiting for the disk or for the database.
- Voice: nothing of the store or the broker is touched under the hub's lock. A message is
  given its number and handed to its listeners under a lock of its own (so a client still
  sees messages in the order of their numbers) and published after it; who takes an
  instant call is read before the lock. On Postgres a slow database no longer holds up
  everyone's sound.
- Topic names, from the one rule (`idn_mqtt::topic`): a machine's level in
  `idn/<machine>/report` (its entry in the site broker's machine list) now keeps `_` and `.` (`Booth_2` →
  `booth_2`, was `booth-2`) and is cut to 64 characters; the link's health names
  (`health/{process,service,file}/<name>/…`) keep spaces and non-ASCII as written
  (`My Service`, was `My_Service`); in both those and the levels of `idn/<node>/v/<point>`
  only `/`, `+`, `#` and control characters are escaped, as `%XX` (`a+b` → `a%2Bb`, was
  `a_b`), and `%` is escaped too in a name that has one of them. Retained messages under
  the old names are not cleared: an outside subscriber pinned to one reads a value that
  no longer changes. Voice's channel topics and the link's machine topics
  (`idn/<machine>/…`) are unchanged.
- `idn_store::Backend::env_is_postgres()`: whether `IDN_STORE` names a Postgres database,
  in one place (the Site Manager's binary read the variable itself).

### Changed (may break)

- **Removed: `idn/site/machine/<topic>`.** A machine's entry in the site broker's machine
  list is `idn/<machine>/report` (retained), beside the link's `idn/<machine>/…`.
- **A carried machine trusts its carrier's release key only.** IDN's built-in release keys
  (`release-keys.txt`, `release::trusted_keys`) are gone: a Node checks an offer against
  its carrier's key alone (`host::Config::release_key`, or `idn-node update carrier …
  --key`), and the Site Manager's release store takes only the carriers' keys
  (`IDN_RELEASE_KEYS`, `carrier-keys.txt`), each for its own product.
  `idn-release show FILE --key HEX` needs the key. `release::trust_for_tests` removed.
- **One site password variable: `IDN_SITE_PASSWORD`.** `IDN_ADMIN_PASSWORD` is gone: the
  sidecar, the service, `--setup` and `admin-password` all read `IDN_SITE_PASSWORD`, and
  every one of them refuses the example's placeholder (`change-me-please`) with a log
  line (`idn_site_manager::env_site_password`).
- **The Node's local API answers what went wrong:** a site-locked Node's `PUT
  /settings/node` and `PUT /settings/files/{name}`, and `POST /enrol` refused by the lock
  or by the Site Manager: 403 (were 500/400); `DELETE /settings/files/{name}` of a file
  that isn't there: 404; a request whose `Host` isn't a loopback name: 403 "Host must be
  a loopback name" (was 401). `POST /files` and `POST /webhooks/{name}` take bodies up
  to 16 MiB (were 2 MiB), 413 above.
- **`host::start` refuses a `Config::product` that isn't a release product's name**
  (InvalidInput; was logged and dropped).
- **Site Manager API:** rollback and pin of an unknown machine, and stopping a screen
  session that isn't running: 404. `/api/health`'s `machines` and `online` count the
  machine list without revoked machines. A hole punch goes only to the IP the machine's
  link comes from (refused otherwise: behind a tunnel or reverse proxy, use a forwarded
  port). A message bridged from MQTT loses user properties named as the Site Manager's
  own (`machine`, `fingerprint`, `tags`, `id`, `time_ms`, `arrived_ms`), its
  `response_topic` and its correlation data.
- **`idn session` runs `idn-session`** beside `idn` (with the desktop worker), and
  `--autostart` writes `Exec=…/idn-session`. The unused `/ui/` files (shell, matrix,
  video, settings) are removed.
- **Postgres store:** a CA file (`sslrootcert`, `IDN_STORE_CA`) with `sslmode` unset or
  `require` checks the server's chain (`verify-ca`), as libpq does; an explicit `prefer`
  still checks nothing. A writer's statements end after 60 s
  (`IDN_STORE_STATEMENT_TIMEOUT`, new; 0: no limit; a URL's `statement_timeout` wins).
- **Version 0.4.0; the link's machines from 0.4.0** (idn-site-manager-sidecar.md §SC.3.5):
  the Site Manager's version status has `min` 0.4.0 and `max` 0.4.x, so a 0.3 machine
  shows `too_old` (shown, never acted on: it stays linked and can be updated over it).
- **One settings document for the Node** (idn-node.md §N.45, May break): `node.toml` holds
  the Node's own settings (as top-level keys and `[video]`, `[audio]`, `[clock]`, `[sites]`,
  `[[programs]]`, …) beside the modules'; `node.xml` is gone, not read (`own.xml` is
  `own.toml`). `GET /settings` shows the document without its secrets; `PUT
  /settings/files/node` and the new `PUT /settings/node` put the Node's keys in force
  through the Node, checked first. For embedders: `link::settings::write`, `write_text`
  and `restore` take one more argument, `node: Option<&dyn SiteStore>` (the Node's core;
  `None` writes the Node's keys to the file as given); `SiteStore` gains
  `set_node_settings` (with a default).
- Updates deliver the carrying application's releases, not IDN's (idn-site-manager.md §SM.9,
  idn-node.md §N.12.4): a release's `product` is any carrier's name (a-z, 0-9, -;
  `idn-release make --product NAME` required, `idn-release pubkey` added, `key-public`
  gone); the Site Manager trusts IDN's keys plus `IDN_RELEASE_KEYS` and `carrier-keys.txt`
  (`GET`/`PUT /api/releases/keys` over the link) and offers a release only to the machines
  that product carries (`managed_by`, the link hello's `carrier`, `node/carrier`); the
  Node's carrier is its host (`host::Config::product`, `release_key`, `on_host_release`) or
  the one registered with `idn-node update carrier PRODUCT --key HEX --run "… {package}"`
  (the local API reads it: `GET /update/carrier`), whose command is run detached with the
  package; rollback hands
  it the release installed before. Removed: IDN's self-update (`media`/`industrial`
  products, `update-apply`, `update-root`, `idn-updater`, `idn-update.path`, the folder
  copy and check-in), `host::Config::updates`, the marker `idn-updates-managed-by` and the
  setting `update.managed_by`.
- **One product: the editions are retired** (idn-site-manager.md §SM.0). There is no IDN Media and no IDN Industrial any more: one IDN Node and one IDN
  Site Manager, each with everything either edition had. The link to the Site Manager
  from outside the LAN (idn-link.md) is part of both. The renames, with no aliases
  (nothing was deployed):

  | Was | Now |
  |---|---|
  | `idn-site-manager-industrial` | `idn-site-manager` |
  | `idn-industrial`, `idn-helper-industrial` | `idn-node`, `idn-session` |
  | `idn-fake-machine-industrial` | `idn-fake-machine` |
  | npm `@adc-industries/idn-industrial` | `@adc-industries/idn-site-manager` |
  | ALPN `idn-industrial/1`, `idn-industrial-join/1` | `idn-machine/1`, `idn-machine-join/1` |
  | the link's WebSocket subprotocol | `idn-machine.1` |
  | tokens `IDNI1-…` | `IDNJ1-…` |
  | `IDN_INDUSTRIAL_ACTIONS`, `IDN_INDUSTRIAL_NATIVE`, `IDN_INDUSTRIAL_VOICE` | `IDN_ACTIONS`, `IDN_NATIVE`, `IDN_VOICE` |
  | spec idn-industrial*.md | idn-link.md, idn-site-manager.md, idn-site-manager-sidecar.md, idn-site-manager-tenants.md, idn-site-manager-napi.md |

  The `edition` field is gone from the status, the API and the update manifests.
- **No pages.** IDN serves no UI of its own: the Node's panel and the Site Manager's
  pages are gone, and the application that carries IDN shows its state and settings
  from the API. The one page left is the Site Manager's embeddable screen viewer, opened
  with a ticket from the API. A program gets a Node API session from
  `/api/v1/session?t=…` (it was the panel's `panel_token`).
- **No installers.** IDN ships no Windows installer, no `.deb`, no tray, icons or
  branding, and no update product of its own: the Site Manager delivers the carrying
  application's signed release. A release's assets are now components for that
  application's installer: `idn-windows-x64-VER-TAG.zip` and
  `idn-linux-x64-VER-TAG.zip` (each with a `-symbols` zip), the sidecar image's archive
  and digest, the napi tarball, and `SHA256SUMS`. `scripts/package.sh [--lab]
  [--sidecar] TAG` builds them into `Releases/VER-TAG/` (`--sidecar` adds the sidecar
  image and the napi tarball);
  `scripts/release.sh TAG` checks them and prints the upload command. How to install
  the components: docs/WINDOWS-COMPONENTS.md and docs/LINUX-COMPONENTS.md. The Docker
  images are `installer/docker/site-manager` (the full Site Manager) and
  `installer/docker/site-manager-sidecar` (the `-industrial` ones are gone); their
  compose files run a local image only (`pull_policy: never`; `IDN_SIDECAR_IMAGE` /
  `IDN_SITE_MANAGER_IMAGE` name a tag), and the sidecar archive loads as both
  `:VER-TAG` and `:latest`. Both zips carry `idn-release`; the Linux zip's `idn-node`
  has the SQL module's ODBC (`libodbc2` in `DEPENDS.txt`) and its `idn-session` real
  screen capture for remote support. `IDN_PACKAGE_SIDECAR=0` (or off/false/no) no
  longer turns the sidecar build on. `scripts/build-napi.sh` takes the build's tag
  (`IDN_BUILD`) and packs only variants built for it; `scripts/release.sh` refuses a
  napi tarball of another build.
- A Node that runs the Site Manager (`sitemanager.on`) puts its local MQTT endpoint on
  `127.0.0.1:1885` unless `[mqtt] loopback` says otherwise (idn-ports.md P.5): beside
  the site broker's 1883 on every address, a loopback bind on 1883 succeeded on Windows
  and took the machine's own clients from it.
- Linux `idn-node service install` makes the unit's extra groups `render video audio
  dialout` where missing (it made `input` instead of `audio`).
- Removed: the switches `IDN_APPLIANCE` (and the Node status's `appliance` field) and
  `IDN_UPDATE_CHECK_S`, which nothing read.
- **Removed:** the VB-CABLE option, the IDN Voice desktop app (`media/idn-voice-app`;
  Voice's web client and handsets are unchanged), the end-user guide (`tools/idn-guide`,
  `docs/guide`), and `scripts/dev/panels/`. `[profile.industrial]` is now
  `[profile.dist]`. `scripts/dev/profile/industrial_load.py` is now `link_load.py`.
- **A module's `enabled` defaults to off.** A module set on a machine runs only once it
  is turned on. Set up a machine without a window with `idn-node service install`,
  `idn-node join --token IDNJ1-…`, `idn-node secret set NAME --stdin`,
  `idn-node module set NAME FILE` and `idn-node module on NAME` (`--state` and `--api`
  choose which Node).
- **MQTT is a broker, not a command path**. On both editions the
  broker carries what is published and IDN acts on none of it; what a connected system
  wants done it asks for over the HTTP API.
  - `POST /voice/api/sos/{id}/ack` takes an optional body `{"by"}`: a program
  acknowledging for a dispatcher names them, as the MQTT command's `by` did. Without it
  the caller's own name is recorded, as before.
- **IDN Voice takes no MQTT commands at all.** `idn/site/voice/cmd/message`,
    `cmd/driver` and `cmd/sos_ack` are gone, with the `driver_result` event that answered
    `cmd/driver` and `idn_voice::hub::Hub::mqtt_command`. `idn/site/voice/…` is now the
    Site Manager's own subtree on both brokers, which clients read. Use
    `POST /voice/api/messages`, `POST /voice/api/driver` and
    `POST /voice/api/sos/{id}/ack` (idn-voice.md §V.10). Gone with it:
    `idn_mqtt::Hook::Published` and `idn_site_manager::mqtt_site::SiteMqtt::on_voice`
    (with `VoiceFn`).
  - **`idn-site-manager` acts on a published command only with `IDN_MQTT_COMMANDS=on`**, off by
    default (`server::Config::mqtt_commands`): `idn/<machine>/cmd/<type>`,
    `idn/<machine>/res/<item id>`, `idn/<machine>/nack/<item id>` and
    `idn/<machine>/to/<topic>`. With it off those are ordinary topics — carried to
    whoever subscribed, acted on by nobody — and everything else is unchanged: status,
    values, messages, events, chat, the inbox's delivery, the `local/` bridge up from a
    Node, retained messages and persistent sessions. Instead:
    `POST /api/machines/{fp}/command`, `POST /api/dead-letters` and the new
    `POST /api/machines/{fp}/to`. An answer to a machine's `req/` has no API yet, so a
    site whose application answers machine requests needs the setting on.
    `GET /api/site` has `mqtt_commands`. A publish to
    a command topic is still acknowledged (it was carried, which is what a PUBACK says),
    so the log says once, the first time one arrives, that commands are off. A command
    held from before the setting was turned off is let go at the next start rather than
    run. With tenants (which have no broker) the setting does nothing and says so.
- **No two machines share a topic.** A machine's entry in the site broker's list and
  `idn/<machine>/…` (the link's) now both use `idn_mqtt::topic::unique_machine_level`: a
  name with nothing a level can keep, or the level `site`, gives `machine-` and the first
  8 characters of the fingerprint, and where two names give one level the second takes
  the first 6 of its fingerprint as well (`booth-2-ff99ee`). The site's list settles it by
  fingerprint order, so a machine keeps its topic across restarts; before this the two
  shared a topic and only one of them was published. The link's rule is unchanged (it
  settled this at enrolment already); for the site's list, a machine whose name gave `machine`
  is now `machine-<8 of its fingerprint>`, and the `idn/site/machines` array is in
  fingerprint order rather than the order the site enrolled them (each entry still carries
  its own `name`, `topic` and `fingerprint`; read it by those, not by position).
- **One machine list** (idn-site-manager.md §SM.7, May break): `GET /api/v1/machines`
  (new; the status's `machines`, the same list) and `GET /api/machines` list every
  machine once, whether on the trust connection, the link or both (joined by
  fingerprint), each `{fingerprint, name, enrolled_as, kind, admin, revoked, online,
  connections, version, compat, node, link, health, node_values, down_waiting,
  attention}` (`down_waiting`: the `to/` items kept for it until its link is back; 0
  without a link).
  `GET /api/machines` no longer gives the link's records at the top level: the record is
  under `link` (`topic`, `tags`, `carrier`, `enrolled_ms`, `last_seen_ms`, `left`), its
  connection is `link.online`, and `online` is now true or false, either way; `compat`
  stays at the top (null without a link record). The status's `machines` gain
  `connections`, `version`, `compat`, `link`, `health`, `node_values`, `down_waiting` and
  `attention`,
  and `online` is true for a machine on the link alone. The Node's report carries its
  health module's values (`<health>`, idn-node.md §N.11.2), so a machine on the trust
  connection alone shows them; the roll-up judges a machine on the link alone by its
  version and `node/update`. `DeviceHealth` gains `connections` and `health`, `online`
  either way. `idn/<machine>/report` is the machine's entry in that list. Removed:
  `SiteManager::machine_with_compat`, `SiteManager::linked_now` (now `link_sides`).

### Changed (may break): update delivery review

- Releases are kept and named by product and version (`releases/<product>/<version>.idnrelease`):
  `release::Store::{path, open, remove, piece}` take the product; `POST /api/v1/update`,
  `release/delete`, `POST /api/updates` take `product`; `DELETE
  /api/releases/{product}/{version}`; the trust connection's piece URL is
  `/release/PRODUCT/VERSION/PLATFORM`, the link's `idn.update.piece` carries `product`.
- A carrier's key signs its own product's releases only: `IDN_RELEASE_KEYS` entries are
  `PRODUCT:HEX`, `carrier-keys.txt` lines `PRODUCT HEX`, `/api/releases/keys` takes and
  gives `{"keys": [{"product", "key"}]}`.
- `idn-node update carrier` writes `update-carrier.json` itself (root, the state folder's
  owner or an elevated administrator only; no service needed) and its version flag is
  `--installed-version`; the local API's `PUT`/`DELETE /update/carrier` are gone (any
  program with the API token could make the Node run its command). Installers register
  before the service starts, and again after each install.
- `--version` asks a tool for its version only as the first argument.
- "Newest" release is by version, not signing time (`release::compare_versions`).
- `IDN_RELEASE_MAX_GB` caps the link Site Manager's uploads too (was 1 GiB there).
- `host::Config::product_version`: a hosted install cut short by the process ending is
  decided at the next start.

### Fixed (settings document review)

- `idn-node` settings document (`node.toml`, §N.45): write answers leave out `psk`,
  `lan_password` and `panel_pin`; a document that doesn't read as TOML is never shown as
  text, its errors give the line and column only, and writes and `DELETE` over it are
  refused (they dropped the Node's keys); a backup leaves such a document out and says
  why (`left_out`) and takes its Node part from the machine's own values (`own.toml`), not
  the site's pushed ones; passwords set through the document are no longer trimmed.

### Fixed (update delivery review)

- The link Site Manager serves `idn.update.piece` only for the release offered to that
  machine and of its carrier's product, and checks the beta/stable track on offers.
- A Node on the stable track refuses a beta release; an offer of the version installed is
  refused; downloads go to `updates/download/<product>/<version>/`; a staged or rollback
  package is checked against its manifest again before it goes to the carrier.
- One update lock per Node for the LAN and link paths and rollbacks; `installing` times out
  (`IDN_UPDATE_INSTALL_TIMEOUT_S`, default 3600) and a carrier command exiting non-zero
  fails the install; a failed re-install keeps the installed release's kept package; each
  `systemd-run` unit name is unique.
- The link Site Manager notes `node/carrier` from a machine's value batches (it was read
  only on a dead path, so a carrier registered after the hello waited for a reconnect).

### Fixed (Site Manager review)

- `POST /api/users` with no role keeps the user's role (a password reset no longer
  demotes to viewer); a change or removal there ends the user's `/api/v1` sessions.
  `SiteManager::set_user` now takes `role: Option<Role>`.
- Revoking is one behaviour from either API or the console (site CA, the `revoked` list,
  the record, the link closed); a machine the site CA lets in again comes off the list
  (a sidecar keeps its list for good). A machine that leaves is marked `left`, its link
  closed, and taken back with a `joined` event when it joins again.
- Two joins at once no longer get the same topic.
- A viewer's `GET /api/events` and `GET /api/dead-letters/{n}` leave payloads out
  (`payload_hidden`); a request refused for its role is audited (`refused`).
- A machine's own `remote.unattended` change now reaches it over the link.
- The link component stops cleanly when the host is dropped inside an async runtime; a
  removed tenant lets go of its QUIC port and database; the Windows sidecar service
  stops as the console one does.
- `IDN_VOICE=off` is honoured by the full Site Manager.
- The site's machines reach `idn/site/machines` and the journal with only the link on.
- Postgres: revokes, approvals and leaves reach the database at once (and at stop); a
  restored database's mark is cleared with or without the link; `--setup`, API and
  scheduled backups and restores are refused (the application backs up its database);
  `restore-pending*` never goes into the database; `IDN_ADMIN_PASSWORD` is set after
  the store put the folder back.
- Backups: Voice's open database copied consistently, `voice/rec` left out; the command
  line's backup of a stopped Site Manager leaves the audit out. An audit line the store
  can't take goes to the folder's file instead of being lost.
- `IDN_MQTT`'s TCP port is served by the link when the API was asked for but didn't start.

### Fixed (remote support over the trust connection review)

- Remote support (§SM.10.7): a clipboard or chat text over 256 KiB as it travels
  (`MAX_REMOTE_TEXT`; a request, answer or Node message over 512 KiB,
  `MAX_REMOTE_PAYLOAD`) is refused with an error both ways instead of dropping the Node's
  trust connection (chat API: 413); a session keeps its way (`via`) for input, stop and
  chat and ends when that way goes; `idn_node_message` is taken only from a Node's
  session, rate-limited (50/s, burst 20); a dedicated stream's first message has an
  overall 30 s deadline and revocation is checked again as it is kept; the station's chat
  replies go up the Node's current membership; the viewer page's input (`{events:[…]}`)
  is unwrapped before it goes to the machine, and the viewer is told why input was
  refused. `Remote::chat_reply` returns `io::Result<()>`; `Remote::set_trust_source`
  (new).

### Fixed (0.4.0 whole-codebase bug round)

- Node, remote support: stopping a screen session (or the desktop helper going away)
  ends it at once (it waited for one more picture, forever once the capture stopped); a
  screen start sent again for a session already starting or running is refused (it
  replaced the first's question or ran a second capture under one id).
- Node, link: settings and a revocation list from the site the Node just left are no
  longer applied to the new one (the old site's list written into the new site's slot
  stopped every connection to it); every failure after a settings change made a new
  site slot removes that slot.
- Voice: a handset leaves a password channel its driver's assignment put it in once the
  assignment no longer gives it (it stayed, as if it had typed the password); a person
  signed in over QUIC is no longer signed out within seconds (the password check had no
  stamp to compare); talk starts are limited to 120 a minute a session; history, missed
  talks and replays are read off the runtime's threads; handset enrolment counts wrong
  codes by the client's address behind a trusted proxy, and a right code takes back
  only its own try.
- Audit: a line's `detail` is at most 4 KiB (a bigger one is kept as its size), objects
  are cut at 64 keys and 8 levels; the file is trimmed by size as well as by lines.
- Discovery server: connections counted by address as the web server does (IPv6 by
  /64). Network ports: large bodies (uploads) only from a token that may change things.
- MQTT broker: a session made by a login-free local client can't be taken by a login;
  a client id containing U+0000 is refused; session expiry no longer removes a session
  whose client came back meanwhile.
- Site Manager: a machine's batch stream is at most 64 MiB and 1000 items (refused past
  it, sent again by the machine), at most 4 streams read at once a link, and its items
  are no longer copied before storing; a join item is at most 64 KiB; a sidecar
  snapshot copies Voice's open database consistently; a machine request waiting under
  an id is never replaced by another machine's (refused), and an MQTT answer counts
  only on the asking machine's own topic; a refusal matches a dead letter by machine
  and id.
- Media: encrypted-multicast and link-repair media count against an input's waiting
  limits (a slow decoder let them pile up without bound); an output refuses audio
  blocks over the total receivers take (channels × samples), and its carried-over sound
  never builds one; an HX input whose queue overflows keeps frames after a queued
  keyframe; in auto sync, an announced group delay is capped at the receiver's own
  maximum need plus a frame; a shared-memory picture whose planes don't match its
  format is refused.
- Switcher: Go and Back pick and fire their cue under one lock (a Go and a follow-on at
  once fired one cue twice; a cue added meanwhile could be fired in another's place);
  layer and global-layer ids above 2^24 from a client are refused or renumbered (the
  next id wrapped to 0); a recording with sound tracks refuses more than 7 before its
  destination opens; recordings started together take distinct file names.
- OBS plugin: routed audio whose router failed to start is started again on the next
  settings update; a settings change with one bad key changes nothing.
- Mixer: Loop turned on at the end of a virtual soundcheck plays what was read ahead
  before wrapping; the reader's seeks no longer hold the lock the desk's clock takes.
  Sound-card capture counters are atomics (no lock on the device's callback).
- Plugin host (VST3): a plugin's state stream is capped at 64 MiB.
- FFmpeg: an ingest whose stream has a subtitle or data stream before its sound or
  video picks the right packets (teletext went to the sound decoder: silence); the
  same for stills, device capture and screen capture; a keyframe the GPU refuses is
  decoded again in software at once; a login in a destination's address is hidden in
  logs and status.
- Remote input: held mouse buttons capped as keys are.

### Fixed (0.4.0 review)

- Postgres: the store warns once at its start when it reaches a database that isn't on
  this machine without checking its certificate (`disable`, `prefer`, `require`): the
  database holds the site's keys (idn-store.md §ST.2).
- Postgres: TCP keepalives (30/10/3) and a 60 s TCP user timeout unless the URL sets them;
  the writer sets the server's keepalives on its session. Connecting again after a lost
  connection, the writer ends its own old session if it still holds the schema's lock
  and waits up to 180 s for it (was 3 s: the Site Manager could not write until the
  server noticed, up to two hours).
- A file read failing for a moment (too many open files, an interrupted call) is tried
  twice more before it counts, and `users.json` that can't be read is left in place and
  the change refused, never set aside and replaced by a list with one user.
- A move from redb with a table the copy doesn't know fails before anything is copied.
- The MQTT broker's held messages: capped at 256 MiB as well as by count (oldest
  dropped), released a part at a time, and a release cut off by a failed publish no
  longer sends the messages already sent again.
- A WebSocket link whose peer stopped answering mid-close is closed after 3 s (it could
  hang, and the link never showed closed).
- `idn-node`: a deadlock between remote support's input and its stop; a site change
  while settings were being applied could apply the old site's; a module reload and a
  site refresh running twice at once; pushed settings applied after a site change had
  cleared them; a downlink item resent while the first copy was still being handed over
  was handed over twice; undoing a failed settings change could delete another site's
  new slot.
- `idn-node`: a poll's failed send and a revocation list that wasn't written are logged
  (were dropped silently); a failed outbox answer is logged with the command.
- Site Manager: a failed `PUT /api/site` audits the part already saved; a store read
  error no longer ends a machine's downlink (it waits and tries again); a cut-off
  release upload leaves no part file (and old ones are swept at start); the MQTT `to/`
  path has the same 10,000-item cap as the API, and revoking a machine drops its queued
  downlink items; a machine's own remote-support audit lines take the user from the
  Site Manager's session table (a session no longer there, and chat, as "station"),
  never the user the machine names.

### Fixed (Beta37 findings)

- The Node's link, on the WebSocket because QUIC didn't answer, tries QUIC again 10 s after
  it came up, the wait doubling up to `IDN_LINK_QUIC_RETRY_S` (new; default 300 s, 10-3600)
  (idn-link.md §L.4.3). Before, the first try came after 5 minutes: a QUIC try missed
  while the network came back (a cable plugged in again) left the link on the WebSocket.
- `idn-session` in its usual mode (which runs the desktop worker off Windows) has a log
  file (`idn-session.log`) and logs the library's lines: remote support's notice lines
  went nowhere.
- A machine enrolled on the LAN gets its first link record (`machine.linked`) under the
  name it joined with (the site's), not its hello's, which is the old name until the
  machine restarts after a rename.
- `idn-node`: a site's slot made while the site loop swept slots without a record could be
  deleted before its record was written, and the join or switch that made it failed with
  "No such file or directory". Making a slot and the sweep now take turns.

### Fixed (Beta36 findings)

- `idn-node`: a stopping Node (SIGTERM, the service stopped, a host program ending)
  closes its link to the Site Manager first and waits up to 1 s for the close to go out
  (QUIC's close with "the Node is stopping", or the WebSocket's close), logging "link:
  closed (the Node is stopping)"; the Site Manager lists it offline at once (it took
  about 32 s, the QUIC idle timeout). `idn-link`: `Link::close_sent` (new); the QUIC idle
  timeout is 10 s by default (was 30 s), keep-alives at a third of it, as the new switch
  `IDN_LINK_IDLE_S` (3-300) on both sides, so a machine cut off is offline within about
  10 s. `idn-node`: `LinkClient::machine_name`, `service::Running::close_link`,
  `service::default_machine_name` (new).
- `idn-site-manager`: every machine's link ending is logged with its reason ("NAME's
  link ended (quic, ADDRESS): REASON; offline"); a WebSocket link silent for two pings
  and 15 s (75 s by default) is closed and the machine listed offline (TCP held one for
  many minutes).
- `idn-node`: `restart_needed` (the local API, `idn-node module set|on|off`, the
  value `node/restart_needed`) lists the machine's name only when the name the settings
  give differs from the one the link runs with; it was listed whenever `node.toml`'s
  `name` differed from the file at the start (a `name` written with the same value, or
  where the Node ran on the computer's name). `link::settings::restart_needed` takes the
  running and the default name (signature change).
- `idn-site-manager`: a machine that joins on the LAN (code or approval) gets no
  link record; one is made when it first connects over the link (audited
  `machine.linked`, a `linked` event). A LAN-only machine on a site with public link
  addresses showed a `link` with `online: null`. The join is still a `joined` event and
  audited `machine.join`; revoking such a machine is still a `revoked` event. `idn-node`: a membership joined on the LAN is shown "over the
  link" (`via` `both`) only when this Node runs the link.
- `idn-site-manager`, `idn-node`: the machine's own name (its Node's set name, else
  the computer's) is its name everywhere: the link's hello sends it and the link record
  takes it at every hello, the Node's link status shows it; a token's name stays the
  enrolment's label (`enrolled_as`, the record's topic). A token-joined machine's name
  flipped from the token's to its own once it was also on the LAN.
- `idn-site-manager`: a remote-support session the machine refuses (the person said
  no, nobody to ask, remote support off) answers 403 `{"ok": false, "refused": true,
  "error", "reason"}`; it was a 500. `start_screen`'s refusal is an error of kind
  `PermissionDenied`.
- `idn-session --help` / `-h` prints its usage; it started the agent.
- `idn-open-protocol`: a membership not enrolled yet looks for its certificate in
  its folder before each join: one the Node replaced while a join with a code waited (a
  settings change) could be given the certificate after this one started, and went on
  asking without the code until a second code was typed.

### Fixed (Beta35 findings)

- `idn-store`: `IDN_STORE` takes libpq's key=value form too (`host=/var/run/postgresql
  dbname=idn user=idn …`), not only a postgres:// URL.
- `idn-node`: a `to/` message the local MQTT endpoint takes while no device has subscribed
  for it is held in `mqtt.redb` and goes when a session subscribes, in order
  (`IDN_DOWNLINK_HOLD_DAYS`, default 7, new); before, it was dropped and the Site Manager
  counted it done. `idn-mqtt`: `Broker::publish_or_hold`, `release_held`, `held` (new).
- `idn-node`: the library's log lines (the link, the local MQTT endpoint, the modules)
  reach the Node's log: `idn-node run` and the Windows service install
  `idn_node::host::library_line` (new) as the logger; before, none was installed and
  they went nowhere. New lines: "link: connected (…)", and for each item sent down
  "link: down ID (kind): taken | nothing on this machine takes it | refused" (taken ones
  at most one line a second); the Site Manager says the same from its side
  ("site manager: down ID (kind) to FP: …", with the retry).

### Fixed (Beta34 findings)

- `idn-store`: Postgres over a Unix socket (`host=/…` or `@…`, either URL form or
  key=value) connects without TLS whatever `sslmode` says, as libpq (`require` and
  `verify-*` failed the handshake); the start log says so once.
- `idn-site-manager`: a `to/` message the machine answers "nothing takes it" (its MQTT
  endpoint off, starting or failed), an error or no answer is kept and sent again after
  `IDN_DOWNLINK_RETRY_S` (default 30 s, new) and at the next link, not dropped.
  `idn-node` starts its local MQTT endpoint before its other modules.
- `idn-site-manager`: snapshots (`POST /api/snapshot`, `IDN_SNAPSHOT_DIR`) work on every
  Site Manager, not the sidecar alone. (May break: `SidecarOptions::snapshot_dirs` moved
  to `Config::snapshot_dirs`, read by `Config::link_from_env`; the napi option is unchanged.)
- `idn-site-manager`: a machine connected on the link isn't `offline` in `attention` while
  its first report is still to come (right after a token join).
- `idn-site-manager`: the site's name given at a token join (`site`) is the one the site
  is announced by on the LAN (a sidecar: its public address's host), so a token-only
  Node shows the same name as on finding the site.
- Docs: at `IDN_UPDATE_INSTALL_TIMEOUT_S` the Node stops waiting for the carrier's
  command but doesn't stop it; the command must give up by itself.

## [v0.3.12-Beta32] — 2026-12-03 (pre-release, source only)

### Added

- Industrial: a link starts on the WebSocket and moves to QUIC when it can, by a
  port-forwarded public address (`IDN_QUIC_PUBLIC`) or by hole punching (STUN,
  `IDN_STUN`), falling back to the WebSocket (idn-link.md §L.4.4). `server::Config` implements
  `Default`; build it with `..Config::default()`.
- Industrial sidecar mode (`IDN_SIDECAR`, idn-site-manager-sidecar.md): an application's
  own endpoint with an event stream (`/api/stream`), snapshots, revocations first,
  `restore-snapshot`, JSON logs; `idn-fake-machine-industrial` for tests; a Docker image.
- LAN passwords are limited per name too (20 wrong a minute from all addresses), not just
  per address; this machine and addresses that logged in lately are exempt.
- `idn-pin`: a pinned site CA accepts only its LAN certificates (`urn:idn:lan:`).
- A site gateway signs the address a relayed join came from; the authority counts and
  lists the join under it when the gateway is named in the options or marked a relay.

### Changed

- Crates 0.3.12.
- `idn_pin::Pin`: a certificate the pinned one didn't sign gets the `refusal` error
  (e.g. "enrol again"), not webpki's unknown issuer.
- The library's push channel (`web::events`) ends on a topic's 401 only; a 403 ("logged
  in, not allowed this") is that topic's error and the channel stays open.
- IDN Data downloads (`formats`, `download`) refuse IPv4 link-local hosts
  (`169.254/16`), as the Node's `request_download` does.
- Switcher: `show_load` reads a saved show as the startup does: an action this build no
  longer takes is left out and named (`{"left_out": [...]}`), not the show refused.
- Switcher: MQTT triggers can't be set to run an administrator's command (`mqtt_set`,
  `destination_save`/`remove`, `pco_login`/`logout`), as §S.35 says.

- `idn_voice::Host::password_stamp` (default `None`): a host that gives one has Voice's
  own logins and live sessions end when a user's password changes. Voice settings
  `guests_per_address` (10) and `guests_all` (200) cap guest sessions.
- Voice channel names can't contain `/`, `+` or `#` (they are MQTT topic levels).
- The library's web server answers a request with `Transfer-Encoding` 411, a bad
  `Content-Length` 400; a body shorter than its length closes the connection. Four of its
  32 connections are kept for this machine; other peers are counted per IPv6 /64.
- Switcher "until a time" timers count to the next time that time of day comes round.
- Industrial audits module pushes and removals, machine commands and inbox items done.

### Fixed

- Login limiter: a login the check itself refused as `TooMany` no longer marks the
  address as known for the name; the "counted against the name" decision is made once,
  so two logins at the same time take back the right counts.
- The ffmpeg gateway: a GPU picture that couldn't be read back left its time stamp
  queued (every later frame one late) and lost an asked-for keyframe.
- Switcher and display: a Windows network path (`\\server\share`) given for an input,
  a title's data or a logo was touched (Windows connects and offers the user's
  credentials) before being refused.
- Switcher: recordings with no home folder went into the switcher's own folder (beside
  its credentials); now its `files` folder.
- Industrial: the screen viewer's WebSocket refuses another site's page (same origin),
  as the rest of the UI does.
- Voice's JSON error layer leaves a compressed error body as it is and drops the old
  body's headers; the QUIC server frees finished stream readers on a long connection;
  the Site Manager's login refusals say why ("missing X-IDN-Node: 1", "another site's
  page"); the library's folder refusal names the real rule.

- Wide run:
  - UDP receive: one packet far ahead no longer makes thousands of good ones count as
    lost; encrypted multicast refuses replayed packets and follows a far packet or message
    number only when three agree.
  - The update floor rises only once the new release has checked in.
  - The temporary file of a saved file is created new, never through a link.
  - Video: a damaged packet costs that packet, not the capture or conversion; a codec
    error no longer ends a WHEP or site-link feed; the player's seek and position count from
    the file's start; the gateway's silence keeps to the pictures' time; odd sizes rounded
    to even; a recording ends (with its trailer) when its encoder does; a 10-bit encoder
    meeting 8-bit pictures reopens.
  - Mixer: snapshot, preset and desk saves can't write older data last; the VST3 IDN
    Send/Return allocates nothing on the audio thread and skips null buffers.
  - Switcher: undo forgets cue steps when the show is replaced and puts an input back
    where it was used; a setup load starts clean and keeps inputs it couldn't make; cue
    errors stay with their cue (5 kept); feeds' XML entities read in linear time.
  - idn-iem: replacing the event callback waits for calls of the old one.
  - Voice: an all-call lets go of a channel's floor when it loses talk there.

- A bug run:
  - Login limits count each address on its own and an IPv6 /64 at the per-name limit,
    so one phone can't lock a LAN out; Voice channel passwords use the shared limiter,
    per client address and per channel, and only a wrong password counts.
  - Join codes counted per IPv6 /64, the oldest address forgotten when full.

## [v0.3.11-Beta31] — 2026-12-03 (pre-release, source only)

### Added

- `idn-pin`: the pinned-certificate TLS check of the phone-side libraries (rustls and
  ring only): `Pin` (the certificate, its SHA-256, what a pinned CA signed whatever the
  name, public authorities when asked; its own refusal error), `sha256`,
  `parse_fingerprint`. idn-iem's receiver and idn-voice-client use it instead of each
  keeping a copy.

### Changed

- Crates 0.3.11.
- `idn_voice_client::parse_fingerprint` (now idn-pin's) also takes spaces between the
  digits, as idn-iem's did.

### Changed (refactor)

- Four oversized functions split into named steps, with no change of behaviour: the
  switcher's command dispatcher (a command table and handler files by area, as the Node's
  requests), the audio mixer's push (`bench_lanes` unchanged), the switcher's frame
  clock (a `Clock` with one function per stage) and the ffmpeg gateway's encoding loop.

### Fixed

- From a bug run of the above: the switcher's frame clock let go of its parts in the
  reverse of the old order (the sound and GPU first); the old order is back. The typed
  commands' test failed without ffmpeg. idn-pin documents which error a refusal carries,
  and refuses an expired certificate its pinned CA signed (tested).

## [v0.3.10-Beta30] — 2026-12-02 (pre-release, source only)

### Added

- `web::httpc::request_with(method, url, headers, body, insecure, timeout, &Policy)`:
  `request` under a policy's address check on its one connection (a request follows no
  redirects); a refused address is an error of kind `PermissionDenied`. `request` is
  `request_with` with `Policy::default()`.
- `idn-switcher --local-feeds` and `--local-cue-web`: let titles' own data sources, and
  the show's web actions, reach this machine itself (both off by default; see Changed).
- `idn_switcher::data::Access` and `SwitcherConfig::data_access`: where titles' own data
  sources may read from; `Switcher::title_data_allowed(&Source)` checks one.

- `web::sessions::{MIN_PASSWORD, check_password_rules}`: one rule for every LAN, site
  and user password, 8 characters at least (re-exported in `web`).
- `web::lan::{Large, start_when_large, start_for_large}`: a network port that takes
  bodies over 64 KiB on the paths given, only from a request carrying a valid token.
- `web::headers::came_by_https`, re-exported in `web`: whether a request came over HTTPS
  (directly, or by a trusted proxy's header).
- idn-common: `net::{split_host, with_default_port, resolve_with_default}` (IPv6 in
  brackets), `sync::CondvarOk` (waits that survive a poisoned lock),
  `text::percent_decode(s, plus_space)`, `fsutil::{file_inside, dir_inside,
  new_file_inside}`. `web::headers::split_host` and the ds module's `with_default_port`
  are now these.

### Changed

- Crates 0.3.10.
- **One HTTP error format in every program** (idn-site-manager.md §SM.3.7): a refusal or failure
  is a 4xx/5xx with `{"ok": false, "error": "<a sentence>"}` and `Content-Type:
  application/json`, as `web::Response::json_err` makes. **Not logged in is now 401
  everywhere** (no credential, or one expired or ended): the Media programs answered 403
  `not logged in` (the engines' LAN panels, the Node panel, the Site Manager, IDN Data,
  the Site Manager's large-body gate); 403 is now only "logged in but not allowed" (and a
  wrong password at a Media login). The shared `ui.js` reloads the page on a 401. The
  answers that were plain text are JSON too: the Node panel's (`not found`, `refused`,
  421 `wrong host`), its media links', the Site Manager's (`not found`, `refused…`, a log
  file's 404, `/metrics`' 401, a release piece's), the 421 of a panel on 127.0.0.1 and
  of `idn view`, WHEP's listening 400 (was `{}`). **Voice** adds `"ok": false` to its
  `{"error"}`. **Industrial** (Site Manager API and the Node's local API) answered plain
  text and now answers this JSON, its empty 404s with a sentence (204 stays empty); its
  pages and `idn-industrial` CLI show the `error`. A client reading the body as the
  message: read `error` from the JSON.
- The switcher's titles' own data sources (§S.20; not IDN Data feeds) follow IDN Data's
  rules: a file only inside the switcher's files folder (`files` in its folder, which itself holds credentials) or the machine's media folder, an
  address (and each redirect) never this machine unless `--local-feeds`. The `title`
  and `add_input` commands refuse others; a source restored from a saved setup or show
  fails its read with the reason. `data::Source::read` now takes `&Access`. An embedding
  program's `SwitcherConfig::default()` allows no files and no local addresses (the
  switcher service adds its two folders).
- A cue's `http` action no longer goes to this machine itself unless the switcher runs
  with `--local-cue-web`; refused, the action's error says so (nothing is sent). A desk
  by address (`mixer` with `url`) is unchanged.

- Passwords: the LAN password of the Node, desk, switcher and IDN Data, the site
  password, and Site Manager and Industrial users' passwords need 8 characters at least
  (some took 6 before, and the Site Manager's help said 6). Old hashes still verify.
- The switcher's `mqtt_set`, `destination_save`, `destination_remove`, `pco_login` and
  `pco_logout` are taken only from this machine or with the switcher's LAN password, not
  with a site token. A remote control asks the program that hosts the switcher, which
  calls it on this machine without a token.
- The switcher's file fields (recordings, a folder's listing, a title's picture) stay
  inside its folder and the machine's media folder; a `file://` address is refused.
- A cue's OSC action follows the `http` action's rule: not to this machine unless
  `--local-cue-web`.
- The desk's and switcher's local port honour a token the caller carries (its holder and
  scope, as on the network port); without one, the caller is this machine as before.
- The desk's OSC `/cmd` takes only the operator's commands (`osc::OSC_COMMANDS`), not
  settings such as plugin scans.
- IDN Data's downloads, and the Node's `request_download`, refuse an address any of whose
  resolved addresses is this machine (unless `idn-data --local-feeds`).
- IDN Data's network port takes uploads up to 5 MiB from a token holder (was 64 KiB).
- The Site Manager's Voice sign-in counts failed attempts per name with the panel's
  limiter. Industrial webhook tokens compare in constant time and an empty token never
  matches; IEM fingerprints must be exact hex. Voice and Industrial set secure cookies,
  and the Voice QR code uses https, only when the request came by HTTPS.

### Fixed

- From testing Beta30: a 403 for another site's page said "missing X-IDN-Node: 1"
  when the header was there (`web::Request::change_refused` gives the reason); a
  request a browser marks `Sec-Fetch-Site: cross-site` without an `Origin` is refused
  like a foreign `Origin`; Industrial's UI calls from another site's page get 403
  "another site's page" (were 401 "API key needed"); the Voice and Industrial servers'
  own refusals (a body that isn't the route's JSON, a bad path or query, a method not
  allowed, a body too large) are JSON `{"ok": false, "error"}` too
  (`idn_voice::http::json_errors`, an axum `map_response` layer).
- `host:port` with an IPv6 address in brackets, in the site link, Industrial transport,
  Voice app, Node and pairing (several split at the first `:`).
- The display's API and WHEP decode `%` escapes with one shared decoder (the copies
  differed, one mis-decoding some escapes).
- Eight waits on a lock that a panicking thread had poisoned now carry on instead of
  panicking in turn.
- From a bug run of the above:
  - a cue's switcher action could run `mqtt_set` and the other administrators' commands
    (a show saved with one is now refused, naming it);
  - a title's data source could read the switcher's own credentials: its files now live
    in `files` inside its folder, and only that subfolder is allowed (move your files);
  - a LUT filter read any path, a device or network share among them: now only from the
    allowed folders, 16 MB at most;
  - a cue's desk action by address could choose the desk's command: the address is
    `http(s)://host[:port]` or `osc://host:port` only;
  - the desk's OSC `/cmd` could set a strip's plugin inserts within its patch (refused);
  - `/cmd snapshot_save` is allowed again, the one save OSC may do (as `/snapshot/save`);
  - the desk and switcher stopped at start on a LAN password under 8 characters: they
    now run on without it (the network takes site tokens), saying why;
  - Industrial's session cookie lost `Secure`, and Voice's links and QR codes said
    `http`, behind the Docker setup's tunnel;
  - a Voice sign-in over its name's limit said "wrong name or password" (now 429);
    `idn_voice::Host::login` returns `Result<User, LoginRefused>`;
  - an Industrial webhook with an empty token was unreachable (it now takes the API's);
    the Industrial administrator's password counts characters, not bytes;
  - `[fe80::1%3]` lost its default port; `mqtt://[fe80::1%eth0]` was refused and
    `mqtt://sm:` taken;
  - a Windows network path was opened before being refused; a path ending in `/.` was
    taken as a file to write; `/api/v1/uploadX` had the upload's allowance.
- idn-common: `net::is_ipv6`, `fsutil::{read_capped, on_network}`.
- From a second bug run (after the refactor):
  - QUIC: a connection's `Closed` came before its streams' last messages (a large last
    frame could be lost to a receiver that stops at `Closed`); now always last.
    `quic::Client::close` waits up to 10 s in all for the receiver to have everything
    (2 s a stream before);
  - the same-origin check refused the Industrial UI behind a proxy that rewrites `Host`
    or adds the default port: `X-Forwarded-Host` and default ports are taken;
  - a right login from an address known for the name took back another's failure on
    the name; a try refused unchecked (over a limit) stays uncounted;
  - the Node panel answered another site's page 401 (now 403), and its local page forgot
    the session on any 403 (now on 401 only); the shared status poll reloads on 401 only;
  - Industrial answers an unknown address with the JSON error too;
  - library file names: trailing dots and spaces trimmed together; `CONIN$`, `CONOUT$`,
    `CLOCK$` are device names; IDN Data still reaches a folder made elsewhere whose name
    isn't Windows-safe;
  - a Windows service whose program panics now reports a stop and writes
    `service-error.txt`; a refused service registration is logged.

### Removed

- Library functions nothing called (the integrator checked first): `quic` client
  `debug_state`, `ext::secure_hello` (`secure_hello_ca` stays), `audio::pace::Pacer::
  set_reference`, `discovery::ds::source_advert_element` (`_with` stays),
  `node::rate::heard_yet`, `web::events::run_as_requests` (`run_as_requests_awaiting`
  stays), `api::Output::readers_on_this_machine`, the device's `via_node_endpoint`,
  `idn_common::supervisor::user_lock`.

### Changed (refactor)

- `trust::Authority::export_ca_key` returns `io::Result<Vec<u8>>`: an error when the CA
  key is held by the IDN Node (it returned an empty key, so a backup looked done).
- `idn_common::sync::Version` (a counter to wait on) replaces four copies; one name rule,
  `idn_common::fsutil::safe_name`, for names that become files or folders: the library's
  file names (a Windows device name gets `_`; at most 200 bytes, was characters), its
  folders, IDN Data's download folders and alert names now also refuse a trailing dot or
  space, `<>"|?*` and device names.

## [v0.3.9-Beta29] — 2026-12-02 (pre-release, source only)

### Added

- `idn_feeds::read_table_with(from, format, &ReadOptions)`: `files: false` takes only an
  `http://` / `https://` address, and `web: Policy` sets the redirect limit (`0`: not
  followed) and an address check run on every connection, redirects included, against
  the addresses of one name lookup. Ready-made checks `not_this_machine` (loopback,
  unspecified, this machine's own addresses) and `public_only` (also private, shared,
  link-local, multicast). A refused address is an error of kind `PermissionDenied`.
  The same in the HTTP client: `web::httpc::{get_with, Policy, AddressCheck,
  not_this_machine, public_only}`.

### Changed

- Crates 0.3.9.
- IDN Data reads a feed's address (and its redirects) never from this machine itself:
  an API client could have it read the machine's own local web APIs and show the answer
  in a preview. `idn-data --local-feeds` allows it.
- `node::Node::hold_site` is sent again after the client reconnects (a Node that
  restarted had forgotten it, and the program never knew). The Node refuses a hold from a
  program that is disconnecting, and takes IPC `site_hold on=` as true only for
  `true`/`1`/`yes`/`on`.
- `notices` / `Node::notices_since` and the Site Manager's events: a place past the
  newest (from before a restart) now gives every event kept with `lost` true; it gave
  none and `lost` false, so the events after a restart were missed silently.

### Fixed

- Remembered sites (bug run): the site loop could pair one site's enrollment with another
  site's slot during a switch and drop the wrong slot; the "one slot per site" merge never
  ran; a site that revoked the machine was deleted at the next switch instead of shown
  as revoked; a switch by hand was undone about two minutes later when the new site
  wasn't connected yet; leaving the site, or `server=`, was undone by the auto-switch
  while the Node ran; an automatic switch could ignore a hold taken during its 2 s
  search; leaving this machine's own site for another server left its Site Manager on
  and its slot kept, and a new site made afterwards could come up with the old one's CA;
  a failed change of server left a slot behind; retyping a pending join's address
  dropped it; a join in progress left its slot when switching; a machine locked when it
  moved to the slot layout stayed locked in every later site; a move into a slot cut
  short lost the membership at the next start; a Site Manager's message that waited
  while the machine switched sites was applied to the new site (its values kept as the
  new site's pushed ones): a message is now applied only if it came from the active
  site, checked under the same lock as a switch, else answered not applied.
- The Node panel lists the programs holding the auto-switch back (§N.43.5).
- `web::httpc`: an address with `?` or `#` and no path (`https://a.org?x=1`) took them
  for the host; the fragment was sent; a 204/304 without a length over TLS closed without
  its notice was refused.

### Documentation

- `idn_feeds::read` / `read_table` and `web::httpc::get` say how redirects are followed:
  up to 5, only to `http://` / `https://` (never a file or another scheme; `https` to
  `http` is followed), to any host unless a `Policy` limits it.

- The remembered sites' command-line keys (`idn-node set sites-auto-switch=off`,
  `sites-switch-after`, `sites-max`) in idn-node's README; Beta27's entry named only the
  dotted IPC names, which fail as command-line keys.

## [v0.3.8-Beta28] — 2026-11-30 (pre-release, source only)

### Added

- For a program that is the Node's client (an installed Node it found running):
  `node::Node::sites()` (`node::sites::Sites`: the remembered sites, the auto-switch and
  who holds it), `hold_site(reason)` / `release_site()` (the auto-switch held back while
  the connection lasts, ended when it closes), and `notices_since(after)`
  (`node::sites::Notice`: the Node's typed events, `site_switched` and `site_revoked`
  among them). IPC `site_hold`, `notices`. `idn-node sites` and the panel list the holds.

### Fixed

- A site switched to (or named in a notice) just after joining it had no id for up to
  2 s: switching by id failed and `site_switched` carried an empty id.
- `host::Handle::join_with_code`'s documentation said it is refused while in a site; the
  notice fields of `site_switched`, `site_revoked` and `too_many_sites` are documented.

## [v0.3.8-Beta27] — 2026-11-30 (pre-release, source only)

### Added

- **Remembered sites** (idn-node.md §N.43): a machine keeps its membership of several
  sites, one active at a time, and switches between them without asking a site to
  approve it again (a volunteer serving at two or three churches). Each site's
  certificates, pushed settings, routes and audio pool live in a slot of their own
  (`sites/site-N/`); the machine's own settings in `own.xml`; a site's pushed values
  apply only while it is active. The auto-switch moves to the one other remembered site
  found on the network when the active one is out of reach (settings `sites.auto_switch`,
  `sites.switch_after`, `sites.max`; on the command line `idn-node set
  sites-auto-switch=off`, `sites-switch-after=SECONDS`, `sites-max=N`: the dotted names
  are the IPC's and the panel's, and fail as command-line keys). Old state folders move into a slot at the first
  start, with nothing to approve again.
- `host::Handle::{sites, switch_site, forget_site}`, `host::Config::auto_switch`,
  `server::RememberedSite` / `SiteRole`; notices `site_switched`, `site_revoked`,
  `too_many_sites`.
- IPC `sites`, `site_switch`, `site_forget`; panel `site/switch`, `site/forget` and a
  "Sites remembered" list on the Membership page; `idn-node sites`, `switch`, `forget`.
- `trust::token::site_of(token)`: a token's site, read without checking it, for a
  client holding one key per site.
- `trust::Enrollment::close()`: ends a membership at once (its connection closed, nothing
  more acted on), for a holder replacing it with another.

### Changed

- `set_site` / `server=` with another site's address while in a site joins that site and
  keeps the active one remembered (it was refused with `already_in_site`). `already_in_site`
  now means a join code typed for the site the machine is already in.
- `server=` empty leaves every site inactive (still remembered); `leave` removes the
  active one.

### Fixed

- Leaving a site left its passphrase, lock, pushed settings, routes and audio pool behind:
  a machine that left a locked site was locked again by the next site it joined.
- A membership the Node replaced for another site (switched to, or left) kept its
  connection until its next read timed out, and acted on what arrived meanwhile (that
  site's revocation deleted its certificate here): now closed at once, and an enrollment
  no longer held acts on nothing more.
- After a new membership (a site switched to, a name changed) the Node's first report
  waited up to 30 s, the site showing the machine offline and refusing its settings.

## [v0.3.8-Beta26] — 2026-11-28 (pre-release, source only)

### Added
- The embedded Node joins a site as a standalone one does: `host::Handle::set_site`,
  `join_with_code`, `leave_site`, `sites_found` and `search_sites`.
- The embedded Node:
  - `host::Handle::token_check(engine)` and `web::TokenCheck::following`: token checks
    that follow the Node's current membership (key uses are reported through it).
  - `host::Config::product`: the host product's name, shown as who updates an embedded
    Node with its updates off.
  - `node::clock::clear_here`, `node::rate::set_here` and `node::video::set_here`: the
    hosting process also hears the machine's audio rate and video settings.
- `api::RouterSet::states()` and `api::RouterState`: each router running (full name,
  port) or failed (error, next try). The Node's status has `<router_state>` and the panel
  `router_states`; the Routers card reads Running · N / N failing / Starting / None set,
  and a failing router shows why.
- `Node::probe(app)`: connects to the IDN Node without making it the program's
  LAN-certificate membership or handing over its log and crash reports.
  `doctor::Options::node` passes an existing connection in.
- `log::eprint_logger` and `cli::SecureArgs::status_to_stderr`.
- Windows: `idn-node group-setup` and `group-remove`. They make the local `idn` group and
  add the user signed in at the console (also for Entra ID, silent and over-the-shoulder
  installs), and remove it only if they made it. The installer runs them before the
  service starts.

### Fixed
- A Node without its panel no longer hands out panel links (`panel_token` → `no_panel`)
  or reports a panel port or LAN panel; the Site Manager no longer offers a LAN link to
  it.
- Every exit of the Node after its endpoint is taken cleans up the endpoint, and every
  exit after its core starts shuts it down.
- A Node socket the caller may not connect to (not in group `idn`) counts as a running
  Node, not a stale file to remove.
- `site_now()` stops after a hosted Node stops; clock offsets are always finite.
- An embedded Node with its updates off reports itself managed by the host program
  (`managed_by_source="host"`), so the Site Manager no longer offers updates that fail.
- The Node's own routers are registered as outputs again (under "IDN Node" among the
  programs), so the status and the Site Manager report list them.
- Routers:
  - Their publisher retries with a backoff (1 s to 60 s) instead of every second.
  - Keep-awake holds while a router runs, not while routers are merely set.
  - `services_off` ids that name no service (the old `routers`) are dropped when the
    settings load.
  - A router's finder browses on the publisher's interface when one was given.
- sync/1:
  - With a lead, a picture whose hand-over time had passed while it decoded could
    overtake held pictures already due; they now go out first, in order.
  - The lead applies to pictures only. Audio is handed over at its instant, so sound
    played on arrival doesn't run ahead of the picture.
- idn doctor:
  - Running the doctor inside a program no longer takes away that program's
    LAN-certificate membership.
  - It asks the IDN Node once, and the media tests use the same Discovery Server as site
    trust.
  - With `--json`, stdout carries only the report.
  - `--only gpu` and an empty `--only` are refused.
  - The Windows Firewall check reads Group Policy's setting before the local one.
  - Reports from other versions load, missing fields as defaults.
  - An encrypted stream falling back to the control connection (UDP blocked) is a
    warning on `media.receive`, with the UDP fix; `media.encryption` stays ok.
- machine/1 on Windows:
  - A receiver opens another account's rings only when their owner is SYSTEM, the
    Administrators, its own account, or the `idn` group or one of its members.
  - A program outside the group no longer gives the group access to its rings.
  - The group must be a local group of this computer.
  - A group made after a program started is found within about 5 s.
  - A failed `Global\` ring falls back to the session's namespace whatever the error.
- The SO_PEERGROUPS test is skipped on kernels without it.

## [v0.3.8-Beta25] — 2026-11-28 (pre-release, source only)

### Added
- The IDN Node embedded in a product (docs/MEDIA-API.md, "Embedding the Node in a
  product"):
  - `host::Config::hosted(place)` sets no panel, no updates of the Node's own, and the
    host's own stderr and panic hook. `Config::panel` and `Config::updates` are new fields.
  - `host::running_node()` and `host::already_running(&e)`: one Node per machine. The
    endpoint is taken before anything of the Node starts. On Windows a taken pipe name is
    `AddrInUse` too.
  - `Handle::clock()`, `site_address()`, `site_status()` and `enrollment()`.
  - The site clock reaches `node::clock` in the Node's own process
    (`node::clock::set_here`), so a host's senders and receivers are on site time
    without connecting to itself.
- `api::RouterSet` runs a machine's routers from a `RoutersSetting`: it starts, switches
  and ends them, and retries with a backoff. `PublisherConfig::interface` is new.
- sync/1:
  - Synced pictures (`VideoIn`) and audio blocks (`AudioIn`) carry their presentation
    instant: `present_at` (this machine's monotonic clock) and `present_site_us` (the
    same moment on the clock frames are stamped with). Both are `None` for unsynced
    inputs.
  - `SyncConfig::lead` / `.with_lead(d)` (default zero) hands held frames over that much
    before their instant, so a display that renders to vsync itself can queue each for the
    right refresh. Late frames are still dropped by their real instant.
- machine/1: programs of other accounts in the trusted group read and write an
  output's rings as its own account does, e.g. a product's service and the desktop's OBS
  plugin, either way. The group is set by `IDN_SHM_GROUP` (default `idn`; `off`: this
  account only).
  - Linux: the group's members get the same memory, GPU import and gpu/1 buffers
    included.
  - Windows: the rings have an access list for SYSTEM, the maker and the group. They are
    in `Global\` when a service makes them, else in the maker's session; the offer says
    where (`ns`).
  - New `shm::Region::create_shared`, `open_shared` and `shm::Namespace`.
- `web::TokenCheck::pinned()` takes only tokens for this machine alone. One for any
  machine of the site (`aud.machine` `*`) is refused with the new
  `TokenError::NotPinned`, e.g. one token per display box under an `app:` audience.

### Changed
- The IDN Node runs its routers in its own process. Their messages go to the Node's log,
  and they start again when the machine's name, server, interface or trust changes. The
  panel's Routers card shows how many are set.

### Removed
- `idn router --from-node`, the Node's `routers` service, and `RoutersSetting::command()`.

### Fixed
- A site's `sync.group` setting no longer resets the program's sync delay, clock and
  lead.

## [v0.3.8-Beta24] — 2026-11-28 (pre-release, source only)

### Added
- `idn_open_protocol::doctor`: `idn doctor`'s checks as a library (a program's own
  diagnostics page). `run(&Options)` / `run_with(&opts, progress)` return a serde `Report`: each
  check with a stable id (`doctor::ids`), subject, title, status
  (`ok`/`skipped`/`warning`/`failed`), explanation and fix, plus the machine's facts
  (interfaces, multicast route, IDN Node, site clock, firewall, sources, media tests).
  `Options` picks groups and sets each wait. New checks: the IDN Node, the site clock
  (PTP state, lock, offset), and the firewall (ufw/firewalld on Linux, Windows Firewall's
  profiles). Interfaces are now looked at on Windows too (Wi-Fi, speed).
  `idn_ffmpeg::doctor::add` adds the GPU encoders and decoder (docs/INTEGRATION.md §7).
- `idn doctor --json` (the report as JSON) and `--only GROUP,…`.

### Changed
- `idn doctor` prints the library's report: a fix on its own line under its finding,
  and new sections for the IDN Node, the site clock and the firewall.

## [v0.3.8-Beta23] — 2026-11-28 (pre-release, source only)

### Fixed
- Captions: a Vulkan device drawn in software on the CPU (Mesa's llvmpipe/lavapipe,
  SwiftShader), listed when `GGML_VK_VISIBLE_DEVICES` exposes it, is no longer taken for
  a card of its own (nor chosen by "auto"); other GPUs keep their indexes.
  `idn captions --list-gpus` finding none says so when `GGML_VK_VISIBLE_DEVICES` is set
  (a number in it that isn't a device hides every GPU).
- Voice client library (tested on Beta22):
  - A talk the app still holds is started again when the server ends it with "link
    lost"/"no sound" even with none of its packets waiting; a move from the WebSocket
    back to QUIC mid-talk ended the talk.
  - `bye` "QUIC is off on this site" (the site turned its link off) resumes the session
    on the WebSocket at once, QUIC not tried until a `hello` offers it again
    (VOICE-CLIENT.md §12 step 5); it closed the client for good.
  - A link that dies without a word is left when a ping goes unanswered for
    `link_connect_ms` (at least 2 s) with nothing else from the server, not at the 30 s
    idle timeout: a talk moves to the WebSocket within seconds of UDP being blocked.
  - Out of a dead zone in seconds: while a reconnect try still waits, another starts
    every `retry_overlap_ms` (new setting, default 3000; 0: one at a time; at most
    three at once) and the first to connect is taken. A try begun in the dead zone held
    the session up to `ws_connect_ms` (10 s) after the network was back, so more of a
    long talk went past `hold_mic_s`.
- Voice: a handset's resume keeps the tokens sent since the one it came with (as §V.13.6
  says): two overlapping tries resuming with one token left the first's new token
  unknown after the second won, and the client's next resume became a fresh session
  (the held talk came under a new talker).
- Voice: sessions on the WebSocket get a `link` message (`hello`'s `link` block) when
  the site turns its link off or on; a handset moved to the WebSocket when QUIC went off
  goes back within seconds once it's on again (it stayed on the WebSocket).
- Voice, from a bug run on the Beta23 changes:
  - A second resume with the same token arriving just after the first (a client's
    overlapping tries) no longer fails its check under the lock: it resumed as a fresh
    connection and took the session over, ending the connection the client had kept
    with "this handset connected again", for good.
  - The resume's `hello` takes who the handset is (its driver) under the lock.
  - A change of the site's `link` setting while a session's `hello` was being made is
    no longer missed; WebSocket sessions are also told (`link`) when the listener's
    offer changes (its address or certificate); a settings save and its notice are one
    step (two saves at once could leave QUIC offered but every QUIC session ended).
  - Client: a ping is given the time the unconfirmed data ahead of it, past a live
    talk's few seconds (32 kB), takes at 32 kbit/s (a held talk's burst on a slow uplink was taken for a dead link, again
    and again, the burst sent anew each time); a ping isn't sent while the writer is
    full (the loop waited on it). What comes from the server puts the deadline off
    (the way down works) but never past three times `link_connect_ms` after the ping:
    a handset whose uplink died while it heard others talk noticed only when the server
    gave up on it (~30 s).
  - Client: each reconnect try keeps the network it began on (a change during the
    tries dropped the new connection at once), and a network change starts a try at
    once.
  - Client: a session taken by one of its own tries just after connecting resumes at
    once (no back-off); resumed elsewhere later three times in a row (another copy of
    the app with this session) ends the client (`Closed`).
  - Client: a network-change wakeup left from while connected no longer starts a
    second try at once (two resumes racing for nothing); a link that dies while the
    writer is full is noticed in seconds (counted from when no ping could be sent), not
    at the idle timeout; the QUIC move-over resets the ping accounting.
  - QUIC offered again (`link`) is tried within 1–5 s, spread between handsets, not at
    the next `link_retry_s`.
- `idn send`'s usage shows `--seconds`' default (30).

## [v0.3.8-Beta22] — 2026-11-28 (pre-release, with installers)

### Changed
- Captions: GPU choice; by default never an integrated GPU (it shares the screens'
  rendering): a discrete card, else the CPU. `idn_captions::EngineConfig::gpu_device`
  (`GpuDevice::Auto`, the default; `Integrated`, the old behaviour; `Index(N)`;
  `Name(S)`; one not found is logged and `Auto` used); `gpu: false` is still the CPU
  whatever it says. A machine with an integrated GPU alone now runs captions, and
  measures "auto", on the CPU. `idn captions --gpu auto|any|N|NAME` (`integrated` is
  `any`: any GPU, a built-in one too, a card still first; `--cpu` kept). `N` is a GPU's
  index in ggml's numbering (not its place in `gpus()`, which is sorted best first); a
  number of 100 or more no GPU has as its index is looked for as a whole run of digits
  in the names (`--gpu 3060`; `1` never finds "ADL-S GT1"); `index:N`
  and `name:TEXT` say which is meant, and `GpuDevice`'s text form writes numeric and
  keyword names as `name:TEXT`. `idn captions --list-gpus` prints each GPU's index,
  name, kind and memory (asked of the worker when one starts) and ends;
  `idn_captions::gpus_here(&cfg)` lists them. A GPU asked for that isn't here is logged
  once a process. The Node's `captions.gpu` (`auto`, `cpu`, `integrated` or `any`, a
  number or a name; control characters refused), "Runs on" on its Live captions card and
  in the Site Manager's machine settings; a machine's own setting (not copied to other
  machines nor kept in templates). The captions worker's protocol is 2 (the GPU choice
  in `load` and `devices`, and `gpus`); the engine uses only a worker of its own
  protocol (both ship in `idn`).
- API changes with it: `idn_captions::GpuDevice` (new enum; `parse` and `Display`
  round-trip, a blank name printed as `auto`) and `EngineConfig::gpu_device` (new field:
  build `EngineConfig` with `..Default::default()`); `idn_captions::gpus_here(&cfg)`
  (new); `idn_open_protocol::node::bridges::CaptionsSetting::gpu` (new field,
  `Option<String>`; `CaptionsSetting` is not `#[non_exhaustive]`, so a struct literal
  without `..Default::default()` breaks); `bridges::CAPTIONS_KEYS` is now `[&str; 7]`
  (was 6; `"gpu"` added); the IDN Node's typed status `CaptionsService::gpu` (new
  field, `String`, `#[serde(default)]`: empty is auto). The Media Site Manager's
  `GET /api/v1/settings_schema` fields may carry `other: true` (today only
  `captions.gpu`): values outside the select's options are valid, and a UI shows and
  keeps them rather than clearing them.

### Fixed
- IDN Voice: provisioning a handset with `issue: "credential"` takes the request's `url`
  (VOICE-CLIENT.md §10) as the first of `urls` and for the link; it was ignored.
- Panels: a select whose value isn't among its choices (set from the command line or
  the Site Manager) shows it, marked, instead of nothing, and a save keeps it; before,
  the next save cleared it. The desk's block set to 64 shows as the default.
- Linux ASIO driver list (`idn_asio_abi` `register`): a driver folder it creates gets
  mode 0775 and its files 0664 whatever the umask (a file of the same user already
  holding the same text but another mode gets 0664, best effort, and only when it is
  still that regular file); a folder already there, or a link to one, keeps its mode
  and owner, so registering again works for a user who doesn't own it.

## [v0.3.8-Beta21] — 2026-11-27 (pre-release, with installers)

Crates 0.3.8. The first public release with installers (Windows: IDN Media and IDN
Industrial; Linux: `.deb` for Debian 12, Ubuntu 24.04 and 26.04). Lab-checked on Linux;
the Windows installers are not yet checked on a Windows PC.

### Fixed
- Idle CPU (machines doing nothing should stay near 0%):
  - mDNS announcers no longer spin a core.
  - The Node's status no longer rebuilds, with device scans, four times a second; the
    drivers and virtual screens are read again every 30 s or after a change.
  - The desk's soundcheck reader sleeps until the desk takes a block instead of spinning.
  - Processes and connections that keep failing are tried again after growing waits (up
    to a minute) rather than every few seconds: display screens, the switcher's
    displays, streams and MQTT broker, the desk's plugin host, the Industrial session
    helper; the Node's IPC listener up to 2 s; IDN Data's timed-out probes up to 10
    minutes. A lost WASAPI device
    and an `idn audio` capture stay at 2–3 s, so a replugged interface is back quickly.
  - The virtual camera receives and decodes the source only while an app has it open.
  - The Industrial inbox is read again from the start only when a session subscribes, as
    a fallback every 5 minutes while a persistent session exists, else hourly (to let go
    of items past the hold), whatever the traffic.
  - A QUIC input's thread ends when its endpoint has ended instead of polling it.
  - Same-machine transports' polling wait (outside Linux) backs off from 1 ms to 4 ms
    while nothing comes.
  - The display service lists screens less often while none are found (10 s up to 30 s),
    and at once after a command reads the screens or changes a screen's settings or feed.
- The Node makes its media folder at start, so `media_send` works on a Node run by hand.
- Captions' "CPU (N threads)" label shows the threads a pass uses, not the machine's
  count.

### Changed
- The Site Manager's and the Node's pushed `state`: the live figures (uptime, CPU, clock
  offset, `last_seen`) no longer make a new version as they tick; they refresh about
  every 10 s. `GET /api/v1/state` returns the current ones.
- Switcher: `version()`/`wait_change()` unchanged (they move on timer seconds too); the
  new `state_version()`/`wait_state_change()` count only real changes, and the switcher's
  own watchers (saved mixes, pending shots, setups, MQTT) use them.

## [v0.3.8-Beta18] — 2026-11-27 (pre-release, source only)

Crates 0.3.8. The first release published in the public repository
(github.com/ADC-Industries/idn-open-protocol); development continues in a private one,
whose history is not published.

### Added
- **IDN Voice over IDN's link** (idn-voice.md §V.14; the client protocol in
  `docs/VOICE-CLIENT.md` §12): handsets connect over QUIC with connection migration, so
  a phone moving between Wi-Fi and cellular keeps its connection; the WebSocket stays as
  the fallback. ALPN `idn-voice/1`, mode open, one stream of length-prefixed frames
  carrying the WebSocket's JSON and sound messages; the first frame is `auth` (the
  handset's credential, `resume`, `have`). The same session as the WebSocket's (the
  code is now shared, `session.rs`): resume and `have` work across both. IDN Site
  Managers listen on UDP 29203 (the Voice HTTPS port's number; Industrial at
  `IDN_VOICE_HTTPS`'s address, `off` turning both off) with a link key of Voice's own
  (`voice/link.key`, carried by the site backup); the Docker images and compose files
  publish `29203/udp`; enrolment and provisioning answers and the QR link
  carry `link` (`HOST:PORT`s) and `link_cert_sha256` to pin; `hello`'s `link.quic` says
  where it is. New site settings: `link` (on), `link_connect_ms` (3000),
  `link_retry_s` (60), `link_keepalive_ms` (5000). API: `Voice::serve_link`,
  `Voice::serve_link_connection`, `Voice::offer_link`; in the library
  `link::ServiceListener` (services over the link for clients that hold no IDN key).
  Unauthenticated connections are counted until they sign in (64 at once, 8 per
  address; `ServiceListener::bind`'s `on_accept` gets a `ServicePending` to drop then)
  and their flow control is bounded (`ServiceTransport`'s `streams`, `stream_window`,
  `receive_window`; Voice: one stream, 2 × 64 KiB, 256 KiB); the stream and `auth`
  share one 10 s deadline. Frames to the server 64 KiB at most, from it 4 MiB (the
  server ends a session rather than write a longer one). Turning `link` off ends the
  sessions on it (`bye` "QUIC is off on this site"; clients resume on the WebSocket).
  The listener holds Voice weakly (Industrial: no reference cycle, Voice's store closed
  at exit); two listeners on one Voice each clear only their own offer.
- **IDN Voice's client library**, `core/idn-voice-client` (roadmap R.21): the client
  protocol (`docs/VOICE-CLIENT.md`) as a library for native apps, first an
  Android app on the Inrico B01. QUIC on IDN's link first, the WebSocket as the fallback
  and the move back (learning the link from `hello`, over a pinned connection only, when
  enrolled before it), resume
  with the newest token and `have` after a drop, Opus at 24 kbit/s with FEC in 20 ms
  frames sent only while talking, a jitter buffer per talker (from `hello`'s and each
  channel's jitter settings, growing after a stall, catching up on a backlog) with
  concealment, mixed to 48 kHz mono. A talk through a dead zone loses nothing: the
  microphone's packets are held while the link is down (`hold_mic_s`, 30 s, the oldest
  dropped past it and counted) and kept until a `pong` confirms them, then sent after the
  resume, the talk started again first, at 4× real time (listeners hear a late burst).
  In-band FEC is planned for 10 % loss (`fec_loss_pct`): at the 5 % first set, Opus coded
  none, and a dropped frame was only concealed.
  Rust API `Client` (`connect`, `join`, `talk_start`,
  `push_mic_i16`, `pull_speaker_i16`, `network_changed`, `close`, …) and a C ABI
  (`include/idn_voice_client.h`: `idn_voice_connect` with a JSON configuration and a JSON
  event callback, `idn_voice_talk`, `idn_voice_push_mic_i16`,
  `idn_voice_pull_speaker_i16`, …) for JNI. Its own two-thread runtime; nothing
  desktop-only, so it builds for `aarch64-linux-android` with the NDK (`cargo ndk … rustc
  --crate-type cdylib`; the crate itself is an `rlib`).
  Its bug run (before release): a silent link is noticed at `idle_timeout_s` (the timer
  restarted every loop); a QUIC dead zone the connection survives no longer loses the
  packets the server dropped after "no sound"; talks are numbered, so a restart starts
  the talk its packets belong to, once, and a late end of an older talk leaves a newer
  one; the app's other commands are kept until confirmed and sent again after a drop;
  stale network changes no longer end later connections; `busy` is a `talk` event; a
  connection shorter than 5 s keeps the back-off; `have` capped at 256 talkers; the
  jitter buffer jumps gaps a reliable link never fills, takes a replay counting from 0,
  and compares `seq` as serial numbers; 32 streams at most; `IDN_VOICE_CODEC`; `send_json`
  refuses `bye` and a `talk` with no target.

### Fixed
- **Captions take no CPU from frames** (an integrator's bug run): whisper.cpp starts its
  own threads each pass, and on Windows new threads don't inherit the caller's thread
  priority (ggml leaves them at NORMAL). whisper now runs in a worker process below
  normal priority by default (Windows: the below-normal priority class; Unix: nice 10);
  everything else of `idn_captions::Engine` stays in its program. New
  `EngineConfig::priority` (`Priority::Low` by default, `Lowest`: the idle class / nice
  19, `Normal`: in-process as before), `EngineConfig::worker` (the program to run; unset:
  the switch `IDN_CAPTIONS_WORKER` (`off`: none), else `idn` next to the program, then
  each `idn` on `PATH`) and `EngineConfig::worker_timeout` (120 s); `Engine::in_worker`
  and `Engine::priority` say where it runs. `idn_captions::worker::serve_if_asked()` makes
  a program a worker (`idn` calls it; an embedder can call it in its own `main` and set
  `worker` to its own program). A worker says hello first (protocol 1); a program that
  doesn't within 5 s is passed over for the next (GNU libidn's `idn` on `PATH`). whisper
  runs in-process only when no worker program starts and says hello (logged once a
  process). A slow pass is skipped and the worker kept; a worker that ends is started
  again after 1 s, 5 s, 30 s, then every 60 s (on the CPU after one that ended loading the
  model on the GPU), steps failing meanwhile, never in-process; a model the worker can't
  load is `Engine::new`'s error. Dropping the engine never waits: the worker is ended on a
  thread of its own. "auto" asks the worker for its device and measures there, under the
  machine's load at the time (delete `auto.txt` / `auto-multilingual.txt` to measure
  again). `idn captions` says a repeated step error once. Measuring a model no longer uses
  whisper-rs's `set_abort_callback_safe`, whose trampoline reads its closure as the wrong
  type (whisper-rs 0.16.0): the stop flag it saw was whatever lay there.
- **IDN Voice: a client that stops reading** held its session's writer for good, its
  JSON queue growing without end (the 10,000-behind check never ran while a write
  waited). A write that waits for the site's `idle_timeout_s`, or with 10,000 messages
  behind it, now ends the session (logged; a handset resumes). Server messages are held
  to 4 MiB on the WebSocket too.
- **IDN Voice: the site program's sessions** (Industrial's API key, user `api`) were
  signed out within 5 s, as a user missing from the site's users. A session signed in
  with the program's credential is now marked (`Who::api`) and not followed; hosts say
  which credential is the program's with `Host::is_program` (default: none; Industrial:
  its API key). Media has no program sign-in to Voice, so nothing changes there.

## [v0.3.6-Beta17] — 2026-11-26 (pre-release, source only)

The crates are version **0.3.6**. Coming from
Beta15, read Beta16's section too. This release removes IDN's own legacy
(nothing is deployed): "Changed (may break)" lists every change an
integrator could see, with what to use instead. The 23 largest files were split into
modules (public paths unchanged).

### Added
- **Network audio device settings changed from the Site Manager** (roadmap R.32 stage 2,
  idn-aoip-controller.md K.14). `POST network-devices/do` takes `set_latency`, `set_rate`,
  `set_encoding`, `set_aes67`, `set_preferred_leader`, `set_word_clock`, `identify`,
  `reboot`, `factory_reset` and `clear_config` (`value`; reboot and the resets need
  `confirm`, the device's current name) and answers with what the device reads back
  (`did`). `GET network-devices/settings?device` reads what a device has and offers (its
  rates, encodings, latency choices, AES67, clock, capabilities). Operators and up,
  audited, refused on a read-only site. **Each command is offered only once checked on
  real equipment** (none checked yet): until then it is refused with "not checked on
  real equipment yet (lab N)". The Node's lab switch `IDN_NETAUDIO_UNCHECKED=1` offers
  them for the lab runs. A value is sent only from the device's own lists. After a change
  the device list reads the device again at once.
- **`POST network-devices/do` answers `{ok, did}` for every op**, stage 1's (subscribe,
  unsubscribe, the renames) included: `did` says what was done.
- **IDN Voice handsets and drivers** (idn-voice.md §V.13; the client protocol in
  `docs/VOICE-CLIENT.md`). Handsets (an Android app on Inrico B01 radios) enrol
  once with a one-time code and its QR (`POST /voice/api/handsets`, `POST
  /voice/api/enrol`), or are provisioned with a credential at once (`issue:
  "credential"`); they sign in with `Authorization: Bearer idnv1.…` in both editions,
  never as administrators; their answers carry the Voice certificate's SHA-256 to pin
  (`VoiceConfig::cert_sha256`; IDN Media: the panel's). List, rename, revoke (live
  sessions end), remove, new code or credential. The dispatch system puts drivers on handsets and
  into their channels past those channels' gates (`POST /voice/api/driver`, MQTT
  `idn/site/voice/cmd/driver`): a live handset becomes the driver at once. SOS from a
  handset to every dispatcher until acknowledged (`sos`, `sos_ack`; MQTT `events`). A
  handset whose link drops keeps its session for `resume_s` and resumes with its token
  (`?resume=`), getting the sound that came meanwhile (store-and-forward); a fresh
  connection takes over its earlier session. Every timing and limit is a Voice setting,
  `POST /voice/api/settings` changes only the fields given, and channels may set their
  own store-and-forward and jitter values. `hello` carries `link` (ping, idle timeout,
  resume, jitter) and `media`.
- **IDN Voice over a slow link**: a WebSocket listener's sound waits in a queue of its
  own (each frame up to `ws_queue_s`, 10 s; the oldest dropped past that, counted in
  `status`' `frames_dropped`), where the newest was dropped as soon as the session's 256
  queued items were full. A talk with no sound for `talk_silence_s` (3 s) ends, so a
  talker whose link dropped no longer holds a half-duplex floor until the session times
  out.
- **IDN Voice over HTTPS in IDN Industrial**: Voice has a TLS port of its own,
  `IDN_VOICE_HTTPS` (default `0.0.0.0:29203`, `off`), with a self-signed certificate made
  once in `<IDN_DATA>/voice/` (in the backup); its SHA-256 goes to handsets to pin. Over
  plain HTTP, handset credentials, enrolment and provisioning are refused (403) unless
  they come through the site's tunnel (a trusted proxy saying `X-Forwarded-Proto:
  https`) or the new `plain_handsets` setting is on. New `Host::trusted_proxy` (default
  false). The Docker image and compose file publish 29203.
- **IDN Voice resume without loss**: a handset's sound is kept after it is sent, for its
  window, and a resume's `&have=TALKER:SEQ,…` says what the client got: the rest is sent
  again (a silent cellular drop swallowed what was written into it). New settings
  `frame_budget_mb` (all queues together), `enrol_all_per_minute`, `plain_handsets`.

### Fixed
- **IDN Voice handsets (bug run on the new code)**: a driver's name was their identity,
  so a driver named like a site user passed that user's Auth and dispatch entries and
  read their direct messages, calls, recordings and settings. Handset sessions now have
  a key of their own (`driver:ID`, `handset:ID`; `hello.me.key`, presence `handsets[].key`,
  messages' and transmissions' `from_id`); `user` list entries never match a handset;
  site users' `users` presence no longer lists handsets. Also: expired sound was sent on
  resume (now dropped when taken or moved too); a long backlog starved replies and JSON
  was dropped past 256 queued (one frame at a time now, JSON never dropped, a client
  10,000 behind is closed); two resumes with one token could both win, and a revoke
  between sign-in and the session's start was missed (both checked under the lock now);
  the token a lost `hello` replaced is still accepted; clearing a driver left Open and
  Guest channels the assignment had joined; channel renames weren't followed by drivers'
  assignments; one-driver-one-handset wasn't atomic; enrolment throttling counted IPv6 by
  whole address, had no site-wide cap and codes could be 8 characters (now 10–16);
  `POST /voice/api/settings` took unknown names silently (now 400).
- The device list's AES67 (from a device's settings read) said "on" for a device set
  off: 1 is off, 3 is on (spec idn-aoip-control.md §4.2).
- **Key-request codes were not uniform**: the six digits came from a random `u32`
  `% 1_000_000`, so low codes were a little likelier. All codes now come from
  `random::code_digits` (drawn again past the last whole round).
- **`IDN_NODE=0`, `false` or `no`** used the Node anyway: only `off` was read as off
  (`node::endpoints`, `idn` commands). It now takes the switches' words.
- **A multicast group's key, and every id, could come from the clock** when the system's
  random generator failed (`quic::server::random_bytes` fell back to a hash of the time).
  There is one source now, `random::secure_random`, and it never falls back.
- **Damaged state files were read as empty and then saved over**: the library's
  metadata, a device's site options, the site authority's CRL number, the linked
  computers' keys, the update helper's files. They are set aside as
  `NAME.bad-SECS-PID-N` and logged (`fsutil::load_json` / `load_saved`).
- The library's tests left their temporary folders behind: they use `TempDir` now
  (removed at the end).

### Changed (may break)
- **Shared helpers** (consolidation, 2026-11-26; `STYLE.md` lists them). New in
  `idn_common`: `text::parse_on_off`, `text::on_off_setting`, `hex` (`hex`, `unhex`,
  `hex_upper_colons`), `err` (`other`, `invalid_data`, `invalid_input`),
  `epoch::secs`/`millis`, `fsutil::load_json`, `net::local_addr_towards`/
  `local_v4_towards`/`outgoing_ip`, `backoff::Backoff`, `log`, `win` (Windows: `wide`,
  `wide_os`, `reg_sz`, `reg_dword`, `windows_build`), `testing::TempDir`,
  `testing::wait_for`. In `idn_open_protocol`: `random` (`secure_random`, `fill`, `below`,
  `token_hex`, `code_digits`, `code_base32`), `hash` (`sha256`, `sha256_hex`),
  `secure::crypto_provider`; in `web`: `Headers`, `bearer`, `cookie`, `set_cookie`,
  `split_host`, `is_loopback_name`, `PinLock`, `PasswordChecks`, `LoginLimits`; and
  `update::fetch_package`/`FetchOptions`, `release::Store`/`safe_version`.
- **Moved**: `idn_common::text::hex`/`unhex` → `idn_common::hex`;
  `idn_open_protocol::squic::secure_random` → `random::secure_random`;
  `library::now`/`trust::token::now` → `idn_common::epoch::secs`. The old paths are
  removed. `quic::server::random_bytes` is gone.
- **One on/off rule**: every on/off setting (`captions.on`, `data.on`, `data.library`,
  `apps.*`, `sitemanager.on`, `audio.mic`/`speaker`…, `netaudio.*`, `parallel_decode`)
  takes on/off, true/false, yes/no or 1/0 in any case; empty is off (`parallel_decode`:
  unset). Errors read `KEY "VALUE": on or off`.
- **One logger**: `idn_open_protocol::log::set_logger` is `idn_common::log::set_logger`,
  so `idn_common`'s own lines (a clock restarted, a bad `IDN_MEDIA_PORTS`, a settings copy
  that failed) reach the program's logger; with none installed they still go to stderr.
  The session agent's lines (`node::session`) go through it too.
- **Linking without a site speaks version 3 only** (§E.28): the version-2 exchange (no
  last word from the asker) and the asker's fallback to it, 16 s later, are gone.
  `trust::pair::Heard::confirms` and `Asking::version` are gone (always version 3).
- **Network-audio rings**: the device's "shares channels" flag is gone (every device
  does): `idn_common::netrings::Rings::shares_channels` is removed and the desk's claim
  moved into the flag's place in the head.
- **Network-audio rings' version is 2**: the head's layout changed (the claim at byte 56,
  the features word gone), so rings of another build are refused ("not this build's
  rings"): a desk and a device on one machine must be the same build.
- The one-time admin code uses the typeable alphabet (`random::CODE_ALPHABET`: no 0/O or
  1/I) instead of RFC 4648 base32.
- Discovery's query pacing and the audio routes' retries use `Backoff` (same waits).
- `release::Manifest::from_json` requires `product`: a manifest without one is no longer
  read as IDN Media's. `to_json` always writes `product` and `track`.
- The update helper no longer removes programs older IDN versions shipped (idn-tray,
  idn-panel, idn-remote, idn-voice) after an update.
- `update`: a damaged `staged.json`, `pending.json` or `result.json` is set aside and
  logged instead of read as none; the helper writes its job and result whole (beside,
  then renamed). A damaged `newest-installed` refuses the update ("remove it to take any
  release again") instead of allowing any release.
- `web::Logins` moved to `web::limits` (still `web::Logins`); `Logins::new(LoginLimits {
  per_address, per_name, window, known_for })`, `Default` still 5 a minute per address;
  `attempt_as`/`succeeded_as` also count per name (20 a minute by default).
- Logins (`web::Logins`): a right password takes back only its own try (not the address's
  other failures); an address that logged in as a name passes that name's limit for
  `LoginLimits::known_for` (default a day). The MQTT broker has no per-name limit.
- `web::TokenCheck::carried` and `PasswordGate::who` read the token with `web::bearer`:
  the scheme in any case, any white space; `Authorization: Bearer` with an empty token is
  no token (the session or `?token=` is used, not a 401).
- `web::loopback_host` takes every loopback name (`is_loopback_name`: 127.0.0.0/8,
  `*.localhost`, `::ffff:127.x`, `[::1]`); `web::lan_host_ok` refuses a bracketed Host
  whose port isn't a number. An in-process input (`InputConfig::local`) matches any
  loopback name.
- `web::client_ip` is new: the client's address, from the forwarding headers only behind
  a trusted proxy. `web::is_loopback_host` is new: strict, for Host-header checks (no
  `*.localhost`).
- `web::split_host` reads an empty port (`host:`, `[::1]:`) as the default port.
- The web server joins repeated `Cookie` headers, so `Request::cookie` finds a cookie in
  any of them (it read the last only).
- `PasswordGate` logins run at most 4 Argon2 checks at once in the process
  (`web::PasswordChecks::shared()`); more wait their turn.
- Simple mode's local PIN uses `web::PinLock`: a try counts before its check, checks no
  longer queue under one lock; still 5 wrong, then a minute.
- The panel certificate no longer deletes `panel.key`/`panel.crt` left by older builds.
- `web::httpc` reads `http://[v6addr]/` without a port (it kept the brackets).
- `idn_common::ports`: the notes on the old 79xx ports are gone (nothing used them).
- `idn-common` depends on `serde` and `serde_json` (for `fsutil::load_json`);
  `idn-open-protocol` no longer has the `hex` dev-dependency.
- **IDN Node, Site Manager, `idn`, tools; site trust's hello** (consolidation group A):
  - Site trust (§E.10.2): the authority serves version 2 hellos only. A hello without
    `version="2"` or later gets no answer (a device then sees no authority); every
    `idn_trust_ok` carries `join`. A join without a code in `code_and_approval` is always
    answered `code_needed` (the version-1 `closed` is gone).
  - Site trust (§E.10.4): a device no longer sends the old `psk_mac` join proof, only
    `psk_at` + `psk_mac2`.
  - `IDN_PANEL_URL` and `IDN_PANEL_APP` are removed (the panel window that read them is
    gone).
  - `idn_node::media::safe_name` is removed: use
    `idn_open_protocol::library::safe_file_name`.
  - `library::safe_file_name` is public (no folders, nothing hidden or `.part`, nothing
    Windows refuses, 200 characters); the Node's media folder uses it for files pushed to
    it, so a pushed `NAME.part` is refused. The Node no longer finds library items by their
    path (a program from before library v2): by lasting id only.
  - Node settings (`node.xml`): no more reading of the passphrase in clear (`passphrase=`),
    the old panel ports 7959/7960, the "Mixer" name for desks set up before "Network
    Mixer" (`netaudio_desk_named` no longer written), or a missing `welcomed` as done (a
    file without `welcomed="true"` shows the wizard). `hub.xml`, the "IDN Hub" state
    folders and the `idn-hub` service are no longer carried over or removed at install.
    A damaged `node.xml` is said once, through the logger (stderr when none).
  - `idn-node set` takes the documented dashed names only (`netaudio-on`, `audio-rate`,
    `update-managed-by` …): the dotted and underscored copies (`netaudio.on`, `rate`,
    `routers-list`, `update_managed_by` …) are gone.
  - `idn bridges` (the former name of `idn session`) is gone, with the cleanup of its
    autostart entry; `idn-session` no longer removes the old tray's autostart entries.
    The Node's `session_tray` module is `session_agent`.
  - Node updates fetch through `update::fetch_package` (4 MiB pieces): 4 tries a piece
    with growing pauses (2 s up to 8 s), progress every 5 %, a `.part` file until the
    package checks out.
  - Site Manager releases through `release::Store`: a release over 1 GiB, a version that
    can't be a file's name, or a file renamed by hand to another version is refused;
    deleting one that isn't there says "no such release" (NotFound).
  - Site Manager: logins (and the Node's LAN panel login) run through
    `PasswordChecks::shared()`; `/metrics` reads its token with `web::bearer` (any case
    of the scheme); Voice reads the panel cookie with `web::cookie`. A damaged
    `backup-schedule.json` or `mqtt.json` is set aside and logged, not read as off and
    saved over.
  - Site Manager: a machine's services list is its report's only (no list worked out
    for a Node without `<service>`); a clock is off only by its `enabled` setting; a
    network link is watched only when the report says `physical="true"`; an empty
    `captions.lang` is sent (English); a Node's network devices no longer need
    `changes="1"` to be pooled or changed (the Node no longer sends it); an update to a
    machine that hasn't reported `<update>` says so ("try again once it is online").
  - Node: `require`, `auto_site`, `welcomed`, `clock`, `approve_programs`,
    `link_requests`, `panel_site_only`, `site_lock` sent to it as a setting take any
    on/off word; the network-audio API's yes/no values and the Site Manager's form
    booleans too.
  - The Node's simple-mode PIN uses `web::PinLock` (same 5 tries, a minute).
  - The site MQTT's machine topic level (`mqtt_site::topic_name`) works per character as
    the switcher's: only ASCII letters are lower-cased (the Kelvin sign is no longer a
    `k`, `İ` no longer two characters), everything else `-`.
  - The Site Manager folder the Node makes is made private (0700) every time
    (`fsutil::private_dir`), not only when made.
  - `IDN_CLOCK_PORTS`, `IDN_NODE_INPUT`, `IDN_VOICE_PORT`, `IDN_VOICE_UDP`,
    `IDN_SITE_MANAGER_DIR`, `IDN_PASSPHRASE`, `IDN_BACKUP_PASSPHRASE`,
    `IDN_SITE_PASSWORD`, `IDN_TOKEN` and idn-release's PIN variables are read through
    `idn_common::switches`: set but empty is unset.
  - `idn-site-manager` and `idn-release` no longer depend on `sha2`; `idn-release`
    depends on `idn-common`.
- **Sound, ASIO, OBS, plugins, Voice app, network-audio device** (consolidation group C):
  - `idn-voice` (desktop app): a damaged `voice-app.json` is set aside
    (`voice-app.json.bad-SECS`) and logged, not reset and saved over; saved whole through
    `fsutil::write`. Server addresses on the old Voice port (`:7962/`) are no longer moved
    to 29203 (nothing deployed used it).
  - `idn-asio`: a damaged `asio.json` is set aside and logged; the driver starts on its
    defaults.
  - OBS plugin: a damaged `idn-output.json` is set aside and logged. The source's old
    `buffered` checkbox is no longer read (the `timing` list alone decides; unset is
    automatic), and SpeedHQ decoding `hybrid` is no longer read as `gpu`.
    `IDN_OBS_SHQ_GPU` takes on/off words (1/0 still work); `two_at_once` takes them too.
  - `IDN_AUDIO_HOST`, `IDN_CWASIO_DIR`, `IDN_PLUGIN_HOST`, `IDN_OBS_IDCT`,
    `IDN_SHQ_GPU_MOST_MB` are read through `idn_common::switches`: set but empty is unset
    (an empty `IDN_AUDIO_HOST` was "not available").
  - `idn-asio-abi` depends on `idn-common`; its registry reads trim the value and read an
    empty one as missing (an empty `CLSID` unregisters as "not listed").
  - `idn-aoip-device`'s network-device lines go to the logger (stderr when none is set).
  - A lost sound card's reopen waits use `Backoff` (same 3, 6 … 60 s).
- **IDN Industrial, IDN Voice, MQTT broker** (consolidation group D):
  - Industrial Site Manager: the web UI's logins go through `web::Logins` (5 wrong an
    address and 20 a name in a minute; a right password takes back its own try) and the process's `PasswordChecks`; its session cookie is made with
    `web::set_cookie` and its token is hex. The API key and the UI session are read with
    `web::bearer`/`web::cookie` (any case of `Bearer`, every `Cookie` header).
  - Industrial Site Manager: releases are kept through `release::Store`
    (`only_product("industrial")`, 1 MiB pieces). Another product's release is refused
    with "a release of media, not of industrial"; a file renamed by hand to another
    version is no longer offered.
  - Industrial Site Manager: a damaged `settings.json` is set aside and logged (the hold
    starts at 7 days). An `api.key` that is there but can't be read stops the start
    instead of a new key being made over it; a new key is 64 hex digits.
    `IDN_QUIC`/`IDN_MQTT` take any off word (and `none`); `IDN_DATA`, `IDN_API_KEY`,
    `IDN_ADMIN_PASSWORD`, `IDN_BACKUP_PASSPHRASE`, `IDN_TRUST_PROXY`, `IDN_HTTP`,
    `IDN_PUBLIC_URLS`, `IDN_VOICE_UDP` and `IDN_VOICE_HTTPS` are read through
    `idn_common::switches` (set but empty is unset). A bad `IDN_VOICE_HTTPS` is logged.
  - Industrial Node: a damaged `site.json` is set aside and logged (the machine starts
    not joined); a damaged `secrets.toml` is set aside and said (setting a secret wrote
    over all the others). An unreadable `api.token` is an error, not replaced. The local
    API's Host check takes every loopback name (`localhost` in any case, `127.x`, `::1`,
    with or without a port). Updates are fetched with `update::fetch_package` (4 tries a
    piece, 3 s apart, into `NAME.part`). Reconnect waits keep 1 s doubling to 30 s, each
    up to a quarter shorter at random. The state folder of the old name
    (`idn-node-industrial`) is no longer moved, by the Node or its helper.
  - Industrial: Voice's logins count in the web UI's login limits (the same
    `web::Logins`).
  - Industrial: rustls configs use `secure::crypto_provider()`; a dead letter kept
    without its op is no longer sent again as a message.
  - `idn-voice`: Voice's sign-in cookie is `SameSite=Strict` (was `Lax`); the console
    link's stays `SameSite=None; Secure` over HTTPS and is `Strict` over plain HTTP.
    Login and console tokens and IEM feed tokens are hex. Password checks take turns
    with the process's others (`PasswordChecks::shared()`; `http::CHECKING` is gone).
    `IDN_VOICE_PUBLIC`, `IDN_VOICE_CERT_SHA256`, `IDN_VOICE_URLS` are read through
    switches; a bad `IDN_VOICE_UDP` goes to the logger. A feed that keeps failing waits
    3 s, then 6 s … up to a minute (the first wait was 6 s). The `ring` dependency is
    gone.
  - `idn-mqtt`: logins take a `PasswordChecks` turn, then `Logins::attempt_as` (5 wrong
    an address in a minute, no per-name limit; a right one takes back its own try). An
    address that isn't one counts with every other such. Client ids made for clients that send
    none come from `random::token_hex` (a failed random fill gave all zeros). The
    `ring` and `data-encoding` dependencies are gone.
- **Switcher, desk, displays, IEM, network audio, Data, captions, FFmpeg, OMT, feeds**
  (consolidation group B):
  - Desk (`idn-mixer`): the state's `network_audio.routes_keep_others` is gone (every
    device keeps its routes on the channels the desk doesn't claim). `idn-aoip` no longer
    gives a desk that claims nothing every transmit channel: until a desk sets its claim,
    the routes play on all of them.
  - Desk: `Settings::parking_rule`, `Settings::first_route_parking`, `PARKING_RULE` and
    `Settings::renamed_snapshots` are removed. A desk saved before the first-route parking
    rule no longer has its parked channels unset at load; a `scene:NAME` user button is
    no longer read as `snapshot:NAME`; `scenes.json`/`scene.txt` are no longer carried
    over to `snapshots.json`/`snapshot.txt`; a matrix saved with the old 21 or 17 sources
    (before 2026-11-08 / 2026-10-27) loads its sources by position; the network desk
    (`--network-audio`) no longer copies the session desk's files into its own `network/`
    folder at its first start.
  - Desk: a damaged `desk-shape.json` or `snapshot-order.json` is set aside
    (`NAME.bad-SECS`) and logged (`saved_channel_count` gives `None` for it). OSC on/off
    strings take `parse_on_off`'s words in any case. IEM flow ids and group addresses come
    from the secure random source.
  - Switcher: saved data from before scenes is no longer carried over: a show cue, saved
    show, MQTT trigger or `mixes.json` entry that puts an input that isn't a scene on a
    bus fails as the API command does (a saved mix's bus stays empty); only a starter's
    own cues still get their `LABEL (scene)`. `setup_load` no longer turns a setup's
    `overlays` into global layers. A show's desk action is read with `snapshot` only (the
    `scene` key is refused). A stream destination's body takes `url` or `file` (the
    `target` alias is gone).
  - Switcher: `setup_load` refuses a damaged setup with the reason and sets it aside as
    `NAME.json.bad-SECS` (it answered "no setup"); damaged `templates.json`,
    `audio-offsets.json`, the Planning Center token and `format.json` are set aside and
    logged, not read as empty and saved over. Its warnings about saved items it couldn't
    make go through the library log (`switcher: …`), not stderr.
  - Switcher MQTT: triggers are matched with rumqttc's matcher (a topic starting with `$`
    no longer matches `+` or `#`). The machine's topic level (in the default base
    `idn/<machine>/switcher` and the client id) is made one character at a time: ASCII
    letters lower-cased, digits kept, anything else `-` (a non-ASCII letter could become
    an ASCII one, or two characters).
  - Display service: a damaged `screens.json` or `service.json` is set aside and said, not
    read as empty and saved over at the first change.
  - `idn-aoip`: the previous engine's state (`device-id` and its TOML files) is no longer
    imported at a device's first start (spec idn-aoip-device.md §10.5 marked not built); a folder
    with only an old `device-id` no longer stops a rename from being followed.
  - IDN Data: a damaged `rows.json` is set aside and logged. `IDN_DATA_PANEL_KEY` is read
    through `idn_common::switches`; the `sha2` dependency is gone (`hash::sha256_hex`).
  - Captions: the "isn't the pinned model" line goes to the library's logger (it was
    stderr).
  - FFmpeg: `IDN_DECODER`, `IDN_GPU_DOWNLOADS`, `IDN_VAAPI_DEVICE`, `IDN_GPU_ENCODER`,
    `IDN_VOICE_FEED_TOKEN`, `IDN_LISTEN_PASSWORD` and `IDN_VIEW_PASSWORD` are read through
    `idn_common::switches` (set but empty is unset). The viewer's, site link's and
    screen share's lines go to the library's logger (they were stderr). The listening
    state's `url` reads the Host with `web::split_host`/`is_loopback_name` (every loopback
    name; an IPv6 address kept in brackets) and, opened on this machine, gives
    `net::outgoing_ip()`. An ingest that keeps failing waits 2 s, then 4 s … up to a
    minute (the first wait was 4 s).
  - `idn-iem` has a dev-dependency on `idn-common` (its tests' waits and folders); the
    library itself still depends on nothing of IDN's.
- **Saved files and folders** (bug run on the consolidation, 2026-11-26):
  - `fsutil::private_dir` follows a link (a symlink to another disk, systemd's
    `StateDirectory` under `DynamicUser`, a Windows junction) and works on its target; it
    narrows to 0700 only a folder this user owns whose mode is wider, and leaves another
    account's as it is. It returns `io::Result<bool>` now (`false`: another account's).
    The Node's Site Manager folder and the Site Manager | Industrial's data folder log
    and go on instead of stopping (a link there stopped them; a folder this user may
    write but doesn't own gave EPERM at each start). On Windows a junction's target still
    isn't locked down (`lock_down_dir` refuses links): the Node now logs that.
  - `fsutil::load_saved` / `load_json` set a damaged file aside as
    `NAME.bad-SECS-PID-N` (was `NAME.bad-SECS`: two in one second, or two processes,
    replaced each other's copy), never over another copy, and only when it is still the
    file that was read (one saved meanwhile is left in place and the `Err` says so). The
    newest 5 copies per file are kept (`fsutil::KEEP_SET_ASIDE`;
    `load_saved_keeping` for another number), the older removed. New:
    `set_aside_copies`, `remove_set_asides`, `copy_aside` (the desk's snapshots use it).
  - New `fsutil::load_json_readonly` for a file only people write and the program never
    saves: never moved; the `Err` names the file, line and column. **`asio.json`** uses
    it: a damaged one is logged and left in place, the defaults used (it was set aside).
    Every other `load_json` / `load_saved` caller's file is written by its program, so
    stays as it was.
  - A removed secret takes its file's set-aside copies with it: `set_secret(None)` in
    IDN Industrial (`secrets.toml`), a Planning Center sign-out (`planning-center.json`,
    now written readable by its user only), the OBS output's passphrase cleared, simple
    mode's PIN wiped, a Site Manager user removed. Set-aside copies keep their file's mode
    (a hard link or rename of it).
- **IDN Node | Industrial with an unreadable `api.token`** starts without the local API
  and panel (the link, modules and MQTT run) and logs why; it stopped before, and under
  `Restart=always` started again and again. The token is still never replaced on its
  own: `idn-industrial token --new` makes a new one on purpose (the old one stops
  working; restart the Node and give the programs the new one).
- **Release versions that are Windows device names** before the first dot (`CON`,
  `PRN`, `AUX`, `NUL`, `COM0`–`COM9`, `LPT0`–`LPT9`, any case) are refused by
  `release::safe_version`.
- **IDN Media's Site Manager takes IDN Media's and the host products' releases only**:
  `release::Store::products(&[..])` (an allow-list; `HOST_PRODUCTS` stands for every
  product that isn't IDN's own; `only_product` is a list of one). An IDN Industrial
  release is refused at upload with the reason, and one kept there by hand is no longer
  listed or offered.
- **IDN Media's Site Manager takes releases up to 8 GiB** (was the store's 1 GiB, a
  limit it didn't have before the consolidation), `IDN_RELEASE_MAX_GB` to change it
  (whole GiB, 1–1024); `Store::max_size` sets any store's. **Integrators: say if a
  release for several systems can be larger than 8 GiB.**

## [v0.3.5-Beta16] — 2026-11-26 (pre-release, source only)

Everything after `v0.3.5-Beta15`. The crates stay 0.3.5.

### Added
- **ASIO instances on Windows** (asio-interface.md §A.6). `idn asio register NAME
  [--description TEXT]` and `idn asio unregister [NAME | --all]` now work on Windows too,
  from a terminal opened as administrator: each name is a key `HKLM\SOFTWARE\ASIO\NAME`
  with IDN's class id, an instance with its own settings and source. `--all` takes every
  name of IDN's driver off, the installer's "IDN" too. `idn asio list` shows each name.
  `idn_asio_abi::register(name, clsid, description)` and `unregister(name, clsid)`
  (Windows; the Linux ones keep their arguments). Uninstalling (`DllUnregisterServer`)
  now takes off every name with IDN's class id, not just "IDN".
- **The desk and IDN's routes share a network-audio device's transmit channels** (roadmap
  R.33). A desk in `idn-aoip`'s rings (`idn mixer --network-audio`) claims only the
  transmit channels its outputs go on, written in the rings' page before its first
  block; the device leaves it those and keeps playing its routes on the others (before,
  the desk had them all). `--network-audio-outputs N` sends only the desk's first N
  outputs to the device (`NetAudioConfig::outputs`). The desk's state `network_audio`
  has `out_first`, `out_count` and `routes_keep_others`; the device's log says which
  channels the desk has and which routes are left out for it. Compatible both ways: the
  page stays version 1 (an older desk claims nothing and has every channel; with an older
  device the desk keeps them all, as before). `idn_common::netrings::Claim`,
  `Rings::set_claim`, `claim`, `shares_channels`, `silence_channel`. Under the Node:
  `netaudio.desk_outputs` N (`idn-node set netaudio-desk-outputs=8`, the panel's Sound →
  Network audio, the Site Manager's form), reported in `<netaudio desk_outputs>`.

### Changed
- `idn_mixer::netaudio::NetAudio::new` takes the desk's output count as a third argument;
  `NetAudioConfig` has the field `outputs` (build it with `..Default::default()`).

## [v0.3.5-Beta15] — 2026-11-26 (pre-release, source only)

The crates are version 0.3.5. From Beta13: Beta14's section below too.

### Added
- **ASIO on Linux, cwASIO's way** (asio-interface.md §A.5).
  - idn-audio's ASIO host (`IDN_AUDIO_HOST=asio`, the `asio` feature, on by default) now
    builds on Linux too. It lists the drivers in `/etc/cwASIO/<name>/` (`driver` = the
    library's path, `description`), loads them with `dlopen` and `instantiateDriver`, and
    never closes them. IDN's own driver (`libidn_asio.so`) is left out, as on Windows.
  - IDN's ASIO driver builds as `libidn_asio.so` for Linux cwASIO hosts. It exports
    `instantiateDriver`, `releaseDriver`, `registerDriver` and `unregisterDriver`. Install
    it in `/usr/lib/cwASIO/` and call `registerDriver("IDN")` as root. The settings are
    `asio.json` in the IDN state folder, as on Windows.
  - `idn_asio_abi::DriverId` (a class id, or a registration and its library), `drivers_in`,
    `register` and `unregister` (Linux), and `IDN_CWASIO_DIR` for another list folder.
  - Instances (cwASIO's multi-instance drivers, §A.6): IDN's driver takes
    `future(kcwASIOsetInstanceName, name)` before `init`, with each instance's settings in
    `asio.json`'s `"instances"` and its own source name; IDN's host names the instance on
    Linux. `idn_asio_abi::kcwASIOsetInstanceName`, `idn_asio::Config::load_instance`,
    `idn_asio::DEFAULT_INSTANCE` ("IDN").
  - `idn asio list | register [NAME] | unregister [NAME | --all]`: the ASIO drivers
    (Windows and Linux), and IDN's listed for cwASIO hosts (Linux; register and
    unregister as root).
  - The `idn-media` .deb installs `/usr/lib/cwASIO/libidn_asio.so` and lists it as "IDN";
    removing the package takes its listings off.

### Fixed
- **A sound card's callback never waits for the network side** (audio mixer, every
  `Mixer` consumer: sound cards, the IDN ASIO driver's inputs, the OBS plugin). A lane's
  ring is also locked by the pushing thread through its level keeping; a callback finding
  it held now plays the block it copied the last time (and that comes off the ring's front
  afterwards, unless a cut took it meanwhile), and a lane added or let go never holds the
  callback up (the callback keeps its own copy of the lane list). Only a block larger than
  the last, a lane's first block, or the ring held through two callbacks running, still
  waits. What the callback played from its copy comes off exactly by the ring's own
  counts of frames cut or put in front meanwhile, so nothing plays twice; lanes let go
  are freed off the callback's thread, and the copy's room is made with the lane.
- **Two IDN ASIO drivers in one program** stopping each other from their callbacks no
  longer hang: on any IDN driver's clock thread, a stop only tells the clock to end, and
  start, buffers and rate are refused (asio-interface.md §A.4); a last Release there lets
  the object go on a thread of its own once its clock has ended.

### Changed (may break)
- `idn_asio_abi::DriverEntry` has `id: DriverId` in place of `clsid: Guid`, and
  `Loaded::load` takes a `&DriverId`. On Windows, use `DriverId::Clsid(guid)`.
- From another IDN ASIO driver's callback, `createBuffers`, `start` and `setSampleRate` of
  an IDN driver are refused (they were taken, and could wait on that driver for ever).

## [v0.3.4-Beta14] — 2026-11-26 (pre-release, source only)

### Added
- **Updates managed by another product** (idn-site-manager.md §SM.9). A machine whose IDN Node
  another product installs and updates itself takes no IDN Media update from the Site Manager.
  - That product's package writes `idn-updates-managed-by` (first line: its name) in IDN's
    programs folder. Or set `update.managed_by`: through Apply, or `idn-node set
    update-managed-by=NAME` as root / an administrator.
  - The report's `<update>` gains `managed_by` and `managed_by_source` (`package` or
    `setting`); `DeviceHealth` gains `update_managed_by`.
  - `POST update` leaves such machines out, each with "updates managed by NAME: update
    it there". The machine refuses the offer and a rollback too.

- **File conversion** (`idn_ffmpeg::media::convert`): a hard-to-play upload (ProRes,
  MPEG-4 Part 2, H.264 4:2:2, interlaced, variable rate, 44.1 kHz) made an MP4 of H.264 or
  HEVC 8-bit 4:2:0 at a constant rate with AAC 48 kHz stereo, faster than real time, on the
  GPU's encoder where there is one; progress, cancel, low priority.
- **More probe facts**: `VideoInfo::avg_frame_rate`, `base_frame_rate`,
  `variable_frame_rate`, `field_order`, `interlaced`, `bit_rate`; `MediaInfo::bit_rate`.
- **`media_send replace="true"`** (idn-node.md §N.25): the receiving machine replaces its
  file of the same name once the new one is whole and checked; the reply carries `offer`.
- **The sender's transfer says `sent`** once the receiver fetched the whole file
  (`Handler::on_served`, `channel::Served`; a fetch now reads the stream to its end).
- **The Site Manager's status** passes on each machine's `apps` and the services'
  `auto` and `runs`; the settings form has the display service's two switches.

### Changed (may break)
- `idn_ffmpeg::media::VideoInfo` and `MediaInfo` have new fields (above): code building
  them with a struct literal must add them (reading them is unchanged).
- A file fetch over `channel/1` now reads the stream to its end (up to 5 s) and fails
  if more bytes follow than announced. A receiver from before Beta14 lets the stream go
  early, so its sender shows `failed: … stopped the transfer` though the file arrived:
  during a mixed upgrade, trust the receiving machine's own `received`.
- `media_send replace="true"` is refused by a receiver from before Beta14.

## [v0.3.4-Beta13] — 2026-11-25 (pre-release, source only)

### Fixed
- **ASIO bug run** (the new host and driver):
  - The driver's notices (reset, rate, latencies) are now handled on the host's thread.
    Before, they raced the buffer switch.
  - Stopping waits for a switch in progress.
  - A stream dropped in a callback no longer deadlocks.
  - An open that timed out no longer leaves a stream running.
  - A panicking callback no longer aborts the program.
  - A refused open no longer interrupts the running stream.
  - A reset request sets the buffers up again.
  - Buffer sizes snap to the driver's granularity.
  - Probes are kept 60 s, failures included, and no other driver is loaded while one runs.
  - IDN's own ASIO driver is never loaded by the host (it joined the site at every listing).
  - A driver that won't start is "busy", not "missing".
  - The host's thread pumps window messages.
  - 32-bit containers with zero top bits are read with their sign, and NaN is read as
    silence.
  - IDN ASIO driver:
    - registered "Both";
    - stops its clock before the last release;
    - drops old callbacks on a failed `createBuffers`;
    - no longer echoes a host-set rate;
    - no longer claims overload reports;
    - gives no buffer for a negative channel;
    - no panic with a 0-channel routing input.
  - Second ASIO bug run:
    - Host: driver notices are atomics tagged with their run, never locks or allocation
      on the audio thread; one buffer switch at a time; latencies held outside the
      switch's state.
    - Host probes: answered and kept only on the host's thread; failures kept 5 s; the
      running driver is not asked about rates mid-stream; a driver busy because another
      runs keeps its last good formats in the pickers.
    - Host opens and resets: defaults prefer the running driver and put wrappers last;
      an open is checked for sample types and buffer size before anything stops; a reset
      takes the new buffer size; a stuck switch can't hang the host's thread.
    - An unplugged card reads as missing, not busy.
    - Capture and Playback report a stream the driver invalidated as lost.
    - IDN ASIO driver: a control lock (no two clocks from two threads), the clock thread
      told apart per driver, the latency read without locks, no allocation on the clock
      thread, a refused `createBuffers` stops the clock, null host pointers refused.
  - Third ASIO bug run:
    - Host: each run has its own gate, so a stuck switch can't hold the next runs, and its
      driver is set aside, never released; notices are one atomic with their run; a rate
      changed meanwhile is seen at set-up; the open's probe is kept for the defaults;
      the driver is probed again after a rate change; listings reuse old answers.
    - IDN ASIO driver: the last Release from inside the switch no longer touches freed
      memory; send blocks are about 100 ms; a stop from the first callback is no longer
      lost; dispose from the callback stops the clock; panics in the sender are caught;
      the seqlock is fenced.
- **Lost sound cards opened again:**
  - The desk's input card, and the switcher's card and monitor card, are opened again in
    place (`idn_audio::reopen`: after 3 s lost, 15 s to start, backing off to 60 s).
  - The desk's output card makes the desk start again (supervised; after its first
    minute; at most once in 10 minutes).
  - A lost card is an error in the desk's `cards` (`card_lost`).
  - idn-audio: a driver's "ended" counts once the sound has stopped too.
- **The IDN ASIO driver tells hosts when its latency changes** (`kAsioLatenciesChanged`),
  and its desk-clock reading is a seqlock.
- **`idn_audio::devices_known()`:** a listing made every minute (the display service's)
  doesn't load ASIO drivers already asked.
- **Windows: the Node checks that a program's log file is its own** (the file's owner
  against the program's account SIDs, on the handle it reads). Only drive paths are
  taken, an unknown account is refused, and old entries count once registered again.
  On Unix the registration check is unchanged.
- **The program's account is taken from the pipe connection** (Windows): the Node
  impersonates the client for a moment once it has written its hello, instead of looking
  up a process id that may have been reused. A log file's owner is a typed
  `diag::Owner` (a uid or SIDs).
- **ASIO host:** every channel count from 1 to the driver's full count is offered, so the
  desk taking 8 of 64 converts 8. `probe_device` on the running driver no longer opens a
  stream (two dropouts). The host is split into `asio_host/{device,probe,engine,switch}`
  with no behaviour change.

## [v0.3.4-Beta12] — 2026-11-25 (pre-release, source only)

### Added
- **The display service with no desktop (Linux, idn-display.md §D.8.9).** On a headless
  box the service holds the graphics cards (DRM master), names the screens by connector
  (`HDMI-A-1`, `DP-2`) and hands each screen's process a DRM lease; the same API, modes,
  hot-plug, identify, thumbnails, walls and sound. The IDN Node runs it from boot, with
  no one logged on, when `apps.display_boot` is on (`idn-node set
  apps-display-boot=on`, with `apps.display`); the Node's unit gains the `audio` group.
  `AppsSetting::display_boot` is a new public field (build it with `..Default::default()`).
- **`Authority::lan_client_config(fp)` / `Anchor::lan_client_config(fp)`** (an integrator's
  ask): a TLS client for a site machine's HTTPS ports (the display service's 29223, the
  Node panel) pinned to that machine's fingerprint, at any address; `Anchor::verify_lan_of`.
- **Identify on a wall tile** shows its place: `Wall R1 C2 of 2×3 · GROUP`.
- **ASIO without Steinberg's SDK**. New crate
  `idn-asio-abi`: the ASIO interface written from cwASIO's MIT headers
  (spec/extensions/asio-interface.md). idn-audio's `asio` feature is now IDN's own host (a
  cpal custom host; `IDN_AUDIO_HOST=asio` as before; f32 streams, input and output on one
  driver share its buffers); the IDN ASIO driver (idn_asio.dll) is all Rust (the C++ shim
  is gone). Builds need no `CPAL_ASIO_DIR`, bindgen or C++ for ASIO; the `asio-sys` patch
  is gone. Integrators building idn-audio or idn-display for Windows no longer compile
  Steinberg code. The cwASIO MIT notice ships in LICENSE.txt.

### Fixed
- **Pairings and joins dropped under load** (reported on Beta11): an interrupted socket read
  (EINTR: a debugger stopping every thread, a signal) was taken for a lost connection,
  ending the trust session and refusing the relayed pairings waiting on it; it is read
  again now (`transport::is_poll_timeout`, `proto::recv_into`).
- **A typed join code** is used up by the site's answer, no longer at the start of the
  exchange: a join cut short keeps it for the next try (it left the device waiting for
  approval with the code gone). Each answer has 10 s (was 10 s for the whole exchange).
- **`Enrolled{connected:true}`** is set once messages can go, and `connected:false`
  before waiting pairings are refused; `request_key` and `pairing_code` return
  `NotConnected` instead of dropping a message sent as the connection ended.

## [v0.3.4-Beta11] — 2026-11-25 (pre-release, source only)

Everything after `v0.3.4-Beta10`: captions in other languages and a cancel for their
downloads, pairing relays, `app:*` control tokens for administrators, and three bug runs
(the whole codebase by area, by kind of bug, then public APIs, Windows, recovery and the
day's own changes). The crates stay 0.3.4.
**Mark each box that relays pairings once** (`SiteCommand::Relay`).

### Added

- Captions in other languages: the multilingual whisper models tiny,
  base, small and medium (pinned like the others), `idn_captions::LANGUAGES` (24 common
  languages: code and name), `model_speaks(model, lang)`; "auto" picks among the
  multilingual models when the language isn't English. The IDN Node's captions take
  `captions.lang` (panel: "Language spoken"; Site Manager settings too; typed status
  `CaptionsService::lang`).

### Changed

- **Pairing relays**: only machines the Site Manager marks as relays
  (`SiteCommand::Relay { fingerprint, on }`, `Authority::set_relay`; `DeviceHealth::relay`,
  `EnrolledDevice::relay`) get the site's pairing codes, so only a client pairing through
  one is PIN-verified (`code_ok`). Through any other machine a pairing waits for a
  person. Before, any machine of the site could ask for its own code and verify its own
  request (a compromised display box got a lasting API key). **Mark each box that relays
  pairings once after updating.**

### Added

- Captions cancel (an integrator's ask on v0.3.4-Beta10): `ensure_model_stop`,
  `auto_choose_stop`, `Engine::measure_stop` take an `Arc<AtomicBool>`; set, they end
  within about a second (a download or a measuring pass included) with the error
  `idn_captions::STOPPED`, nothing left under the model's name.
  `web::httpc::download_stoppable` likewise (`ErrorKind::Interrupted`). Two downloads of
  the same model to the same folder at once are safe (each its own part file; only a
  whole, checked file is renamed into place).

### Changed (may need a change in a host)

- New public fields since v0.3.4-Beta10 (code that builds these structs field by field,
  e.g. in tests, adds them): `EnrolledDevice::relay`, `DeviceHealth::relay`,
  `CaptionsSetting::lang`; `SiteCommand::Relay` is a new variant (an exhaustive `match`
  adds it); `idn_captions::MODEL_LIST` / `MODEL_PINS` are now 9 long.

### Fixed (a bug run, 2026-11-25: public APIs, Windows, recovery, today's changes)

- Pairing relays: the program hosting the Node is recognised by its process, not its
  executable's path (on Windows the paths never matched, and on Linux not after an
  upgrade replaced the running file: its pairings lost their PIN). Errors through the
  Node keep their kind (`PermissionDenied`, `AlreadyExists`, …). A stale unnumbered
  admin answer from an older authority isn't taken by the next call; a disk error at
  the authority isn't read as a wrong admin code.
- Stoppable downloads: a stop over HTTPS no longer loops (it was told as `Interrupted`,
  which TLS reads again), connecting is stoppable too, and the idle time counts across
  reads; checking a model already there and loading it see the stop as well. The
  captions `Engine` refuses an English-only model with another language.
- A channel dropped takes its endpoint out of the site's directory (port 0 withdraws).
- Site Manager: English is sent as `en` when chosen (empty was left out, so a machine in
  Spanish was never set back); a template saved without its Simple mode group no longer
  keeps its old PIN.
- Windows: a file offered is bound to its volume and file index (the folder-swap fix
  worked only on Unix); the Virtual Display Driver's settings folder is taken over by
  SYSTEM before it reads or writes there; the Node at log-on (not SYSTEM) can serve more
  than one program, and only its own user may use its pipe; the Industrial helper
  follows the desktop (it tells the service as it leaves) and is started again when a
  user logs on (a SYSTEM helper went on in the user's session), without a console
  window; mDNS loops treat a read timeout as one; program paths compare without letter
  case; the ASIO driver's settings button opens the panel as the IDN Node shortcut does.
- Recovery: the Industrial local MQTT endpoint doesn't half-start (it acknowledged
  messages it dropped); a silent Modbus device behind a gateway goes bad; the Node's
  update state follows the helper once it has the package (a refused one left
  "installing" for good); the mixer opens its control surface again while it is missing
  or gone; a VISCA camera that closed its connection is connected again before a
  command; IEM phones notice a silent desk on their update channel; a remote site link
  closed while connecting ends; Voice feeds say why they ended and wait longer while
  they keep failing; stream ingest backs off from a dead address; a program that said it
  can't run here (exit 5) is tried again a minute later; an HTTP poll's value not taken
  is sent again; Voice recordings that couldn't be written aren't listed; PTZ recalls
  start again after a failed thread start.

### Fixed (a bug run, 2026-11-25, by kind of bug)

- Security:
  - Pairing relays: on a relay machine only the program hosting its IDN Node
    and an administrator get the pairing code, and only their relayed requests carry a
    PIN (another user's program there could read the code and verify its own request; a
    program of the hosting user counts as an administrator of that Node, as it can read
    its keys anyway); a machine that leaves or withdraws its join is no longer a relay.
  - Audits: an address keeps only its scheme and host (`rtmp://host/…`): stream keys in
    paths and `user:pass@` were kept, readable with a read token.
  - Discovery Server: a client's monitor events reach a listener only about devices it
    advertises; a device's monitored properties are bounded (64, values of 256 bytes);
    full listings at most once a second a connection; 8192 adverts in all.
  - `idn-session --open` (and every browser opening on Linux) runs the system's
    `xdg-open` by its full path, without `BROWSER` or library preloading handed down.
  - Site Manager: control tokens for a program's engine (`app:*`, e.g. `app:myapp`) are
    for administrators only (an Operator's amounted to the host's site administrator
    under its default access, and a token can't be revoked as a key can); operators
    still get read tokens.
  - Remote-admin answers are numbered: two requests at once (or an answer after its
    caller gave up) no longer swap answers.
- Correctness:
  - Site Manager: a template read from the status (its PIN shown as `pin_set`) saves
    back, keeping its PIN; an empty `captions.lang` isn't sent (older Nodes refused the
    whole message); a backup folder inside the Site Manager's own (saved before that was
    refused) is left out of the backups.
  - Admin code: a failure at the site (not a wrong code) is answered `retry`, and the
    device tries again; a claim not saved is taken back with its code.
  - Leaving a site removes the old site's options too.
  - Tally: the sender's combined tally (NDI echo) and OMT's for a receiver joining
    during a change are no longer left stale.
  - IEM: talking reads the desk with the sessions let go; Voice writes recordings on a
    thread of their own (not under the hub's lock); the ASIO driver's clock thread no
    longer allocates every buffer.
  - Captions "auto": one choice for English and one for other languages.
  - OMT bridge: a BT.601 picture without alpha is converted (it went out as BT.709).
  - Shared-memory handouts don't wait 2 s on a silent connection; Industrial reloads
    pushed settings off the link's runtime; a PTZ camera's recalls run one at a time,
    the latest wanted; the GRUB edit is written whole and synced; bounds on held remote
    keys, a site browse's list and the Modbus simulator's header.

### Fixed (bug run 2026-11-25, the whole codebase)

- Security:
  - IDN Node: while programs need approval, the Node's own command-line tools get no
    panel session (a waiting program ran `idn-node open`, read the printed address and
    linked the machine, cleared the PIN or switched services); only the session agent's
    `--open` and an administrator. Crash reports from programs wait for approval too.
  - Site Manager: the status shows a template's PIN as `pin_set`, not its hash.
  - Trust: a device's site options follow the site's CA (a previous site's higher
    version kept its options, `secure.require` among them, in force); a refused admin
    code isn't sent again at each reconnect; a machine leaving revokes every certificate
    it holds.
  - MQTT: the failed-login limit holds with many CONNECTs at once; an MQTT 5 clean
    session can't be made lasting at DISCONNECT.
  - IDN Voice: guests no longer get the signed-in users' names.
  - OMT: the VMX preview buffer is sized for either height (a sender's interlaced flag
    that didn't match the coding had libvmx write past it).
- Correctness:
  - sync/1 measures and compares on the clock frames are stamped with (site time on a
    site): a sender's system clock off the site's had every frame dropped as late. Sync
    groups no member is in any more are dropped.
  - Trust: the authority's wait after an approval no longer spins for good on Windows.
  - Library marks: a refused request no longer leaves an empty holder behind.
  - Push channels: a token is tried before it is said to be taken.
  - Desk: the clock keeps real-time priority after a short stall (counted on its blocks'
    own work, not on starting late).
  - Supervised programs (Linux) end with their supervisor, their ports freed.
  - OMT receiver: `set_preview` / `set_tally` during a connection's start aren't lost;
    the bridge changes an output's alpha and frame rate in place (receivers kept); the
    sender's combined tally can't be stored out of order.
  - Site backups skip restores set aside (`restore-pending.*`), and a schedule's folder
    can't be inside the Site Manager's own; crash reports are pruned oldest first; the
    GRUB edit for virtual screens keeps the original, writes atomically and is undone when
    update-grub fails.

## [v0.3.4-Beta10] — 2026-11-25 (pre-release, source only)

Everything after `v0.3.3`: an integrator's ask on it (the OMT sender's colour matrix). The
crates are version 0.3.4.

### Added

- OMT sender: `Sender::set_color_space(Option<u16>)` states the colour matrix its pictures
  were made with (601 or 709), marked on each picture; `None` (the default) keeps VMX's
  rule by the height (709 from 720 lines, 601 below).

## [v0.3.3] — 2026-11-25 (pre-release, source only)

Everything after `v0.3.1-Beta8`: integrators' OMT and captions asks, and the library marks'
holder-name limit made one. The crates are version 0.3.3 (there is no
0.3.2). Still a pre-release.

### Added

- OMT receiver (`idn_omt::Picture`): `color_space` (601 or 709, as the sender gave it),
  `premultiplied` (the sender's alpha flag) and `preview`; `Receiver::set_preview(bool)`
  takes the sender's previews (an eighth of each side) for thumbnails; the sender marks
  premultiplied alpha with `Sender::set_premultiplied`. The `idn omt recv` bridge uses the
  picture's matrix and alpha convention.
- Captions: `auto_choose_with(dir, cfg, log, progress)`, the downloads as numbers
  (model, bytes, size) as `ensure_model` gives them.

### Fixed

- Library marks: a holder's name is at most 64 characters everywhere, as
  `LibraryServer::marks` has taken since library v2 (Beta8's index check, and the
  spec and notes with it, said 128).

## [v0.3.1-Beta8] — 2026-11-24 (pre-release, source only)

Everything after `v0.3.1-Beta7`: each machine's hardware in device health, idle Nodes
reporting every 30 s, and two bug runs (the new code since bug run 4, then the whole
codebase).

### Added

- **What machine each one is**, for a site's machine list: `DeviceHealth::machine`
  (`DeviceMachine { cpu, cpus, gpus, os, os_version, kernel, boot_time, memory_total,
  memory_free }`) and `DeviceHealth::node_started`, as each machine's Node last reported
  them. Nodes report them in a new `<machine>` element (`idn_common::machine` reads them
  on Linux, Windows and macOS). `machine` is `None` for older Nodes.
- `Authority::clean_name` (a device name as the site keeps it) and
  `Authority::take_unclaimed_keys` (keys a relayed pairing's client took back as they
  were sent; the Site Manager's host revokes them).

### Changed

- An idle IDN Node no longer resends its whole report every 2 s: its uptime, CPU, GPU,
  free memory and services' running times count as a change only with the 30 s report
  (or while a matrix watches). CPU and GPU use are measured as a report is sent.
- `Enrollment::withdraw_key_request` on a request already answered: refused
  (`AlreadyExists`), the answer kept for `key_answer` (it was dropped, and a key with it).

### Fixed (bug run 2026-11-24)

- Channel, a device with more than one endpoint: a program's connection that only
  received was closed as idle after 5 minutes (only the announced endpoint's use
  counted); an announced endpoint not answering cost every call 5 s (now skipped for
  30 s while another endpoint is connected); a push refused by the Node never reached a
  program beside it; a fetch whose connection closed while awaiting the reply didn't try
  the next endpoint.
- Library cache: `want` / `pin` look at once on a library before v2 too.
- Relayed pairing: a key approved as its client took the request back is revoked (it was
  valid at the site and nobody's).
- IEM: turning the desk's `iem_control` off ends the sessions a `control` token opened.
- Site Manager: the approval name sent to the machine's Node is cleaned as the
  certificate's; `last_seen` / `node_started` no longer move by a second between looks.
- Machine info: `/usr/lib/os-release` fallback and single-quoted values; Windows lists the
  display adapters present on PCI (not removed or virtual ones).
- `LibraryServer::close` documents that background work stops at once.

### Fixed (bug run 2026-11-24, wider: the whole codebase)

- Security:
  - IDN Node: a program's name and path can't carry line breaks or tabs into the
    program rules (a program waiting for approval could add an "allow" rule for another
    program, taking effect at the next restart).
  - Channel: a file offered is served only if it is still the same file (Unix: device
    and inode), so a folder swapped for a link after `media_send`'s check can't send the
    Node's own files; a pushed file must match its offer's size and version.
  - Trust: five wrong admin codes use the code up; a device that claims admin keeps its
    first certificate's record (revoking it lists both), and applies later CRLs to its
    new credentials.
  - Library cache: files named by a hash for ids that aren't v2 ones (a v1 library's
    path ids could write outside the cache); library marks bounded (known ids, 10 000 a
    holder, 256 holders).
  - Open web pages (WHEP, listening): this machine's name is taken only in the
    system's search domains, not under any domain.
  - Compressed video (H.264/HEVC/AV1) has the input's picture-size limit, and the
    decoder refuses pictures above 8K from the stream's own description.
  - Site Manager: a user's tokens withdrawn include those issued in that same second.
  - IEM: a subscribe flood from many addresses no longer walks the rate table under the
    sessions lock at each packet.
- Correctness:
  - IDN Node: restart from the Site Manager works on a machine the site locked;
    rollback is refused while an update downloads or installs (it installed anyway).
  - Site Manager: a scheduled backup no longer writes back a schedule changed while it
    ran.
  - Display: thumbnails that answer after their asker gave up no longer stay in memory.
  - Trust: the site's transmitter list stays under half a trust message (one machine's
    long labels ended every asking machine's trust session).
  - Inputs: a control message cut short by the write timeout ends the connection (the
    next was read from its middle); a sync clock step hands held frames over first, in
    order.
  - Outputs: audio at a rate receivers don't play (outside 8–384 kHz) is refused with
    `SendError::BadAudio` instead of being dropped by every receiver.
  - Desk: an insert chain's latency is taken as at most a second (a plugin saying -1 had
    the clock thread ask for a 16 GiB delay line); the plugin host sums latencies
    saturating.
  - IDN Voice: a role change recomputes each channel's talk right (and ends a talk no
    longer allowed) instead of keeping it, and no longer drops password-channel members.

## [v0.3.1-Beta7] — 2026-11-24 (pre-release, source only)

Everything after `v0.3.1-Beta6`: an integrator's question on a taken API port.

### Added

- `idn_site_manager::host::Handle::api_error()`: why the API asked for (`Config::api_port`)
  isn't served, e.g. its port taken by another program. `start` still succeeds then (the
  site runs without its API, `api()` is `None`); no other port is tried. Documented on
  `Config::api_port`, `Handle::api` and in MEDIA-API §5.

## [v0.3.1-Beta6] — 2026-11-23 (pre-release, source only)

Everything after `v0.3.1-Beta5`: two integrator reports on Beta5, and no PTZ over MQTT.

### Fixed

- **The name given when approving a join** (`SiteCommand::Approve { id, name }`). The
  machine's certificate is now issued under that name, so the authority's
  `devices()`, `Handle::device_health()` and the site's directory show it, and the
  machine reads it with the new `Enrollment::name_in_site()`. A machine with an IDN Node
  is still named on its Node too. Library: `Authority::approve_as(id, name)`. Before, the
  name only went to a Node, so a program enrolled by itself kept the name it asked with.
  (An integrator's report on Beta5.)

### Added

- **`DeviceHealth::services`**: each machine's services as its Node last reported them,
  `DeviceService { id, name, state }`; `id` is what `SiteCommand::Restart` takes.
  (An integrator's report on Beta5.)

### Changed

- **No PTZ over MQTT** (idn-switcher, §S.33). The switcher's MQTT link no longer
  takes `ptz`, as a command or as a trigger's command: cameras move over the IDN control
  channel only, from the switcher's API, panel and cues. A trigger set with `ptz` is
  refused; one already saved isn't run (its status says why). `preview` over MQTT still
  recalls a preset input's camera preset, over the control channel as before.

## [v0.3.1-Beta5] — 2026-11-23 (pre-release, source only)

Everything after `v0.3.1-Beta4`: an integrator's report on Beta4.

### Fixed

- **`host::Handle::join_own_site` after a site restore.** A membership from another
  site is now set aside in `dir/old-site-ID/`, and the program joins this site anew with
  the same identity. "Another site" covers a site restored from another box's backup,
  or one made anew. Before, `join_own_site` returned the old membership, which stayed
  `Enrolled { connected: false }` and wasn't in the site's device list. (An integrator's
  report on Beta4.)

## [v0.3.1-Beta4] — 2026-11-22 (pre-release, source only)

Everything after `v0.3.1-Beta3`: two integrator reports on Beta3 (show boxes).

### Fixed

- **A device with two channels** (`channel`, §E.12.3). A machine's IDN Node and a
  program on it, or a program's own channel beside the one `Library` starts, are two
  endpoints with one device certificate. Before, the other device kept one connection per
  device. Each new connection replaced the last, closing it as "duplicate" and cutting any
  transfer under way, so a cache's large copy could be cut whenever the program's channel
  reconnected. A request to the device then went to whichever endpoint had connected
  last. Now:
  - a connection is kept per endpoint;
  - `Channel::request` asks the device's announced endpoint first, then its others,
    until one knows the type (`Reply::Unknown` only when none does);
  - `Channel::send` reaches each endpoint;
  - a push's file is fetched back from the endpoint that offered it.

  A library's machine can therefore send requests to a program on a show box with no
  change to the program.
- **`Cache::state` of an item just asked for** is `Waiting`, not `Missing`. `want(id)`, or
  a newly pinned id that the cache hasn't seen in the library, makes the cache look at
  once. Before, the item stayed `Missing` until the next look, up to 5 s.

### Added

- `Library::find_named_via`, `find_on_via` and `list_via` take the program's own
  `Arc<Channel>`, so the program has one endpoint toward the library's machine.
  - That channel's handler doesn't need to answer the library's requests.
  - On a machine where the IDN Node holds the machine's endpoint, start that channel
    `client_only`.

## [v0.3.1-Beta3] — 2026-11-22 (pre-release, source only)

Everything after `v0.3.1-Beta2`: integrator reports on Beta1, and keyed links removed.

### Removed — action may be needed
- **Site-keyed library links**: `Library::keyed_link`, the IDN Node's
  `/lib/item/ID/NAME?key=…` and the `"keyed"` field of `idn.library.link`'s answer. A
  host program's long-lived `app:…` key crossed the network in plain HTTP, in the
  address. Use `Library::link(id)` (its own short-lived token), or serve previews from
  `path_of` on the library's own machine. `web::KeysTold` and
  `TokenCheck::from_enrollment_told`, added for them, are gone too.

### Added (integrator reports on Beta1)
- More endings taken as media: video mpg, mpeg, m2v, m2ts, vob, 3gp, 3g2, ogv, flv, f4v,
  dv, asf; pictures jfif, heif, avif, tga; sound ac3, mka, caf. `library::take_endings`
  adds a host's own.
- `LibraryServer::close()`: returns once its work has stopped and everything is saved.
  One instance on a folder at a time in a program: a second `open` waits up to 10 s for
  the first's end (one dropped while its worker held it saved its index over the next
  instance's).
- `Library::marked(holder)`, `LibraryServer::marked(holder)`, `idn.library.marks` with
  `"how": "list"`: a holder's marks read without a change.

### Fixed
- The library's `facts.json`, unreadable, is set aside and said, not saved over.

## [v0.3.1-Beta2] — 2026-11-22 (pre-release, source only)

Everything after `v0.3.1-Beta1`: integrator asks on Beta1 and an IEM change.

### Added (integrator asks on Beta1)
- `Library::list(member, timeout)` → `Vec<LibraryInfo { name, machine, fingerprint,
  items, v2 }>`, `Library::find_named(member, name, timeout)`,
  `Library::find_on(member, fingerprint, timeout)`, `Library::host_fingerprint`: a site
  with more than one library (a host program's box and an IDN Node) reaches the one it wants.
- `Enrollment::withdraw_key_request(ticket)`: a relay takes a waiting pairing back (trust
  `idn_key_withdraw`, IPC `key_withdraw`); the host gets `KeyRequestCancelled`.

### Changed — action may be needed
- **IEM:** a phone's `control` desk token is taken on the IEM flow only
  when the desk's new setting `iem_control` is on (`desk {"iem_control": true}`; off by
  default): the token crosses the network in plain UDP. `iem:<mix>` and `read` tokens are
  unchanged.

## [v0.3.1-Beta1] — 2026-11-22 (pre-release, source only)

Everything after `v0.2.0-Alpha98`, and the first Beta: the crates are version **0.3.1**
(a minor bump: the API changes below). A profile run, five bug reviews over the whole
codebase, and dependency updates.

### Changed — action may be needed
- **Version:** the crates are 0.3.1; pin `tag = "v0.3.1-Beta1"`.
- **API:** `LibraryServer::open` refuses a library whose `index.json` can't be read
  (`Index::load`; `Index::open` sets it aside). `diag::tail_owned` is new. The site's
  authority refuses to start with an unreadable `options.xml`, as with `devices.tsv`.
- **Node:** while programs need approval, linking and joining from the command line
  (`idn-node link …`, `idn-node join`) need root / an elevated administrator, and `pairs`
  waits for approval. A panel a program opened can't create or join a site. A remote
  download of a loopback or link-local address is refused.
- **Push channels** (the Site Manager's, the Node panel's) close when their session or
  login ends. MQTT connections close when their login is removed or its password changes.
- **Library (§E.12.11.1):** adding or removing an indexed folder (`roots`) and changing
  the trash's days (`settings`) over the site channel need a site administrator
  (`Peer::admin`); listing stays open. `LibraryServer::add_root` (a host's own call) is
  unchanged.
- **Relayed pairing over the Node's IPC** (`key_request`, `pairing_code`, `key_answer`,
  `key_used`) waits for the program's approval like the identity's other uses, and a
  ticket is answered only to the program that asked (by its program file).
- **Node panel:** `idn-node open` now opens a *limited* session while programs need
  approval; the full one comes from `idn-session --open` (the menu entry) or an
  administrator. The site's Site Manager settings (`sitemanager.*`) over IPC need an
  administrator, and its password is 8 characters at least.
- **Switcher:** saved stream destinations get random ids (`d` + 12 hex digits; earlier ids
  keep working). `camera` is no longer an MQTT command (setup, behind the password).
- **Site Manager:** setting the site password for the first time also withdraws the
  built-in administrator's engine tokens.
- **Spec numbering:** the site's media library is §E.12.11, the site's transmitters
  §E.12.12.
- **Certificates:** with rcgen 0.14 a site's CA certificate encodes its key usage as DER
  requires; its bytes change once, its key, name and every fingerprint don't. Device
  certificates are unchanged.

### Performance (profile run; a library of 20 000 files)
- Looking at the folder 1.4 s → 70 ms, walked without the index held; the catalog
  1.43 s → 67 ms (no second walk), written straight to text (183 ms → 5.5 ms);
  `idn.library.item` 1.43 s → 40 µs.
- A show box's `Cache` follows the library's `changes` instead of reading the whole
  catalog every 30 s.
- Keyed links tell the site a key's use once a minute (it was every range request).

### Fixed (highlights; about 90 in all)
- Security: a program waiting for approval could approve itself (`idn-node open`) or
  take a relayed pairing's key; a limited panel session could reset the site
  administrator's password; the panel's PIN was written to the audit in clear; a rogue
  authority could guess a typed join code many times in one join; a revoked machine's
  trust session went on being served; an unreadable API-keys file made revoked keys valid
  again; the Node's log-file list could be steered to other users' files.
- Robustness: the MQTT broker could be made to queue without bound (retained flood,
  unacknowledged messages, a 16 MB CONNECT before login); QUIC bodies were allocated at
  the length a peer claimed; one slow receiver could stall every output's frames; idle
  trust relays held their slots; a capture card that lost its signal hung its stop.
- Saved state: many settings files were read as empty after an error and then saved over
  (desk presets, switcher shows/templates/MQTT/destinations, Industrial pins and SQL
  cursors, Node pools); they are now set aside and said, or refused.
- Library: an upload's folder can no longer leave the library on Windows (`C:/…`); the
  library's own folder out of reach no longer removes every item; two uploads of one name
  no longer overwrite each other; partial uploads are cleared.
- Concurrency: two sender locks taken in opposite orders; the Node's link listener now
  stops with the Node; site-link sessions close their connection.

### Dependencies
- tungstenite / tokio-tungstenite 0.30, argon2 0.6 (same defaults: existing password
  hashes and backups check the same), hkdf 0.13, sha2 0.11, rcgen 0.14, libloading 0.9,
  sysinfo 0.40, odbc-api 30; 64 compatible updates.

## [v0.2.0-Alpha98] — 2026-11-22 (pre-release, source only)

Everything after `v0.2.0-Alpha97`.

### Added — media library v2 (a host program's library on IDN; idn-extensions.md §E.12.11.1)
- `library::index` holds lasting item ids and SHA-256, changes, marks and the trash.
  `library::server::LibraryServer` is embeddable: the IDN Node runs it, and a program
  hosting the Site Manager runs it with `serve(member)`. `library::cache::Cache` is a show
  box's cache: pins, states with progress, a size cap.
- The client `Library` gains `item`, `changes`, `upload` (deduplicated by SHA-256),
  `delete`, `delete_in_use` (the name typed back), `trash`, `restore`, `marks`, `space`,
  `set_trash_days`, `add_root`, `remove_root` and `keyed_link`.
- `idn_ffmpeg::media::library_facts`, and `MediaInfo::audio_tracks`. IDN Data's metadata
  gives `alpha` and `audio_tracks`.
- `trust::token::engine_of` (unverified; picks the check).

### Changed — action may be needed
- Library `Item::id` is now the item's lasting id, not its path; `Item::path` and
  `Item::sha256` are new, as are `alpha` and `audio_tracks`. `lib:PATH` still fetches.
- `MediaInfo` has a new field, `audio_tracks`.

### Fixed
- (Found in this round's tests, never released) the IDN Node's media module held the
  machine's site membership for checking keys on links; after the Node rebuilt its
  membership, the old one stayed connected and the site's requests to the machine went
  unanswered. It now asks the Node for the membership each time.

### Added (integrator asks on Alpha97)
- A relay is told at once when a typed pairing code was wrong:
  `Enrollment::key_status(ticket)` → `trust::KeyStatus::Waiting { code_wrong }` or
  `Answered(KeyGrant)` (`key_answer` is unchanged). Trust protocol `idn_key_status`; IPC
  `key_answer` adds `code="wrong"`.
- `Enrollment::pairing_code_left(timeout)` → `(code, until, left)`: the seconds left, for a
  relay whose clock is off. `Authority::pairing_code_left`.
- `Authority::set_pairing_code_life` (hidden, tests), as `set_key_request_life`.

## [v0.2.0-Alpha97] — 2026-11-22 (pre-release, source only)

Everything after `v0.2.0-Alpha96`.

### Added
- **Pairing codes from the site**: `Enrollment::pairing_code(timeout)`
  (IPC `pairing_code`; trust protocol `idn_pairing_code`), `Authority::pairing_code_for`.
  A relayed request typed with its relay's code is marked `code_ok`
  (`KeyRequest`, `AuthorityEvent::KeyRequested`, `SiteEvent::KeyRequested`, push channel),
  checked by the site; a right code is used up, and 5 wrong tries burn it.
- **`host::Handle::join_own_site(dir, name, role)`**: a service on the Site Manager's
  machine joins its site at once.
- **Zoom transition** (`zoom`, switcher §S.4): the preview grows from the centre over the
  program, eased in and out; CPU and GPU.

### Removed
- The appliance code (`appliance/`): IDN no longer makes an appliance.

### Changed — action may be needed
- `AuthorityEvent::KeyRequested`, `SiteEvent::KeyRequested` and `KeyRequest` have a new
  field, `code_ok`.

## [v0.2.0-Alpha96] — 2026-11-20 (pre-release, source only)

Everything after `v0.2.0-Alpha95`.

### Changed — building and testing this repository
- Each crate's integration tests are one test program, `tests/all/main.rs`, with a module
  per former file (76 programs became 10). nextest filters name them
  `binary(all) & test(/^module::/)`. A full test build linked and wrote so much that the
  shared host's disk stalled its other services. A full run now spends 1% of its time
  with the disk stalled (it was ~26%), and the debug build takes 278 s (it was 654 s).
- `[profile.dev.package."*"] debug = false` (our crates keep line tables). The test
  script builds without incremental caches, under a 4-core CPU ceiling, at low priority,
  holding the host's shared `/tmp/heavy-build.lock`.

### Fixed (integrator reports on Alpha95)
- **A new named key could vanish from the list** (about 1 run in 3): noting a key's use
  and making or revoking one each read the keys' file, changed it and wrote it back, so
  one write undid the other. A key so lost still verified and couldn't be revoked. Every
  change to the file now takes one lock.
- **A relay is told when its request ends unanswered**: the site refuses it ("ended
  unanswered") when its 10 minutes pass. Expiry is checked each second by the Site
  Manager's host, and on listing or answering. A relay that loses its connection marks
  its waiting tickets refused, so `key_answer` never stays `None` forever.
  `Authority::expire_key_requests` is public.
- **`Enrollment::tell_leaving()` errs when not connected** (`NotConnected`): nothing
  would have reached the site.
- **No latency step ~2 s after a lane's first start**: the start's check now leaves a
  level within a source block and a device block of its aim as it is. That difference
  is the start's timing, and `heard_at` already says the true latency. Correcting it was a
  2–7 ms cut or pad at the first quiet moment (3 real-card runs in 10). Larger bursts and
  a source coming back after a pause are set right as before.

## [v0.2.0-Alpha95] — 2026-11-20 (pre-release, source only)

Everything after `v0.2.0-Alpha94`.

### Added — pairing relayed through another machine (idn-node.md §N.42.3)
- Relay side: `trust::Enrollment::request_key(client, pin)` and `key_answer(ticket)`
  (through the IDN Node too: IPC `key_request`, `key_answer`). Trust protocol:
  `idn_key_request` and `idn_key_result`.
- Site side: `Authority::key_requests`, `answer_key_request`, and the events
  `AuthorityEvent::KeyRequested` and `KeyRequestCancelled`. On the host:
  `host::Handle::key_requests`, `approve_key_request`, `deny_key_request`, and
  `SiteEvent::KeyRequested` / `KeyRequestCancelled` (push channel `key_requested`,
  `key_request_cancelled`, without the PIN).
- `host::Handle::api_keys()` → `Vec<ApiKeyInfo>`.
- Leaving tells the site: `Enrollment::tell_leaving()` (`idn_leave`), and the IDN Node's
  leave sends it first. `AuthorityEvent::Left`, `SiteEvent::DeviceLeft` (push
  `device_left`): the machine is no longer listed and may join again.
- Keys with a shorter life: `SiteCommand::ApiKey { days }` (1–3650),
  `Authority::issue_key_lasting`. Keys past their life drop out of the list and their
  revocations are forgotten.

### Changed — action may be needed
- At most 500 active named API keys (was 64; revoked ones never counted).
- `SiteCommand::ApiKey` has a new field, `days` (`None`: 10 years, as before).
- `AuthorityEvent` has new variants (`KeyRequested`, `KeyRequestCancelled`, `Left`): an
  exhaustive `match` needs them.

## [v0.2.0-Alpha94] — 2026-11-20 (pre-release, source only)

Everything after `v0.2.0-Alpha93`.

### Added
- `host::Handle::verify_token` notes a named API key's use (`last_used`, `last_machine`
  in the Site Manager's list), at most once a minute a key, as the Nodes report keys used
  on other machines.

### Fixed
- Several Site Managers in one process (a host's parallel tests), stopped from tokio's
  blocking threads: IDN Voice's thread panicked ("Cannot drop a runtime in a context where
  blocking is not allowed"). Voice's tasks held the Site Manager's state, and the last of
  it, with the MQTT broker's runtime, went on Voice's threads. Voice now holds it weakly,
  and the Site Manager's runtimes (Voice's, the broker's) shut down safely wherever they
  are dropped.
- An API key revoked in the second it was made still worked: its "not before" is now a
  second on.

## [v0.2.0-Alpha93] — 2026-11-20 (pre-release, source only)

Everything after `v0.2.0-Alpha92`: the gaps an integrator found embedding the Site Manager.

### Added — the Site Manager in a host
- **Typed site events:** `idn_site_manager::host::Handle::events(since)` and
  `events_wait(since, timeout)` give `SiteEvents { events, next, missed }`, each a
  `SiteEventEntry { seq, at, level, text, event: SiteEvent }`: join requested, cancelled,
  denied, refused, withdrawn; device joined, removed, online, offline; join code used,
  expired, burned, tried wrong; and `Other` (the roll-up's and the machines' events). The
  push channel carries the new ones too (`join_requested`, `join_cancelled`,
  `device_joined`, `join_withdrawn`, `join_code_used`, `device_online`,
  `device_offline`). `web::problems::Events::since_numbered` / `wait` underneath.
- **The caller in the audit:** `Handle::run_from(user, &Caller { address, client }, cmd)`
  and `issue_token_from(user, &Caller, …)`.
- **Typed machine health:** `Handle::device_health()` → `Vec<DeviceHealth>` (online, last
  seen and build kept after a machine goes offline, services restarting, an update
  running, its problems).

- **Tokens for a host's own API:** the audience `app:<name>` (`app:myapp`) beside the
  engines (`token::APP_PREFIX`, `token::engine_ok`); the Site Manager issues them, and
  `host::Handle::verify_token(token, app)` checks one (signature, audience, life, the
  user's tokens withdrawn).
- **Voice optional:** idn-site-manager's `voice` feature (default on); off, the crate
  builds without IDN Voice's WebRTC stack (str0m, aws-lc-sys: no cmake). `host::Config::voice` turns it off at run
  time; `SiteManagerPanel::start_with(…, voice)`.

### Fixed
- The Site Manager's audit wrote no `client` for changes over HTTP (`X-IDN-Client`): it
  does now, as the engines' audits do.
- Dropping a hosted Site Manager's `Handle` without `stop()` inside async code (a task, a
  `#[tokio::test]` unwinding) panicked on IDN Voice's thread ("Cannot drop a runtime in a
  context where blocking is not allowed"): Voice's runtime is let go to end by itself
  there.
- The site password takes 8 characters or more, as users' passwords (it took 6).
- A new user's name is letters, digits and `. _ - @` (`a b/c` was taken); users made
  before keep theirs.

### Changed — action may be needed
- `idn_site_manager::host::Config` has a new field, `voice` (`true` for the Site Manager
  as before).

## [v0.2.0-Alpha92] — 2026-11-20 (pre-release, source only)

Everything after `v0.2.0-Alpha91`: the problems an integrator's port tests found.

### Fixed
- **`AudioReader` plays keep their length** (port 1): where the sound ends before the out
  point (a soundtrack shorter than the container), silence fills the play, so play `n`
  starts at `n × (out − in)` whether the caller seeks or reads straight through (it
  started where the sound ended, drifting by the gap each loop).
- **`AudioReader::read` gives every sample up to `length()`** (port 2): the resampler's
  last samples (a WAV was 17 frames short) and the silence to the end.
- **MP3 is sample-accurate** (port 3): times count from the file's first timestamp, as
  FFmpeg's tools do (an MP3's started 25 ms late: its encoder delay), a gap before the
  first sound is silence, a seek decodes from half a second before (no warm-up silence),
  and after a seek the resampler starts where the file's samples and the output's
  coincide (it was a fraction of a sample off). WAV, AAC and MP3 match FFmpeg's decode.
  `VideoReader` and `thumbnail` count from the same start.
- **`thumbnail` gives its picture's time** (port 6): `time` and `file_time` (they were 0).
- **A lane starts at its level** (audio 1): a source pushing evenly (in real time) starts
  at once, silence before its first block making up the level, so a sample's latency is
  the same from the first block on; nothing it pushed is cut (a new lane cut its first
  block, started a block over its level, and cut ~8 ms at a quiet moment ~2 s later: a
  step in the lip-sync). A route's uneven first blocks still wait 40 ms.
- **`Lane::latency()` / `heard_at()` are exact whenever asked** (audio 1): they count the
  time until the device takes its next block (they read up to a device block low, by
  when in its period they were asked), and before the lane plays they give the level it
  will start at (they rose from 0).
- **A busy sound card is `Busy`, not missing** (audio 2): `find`ing a device no longer
  opens it; `probe_device`, `Playback::start` and `Capture::start` report one another
  program holds as busy (`io::ErrorKind::ResourceBusy`; `PermissionDenied`, `NotFound`
  likewise).
- **Probes are quick and safe together** (audio 3): one at a time, the device opened in its
  default format and closed without starting (tens of ms, was ~0.55 s); a missing one's
  message is one line with a count (it listed every PCM).

### Added
- `VideoReader::decoding()` (`media::Decoding`: the GPU decoder in use, or software and
  why) (port 4).
- `VideoInfo::end` / `AudioInfo::end`: where each stream itself ends (port 5; a play's
  default end stays the file's duration, the same for picture and sound).
- `DeviceInfo::busy`: a device another program holds, still listed.

### Changed — action may be needed
- `VideoInfo`, `AudioInfo` and `DeviceInfo` have new fields: a struct literal of them
  needs them (they are returned, not usually built).
- `Lane::latency()` is up to a device block (5 ms at a 20 ms latency) more than before:
  the true value. A lip-sync offset tuned against the old one can drop that much.

## [v0.2.0-Alpha91] — 2026-11-19 (pre-release, source only)

Everything after `v0.2.0-Alpha90`.

### Added
- **Decode capabilities** (integrator gap 5): `idn_ffmpeg::media::capabilities` (the GPU
  decoder and its codecs, FFmpeg's software ones, FFmpeg's and its libraries' versions).
- **Sound-card health** (gap 7): `Playback::status()` / `Capture::status()`
  (`DeviceStatus`: running, failing, lost, with the last error's words) and
  `on_status(f)` (called at each change). `Mixer::errors()`.
- **Sound-card probe** (gap 8): `idn_audio::probe_device(name, Direction)`: opens now or
  not, why not (missing, busy, no permission, other), the most channels.

### Fixed
- idn-ffmpeg's README said x264 is never used: it is H.264's last CPU fallback where the
  machine's own FFmpeg has it and there is no GPU encoder or OpenH264 (gap 9; kept). Decoding never uses an encoder.

### Changed — action may be needed: idn-ffmpeg's features (gap 11)
- New default features `capture`, `whep` and `voice`. With `default-features = false`
  the crate leaves out `capture`, `remote`, `wayland`, `whep`, `voice_feed` and
  `voice_out` and their dependencies (idn-input, wayland-*, ashpd, tokio, str0m,
  tungstenite): a decode-only build. Default users are unchanged; the `idn-codec` tool
  needs all three.

## [v0.2.0-Alpha90] — 2026-11-19 (pre-release, source only)

Everything after `v0.2.0-Alpha89`.

### Added
- **Media files in-process** (`idn_ffmpeg::media`, integrator gaps 1–4): `VideoReader`
  (pictures for any time on the caller's clock, decoded ahead; in/out points, plays on one
  timeline, exact seek that can wait), 10-bit sources as 16-bit samples (`PixelFormat::P010`,
  `Yuv420p16`) with `bit_depth`, `AudioReader` (a file's sound as float at a chosen rate
  and channel count, read at a sample position), `probe` and `thumbnail`.
- **When a pushed sample is heard** (integrator gap 6): `Mixer::output_delay()` /
  `idn_audio::Playback::output_delay()` (the device's buffer and latency from its
  callback timestamps), `Lane::latency()` (that and what the lane holds) and
  `Lane::heard_at()`.

### Changed — action may be needed: FFmpeg bindings 9
- idn-ffmpeg is built on `ffmpeg-sys-next` 9 (was 8), so it builds beside `ffmpeg-next` 9
  in one program (both link `ffmpeg`). Any FFmpeg from 3.0 to 9.0 still works (the
  Windows kits' 7.1 and 8.1 checked). Cross-building for Windows with MinGW, bindings 9
  read libavutil's D3D11/D3D12 headers, which reach clang's AMX tile type: the repository's
  `.cargo/config.toml` adds `-D__X86INTRIN_H` to `BINDGEN_EXTRA_CLANG_ARGS_x86_64_pc_windows_gnu`
  (a program of your own cross-building the same way needs it too).

## [v0.2.0-Alpha89] — 2026-11-19 (pre-release, source only)

Everything after `v0.2.0-Alpha88`.

### Added
- **Each desk input's source, typed** (an integrator's ask): the desk state's `input_sources`
  (`idn_mixer::engine::InputSource`): an IDN route's transmitter, channel and machine, and
  where its sound starts (`origin {kind, device, channel}`); a network-audio ring input's
  device and the device and channel it subscribes to; a sound card's input; an IEM
  talkback. The site's transmitters carry their origins (`<idn_site_transmitters>`
  `origin_*`, `SiteTx::origin`); idn-aoip's IDN source says where each channel comes
  from (`DEVICE/CHANNEL`, kept up with its subscriptions).
- **Events:** the display service's `decoder_trouble` (pictures failing to decode, or GPU
  → CPU decoding, while playing; the screen's `stats.decode_errors`); the Node's
  `join_code_wrong` (`tries_left`, at each wrong try) and `already_in_site` (a join code
  on a machine already in a site, refused).

### Changed
- `trust::SiteTx` is a struct (`name`, `channels`, `machine`, `origin`), was a
  `(String, u16, String)` tuple.

## [v0.2.0-Alpha88] — 2026-11-19 (pre-release)

Everything after `v0.2.0-Alpha87`.

### Added
- **Desk processing (2026-11-19):** gate `hold`, `mode` (gate, expander, ducker), `ratio`,
  `key` (another channel) and key filters; compressor `mix` (parallel), `detect` (peak or
  RMS), `auto_release`, `key`, `key_hpf`; high/low-pass slopes 6–48 dB/octave; send
  `tap` points (input, pre-EQ, post-EQ, pre/post fader); `dim_db`; talkback `dim_main`
  and `to_iem` (into the IEM flow while talking); DCA and mute-group colours;
  `channel_reset`; recall `parts` and `fade_s`; `snapshot_order`; each IEM mix's `who`.
  Then: noise suppression `denoise_amount`; `insert_point` (pre or post the
  processing); EQ shape `veq`; `channel_count` and `restart`; the routing view's
  network sources with their channel counts (`<idn_site_transmitters/>`, §E.12.12;
  `Enrollment::site_transmitters`; the Node's `<site_transmitters/>`).
  The round trip: the state's calculated `latency` and `latency_test {output, input}`
  (a click looped back and timed).
- **Display service (2026-11-19):** screen `mode` from its `modes`, `idle: fallback`,
  `test_pattern`, `restart`, `label` (identify shows it with the host and IPs),
  `feed_by`/`feed_at`, `lan {on}`, `sound_cards`, `dropped_last_min`, problems
  `screen_smaller` and `dropping`.
- **Node and Site Manager (2026-11-19):** leave the site (`site/leave`, `<site_leave/>`,
  `idn-node leave`, `NodeCore::leave_site`); `site_devices` in the status (the authority
  sends the count with the directory, `Enrollment::site_devices`); programs' logs
  (`GET /api/v1/logs`); typed `host::site_status` / `notices_since` / `problems_now`;
  scheduled site backups (`backup_schedule`, `backup_now`, the status's `backups`);
  daily settings copies in the desk's, switcher's and display service's folders
  (`idn_common::fsutil::daily_settings_copy`).
- **Leftovers (2026-11-19):** the switcher's `format {format}` (kept for the next start;
  under the IDN Node it starts again in it at once; the state's `format_next`;
  `service::saved_format`); scene layers' `radius` (rounded corners, both compositors)
  and `key: none` (a picture's alpha ignored); `gpu_percent` in the switcher's state
  (`idn_common::gpu_load`) and in the Node's report and the Site Manager's machines;
  named API keys' `last_used` / `last_machine` (engines report a key's use through their
  Node: `Enrollment::report_key_use`, `AuthorityEvent::KeyUsed`); checking for updates
  now (`POST /api/v1/update/check`, `<update_check/>`, `NodeCore::check_updates`,
  `AuthorityEvent::UpdateCheck`; the Node's `update.available`, the Site Manager's
  `node.update`); the switcher's state typed below its top level
  (`state_schema::SwitcherState` and its parts, `state_schema::undeclared`); the Site
  Manager on the shared API front (`GET /api/v1/state` with `?after=`, `state_schema`,
  per-control sequence numbers over HTTP; the status's `version`; `web::Who::session`);
  the profile scripts on today's switcher API (scenes on the buses, global layers).
  Then: GPU % on Windows (the `GPU Engine` performance counters, the program's own and
  the machine's); the Node panel on the shared API front (`web::engine`: sequence
  numbers over HTTP, `GET /api/v1/state` with `?after=`, `GET /api/v1/schema`).

- **Switcher (integrator requirements, 2026-11-18):** a mix that **follows the program**
  (`add_mix {format, follow: true}`): the program's scenes and transitions centre-cropped
  to its shape, for "also make a vertical version" (its own buses refused; `mixes[].follows_program`);
  **saved stream destinations** (`destination_save {name, body}` → `{id}`,
  `destination_remove`, `go_live {ids}`; keys kept by the switcher, the state's
  `destinations` without them); `streams[].live_since` and a recording's `disk_free` /
  `disk_total`; **scene thumbnails** `GET /api/v1/scene.jpg?id&w` (drawn whether on a bus or
  not; its inputs come into use for 5 s); a scene's **desk snapshot recalled as it goes
  live** (`scene_snapshot {id, desk, snapshot}`, kept by label); `scene_layer_visible`
  takes a `fade` for this once; `captions {on, layer}` also shows or hides a global
  captions layer in every scene (one CC button); layers keep a `locked` flag;
  `cpu_percent` in the state.
- **Site Manager and Node (integrator requirements, 2026-11-18):** named long-lived **API keys**
  (admins: `api_key {name, aud, scope}` → `{id, key}` once, `api_key_revoke {id}`,
  `GET /api/v1/api_keys`; a key lives up to 10 years and stops at once when revoked;
  `last_used` not filled yet); **release tracks** (`product@beta` when a release is made;
  a machine's device option `update.track`; a beta release goes to beta machines only) and
  **other products' releases** handed to the program hosting the Node
  (`idn_node::host::on_host_release`); `restart {fingerprint, service}` (admins) and
  `identify {fingerprint, seconds}` (operators) on a machine; `approve {id, name}` names it
  once in; `pending[].asked_at`; machines' `uptime_s`, `cpu_percent`, `last_seen_s`.
- **Joining: no "the code matches" on the machine any more**: the
  Site Manager's approval is enough (the code still shows on both to compare).
- **The desk's stream bus, output endpoints, 16 DCAs, a clock chosen by hand** (integrator
  requirements, 2026-11-18):
  - a dedicated stereo **Stream** bus beside main: each channel's `stream` send (on at
    0 dB after its fader on a new desk, so it starts as the main mix), its own EQ,
    dynamics, limiter, inserts and fader, its own loudness meter (`meters.stream_lufs`);
    `bus {bus: "stream"}`, `send {n, bus: "stream"}`, and the `bus:stream` token scope now
    means this bus (`bus:name:NAME` still finds a bus by name). Its outputs are
    `bus:84`/`bus:85` in the output patch;
  - named **output endpoints**: `endpoint_add {name, outputs}` → `{id}`, `endpoint`,
    `endpoint_remove`; each is its own IDN output `"<desk> <name>"` (role
    `desk-endpoint/1`), listed in the state's `endpoints` with its source name;
  - **16 DCAs** (were 8);
  - the desk's **clock** chosen by hand: `desk {clock: "auto" | "card" | "site" | "own"}`
    (one not available falls back to the automatic choice); the state's `clock.chosen`.
- **Failure states as typed events, problems and the site's log** (integrator requirements;
  spec idn-node.md §N.41, idn-switcher.md §S.37, idn-display.md
  §D.8.5; docs/MEDIA-API.md "Events and problems").
  - Every engine's push channel carries `{"type": "event", "event", "level", "text", …}`;
    states gain `problems`; the same events reach the Site Manager's log through the Node
    (alerts with `event` and `detail`), the same one about the same thing once a minute
    at most (`repeats`). Not MQTT. Library: `web::problems` (`Events`, `LogForward`,
    `loss_cause`), `Node::event`, `web::events::run_as_requests_with`.
  - Switcher: `lost` (reason, cause), `other_site`, `reconnecting` (attempt),
    `recovered`, `gone`, `renamed`, `format_mismatch`, `camera_unreachable`,
    `desk_link_lost`/`desk_link`, `overloaded` (compositor or encoder),
    `stream_auth_expired` (the stream's `reason`), `stream_failed`, `dropped_frames`;
    inputs' `lost`/`attempts`, feeds' `linked`, streams' `reason`/`overloaded`;
    `GET /api/v1/events/recent`.
  - Display: `other_site`, a loss's `cause`, `level`/`text` on every event, `problems`;
    the failures to the site's log.
  - Node: `status.problems` and events for a join denied, revoked, a code expired or
    burned, the Site Manager unreachable (15 s), two sites visible, the site clock's lock
    lost; programs' events on its push channel; `<problems>` in its report.
  - Site Manager: `status.attention` (offline, a failed service, an update failed or
    rolled back, a version or build other than its own, the clock unlocked, the Nodes'
    own), `status.versions`, `status.rollout` (sent, ok, failed, waiting); events for
    those, site monitoring's conditions, joins denied or refused, codes wrong, burned or
    expired, and the machines' events; `GET /api/v1/events/recent`.
  - `denied`: a command refused (403) on a push channel is followed by this event on
    that caller's channel.
  - Listening on phones: a listener whose connection was lost counts in its channel's
    `dropped` and is a `listener_dropped` event.
  - Desk (spec idn-mixer.md §M.27): `lost`/`recovered` for routed sources (with
    `cause`), `failover` (a backup input took over, and back), `plugin_failed`,
    `recorder_failed`, `disk_low`, `x32_unreachable`, `card_lost`, `overloaded` (the
    DSP over its time; the state's new `slow_blocks`), `iem_phone_dropped` (mix,
    peer); `problems` in its state; `denied` on its push channel (read-only, outside a
    token's bus or IEM mix, locked); `GET /api/v1/events/recent`;
    `Console::{failure_events, problems, watch_problems}`. A bus's or an IEM mix's token
    gets no typed events but its `denied`.
- **Audio: who receives what, and how** (spec idn-routing.md §A.16).
  - Each route's `via` (`machine`: the shared-memory ring; `network`), `cast` and
    `transport`, from the router's blocks (`route_state` `via`).
  - Receivers' kind: `AudioReceiver::register_as(…, ReceiverKind)` (`program`,
    `sound_card`, `asio_driver`, `network_device`, `desk`, `switcher`; `other` when not
    said); idn-audio, the ASIO driver, OBS, idn-aoip, the editors' returns and the
    switcher say theirs.
  - Transmitters' origin: `Output::set_audio_origin` (`idn-audio send` says its card and
    inputs); a pool's source from its inputs (`DEVICE/CHANNEL`). The desk's receiver is
    a `desk`; its output's origin is the desk and each output's bus or channel name
    (said again on a rename), its IEM output's the IEM channels.
  - The matrix's transmitters have `origin` and `received_by` (machine, program,
    receiver, kind, channels, via); `GET /api/v1/audio_receivers`.
- **Desk: in-ear monitoring for phones** (spec idn-mixer.md §M.26 and
  the new idn-iem.md; docs/MEDIA-API.md §4).
  - A channel's `iem: true` puts it in the IEM flow: after its processing, before its
    fader and mute; a linked pair as one. The desk mixes nothing and uses no aux bus.
  - The flow goes out as an IDN audio source `HOST (<desk> IEM)` (role `iem/1`,
    multicast for receivers that ask), and for phones as one Opus stream a channel
    (mono, 48 kHz, 5 ms, 64 kbit/s) in UDP packets, multicast (port 29253) and unicast
    (port 29224; the network desk's 29225), coded only while a phone listens.
    `GET /api/v1/iem` describes it.
  - Phones' sessions need a site token from the network (`iem:<mix>`, `read`,
    `control`); at most 32 unicast phones (`IemConfig::max_phones`); keepalive 1 s,
    timeout 5 s; requests bounded; the audit has them.
  - IEM mixes saved with the desk (`settings.iem_mixes`, at most 16): `iem_mix_add`
    (answers the id), `iem_mix` (partial), `iem_mix_delete`; the state's `iem`.
  - `iem:<mix id>` tokens change that mix alone and read the IEM channels and their mix.
    `iem_mix` works while the desk is locked.
  - Snapshots: `snapshot_save {"include_iem": true}` holds the mixes and marks; its
    recall puts them back; without it a recall leaves them.
  - Talkback: a phone's push-to-talk plays on its mix's talkback input, one of 16 desk
    inputs after the routed ones (the state's `inputs` counts them).
  - `send {n, bus, level?, on?, pan?, pre?}`: one channel's send into one aux bus (a
    bus token's into its own).
  - New crate `media/idn-iem` (the wire format and Opus coding, shared with the phone
    library); new dependency `opusic-c` 1.6.1 (libopus built from source, BSD-3-Clause).
    Ports `idn_common::ports::{IEM, NET_DESK_IEM, MCAST_IEM}`. Program: `--iem-port`,
    `--no-iem-net`. Library: `ConsoleConfig::{iem, token_check}`,
    `Console::{iem_mix_add, iem_mix, iem_mix_delete, send, iem_description,
    snapshot_save_with, command_answer_as}`, typed `Command::{IemMixAdd, IemMix,
    IemMixDelete, Send}`.
- **The phone mixing library** (spec idn-iem.md §I.8;
  `media/idn-iem/README.md`): what a musician's phone app embeds.
  - `idn_iem::receiver::Receiver::connect(Config)`: the desk's description, a UDP
    session (unicast, multicast, or auto: multicast with unicast as the fallback;
    keepalives; subscribed again on UNKNOWN or silence), the push channel; HTTPS with
    the desk's certificate or the site CA pinned (or a SHA-256 fingerprint); refusals
    as typed `Error`s (`TokenNeeded`, `TokenRefused`, `Full`, `NotAllowed`, `Tls`, …).
  - A jitter buffer by seq (starts at 15 ms, grows on late frames, shrinks when spare,
    10–100 ms), one Opus decoder per channel in the mix, lost frames concealed.
  - `render(&mut [f32])`: the mix, stereo 48 kHz, by level, pan (a pair's balance),
    mute, solo and master, gains gliding over each 5 ms frame.
  - The mix followed live (`mix()`, events `MixChanged`); the phone's changes
    (`set_level`, `set_pan`, `set_mute`, `set_solo`, `set_master`, `set_in_mix`) sent
    as partial `iem_mix` commands with per-control sequence numbers.
  - Push-to-talk: `talk_start`, `talk_feed` (any rate and channels), `talk_stop`.
  - `status()`: transport, buffer, loss, round trip, latency estimate, counters.
  - C ABI (`media/idn-iem/include/idn_iem.h`, `idn_iem_*`, JSON for structured data);
    feature `play` (cpal output and microphone); `idn iem listen` in the `idn` command.
  - New dependencies of `idn-iem` (feature `receiver`): `rustls`, `ring`, `tungstenite`,
    `socket2`, `serde_json` (all already in the workspace); `cpal` with `play`.
- **The display service** (idn-display.md §D.8, docs/MEDIA-API.md
  §9).
  - `idn display --service`, one per computer, run by the Node in the desktop session
    when `apps.display` is on. Each screen given a **feed** (a source, or a routing
    source it follows) runs an `idn-display --commands` on it; a feed change goes to
    that process, the picture held until the new feed's first one (no black, no
    restart).
  - API on 127.0.0.1:29222 (open) and on the network at 29223 (HTTPS, site tokens of
    the engine `display` only; read-only tokens refused changes), audited:
    `state` (screens, feeds, status, receiver figures, settings), commands `feed`,
    `settings`, `identify`, `forget` (typed, `GET /api/v1/schema`), `thumbnail` (JPEG),
    the push channel with typed events (`lost`, `reconnecting`, `fallback`,
    `recovered`, `playing`, `format`, `routed`, `screens`, `stopped`).
  - Per screen, kept by its name in `screens.json`: rotation, overscan, fit / fill /
    stretch, the sound (card, channels, level), the fallback (the last picture held,
    then the site's logo after 5 s by default; black, last or a slideshow; a reconnect
    cap) and a video wall's tile (rows, columns, bezels in mm) with `sync/1`
    presentation in step.
  - Library: `InputStats::retries` (failed attempts since the source was last
    connected); `idn_common::jpeg` (the switcher's JPEG encoder, for planes or RGBA).
  - Ports 29222 and 29223 join IDN's block (`idn_common::ports::DISPLAY`,
    `DISPLAY_LAN`).
- **Desk: an X32's preamps over Ethernet** (spec §M.23.1).
  - With the X32's X-USB card as the desk's card, the desk reads and sets the gain, 48 V
    and X32 polarity of the X32 input behind each channel. It follows the X32's card
    routing, and changes made on the X32 show live.
  - Setting `x32 {address}` (`""`, `auto` or an IP address; `--x32`), kept with the
    desk but not in snapshots.
  - State `preamp` (per channel, and on each channel strip) and `x32`.
  - Command `preamp {n, gain_db?, phantom?, invert?}`; OSC
    `/ch/N/preamp/gain|phantom|invert`.
  - Library `idn_mixer::x32`.
  - The protocol comes from public documentation only.
- **Switcher setups keep the program's live setup:** `setup_save` also keeps the
  program's transition (a luma wipe's pattern by label), the 8 stingers, the global layers
  (`global-layers.json`), the multiview (`multiview.json`), the inputs kept active
  (`keep-active.json`) and the inputs' sound offsets; `setup_load` sets them before it
  answers. Setups saved before this leave them as they are.
- **Switcher scene layers** (spec §S.12): every layer has a stable `id` (kept when
  `scene_items` sends the list back; a new layer gets a new one), a `name`, a `volunteer`
  flag (volunteers may toggle it) and a `fade` (seconds, default 0.5). New command
  `scene_layer_visible {scene, layer, on}` shows or hides one layer by id with its fade:
  live, not an undo step, on the MQTT allowlist (also a trigger action,
  `TriggerAction::LayerVisible`). `scene_item_sound` takes `layer` (the id) besides `item`
  (the place); the engine's `scene_item_sound` takes a `scene::LayerRef`.
- **Switcher global layers** (spec §S.5): `global_layer {layer, add_to_scenes?}` /
  `global_layer_remove {id}`, the state's `global_layers`, `Switcher::set_global_layer`,
  `remove_global_layer`, `global_layers` (see Changed).
- **Switcher `keep_active {id, on}`** (spec §S.3): an input kept receiving while it isn't
  in use; kept by label (`keep-active.json`). State `inputs[].active` (receiving now) and
  `inputs[].keep_active`; `SwitcherConfig::idle_after` (10 s).
- **Switcher multiview layout** (spec §S.7): `multiview_layout {tiles}` (tiles `{kind:
  program|preview|input|scene|mix, id, rect, label, tally}`, or `null` for the default,
  which grows with the inputs) and `multiview {output}` sending it, or not, at run time
  (`Switcher::set_multiview_layout`, `multiview_layout`, `multiview_output`;
  `idn_switcher::multiview::{TileSpec, TileKind}`); kept in `multiview.json`. State
  `multiview {tiles, output, custom}`. Scenes are drawn at their tile's size.
- **Switcher state:** `transition.soft` and `mixes[].transition.soft` (a wipe's edge),
  `mixes[].transition.luma`.
- **Join modes and join codes** (spec §E.10.10, idn-node.md §N.11.8).
  - A site has one join mode, the site option `join.mode`: `approval`,
    `code_or_approval` or `code_and_approval`. New sites start in `code_or_approval`;
    sites made before keep `approval`. Industrial sites stay in `approval`.
  - The Site Manager issues join codes with `POST /api/v1/join_code` (admins only, as a code lets a machine in;
    `SiteCommand::JoinCode`). A code is 6 digits shown `482 913`, single use, lasts 10
    minutes, burns after 5 wrong tries, and survives a restart.
  - `status.site.join_mode` and `join_codes` (expiry and tries, never the digits);
    pending joins have `by_code`. The audit records each code's use, wrong tries and
    burn.
  - A machine joins with `idn-node join CODE`, the Node panel's *Join code* field, `POST
    /api/v1/site/join` or IPC `site_join`. New Node states: `code_needed`,
    `code_accepted`, `wrong_code` (`code_left`) and `code_expired`.
  - The code is checked inside the enrolment exchange as a SPAKE2 password, bound to both
    keys. A rogue Site Manager can't learn it offline from an exchange. An address with
    10 failed codes in 10 minutes waits.
  - Trust hello version 2 carries the mode. Older devices and authorities keep the
    approval path.
  - Library: `Authority::{join_mode, set_join_mode, issue_join_code, join_codes,
    cancel_join_code}`, and `Enrollment::{join_with_code, site_join_mode}`.
  - New dependency: `spake2` (RustCrypto, MIT OR Apache-2.0).
- **Site-signed access tokens for the engines** (idn-site-manager.md §SM.3.5).
  - The Site Manager signs `idn1.…` tokens with the site's CA key: `POST /api/v1/token
    {aud: {engine, machine?}, scope, ttl_s?}` (`SiteCommand::Token`) for the logged-in
    user (viewer: `read`; operator: all but the Node's `control`; admin: all), and
    `host::Handle::issue_token` for a host program's own users. 12 hours at most.
  - Scopes `read`, `control`, `bus:<bus>` (the desk; below), `iem:<mix>` (read-only
    until the IEM mixes are built).
  - The switcher, the desk, IDN Data and the Node's LAN panel take them (`Authorization:
    Bearer`, `?token=` or a first `{"token"}` message on the push channel), checked with
    the site's certificate their Node holds. A read-only token's changes are refused
    (403 `read-only`); a forged, expired or other engine's, machine's or site's token gets
    401.
  - Removing a user or changing their role or password withdraws their tokens at once
    (the site option `tokens.not_before.<id>`, sent to every machine).
  - Library: `trust::token`, `Authority::{issue_token, site_id, ca_public}`,
    `web::{Who, TokenCheck, SiteKeys}`, `web::PasswordGate::{with_tokens, tokens_only,
    who}`, `web::lan::start_when`, `events::run_as_requests_awaiting`;
    `Service::{handle_as, command_as, run_as, events_as, token_check}`,
    `Console::{command_as, events_as, token_check}`.
- **Desk: one bus for a `bus:` token** (spec §M.25), for another program (a streaming program)
  running one mix, the stream's.
  - The bus: `bus:main`, `bus:aux:N`, `bus:group:N`, `bus:matrix:N`, or by its name,
    `bus:name:NAME` / `bus:NAME` (`bus:stream`), found each time the token is used.
  - Allowed: the channels' sends into it (an aux's `sends` element, a group's `groups`
    flag, the main bus's `main`; a matrix mix's `sources`) and the bus's own fader, mute,
    EQ, compressor, limiter and graphic EQ. Everything else: 403 `outside this token's
    bus (…)`, in the audit.
  - It sees its bus alone: `GET /api/v1/state`, `/meters` and `/controls` and the push
    channel are cut down to the bus (a new state shape for this token, `{scope, bus,
    channels, …}`); other pages and the audit topic are refused.
  - Library: `idn_mixer::engine::scoped`, `Console::{access, permits, state_for,
    meters_for, controls_for, bus_state}`; `Console::command_as` now refuses outside the
    caller's scope too.
- **Every engine keeps an audit** (idn-site-manager.md §SM.3.6): `audit.jsonl` in its state folder
  in the Site Manager's line format, with `client`: every change from HTTP, the push
  channel, MQTT (switcher), OSC, the control surface and snapshot cues (desk), refused
  ones too. A fader moved continuously is one line with `repeats`. `GET /api/v1/audit?n=`
  and the push topic `audit`. The Site Manager's lines gain `client`; its redaction is
  `web::audit::redact` (`users::redact` re-exports it).
- **IDN Data on the network:** port 29221 (HTTPS), site tokens only, once the machine is
  in a site (`--lan-port`, `--no-lan`).
- **Site-signed certificates on the network ports** (spec
  idn-extensions.md §E.10.11, idn-site-manager.md §SM.3.5; docs/MEDIA-API.md "Certificates"). An
  enrolled device asks the authority for a certificate for its HTTPS ports over the trust
  connection (`<idn_lan_cert>`: its device key; its host name, `.local`, `localhost`, LAN
  IPv4 addresses and loopback as SubjectAltNames, plus the address the authority sees;
  `urn:idn:lan:<fingerprint>`; server authentication only; 7 days, renewed at half or
  when its names or addresses change; kept as `lan.crt`). The IDN Node passes its
  machine's to its programs (`identity` `lan_cert`) and signs their handshakes with the
  device key. The Node's LAN panel, the switcher's, the desk's, IDN Data's and the display
  service's network ports present it with the site CA after it while the machine is in a
  site, so a client pins the site CA alone; looked at on every connection (joining,
  leaving, renewals without a restart). A client offering no Ed25519 (a browser), and a
  machine not in a site, get the program's own self-signed certificate. New:
  `Enrollment::lan_cert`, `trust::pki::{LanCert, LAN_CERT_LIFE, LAN_URN, pem}`,
  `Ca::issue_lan`, `Anchor::verify_lan`, `Authority::ca_pem`,
  `web::lan::{server_config, start_for, Membership, process_membership,
  use_membership}`; the Site Manager's `GET /api/v1/site_ca` (PEM, no login).

### Changed
- **One API front for the engines (refactor 3, 2026-11-19):** the desk, the switcher and
  the display service answer HTTP and the push channel through
  `idn_open_protocol::web::engine` (`Engine`, `handle_as`, `events_as`): the state's long
  poll, `POST /api/v1/<cmd>` with the change header and per-control sequence numbers,
  refusals audited, `denied` events, subscriptions (`stats`, `meters`, `audit`), and a
  state sent only when what the caller sees changed. Each engine keeps its own pages
  (`Engine::route`). Visible differences: the display service and the switcher now also
  send a state only when it changed for that caller (as the desk did), and look again
  each second.
  The Site Manager joined it later the same day (its logins, sessions and roles giving
  the caller; its push channel and file pages its own); its audit now names a change by
  its command (`route`), as the engines do, not by its path (`/api/v1/route`).
- **Typed states and one command contract (refactor 4, 2026-11-19):** the desk's state
  (`DeskState`), the display service's (`DisplayState`, `ScreenView`) and the Site
  Manager's status (`SiteStatus`; it was built from `format!` strings) are made from
  types with JSON schemas (`GET /api/v1/state_schema`, `/api/v1/status_schema`); the
  switcher's state is typed down to its inputs, layers, buses, mixes, streams and
  problems (`SwitcherState`), those parts made as the types (`Layer::from(&Item)`).
  Later the same day the Site Manager's commands moved to `commands.rs`, run by name
  without a made-up request (one role check, `State::may_run`; one audit line,
  `audit_answer`), and its status is made at most every 250 ms and after any change
  (it was made and hashed for every long-poll look). The desk checks every command
  against its typed form before it runs (`typed::parse`); a bus number as text is part of
  the typed forms (`NumText`).

### Fixed
- A desk with no state or recordings folder (embedded) recorded into the working
  directory; it now records in the desk program's folder.
- The switcher's state no longer gives every input's `source` a `"virtual": null`.
- The desk's §M.28 processing made a busy desk 24% slower with none of it used (the
  plain gate and compressor stopped being inlined); plain strips run as before, and the
  keyed variants are cheaper too (profile round 13).
- Bug runs P and Q (2026-11-19): leaving the site ignored the site lock; a gate or
  compressor keyed from a channel off the desk kept hearing its last block; a send
  tapped at the input of a resting bank repeated a block; `channel_reset` dropped the
  IEM mark; a remote restart switched on a service that was off; an endpoint output of
  0 in a hand-written desk file underflowed; users named `key:…` shared an API key's
  revocation.
- The Node's status left out `code_left` and `join_mode`: `idn-node join` never said
  the tries left after a wrong code.
- **Switcher `audio_offset` is kept** by the input's label (`audio-offsets.json`) and
  comes back at start; it was lost at a restart. An input brought back by undo has its
  offset again.
- **Switcher mixes keep a wipe's soft edge and a luma wipe** (its pattern by label) across
  a restart and in setups; a luma wipe came back as a mix.
- **Desk: a push channel sends a state only when what its caller sees changed** (its
  `version` aside). An IEM mix's phone (and a bus token's panel) was sent its state at
  every change anywhere on the desk, a FOH fader move included.
- **Desk: the IEM multicast copy leaves by the LAN's interface** (IP_MULTICAST_IF): the
  Node's chosen interface, else the one towards the Site Manager, else the default
  route's, or `IemConfig::interface` / `--iem-interface IPV4`. On a machine with an
  overlay too (wt0) it could go out there. The state's `iem.multicast.interface`.

### Changed — action may be needed: the Site Manager's and the Node's push channels send `state`, and the Node's version key is `node_version`
- `GET /api/v1/events` on the Site Manager and the Node panel is the engines' channel
  (`web::engine::events_as`): `{"type": "state", "version", "state"}` at once and when the
  status changes (it was `{"type": "status", "status"}` each second), typed events,
  commands answered in order, `denied`. Read `state` where you read `status`. The Site
  Manager's topics are as before but `audit`, which now sends the lines written after you
  subscribe (`{"type": "audit", "entries"}`) instead of the newest batch every 10 s.
- The Node's status is typed (`idn_node::panel_state::NodeStatus`, `GET
  /api/v1/state_schema`); the Node's own version moved from `version` to `node_version`
  (`version` is the state's number, as everywhere).

### Changed — action may be needed: the switcher works as OBS does (scenes only on the buses, global layers, no input limit)
A clean break (spec §S.3, §S.5, §S.12): the old forms are refused;
only saved data is carried over.
- **Only scenes go on the buses.** `program`, `preview`, `mix_program` and `mix_preview`
  (and `Switcher::program`/`preview`/`mix_program`/`mix_preview`, `TriggerAction::Program`
  /`Preview`) take a scene; an input is refused ("put it in a scene"). Adding inputs no
  longer fills program and preview; the first scenes do. Saved data that put an input on
  a bus — a show's or saved show's cue, an MQTT trigger, a mix in `mixes.json`, a
  starter's cue — is carried over once (at start, `setup_load`, `starter`): the input in
  a scene of its own named `LABEL (scene)` (one full-frame layer, plus the global
  layers), the cue or trigger then naming that scene. A scene of one full-frame layer
  passes its input through (the bus takes its picture as before: no drawing, no added
  latency).
- **Overlays are global layers.** The `overlay`, `overlay_set`, `overlay_on_air` and
  `overlay_transition` commands, the state's `overlays`, `OverlayMode`,
  `engine::OVERLAYS`, `TriggerAction::Overlay` and the GPU compositor's overlay slots are
  gone. A global layer is defined once and added to every new scene as an ordinary layer
  there (moved, hidden per scene); a change of it reaches every copy. A setup saved with
  overlays has each overlay with a source carried over as a global layer in its scenes,
  shown as it was on air. Fade to black still takes everything.
- **No input limit:** `engine::MAX_INPUTS` (16) is gone. An input not in use isn't
  received (a network input disconnects 10 s after its last use, and connects when its
  scene comes to preview, program or a mix, or the multiview shows it); `keep_active`
  keeps one ready.
- **Scenes have at most 16 layers** (were 32 items; `scene::MAX_ITEMS`).
- **State:** `inputs[].program` / `preview` are now the input's tally (shown there,
  through a scene too), not "is the bus's source"; the top-level `program` / `preview`
  are the scenes. The multiview's `tiles` are the layout's (`kind`, `id`, `rect`, `label`,
  `tally`).
- **GPU compositor (`idn_switcher::gpu`):** `Scene::overlays` and `gpu::Overlay` are gone
  (program, preview and a transition's material only: a quarter of the picture memory).

### Changed — action may be needed: engines on a machine in a site open their network port for tokens
- The switcher (29211), the desk (29215) and the Node's LAN panel (29201) now listen on
  the network once the machine is in a site, even without a LAN password: only a valid
  site token (or the password, where one is set) gets in. `--no-lan` keeps the switcher's
  and the desk's closed. Clearing the Node's LAN password no longer turns its LAN panel
  off while the machine is in a site.
- `web::lan::front`'s handler takes the caller too: `|request, who| …`.
- On a machine in a site, these ports (and IDN Data's and the display service's) present
  the site's certificate for the machine to TLS clients that offer Ed25519 (rustls does):
  a client that pinned a program's own self-signed certificate or its fingerprint (an IEM
  phone pinning the desk's) stops connecting there. Pin the site CA (`GET
  /api/v1/site_ca`).

### Changed — action may be needed: join comparison codes are 6 digits; both ends need this version
- **The site join's comparison code** (§E.10.4) is six digits, made from the same hash
  as before (its first 8 bytes modulo 10⁶), in place of 4 base32 characters: one code
  format everywhere, as the linked computers' code already was. A machine on an older
  version shows a different code from a new Site Manager (and the other way round), so
  such a join is refused: update both ends. `JoinRequest::code` and
  `TrustState::Pending/ConfirmCode { code }` are six digits (`"482913"`); show them with
  the new `trust::show_code` (`"482 913"`), and compare a typed code with
  `trust::same_code` (with or without the space). The Node panel, `idn-node status` /
  `code` / `link`, the Site Manager's log and `pending` list, and the session's notices
  show `482 913`; `idn-node link accept` and the panel's `pairs/answer` / `pairs/confirm`
  take the code with or without the space.

### Changed — action may be needed: the desk's scenes are snapshots, in the API too (no aliases)
The sound desk's saved desk states are called **snapshots** (the switcher's scenes keep
their name). A clean break: the old names are refused; only saved data is carried over.
- **Commands:** `scene_save` → `snapshot_save`, `scene_recall` → `snapshot_recall`,
  `scene_delete` → `snapshot_delete` (same bodies, `scope` included).
- **Typed API (`idn_mixer`):** `Command::SceneSave` / `SceneRecall` / `SceneDelete` →
  `Command::SnapshotSave` / `SnapshotRecall` / `SnapshotDelete`; `engine::typed::SceneScope`
  → `SnapshotScope`; `engine::RecallScope` → `engine::SnapshotRecallScope`;
  `Console::scene_save` / `scene_recall` / `scene_recall_scoped` / `scene_delete` →
  `Console::snapshot_save` / `snapshot_recall` / `snapshot_recall_scoped` /
  `snapshot_delete`; `cues::scene_of` → `cues::snapshot_of`.
- **State (and the push channel):** `scenes` → `snapshots` (the names), `scene` →
  `snapshot` (`{name, changed}`).
- **User buttons:** the action `scene:NAME` → `snapshot:NAME` (the `controls` grammar
  too). Saved desks and snapshots are read with the new name.
- **OSC:** `/scene/recall` → `/snapshot/recall`, `/scene/save` → `/snapshot/save`.
- **Files:** `scenes.json` → `snapshots.json`, `scene.txt` → `snapshot.txt` in the desk's
  state directory, carried over once at the first start that finds the old ones (said in
  the log).
- **Switcher cues:** a show's desk action is `{"do": "mixer", "desk" | "url", "snapshot"}`
  (was `"scene"`; a saved show's is read once under the old name and saved under the
  new). It goes to the desk over IDN as `<idn_desk_snapshot name="…"/>` (was
  `<idn_desk_scene/>`: a switcher and a desk need the same version), to a desk's address as
  `/snapshot/recall` or `POST /api/v1/snapshot_recall`. `Switcher::desk_scene` →
  `Switcher::desk_snapshot`.

### Changed
- **The desk has 8 EQ bands and 8 mute groups** (were 6 and 6; `desk_sizes.eq_bands` and
  `desk_sizes.mute_groups` say so). A desk or snapshot saved with fewer loads with the
  extra bands flat (0 dB: not run, so they cost no DSP until used) and the extra mute
  groups off; a settings file with more than 8 bands or mute groups (a later build's)
  loads with the first 8 instead of being refused whole. New desks' default bands: low
  shelf 100 Hz, peaks at 250, 500, 1000, 2500, 4000 and 6000 Hz, high shelf 10 kHz.
- **`shutdown::install` works on Windows.** It handles the console's control events
  (Ctrl+C, Ctrl+Break, the console window closed, log-off, shutdown) and, through a hidden
  window, the session's end (log-off, shutdown) for programs without a console (such as
  `idn-session`): the stop notices go, so a stopped program's sources leave other
  machines' lists at once rather than after about 2 minutes. Log-off is ignored in
  session 0 (services). The IDN Node sends the stop notices of anything still alive when
  it stops (its Windows service's stop too).
- **Push channel replies:** a reply has no `id` when the command message had none (it
  was `"id": null`).

## [v0.2.0-Alpha87] — 2026-11-18 (pre-release)

Everything after `v0.2.0-rv6`. The pre-release tags `v0.2.0-Alpha39`, `-Alpha70`,
`-Alpha85` and `-Alpha86` are steps along the way.

### Changed — action may be needed: IDN Media as a server and libraries (R.34)
- **No UI but the IDN Node panel.** The switcher's, sound desk's, Site Manager's and IDN
  Data's own pages are gone, with IDN Remote, `idn-panel`, Media's IDN Voice app and pages,
  idn-display's studio monitor and source picker, and the listening and watching pages
  (WHEP stays as an API). The embedding application is the UI. Their HTTP/JSON APIs and MQTT stay; the
  reference is [docs/MEDIA-API.md](docs/MEDIA-API.md).
- **The tray is replaced** by the windowless per-user `idn-session`
  (`idn_open_protocol::node::session::Agent`): the session's services and the Node's
  notices. A host with its own tray item runs the `Agent` instead.
- **Embedding:** `idn_node::host::{start, Config}` → `Handle` runs the IDN Node inside a
  program (its services stay child processes; `idn_common::supervisor::set_programs_dir`
  says where IDN's programs are). `idn_site_manager::host::{start, Config}` → `Handle`
  (`run(user, &SiteCommand)`) runs the Site Manager. The switcher is a library service:
  `idn_switcher::service::{Service, ServiceConfig}` (one a process).
- **Push channel:** `GET /api/v1/events` (WebSocket) on the Node, the Site Manager, the
  switcher and the desk: state, status and meters as they change, and commands with
  replies. Other sites' pages are refused (403).
- **Per-control sequence numbers:** a change may carry `control` and `seq` (HTTP:
  `X-IDN-Client`, `X-IDN-Control`, `X-IDN-Seq`); a late, older change is skipped.
- **Typed commands with a JSON schema:** `idn_switcher::service::typed::Command`,
  `idn_mixer::Command`, `idn_site_manager::typed::SiteCommand`; `GET /api/v1/schema` on
  each.
- **What the panels worked out is in the APIs:** the Site Manager's routing matrix
  (`/api/v1/matrix`, `route_cell`), role capabilities, machine settings schema, copying
  settings and templates; the desk's strips, controls, derived values and linked pairs;
  the switcher's title templates, `overlay_set`, `slide`, cue edits and filters schema.

### Changed
- **The repository is laid out by edition** (README "Layout"): `core/`, `media/`,
  `industrial/`, `tools/`. A git dependency on `idn-open-protocol` is unchanged (Cargo
  finds the crate in its folder). The Node service moved out of the library into the
  `idn-node` crate: `node::server`, `node::supervisor` and `node::update` are now
  `idn_node::server`, `idn_node::supervisor`, `idn_node::update`; the Site Manager
  (`site_manager`) is the `idn-site-manager` crate with the `idn-discovery-server`
  program. `idn_open_protocol::node` keeps `Node`, `clock`, `routing`, `video` and
  `bridges` (the Node's settings).
- **Switcher stream inputs are site sources** (idn-switcher §S.22): each stream is taken
  in by `idn-codec ingest` (new `--status`, `--parent-pipe`), started by the switcher as
  its own program and announced like any source, so other receivers can use it;
  `idn_switcher::streams::StreamIn`. The state's stream gains `receivers`.
- **A cue recalls a mixer's scene over IDN** (idn-switcher §S.27, idn-mixer §M.21): by
  the desk's source name, on the switcher's connection to it; the desk takes it only from
  devices of its site. New: `Output::recv_messages` (`api::ReceiverMessage`: receiver,
  XML, `site`), `Switcher::desks`, `Switcher::desk_scene`, `idn_mixer::cues`,
  `Console::receiver_messages`. Cues by address (`url`) keep working.

### Added
- **IDN Data, stage 1: data feeds** (roadmap R.22, idn-data.md): the `idn-data` crate and
  program (`idn data`, panel on port 7975), run by the Node as a service (`data.on`,
  idn-node §N.24; `node::bridges::DataSetting`). Each feed (a Google Sheet, CSV, TSV,
  JSON, XML/RSS) is read every so often and sent as a text-only source. **Text-only
  sources** in the library: `text` (`text/1`, idn-extensions §E.22: `TextSource`,
  `TextReceiver`, `DataMessage`). The switcher's data titles take a feed by name
  (`"data": {"feed"}`, `Switcher::data_feeds`); its reading and formats moved to
  `idn_data::feeds` (`idn_switcher::data` re-exports them).
- **IDN Data, stage 2: video downloads** (idn-data.md §D.6): yt-dlp fetched from its
  GitHub releases, checked against `SHA2-256SUMS` and checked weekly
  (`idn_data::ytdlp`); a link's formats offered plainly with presets (1080p default, best
  up to 4K, best available, sound only) and hardware-decoding notes; download jobs with
  progress into the media folder as MP4 (`idn_data::downloads`); `web::httpc::get_up_to`.
  The Windows installer now also installs `ffmpeg.exe` (same LGPL build).
- **Files between the site's machines** (R.22 stage 3, idn-node §N.25, idn-data §D.7):
  the Node has a media folder every user reads and runs the site's file channel
  (`channel/1`) once enrolled; `<media/>` and `<media_send to path|file/>` (only files of
  the media folder); the receiving Node keeps pushed media files, checked, never over a
  finished file (`idn_node::media`). IDN Data downloads into the Node's media folder and
  sends files from its panel (`send`). A program's own channel endpoint through the Node
  is refused while the Node's runs.
- **The site's media library** (R.23, idn-extensions §E.12.11, idn-node §N.26, idn-data
  §D.8): `idn_open_protocol::library` (`Library::find/catalog/thumbnail/fetch/prefetch/
  link/download/job`, `scan`, `Catalog`, `Item`); `ChannelConfig::client_only`; the
  channel passes `idn.library.*` requests to the application. The Node serves its media
  folder as the library with `data.library` on, with play-direct links (HTTP ranges,
  port 7977). IDN Data keeps it: lengths, sizes, codecs (`ffprobe`), thumbnails,
  titles, tags, folders, uploads, deletes, and programs' download requests
  (`idn_data::library`). The Windows installer also installs `ffprobe.exe`.
- **Open Media Transport** (idn-omt.md, idn-node §N.27, vMix F9): the `idn-omt` crate
  (`Sender`, `Receiver`, OMT 1.0's wire format, the VMX codec from vendored libvmx, MIT)
  and `idn omt list|recv|send`, the bridge between OMT and IDN with tally both ways; the
  Node runs it (`omt.sends`, `omt.recvs`, `node::bridges::OmtBridges`). The library's
  `discovery::service` announces and finds any DNS-SD service type.
- **Live captions (G2, stage 1)** (idn-captions.md, idn-node §N.28): the `idn-captions`
  crate and `idn captions` (whisper.cpp on the CPU through whisper-rs; models downloaded on
  first use; drafts every second, final at a pause; a word list); caption lines on text
  sources (`text::CaptionLine`, `TextSource::send_caption`, `TextReceiver::captions`,
  `new_finals`); `web::httpc::download` (to a file, streamed); the switcher's closed
  captions from a captions source (`Switcher::captions_from`, `captions {from}`) and
  titles from one (`{caption}`, `{line}`, `{final}`); the Node service (`captions.*`,
  `node::bridges::CaptionsSetting`). `whisper-rs-sys` vendored with a MinGW link patch.
- **Updates from the Site Manager (idn-node idn-site-manager.md §SM.9, G10).** `idn_open_protocol::release`
  (signed release files) and the `idn-release` tool; `release-keys.txt` (the public keys
  every build trusts: ADC Industries' interim file key, 999d622f…, until the YubiKeys); `node::update` (fetch,
  install now or at the next start, check-in, rollback by itself and by hand) and
  `idn-node update-apply`; the Site Manager's Updates card and `/api/v1/release/…`,
  `/api/v1/update`, `/api/v1/rollback`; `web::serve_with` (larger bodies on one path);
  `Authority::update_node`; the installer's `/UPDATE`; `scripts/release.sh`,
  `scripts/compat.sh`. The release key is on a YubiKey (`idn-release` crate: `card-status`,
  `card-pins`, `card-keygen`, `make --card`); a release's signature covers the SHA-256
  digest of its manifest; `release::make_signed`, `release::signed_digest`. Until then, a
  key file sealed with a passphrase (`release::keygen(path, Some(passphrase))`,
  `release::key_file_info`; `release::make` takes the passphrase).
- **Starters (G6; switcher §S.32, mixer §M.20).** Built-in starting points: the switcher's
  titles, timer and cue list for a Sunday service or a simple stream; the mixer's channel
  names, filters, compressors, DCAs and mute groups for a spoken service or a worship
  band. `starter {name}` in both; `starters` in both states. `Console::touch`.
- **The first-run wizard (idn-node §N.22, G6).** A new machine's Node panel asks its name,
  its site (looking now: `POST /api/v1/sites/search`), the approval, simple mode's PIN and
  what it is for. `Settings::welcomed`, `Change::welcomed`, `NodeCore::search_sites_now`.
- **The Site Manager's forms, copies and templates (idn-node idn-site-manager.md §SM.5.1, G6).** "All settings"
  for each machine, "Copy settings to…" one or many machines, site-wide templates
  (`templates.json`); `POST /api/v1/apply`, `POST /api/v1/template`. The Node takes
  `services_off` and `approve_programs` from the Site Manager; `Change` gains
  `services_off`.
- **Simple mode (G6; switcher §S.31, mixer §M.19, idn-node §N.20).** A volunteer's panel
  in the switcher and the mixer; leaving it takes a button or the machine's PIN, kept by
  the Node and settable from the panels or the Site Manager (which can hold it).
  `idn_open_protocol::simple::SimpleMode`; `Node::panel_lock`, `panel_unlock`,
  `set_panel_pin`; `node::server::Change` gains `panel_pin`, `panel_pin_hash`,
  `panel_site_only`, `from_site` (a struct literal of it needs them: use
  `..Default::default()`); `Console::touch`. The Site Manager's status gains each
  machine's `settings`.
- **Listening on phones (idn-node §N.19, G3).** `idn listen "Name=SOURCE"…` (and the Node's
  `listen` service: `listen.channels`, `.port`, `.title`, `.kbps`; the panel's card):
  channels of IDN sources played in phones' browsers over WebRTC, sound only, with a QR
  code page. `whep::ViewerConfig` gains `listen`, `title`, `listen_kbps`;
  `node::bridges::services` takes a `ListenSetting`; Opus is now constrained VBR.
- **Streams that ride out a bad connection (switcher §S.30, G4 part 1).** In
  `idn_ffmpeg::gateway`: `Gateway::add_opts` with `AddOptions` (`adaptive_floor_mbps`: the
  stream's own encoder, its rate following the upload; `via`: the local address to send
  from), `default_settings()`; `DestinationStatus` gains `adaptive`, `target_kbps`,
  `video_kbps`, `sent_kbps`, `lag_ms`, `via` (a struct literal of it no longer compiles:
  use the gateway's). Reconnects after 1, 2, 3, then every 5 s (was up to 30 s); a stream
  over 3 s behind skips to the next keyframe. `Gateway::record(id, path, container)`
  records a stream as its encoder makes it (no second encode). The switcher: backup
  ingests, `record`, health and alerts, `GET /api/v1/addresses`; `adaptive` is off
  unless asked for.
- **Alerts to the Site Manager (idn-node idn-site-manager.md §SM.7.1).** `Node::alert(level, text)`; the Node
  passes alerts on; `Authority::alerts()`; the Site Manager's card shows them.
  `diag::free_space(path)`.
- **Hand your own wgpu device to the GPU reconstruction.** `idn_shq_gpu::Gpu::adopt(device,
  queue, env)` wraps a host's existing `Device`/`Queue` instead of opening one, so a process
  that already uses wgpu keeps a single device (some Vulkan loaders race with more than
  one). See `idn-shq-gpu/README.md`.
- **Composite the switcher on a host's wgpu device.** `idn_switcher::SwitcherConfig::gpu_device`
  (feature `gpu`) takes `Some((device, queue))`; the engine composites on it via
  `gpu::Gpu::with_device`, which checks the device meets the compositor's limits. See
  `idn-switcher/README.md`.
- **Feed the switcher live pictures in-process.** `idn_switcher::Source::Feed` adds an input
  your app pushes pictures to with `Switcher::feed(id, Arc<Frame>)` — a key or lower third
  your app renders, shown with no network hop.
- **Feed the mixer audio in-process.** `idn_mixer::Console::feed(name, first, sample_rate,
  &channels)` places audio your app holds (program sound, say) on the desk's inputs without
  the routing matrix; `feed_stop(name)` frees it.
- **Delay inputs (switcher).** `idn_switcher::Source::Delay { input, by_ms }` shows another
  input `by_ms` milliseconds late (the switcher buffers and replays its pictures).
- **Triggers (switcher).** `idn_switcher::Switcher::set_triggers` runs internal actions
  (program/preview/cut/FTB/overlay — no shell) on events (an input on air, a transition
  finishing).
- **Recording auto-split.** A file recording can be cut into parts (`name-2.mp4`, …) every
  N seconds and/or megabytes: the switcher's `stream_add` takes `split_s`/`split_mb`
  (`idn_ffmpeg::gateway::Gateway::set_split`). Each part starts at a keyframe. (Crash-safe
  recording already shipped — files are fragmented MP4.)
- **Noise suppression, built in (OBS #12 / mixer M11).** `idn_audio::denoise::Denoiser`, an
  RNNoise-class network (`nnnoiseless`, BSD-3-Clause, model built in), shared by both:
  a mixer channel's `denoise` (panel NR; adds 10 ms, the other channels delayed alike so
  everything stays in line, presets carry it) and the switcher's stream sound
  (`Switcher::audio_denoise`, or `"denoise"` on the `audio` command; its stamps move with
  it so it stays in sync). Steady room noise drops by ~38 dB in the tests.
- **Per-input sound sync offset (switcher, OBS #11).** `Switcher::input_audio_offset(id, ms)`
  (`audio_offset` command, panel Sync button) delays an input's sound by 0–500 ms on top of
  the stream's delay while its sound is used, to put a camera's sound back with its picture.
  (The mixer already has per-channel input delay and PFL monitoring; per-source tracks come
  with multi-track recording.)
- **ISO recording (switcher, vMix F1).** Record any input on its own file beside the program:
  `Switcher::tap_input(id, f)` hands its picture every program frame (full size, the
  program's stamps — the files line up in an editor) with its own sound, on its own worker;
  the program's `iso_add` command (panel: an input's ISO button) gives each its own gateway
  encoder and file (split options too), listed with the streams, stopped by
  `stream_remove`. The library gains `TappedFrame::picture` / `with_audio` / `sound` to build
  frames for a recorder.
- **Recording pause/resume (OBS #6).** `Gateway::set_paused(id, bool)` (the switcher's
  `stream_pause`, panel Pause/Resume): one file, the paused part simply not in it — on resume
  the next keyframe is asked for at once and the file's time carries on.
- **Multi-track sound (OBS #6).** `StreamSettings::audio_tracks` (1–8): channels 1–2, 3–4, …
  as separate AAC tracks in a recording (streams keep track 1). The switcher records the
  program with tracks: `stream_add {"file": …, "tracks": [input ids]}` — track 1 the stream's
  sound, then each chosen input's own sound through its own lane at the program sound's
  latency (`Switcher::tap_sound_tracks`).
- **Hotkeys (switcher panel, OBS #13).** Every action has a key, assignable in the panel's
  Keys dialog and kept by the switcher for every panel (`/api/v1/hotkeys`): cut, auto, FTB,
  inputs 1–9 to preview/program, overlays 1–4, transition kinds. Defaults keep Space/Enter.
- **Scenes (switcher, Wave 1 stage 1a — OBS #1).** `Source::Scene` + `Switcher::scene_items`:
  free-form layered scenes as inputs — items placed, sized, cropped, turned, faded,
  blended (normal/add/multiply/screen on luma) and bordered over a transparent canvas,
  nesting other scenes (groups), kept by the program across restarts; a panel scene
  editor. CPU-drawn: a camera + turned logo + blended lower third takes ~16 ms at 2160p and
  ~2–5 ms at 1080p; a whole-frame turned item is slow at 2160p (GPU drawing is stage 1e).
- **Eight overlay channels (switcher, Wave 1 stage 1b — vMix F2).** Overlays 1–8 (from 4) in
  the API, state, both compositors and the panel (hotkeys F1–F8). `OVERLAYS` is 8.
- **Luma wipes and stingers (switcher, Wave 1 stage 1c — OBS #4, vMix F2).** `Kind::Luma
  { pattern, soft, invert }` wipes by a greyscale picture input; `Kind::Stinger(1–8)` plays a
  clip input over the bus with program/preview swapping at its cut point
  (`Switcher::stinger`, `on_stinger` to start a file clip). GPU matches the CPU to the bit.
- **Scenes drawn on the GPU (switcher, Wave 1 stage 1e).** Where the program is composited
  on the GPU, scenes are drawn there too (`gpu_scene::SceneGpu`, `Gpu::scene_drawer`, one
  compute pass a scene, the CPU's arithmetic: within a step of `scene::render`). The
  whole camera turned at 2160p: 12 ms from 75 ms on the CPU; an upright scene 3.4 ms at
  1080p (from 5). Falls back to the CPU if the GPU fails; `IDN_SWITCHER_SCENES_CPU=1`
  keeps them there.
- **Virtual camera (idn-display §D.5).** `idn-display --virtual-camera`: v4l2loopback on
  Linux; on Windows 11 "IDN Camera" through Media Foundation, with new crates `idn-vcam`
  (the shared memory's layout, NV12 packing) and `idn-camera-source` (`idn_camera.dll`,
  the media source; the installer registers it). The switcher's Screens card has
  "Virtual camera" (`screen: "vcam"`).
- **Closed captions (switcher §S.29).** New module `idn_open_protocol::cea608` (`Captioner`,
  `a53`, `row_pairs`, `wrap`, `parity`); `Output::caption_next`; `TappedFrame::captions`;
  `VideoEncoder::captions_next` (a default method); the gateway puts them in the video.
  Switcher: `Switcher::caption`, `captions`, the Captions card.
- **Setups, undo and the look (switcher §S.28, Wave 3 workspace).** The switcher keeps
  every input (files, pictures, colours, network sources too); `setup_*` and
  `undo`/`redo` commands; the state's `version` counts show and undo changes. Shared
  panels: a theme and accent control (`#look`, `html[data-theme]`/`[data-accent]`).
- **Site backup and restore (idn-node idn-site-manager.md §SM.8, G8).** New module `idn_open_protocol::backup`
  (`make`, `open`, `restore`, `stage`, `apply_staged`); the Site Manager's *Backup* card
  and `/api/v1/backup`, `/api/v1/restore`; `idn-discovery-server --restore FILE` and the
  console's `backup FILE`; `idn-site-manager-industrial backup|restore FILE`. A stopped
  `DiscoveryServer` closes its open connections.
- **Logs and crash reports (idn-node §N.16).** New module `idn_open_protocol::diag`
  (`init`, `init_in`, `log_dir`, `crash_reports`, `mark_reported`, `tail`): a program's log
  file and crash reports; `Node::connect` hands them to the Node; the authority's
  `crash_reports`, `crash_report`, `collect_logs`, `log_snapshots`, `log_file`; the Site
  Manager's *Logs and crash reports* page.
- **The show: a cue list (switcher §S.27, G1).** New module `idn_switcher::show` (`Show`,
  `Cue`, `Action`, `Runner`, `run_external`, Planning Center `Pco`); the switcher's
  `cue_*`, `show_*` and `pco_*` commands and the panel's Show card. The OSC codec moved
  from `idn_mixer::osc` to `idn_open_protocol::osc` (the mixer re-exports it).
- **Screens: outputs full screen on displays (Wave 3, spec/extensions/idn-display.md).** New
  program `idn-display` (and `idn display`): a source full screen on a screen through wgpu,
  or straight on a DRM/KMS connector on Linux with no desktop. Switcher:
  `idn_switcher::displays::Displays`, `Switcher::outputs()`, the `screen` command and the
  panel's Screens card.
- **Each switcher output's own mix from a desk (switcher §S.26, mixer §M.18).** The
  switcher's routable receiver has 10 channels (`FEED_CHANNELS`: the program's pair, then
  four mix slots'); a mix with a routed pair sends it instead of the stream's sound. The
  program and mixes announce `switcher-feed/1`; the switcher follows desks' `<idn_feeds>`
  (`idn_switcher::engine::parse_feeds`, `Feed`). Mixer: its output announces `desk/1`;
  `Console::switcher_feed(name, bus)`.
- **Switchers' outputs as desk inputs (mixer §M.17, switcher §S.25).** `OutputConfig::roles`
  (tokens announced in discovery only; a struct literal needs it). The switcher's outputs
  with sound announce `switcher/1` (`idn_switcher::engine::ROLE`); new `NAME (Monitor)`
  output; Preview carries its input's sound. Mixer: `idn_mixer::switchers`,
  `Console::switcher_inputs(on)` / `switcher_input(name, on)`; patching a channel's input
  pins it on the desk (`shown`).
- **The switcher's monitor (§S.24).** `Switcher::monitor(preview, solo, volume_db, mute,
  card)`, `monitor_solo(id, on)`, `monitor_listen(from, wait)` (the monitor's sound for a
  browser) and `meters()`; the state's `monitor`; `idn_switcher::card::CardOut`. Hear the
  stream as streamed, preview's sound, or soloed inputs, on a sound card and/or in the
  panel (Listen here).
- **OSC control (mixer, M9).** New module `idn_mixer::osc` (`Osc::start(console, port,
  allow)`, the codec `decode` / `encode` / `packets`, and `command_for` / `query` mapping
  addresses to commands); `idn-mixer --osc PORT [--osc-allow IP,…]`. The HTTP commands
  moved into the library as `Console::command(cmd, &body)`, so an embedding program can
  use the API's commands without HTTP (it checks `Console::locked()` itself).
- **Six-band EQ, output delays, integrated loudness, recall safes (mixer, M3, M4, M7,
  M10).** `idn_mixer::desk::EQ_BANDS` is 6: the `eq` arrays of `Channel` and `Bus` are
  `[Band; 6]` (**breaking** for code that builds them as `[Band; 4]`; saved desks with four
  load with two flat bands added). `Settings::output_delay` (ms an output channel, ≤500);
  the meters' `lufs` gains the integrated reading and `Console::reset_loudness()`;
  `Channel::safe`, `Bus::safe` and `Console::scene_recall_scoped(name, RecallScope)`.
- **Built-in effects and graphic EQ (mixer, M1).** New module `idn_mixer::fx`: `Effect`
  (reverb, delay, chorus) on FX buses and `Geq` (31 bands) on main/aux/matrix/headphones,
  as `Bus::effect` and `Bus::geq` (a struct literal needs them). New desks' FX 1–3 are
  Reverb, Delay, Chorus (named so); saved desks are unchanged. Panel: effect knobs on the
  Effects page and FX bus pages, a Graphic EQ module.
- **Multitrack recording and virtual soundcheck (mixer, M5).** New module
  `idn_mixer::record` (`Recorder`, `Soundcheck`, `Session`, `WavIn`): channels' inputs as
  they come to 32-bit float WAVs (crash-safe headers every 2 s, parts at 4 GB), played
  back in place of the live inputs (session-mapped, or any folder of 16/24/32-bit PCM or
  float WAVs). `Console::record_start`, `record_stop`, `recordings`, `soundcheck`,
  `soundcheck_transport`, `soundcheck_live`; `ConsoleConfig::recordings` (a struct
  literal needs it), `--recordings`. Panel: a Record page.
- **`localtime` (library).** The machine's local time (`localtime_r` / `GetLocalTime`), moved
  from the switcher so the mixer can name recordings by it.
- **Automix, ducking, audio follows video (mixer, M8).** `Settings::automix` with channel
  `automix` / `automix_weight` (gain sharing), `Settings::duckers` (4 `Ducker`s: keys,
  targets, threshold, depth, attack, hold, release), `Settings::afv` (`Afv`) with channel
  `follows`: a metadata-only connection to the switcher reads its tally; `Desk::set_on_air`;
  the meters' `auto` per channel. The switcher's program output now sends `<idn_tally …/>`
  (§S.23) on each change and every 2 s. Panel: Setup cards and the channel page's controls.
  `Channel` and `Settings` gain fields (a struct literal needs them).
- **Stream inputs (switcher, Wave 2 stage 2f — vMix F10).** `idn_ffmpeg::ingest` now listens
  as an RTMP server (`rtmp://0.0.0.0:1935/live/KEY` or `?listen=1`: OBS or a phone pushes to
  it) and paces HLS/HTTP streams by their own times (read ahead on a thread, handed out a
  second behind) instead of a segment at a time. The switcher program's stream inputs
  (`add_input {"stream": url}`: SRT, RIST, RTSP, RTMP, HLS, UDP), their status in the
  state with passwords hidden, kept in `sources.json`; panel Add stream.
- **PTZ presets as inputs, virtual shots (switcher, Wave 2 stage 2e — vMix F8).** New
  module `ptz` (`Control::Network | Visca { Ip | Tcp | Udp }`, `Move`, `ViscaLink`):
  cameras moved over their own NDI/IDN connection (`ntk_ptz_*`) or VISCA.
  `Switcher::set_camera`, `ptz`; `Source::Ptz { camera, preset }` recalls its preset from
  preview (not while the camera is on air through another input); `Source::Virtual {
  input, view }` + `virtual_view` (smooth, eased moves). Cameras are wanted at full size
  and tallied through their preset inputs, shots and delay inputs. Program `camera`,
  `ptz`, `virtual_view`, `cameras.json`, shots kept by camera label (waiting for it);
  panel PTZ pad and presets, "+ Shot", a Shot dialog to drag. New `Source` variants.
- **Titles from data (switcher, Wave 2 stage 2d — vMix F6).** `title::Title::data`
  (`data::Source`): CSV, TSV, JSON, XML and RSS/Atom from a file or an HTTP(S) address, a
  Google Sheets link read as its CSV export; `{Column}`, `{row}`, `{rows}`; read every N
  seconds on a thread of its own; rows by hand (`Switcher::title_row`,
  `title_data_read`) or by themselves. New module `data` (`parse`, `sheets_csv`). Program
  `title_row`; panel Data section in the title editor. `Title` gains `data` (a struct
  literal needs it).
- **Title designer, fields, clocks, timers (switcher, Wave 2 stage 2d — vMix F7).** Titles
  carry fields (`{name}` in a text; `Switcher::set_title_fields`, `add_title_field`),
  `{clock}`/`{date}` in local time, `{timer:NAME}` (`Switcher::timer`, `TimerMode::Down |
  Up | Until`, `TriggerEvent::TimerEnd`), and picture layers (`LayerKind::Picture`); new
  `clock` module, `title::render_with`, `Switcher::input_jpeg`. `title::Title` gains a
  `fields` map (a struct literal needs it). Program: `title_fields`, `title_field_add`,
  `title_template`, `timer`, `GET /api/v1/input.jpg`, `timers.json`, `templates.json`;
  panel: a drag-and-size designer with live preview, fields with −/+, templates, more
  Add text styles (name and role, clock, countdown, scoreboard), a Timers card.
- **`web::httpc` (library, feature `http-client`).** The Industrial edition's small
  HTTP(S) client moved into the library (`idn_industrial::httpc` re-exports it), with
  `get(url, timeout)` following redirects.
- **Lists (switcher, Wave 2 stage 2c — vMix F4).** `idn_ffmpeg::player::ListPlayer`: videos,
  sound files and pictures (their own seconds) played one after another on one output —
  next, previous, goto, pause, restart, items replaced live, loop or stop, shuffle. The
  switcher program's list inputs (`add_input {"list"}` with items or a folder, `list`,
  `list_items`), kept in `sources.json`; panel Add list, ◀ ▶ Play Restart Items; the
  PageDown/PageUp hotkeys move a list too.
- **Video filters (switcher, Wave 2 stage 2b — OBS #3).** `Switcher::set_filters(id,
  Vec<filter::Item>)`: chroma key (with spill), colour key, luma key, a picture mask,
  colour correction, `.cube` LUTs (3D/1D), sharpen, scroll — run on each input's own thread
  as its pictures arrive, so it is filtered everywhere it shows; `filter::Chain` for your
  own frames. Program `filters` command, `filters.json` by label; panel Filters dialog;
  the multiview shows inputs with alpha over black.
- **`shq::Plane::buffer(len)` (library).** A plane-sized buffer from the memory pictures
  hand back with `Plane::recycle`, for code that makes pictures each frame. The recycle
  pool now keeps 8 spares (was 4) and, when full, a bigger buffer replaces its smallest,
  so it follows the biggest pictures in use rather than keeping the first ones it saw.
- **Titles, text and slideshows (switcher, Wave 2 stage 2a — OBS #2).** `Source::Title` +
  `Switcher::set_title(id, title::Title)`: boxes and text layers (any installed font,
  shaping and fallback through cosmic-text =0.19.0, DejaVu Sans built in; outline, soft
  shadow, alignment, wrapping) over a transparent canvas, drawn when set. `Source::Slideshow`
  + `Switcher::slideshow(id, SlideAction)` + `set_picture_loader`: pictures by hand or every
  N s, cut or cross-faded, looping or stopping (`TriggerEvent::SlideshowEnd`,
  `TriggerAction::Slide`). Program: `add_input {"title"|"slideshow"}`, `title`, `slideshow`,
  `GET /api/v1/fonts`, kept in `sources.json`; panel: Add text (four styles), a title
  editor, Add slideshow, ◀ ▶ Play, PageDown/PageUp hotkeys. New `Source` variants: a
  `match` on `Source` needs arms for them.
- **Independent mixes (switcher, Wave 1 stage 1d — vMix F3, OBS #5).** Up to four mixes
  (`MIXES`) besides the program, each its own network source with its own size (a vertical
  1080×1920 too), program/preview, transition, AUTO and CUT, sharing the inputs and scenes
  and carrying the stream's sound: `add_mix`, `remove_mix`, `mix_program`, `mix_preview`,
  `mix_cut`, `mix_auto`, `mix_transition`; `tap_mix` streams or records one
  (`stream_add {"mix": id}`). Drawn on the CPU; kept in `mixes.json`; a Mixes card.

## [0.2.0] — 2026-10-28

### Added
- **IDN Node | Industrial** edition: a new `idn-industrial` crate and its programs
  (industrial node, session helper, Site Manager). It does not link or change the
  `idn-open-protocol` library API; existing integrations are unaffected.

### Changed — action may be needed
- `api::OutputStats` and `api::TappedFrame` are now `#[non_exhaustive]`. If you
  constructed either with a struct literal, or matched one exhaustively, that no longer
  compiles from outside the crate. **Migration:** you never need to *build* these (they are
  returned to you); read the fields you use, and add `..` to any pattern. This is a
  one-time change so that later additions — see below — no longer break anyone.
- Over the `0.1.x` line, monitoring counters were added to `OutputStats` for compressed
  video (`codec/1`: `codec_encoded`, `codec_passed`) and encrypted multicast (`mcast/1`:
  `mc_key_changes`, `mc_receivers`, `mc_resent`). Code that exhaustively constructed or
  matched `OutputStats` on an earlier `0.1.x` needed those fields added; with the
  `#[non_exhaustive]` above, that class of break is now closed.

## [0.1.0] — initial clean-room release

The first public cut of the library: `Publisher`/`Output`, `send`/`send_planes`/
`send_audio`, taps, discovery (mDNS + Discovery Server), the IDN link, secure sessions,
encrypted multicast (`mcast/1`), compressed video (`codec/1`, via `idn-ffmpeg`), and the
programs (`idn-node`, `idn-recv`/`idn-send`, `idn-mixer`, `idn-switcher`, `idn-audio`,
the OBS plugin). The version stayed `0.1.0` across this work, so builds taken at different
commits can differ; `0.2.0` is the first bump, and tagged releases start the stable
pin points described above.
