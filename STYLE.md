# Code conventions

What every crate here follows (set 2026-11-02; `cargo fmt` and clippy cover the rest).

## GPU helpers

One copy of what every program on the GPU needs, in `idn_open_protocol::gpu`
(`gpu/pool.rs`): `block_on` for wgpu's requests, `open_device` for a device on the best
GPU (Direct3D 12 on Windows), `Buffers` for buffers handed out as pictures and taken back
once nothing holds them, `Staging` for staging buffers kept mapped for writing. Use them;
don't write another.

## Errors

- **`io::Result`** for anything that does I/O or touches a device: files, the network, the
  GPU, sound cards, child processes. An error's text says what failed, for a log or a
  person (`io::Error::other(format!(...))`, or the kind that fits).
- **`Result<T, String>`** only where what a person typed or chose is checked (a setting,
  a PIN, a feed's text, a panel request), the `String` being the message shown to them.
- **A refusal another program may act on** has a code of the one list
  (`idn_common::code::Code`): a `code::Refusal {code, text}`, or an `io::Error` with one
  inside ("Why something was refused" below). A `String` becomes one by `?`, as
  `bad_request`.
- A program's own code may turn an `io::Error` into its message (`.map_err(|e|
  e.to_string())`) where it answers a person; the library doesn't.
- **Over HTTP** every error answer is JSON `{"ok": false, "error": "<sentence>", "code":
  "<word>"}` (`web::Response::json_err`, whose code is the status's; `json_coded` for one of
  its own; or the program's one helper on axum; no word but `idn_common::code::Code`'s is
  sent there): 401 not logged in, 403 not allowed, 400 bad input, 404 nothing such, 423
  locked, 429 too many tries, 5xx a failure. Never a plain-text error body (refactor
  2026-12-02).

## Environment variables

Every one is listed in `idn_common::switches::ALL` (re-exported as
`idn_open_protocol::switches`) with its kind and what it does; a test fails for any
`IDN_*` name in the code that isn't. Switches are read with `switches::on` / `off` and
all take the same values: `0`, `off`, `false` or `no` is off, anything else set is on. A
`Default` switch is on unless set off (for comparing against the old way); an `Opt` one
off unless set on. Names: `IDN_<PROGRAM>_<WHAT>` for one program's, `IDN_<WHAT>` for the
library's.

## Shared helpers

One copy of each small thing the programs kept writing again (consolidation, 2026-11-26).
Use these; don't write another. Below the library, in `idn_common`:

- **Locks**: `sync::LockOk` (`lock_ok()`, `try_lock_ok()`) and `RwLockOk` (`read_ok()`,
  `write_ok()`): never `.lock().unwrap()` or `unwrap_or_else(|e| e.into_inner())`. A
  `Condvar`'s waits: `sync::CondvarOk` (`wait_ok`, `wait_timeout_ok`,
  `wait_timeout_while_ok`). Something that changes and is waited on (a long poll):
  `sync::Version` (`bump`, `current`, `wait_past`), never a `Mutex<u64>` and a `Condvar`.
- **Functions a host program or the system calls** (a plugin's callbacks, COM methods, a
  window procedure): their work inside `entry::guarded(log, name, safe, f)`. A panic out
  of an `extern` function ends the whole process, the host's with it.
- **On or off**: `text::parse_on_off(v)` (on/off, true/false, yes/no, 1/0, any case; `""`
  is "not set", `None`) for anything a person or a file says; `text::on_off_setting(key,
  v)` for a setting (empty is off; the error names the key). Switches:
  `switches::on`/`off`/`says_off`, the same words.
- **Hex**: `hex::hex` (lower case), `hex::unhex`, `hex::hex_upper_colons` (a fingerprint
  as people compare it). Never a `format!("{b:02x}")` loop.
- **`io::Error`s**: `err::other`, `err::invalid_data`, `err::invalid_input` (anything that
  prints). A module that adds a prefix wraps one in a one-line `fn bad`.
- **Why something was refused**: `code::Code`, the closed list of words an answer carries
  beside its text. `Code::NotFound.why("no such file")` is a `code::Refusal` (what a
  function behind a door gives; a plain text turned into one is `bad_request`),
  `Code::NotFound.io(…)` an `io::Error` with the code in it (`io_as(kind, …)` where the
  callers go by another kind), `code::code_of(&e)` reads it back (an error without one: the
  code that goes with its kind), `code::said_as(&e, …)` says it another way. Over a machine
  link: `Refusal::wire` and `Refusal::read`, which takes plain words too.
- **Time since 1970**: `epoch::secs()`, `epoch::millis()`, `epoch::now()`; a day number
  as a date: `epoch::civil_from_days`, and back: `epoch::days_from_civil`; an RFC 3339
  time read: `epoch::rfc3339`.
- **Saved files**: `fsutil::write` (whole or not at all, on disk), `write_private`,
  `write_quick`; one too big for memory written as a part file, then
  `fsutil::put_in_place(part, to)` (synced, renamed, its folder synced); read back with
  `fsutil::load_json` (serde) or `fsutil::load_saved` (any parser): a damaged file is set
  aside as `NAME.bad-SECS-PID-N` (the newest 5 kept) and the `Err` logged; one that can't
  be read stays where it is and is set aside only by the next save, which fails if it
  can't be. A caller that refuses its request instead reads with
  `fsutil::load_saved_in_place` and asks `fsutil::still_there` whether the file is still
  there (refuse, never save) or was set aside. A file only people write and the program
  never saves (`asio.json`): `fsutil::load_json_readonly`, never moved, the `Err` (file,
  line, column) logged and the defaults used. A secret's file cleared:
  `fsutil::remove_set_asides` too.
- **Speech models**: `speech::MODELS` (name, size, what each is for, its file's pin),
  `speech::model(name)`, `speech::names()` for a refusal, `speech::models_dir(state)` for
  their folder. Transcripts: `idn_voice_audio::transcribe` (feature `transcribe`) has the
  types a transcriber and its askers share, and the askers' job queue (`queue::Queue`).
- **Who listened to what**: `listened::Listened` (an entry), `ListenedPick` (a read) and
  `ListenedPage` (its answer, filled with `take`), for the library's log and Voice's.
- **Tests**: one that can't run here (no GPU, no database, no ffmpeg) says so with
  `testing::skip(need, why)` and returns (`testing::need_value` for a variable that names
  what it needs), never a silent `return` or an `eprintln!`; `testing::wait_until` /
  `wait_for` in place of a fixed sleep before an assertion.
- **Network**: `net::local_addr_towards(peer)` / `local_v4_towards` (the address a peer
  reaches this machine by: reply and advertise with it), `net::outgoing_ip()`.
  `host:port` as typed: `net::split_host`, `with_default_port`, `resolve_with_default`
  (IPv6 in brackets or bare, zones), `is_ipv6`; an address string to an `IpAddr`:
  `net::ip_of_addr`. A thread that receives datagrams: `net::recv_or_wait` (an error that
  isn't a time-out waits a moment, never a busy loop).
- **A body whose length the other side says**: `body::read` / `body::read_async` (memory
  grows as the bytes come, not by the length claimed).
- **Paths a person gives**: `fsutil::file_inside` / `dir_inside` / `new_file_inside`
  (inside these folders, links and `..` resolved, network paths refused first); a name
  that becomes a file or folder: `fsutil::safe_name` (Windows-safe), or made into one
  with `to_safe_name`; a name not taken yet ("NAME (2)"): `free_name`,
  `free_folder_name`, `new_folder` (made at once), `numbered_name`; a file read whole
  that someone else chose: `fsutil::read_capped` (a size cap; never a device or FIFO).
- **Text**: `text::percent_decode(s, plus_space)` (a URL's query or path),
  `text::percent_encode(s, keep)` (a part of one);
  `text::url_host_only(s)` for an address in an error, a log or a status (its scheme and
  host: a key may be in the rest); `text::url_masked` keeps the rest and hides the login,
  the secret query values and an RTMP key, `text::url_parts` takes an address apart.
- **Secrets**: `secret::Secret` for a password, token or key held in a field (hidden in
  `Debug`, wiped when dropped, the plain string to serde); a public `String` field instead
  gets a `Debug` of its own with `secret::Hidden` / `secret::hidden`, naming every field. A
  secret given on a command line: `secret::from_argument` (`-`, `@FILE`).
- **Windows services**: `service::run_service(name, state_dir, stop, body)` and
  `service::program_data(name)` (the service's ProgramData folder).
- **Versions of peers**: `compat::Range { min, newest_series }.status(v)` (ok, too old,
  too new, unknown; `v0.3.8-Beta18` read), `compat::parse`.
- **Retries**: `backoff::Backoff::new(initial, max)` (`.factor`, `.jitter`; `next()`
  each failure, `reset()` on success) for every wait that grows.
- **Work that may wait on a disk, asked for by a thread that must go on**:
  `line::Line::new(name, most)`, `give(job)`: done in the order given on a thread that
  lives only while there is work; `busy()`, `end()`.
- **Pictures waiting between two threads**: `waiting::Pictures` (or `waiting::make_room` on a
  queue of your own) with a `waiting::Limit`, which is a time and a number: the oldest go when a
  newer comes, and are counted; `waited()` for the state. Never a queue limited by a number alone,
  nor one that refuses the newest. Only for pictures that stand alone (not H.264 or HEVC). How old
  pictures are at a place: `waiting::Ages`.
- **The machine**: `machine::memory()`, `machine::CpuUse` (`percent()` since the last
  call); never `/proc/stat` or `/proc/meminfo` read again.
- **Helper programs**: `supervisor::spawn_owned(&mut cmd)` for every child (IDN's secrets
  kept out of its environment unless set on it, no console window, ending with this
  process); `cmd::RunWithin` (`output_within`, `status_within`) for a tool run to its end
  within a limit (the secrets kept from it too; it doesn't end with this process);
  `media_worker` (`facts`, `thumbnail`, `copy`, `SoundWriter`) for whatever FFmpeg reads of
  or makes into a file for a library or an export, never FFmpeg in the host's process;
  `supervisor::scrub_secrets(&mut cmd)`
  before the start of one that can't be (it may outlive this process, or is started some
  other way); `supervisor::Keeper::start(ChildSpec::new(p).args(…)…)` for one kept running
  (the shared exit-status rules, back-off and quick-failure time, output lines logged with
  a prefix, `stdin_goodbye` for one that says goodbye; a stop is asked for first, by SIGTERM
  or on Windows `ask_stop`); `Supervisor` for the Node's
  bridges. Never a restart loop of one's own.
- **IDN's programs and state**: `paths::find_program(name, also_path)` /
  `program_or_name(name)` (IDN's programs folder, which an embedder sets with
  `paths::set_programs_dir`), `paths::exe_name`; `paths::state_dir_or_temp()` for any
  state (Windows included), never a copy of the `LOCALAPPDATA` fallback.
- **Tokio runtimes**: `runtime::build(name, workers)` (feature `tokio`) returning an
  `OwnedRuntime` (shut down safely wherever it is dropped); `runtime::Builder` for one on the
  calling thread, with a limit on its blocking threads, or kept for the whole program.
- **Sound threads**: `rt::audio_this_thread()` first thing in each (what a real-time
  thread starts is at normal priority); `rt::audio_this_thread_quick()` for threads made
  often. One whose work can come without a break calls `pause::Pause::turn()` each time
  round.
- **A thread kept in a `Mutex<Option<JoinHandle>>`**: `worker::join_taken` waits for it with
  the lock free.
- **Logging**: `log::set_logger` / `log::log` is the one logger (the library's
  `idn_open_protocol::log` is it); `log::log_or_stderr` only for lines that must not
  vanish in a program that installs none. Library code never prints. A program that
  writes plain lines on stderr or JSON lines on stdout (pino's shape, for a log
  collector) picks `idn_open_protocol::log::set_format(Format::Plain | Json { name } |
  Off)`, never its own JSON logger or level guess (`log::level_of`); one with plain lines and
  no format to choose installs `log::eprint_logger`. The logger runs on the log's own thread:
  `log::log` waits for nothing. A program ends by returning from `main` or with
  `log::exit(status)`, not `std::process::exit` (on Windows the last lines went with it); a
  test calls `log::flush` before it looks at what was logged. What a program prints about
  itself is `idn_common::err_line!` / `out_line!` (`err_part!` without the line end;
  `tool_line!` in a tool that ends once nobody reads it), never `println!`, which stands
  still before a full pipe; `println!` is for a command's answer.
- **Windows**: `win::wide` / `wide_os` (NUL-ended UTF-16), `win::reg_sz` / `reg_dword`,
  `win::windows_build()`.
- **Tests**: `testing::TempDir::new(name)` (a folder of the test's own, removed on drop),
  `testing::wait_for(what, within, f)` (fails naming `what`), `wait_until`, `test_port`.

In `idn_open_protocol`:

- **An input kept open**: `input::open_kept`, or `input::Reopen` in a loop of one's own (the
  waits between tries, each reason said once), never a fixed sleep.
- **QUIC servers**: `carrier::Places` with `admit` and `open` (places per address, handshakes
  under way included), the socket from `quic::media_socket`. Connections counted per address
  over TCP: `access::limits::ConnSlots`.
- **TCP keepalive**: `transport::keepalive_every`.
- **AAC packets to sound**: `codec::AacIn` (opened for the format, again after a failure).
- **Random**: `random::secure_random::<N>()` is the one source (keys, tokens, ids);
  `random::token_hex(n)`, `code_digits(n)` (uniform: never `% 1_000_000`),
  `code_base32(n)` (no 0/O, 1/I), `below(n)`.
- **SHA-256**: `hash::sha256`, `hash::sha256_hex`; a whole file or reader as hex:
  `hash::sha256_file`, `hash::sha256_read_hex` (other streaming hashers stay `sha2`'s).
- **Secrets compared**: `trust::proto::same_secret(given, want)` for every token, key or
  code a caller sends (constant time; an empty one never matches), never `==`.
- **TLS**: `secure::crypto_provider()` for every rustls config (never
  `ring::default_provider()`); `secure::ed25519_tls13_signatures!(algs)` for a verifier's
  three signature methods. The phone-side libraries (idn-iem's receiver,
  idn-voice-client), which depend on nothing else of IDN's, pin with the `idn-pin`
  crate's `Pin`; never another copy of the verifier. One way each: `secure::tls13_client` /
  `tls13_server` for a configuration, `trust::pki::certificate_spki` for a certificate's key,
  `idn_pin::pem_certificates`, `signature_algorithm` and `ChainOnly` (the name not checked).
- **Fingerprints**, two kinds, never mixed: of a key (a machine, a device, a site CA:
  `idn_pin::KeyFingerprint`, as text `trust::pki::key_fingerprint(spki)`), and of a whole
  certificate (what a client pins, `cert_sha256`: `idn_pin::CertFingerprint`).
- **Web** (`web`): `bearer(&headers)` (never `strip_prefix("Bearer ")`), `cookie(&headers,
  name)` (every Cookie header), `set_cookie(name, value)…` for every `Set-Cookie`,
  `split_host` (IPv6 brackets) and `is_loopback_name` (never a list of names),
  `came_by_https` (a trusted proxy's word; whose word: `TrustedProxies`, `from_env()` for
  `IDN_TRUST_PROXY`, `trusts` as the check) and `same_origin` / `same_origin_by` (a
  change's Origin is this server), `Logins` (failed logins per address and name: every
  login through `check_in_turn` / `check_in_turn_async`, or `check` / `check_as` in a turn already
  held, never attempt, verify and succeeded by hand),
  `check_password_rules` (a new password; checked when set, never when verifying), `PinLock` (a PIN's wrong tries: `check(|| …)`), `PasswordChecks` (the cap on
  Argon2 checks at once: `run(..).await`, `run_blocking`, `shared()`). These take any
  `web::Headers` (the library's `Request`, an axum `HeaderMap`).
- **Engines and panels** (`idn_web`): `login_life()` for every login's length,
  `problems::disk_level` (a recording's disk almost full) and `problems::CALM_AFTER`.
- **Words in a header or list**: an XML list attribute's tokens through `ext::lists`
  (inside the library).
- **Reconnecting to site media**: `link::site_media::Reconnect`.
- **Linux input events**: the numbers are in `idn_input::evdev`.
- **Voice and phone sound** (crate `idn-voice-audio`, libopus only, builds for phones):
  Opus (`Encoder` with `EncoderConfig::handset`/`feed` or its own settings,
  `StreamEncoder` for planar pieces, `Decoder`, `packet_samples`), a talker received and
  played (`timed::talk` with `TalkSettings::handset`, which hears all of a backlog, or
  `::desk`, which stays near live; `timed::out::Speaker` adds talkers up), a numbered
  stream's count (`jitter::SeqExtend`), `soft_clip`, the sound frame (`AudioFrame`,
  `frame::uplink`) and `timed::mic::ToRate`. In idn-ffmpeg an IDN source's sound to Opus
  goes through `opus_feed::OpusFeed` (AAC decoded, `|ch=N`), and any 48 kHz step through
  `opus_feed::To48k`.
- **NATs** (crate `idn-nat`): STUN (`stun`), hole punching and the socket QUIC shares
  with them (`punch::SharedUdp`), port mapping on the router (`portmap`: PCP, NAT-PMP,
  UPnP IGD), each with its options (`StunOptions`, `PunchOptions`, `portmap::Want`).
- **Updates**: `update::fetch_package` (with `FetchOptions`: pieces, retries, progress,
  `.part` file, size and SHA-256 checked; pass the piece fetcher) and `release::Store` (a
  Site Manager's kept releases: add, open, list, remove, pieces, uploads,
  `release::safe_version`).
