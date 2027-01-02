# IDN Open Protocol

**IDN** (Intelligent Device Network) Open Protocol is an open, NDI-Compatible network
video protocol implemented in Rust. It sends and receives live video, audio and metadata
on a local network, and interoperates with NDI 6.3 senders and receivers. It was written
clean-room, from public documentation and black-box testing, without vendor code.

## What's in it

- **Components, not products.** IDN ships libraries and plain programs, with no
  installer, UI or branding of its own: an application that uses IDN carries them
  in its own installer and builds its UI on their APIs. Each tagged release carries the
  napi tarball, the browser Voice library's tarball, the Android libraries and `SHA256SUMS`;
  the application links the crates
  from the tagged source and builds the few programs it carries itself (the sidecar's
  container image is built from its Dockerfile, not shipped);
  [docs/WINDOWS-COMPONENTS.md](docs/WINDOWS-COMPONENTS.md) and
  [docs/LINUX-COMPONENTS.md](docs/LINUX-COMPONENTS.md) say how to build and install them: the
  `idn-node` service, its per-user helper `idn-session`, permissions, firewall, plug-ins,
  drivers and a silent setup (`idn-node service install`, `idn-node join --token …`).
- **Specification**: the IDN specification (the documents referred to in the code as
  `spec/…` and `spec/extensions/…`) is published separately and is coming soon.
- **Library** (`idn_open_protocol`):
  - many named outputs per process, fed RGBA frames without blocking;
  - inputs that deliver decoded SpeedHQ pictures, or H.264/HEVC access units for your own
    decoder;
  - a live source browser;
  - mDNS and Discovery Server support;
  - QUIC, UDP, multi-TCP and multicast transports.

  See [docs/INTEGRATION.md](docs/INTEGRATION.md) for the guide, and
  [CHANGELOG.md](CHANGELOG.md) for versioning and what to depend on — pin the tagged
  release **`v0.4.60-Beta95`** (a pre-release; 0.4 is the baseline of the one IDN Node
  and Site Manager), not `main`. For the API reference, run
  `scripts/build-docs.sh` and open `docs/api/index.html` (static HTML, works offline);
  if you depend on the crate, `cargo doc -p idn-open-protocol` from your own workspace
  builds the same reference, so you don't need this repo's script.
- **Tools**, as one command, `idn` (`media/idn-cli`; `idn help` lists them, `idn COMMAND --help`
  each one's options). The command is always the first argument (`idn send`); the old
  program names (`idn-send`, …) are gone.

  | Command | Purpose |
  |---|---|
  | `idn send` | Test source |
  | `idn recv` | Receiver and recorder |
  | `idn find` | List sources |
  | `idn publish` | Announce sources |
  | `idn channel` | The control and file channel between devices (`channel/1`; a lab tool) |
  | `idn router` | Routers set by hand: one name whose receivers (IDN and NDI) follow the source it is switched to (the Node runs its `routers` setting's itself) |
  | `idn doctor` | Network setup checker |
  | `idn discovery-server` | Discovery Server; with `--trust-dir` the site authority (the IDN Site Manager's LAN side; the program `idn-site-manager` runs it all) |
  | `idn dsctl` | Discovery Server client |
  | `idn ptz` | Camera control |
  | `idn trusted-devices` | The devices each program encrypted with, and forgetting one that was replaced |
  | `idn audio` | Sound cards (`media/idn-audio/README.md`) |
  | `idn mixer` | The mixing desk (`media/idn-mixer/README.md`) |
  | `idn data` | IDN Data: data feeds as text-only sources (`media/idn-data/README.md`) |
  | `idn omt` | Open Media Transport: OMT sources as IDN sources and back (also run by the Node as a service) |
  | `idn captions` | Live captions on this machine from a sound source (whisper.cpp; also run by the Node as a service) |
  | `idn node`, `idn route`, `idn routes` | IDN Node: the machine's site identity, settings and audio routes (`media/idn-node/README.md`; the program `idn-node`) |
  | `idn switcher` | The video switcher (`media/idn-switcher/README.md`; the program `idn-switcher`, which needs FFmpeg) |
  | `idn display` | A source full screen on a display: projectors, confidence monitors (`media/idn-display/README.md`; the program `idn-display`) |
  | `idn codec` | H.264/HEVC through FFmpeg (the program `idn-codec`) |
  | `idn iem` | A desk's in-ear mix on this sound card, as a phone takes it |
  | `idn asio` | ASIO drivers: list them; IDN's own for cwASIO hosts (Linux) |
  | `idn capture` | A screen or webcam as an IDN source |
  | `idn view`, `idn listen` | Sources for browsers to watch, channels for phones to hear (WebRTC) |
  | `idn ingest` | An SRT, RIST, RTSP or RTMP stream as an IDN source |
  | `idn link` | This site linked with another location over the internet |
  | `idn aoip` | This machine as a device on a network of Dante-compatible equipment |
  | `idn session` | The Node's side in this desktop session (runs `idn-session`) |

## Layout

One Cargo workspace:

| Folder | What |
|---|---|
| `core/` | What every program shares: the protocol library `idn-open-protocol` (with the basic tools, `idn send`, `idn recv`, …), `idn-ffmpeg` (hardware codecs, stream gateways), `idn-shq-gpu`, `idn-omt` (Open Media Transport), and three small shared crates by what they need: `idn-common` (below the library, the standard library only: saving files safely, the state folder, real-time threads, HTML escaping, the helper-program supervisor), `idn-dsp` (sound processing: noise suppression), `idn-sound` (the sound engine: one sample timeline, the timed ring, the one delay decision, the converter for equipment on another clock, the taking and playing ends) with `idn-sound-bench` (its test bench: simulated sound cards and networks in pretend time, and the measuring tools) and `idn-feeds` (data feeds read as rows, for IDN Data and the switcher's titles); `idn-nat` (STUN, hole punching, port mapping on the router); `idn-link` (a machine's link to its Site Manager over QUIC or a WebSocket, the token join, the outbox); `idn-store` (the one store: tables over redb or Postgres, snapshots); `idn-s3` (a client for S3-compatible object stores) and `idn-rclone` (rclone as IDN runs it: destinations and their sign-ins, a Google Drive or an SMB share served as an S3 store; a folder destination reached by its own code, with no rclone); `idn-storage` (named storage locations: the one list of the places files go, their sign-ins sealed, one way to open each, its health and its speed); `idn-mqtt` (the MQTT broker and topic names); `idn-voice` (IDN Voice for the Site Managers), `idn-voice-server` (Voice started and kept: in a Site Manager, or as a program of its own that goes on while the Site Manager restarts: [core/idn-voice-server/README.md](core/idn-voice-server/README.md)), `idn-voice-audio` (Voice's sound: Opus, a talker's playing), `idn-voice-client` (the handset library, Rust and C) and `idn-pin` (the phone libraries' pinned TLS check); `idn-display-proto` (the display's screen protocol and fallback timing) and `idn-display-service` (the display service's engine), shared by the desktop and Android displays; `idn-cec` (a TV over HDMI-CEC for the display or a host program: on, its input, standby, its volume); `idn-input` (keyboard and mouse injected, for remote support and control); `idn-asio-abi` (the ASIO driver interface, from cwASIO's headers); `idn-aoip-device` (the network-audio engine); `idn-cloud` (backup to the cloud: the one runner of the copy, its restores and its checks that a Node and a Site Manager each have, by its own code or through rclone, run as its own program) |
| `media/` | The programs and libraries, with no UI (the UI is the carrying application's, on their APIs: [docs/MEDIA-API.md](docs/MEDIA-API.md)): `idn-node` (the Node service, embeddable, its per-user helper `idn-session`, its link to the Site Manager, its modules, and the test tool `idn-fake-machine`), `idn-site-manager` (the Site Manager: on its own, embedded, as a sidecar, with tenants; and `idn-discovery-server`), `idn-site-manager-napi` (the Site Manager inside Node.js, `@adc-industries/idn-site-manager`), `idn-voice-web` (IDN Voice for a browser, plain JavaScript: [media/idn-voice-web/README.md](media/idn-voice-web/README.md)), `idn-data` (IDN Data), `idn-captions` (live captions), `idn-switcher` (engine and service), `idn-mixer`, `idn-plugin-host`, `idn-audio`, `idn-asio`, `idn-display`, `idn-vcam`, `idn-camera-source`, `idn-plugin-kit` (the framework a host application's IDN plugin is built on, with no host's API in it: [media/idn-plugin-kit/README.md](media/idn-plugin-kit/README.md)), `idn-obs` and `idn-obs-loader` (the example OBS plugin on it, which an application builds and ships under its own name), `idn-audio-plugins` (IDN Send / Return, CLAP and VST3), `idn-cli` (the `idn` command), `idn-aoip` (an endpoint on networks of Dante-compatible equipment, on IDN's own engine `core/idn-aoip-device`), `idn-iem` (in-ear monitoring: the desk's IEM flow and the phone library, C ABI), `idn-iem-android` (that phone library for Android apps, an AAR with Kotlin classes: [docs/ANDROID-IEM.md](docs/ANDROID-IEM.md)), `idn-android` (the display on Android TV devices: [docs/ANDROID.md](docs/ANDROID.md)), `idn-test-site` (for tests only: a Site Manager, Nodes and the media library in the test's own process, on free ports, in a folder removed on drop: [media/idn-test-site/README.md](media/idn-test-site/README.md)) |
| `third-party/` | Others' libraries IDN keeps its own copies of, each under its own licence with a README-IDN.md of what IDN changed: `statime` (PTP, with v1; Apache-2.0 OR MIT) |
| `tools/` | ADC Industries' own: `idn-release` (signs a carrying application's releases for the Site Manager's updates) |
| `installer/` | No installers: the Linux build of the programs, in a Debian 12 container (`installer/linux/build`), sample units and rules (`installer/linux`), the Site Manager's two container images (`installer/docker`) |

The library keeps what every program needs, including how a program talks to its Node
(`idn_open_protocol::node`). Beside it, each a crate of its own
since 2026-12-09 (before: modules of the library): `idn-web` (the small web server,
sessions, site tokens; was `idn_open_protocol::web`), `idn-library` (the site's media
library; was `::library`), `idn-doctor` (the setup checker; was `::doctor`),
`idn-authority` (the site authority; was `::trust::Authority` and its types),
`idn-node-support` (the Node's bridge and service settings and the session agent; was
`::node::bridges` and `::node::session`) and
`idn-release-file` (release files; still also `idn_open_protocol::release`); the Node service itself is in
`idn-node`, the Site Manager in `idn-site-manager`.

## Building from source

Linux: Ubuntu 24.04 or newer, or Debian 13. (Debian 12 can't build it: its FFmpeg is 5.1
and IDN needs 6.1 or newer, and its Vulkan headers lack `VK_EXT_layer_settings`. The
Linux programs built in a Debian 12 container still run on Debian 12 and bring their own
FFmpeg.)

1. Rust from [rustup](https://rustup.rs) (stable), and git.
2. The system packages (Ubuntu/Debian names):

   ```sh
   sudo apt install build-essential pkg-config cmake clang libclang-dev \
     libglib2.0-dev libasound2-dev libpcsclite-dev \
     libobs-dev libavutil-dev libavcodec-dev libavformat-dev libswscale-dev \
     libswresample-dev libavfilter-dev libavdevice-dev libvulkan-dev glslc \
     libxkbcommon-dev libwayland-dev libudev-dev
   ```

3. Every program and library: `cargo build --release --workspace` (a plain
   `cargo build --release` builds only the `idn-open-protocol` library, the workspace's
   default member). On a 4-core machine this takes about 10 minutes and about 3 GB of
   `target/`. This compiles the ASIO driver and the audio plugin with sound card code, which
   they shouldn't ship with: for copies to ship, build each alone afterwards
   (`cargo build --release -p idn-asio`, then `-p idn-audio-plugins`). The programs are in
   `target/release/` (`idn`, `idn-node`,
   `idn-site-manager`, `idn-switcher`, …); `target/release/idn doctor` checks the machine.
4. One crate: `cargo build --release -p idn-open-protocol` (the library alone needs only
   Rust and a C compiler).

Windows builds are cross-compiled from Linux (`scripts/setup-windows-kit.sh`, then
`scripts/package.sh TAG`, which builds every program for the lab's handoff and checks
that they build; `scripts/release.sh TAG` gathers the release's assets); the exact
commands are in the two component guides. Building natively on Windows isn't covered yet.

Test with `cargo test --release --workspace`. The NDI|HX compatibility tests need ffmpeg
with libx264 and libx265 and are skipped without them, as other tests are without a GPU
or a database; set `IDN_TEST_REQUIRE=ffmpeg` (names comma-separated, or `all`) to make
that a test failure instead. A skipped test prints `SKIPPED(need): its name`.

## Trademarks

NDI® is a registered trademark of Vizrt NDI AB. Dante® is a registered trademark of
Audinate Pty Ltd. Other names are trademarks of their respective owners. IDN is not
affiliated with or endorsed by them. "NDI-Compatible" means that IDN interoperates with
NDI devices and software.

## License

Copyright (c) 2026 ADC Industries.

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or
  <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option. Except: the example OBS plugin (`media/idn-obs`, `media/idn-obs-loader`)
is GPL-2.0-or-later (it links libobs; the kit it is built on, `media/idn-plugin-kit`, is
MIT OR Apache-2.0 and links no host); and `third-party/` and `vendor/` keep each
library's own licence (see [NOTICE](NOTICE)). No MIT/Apache crate links the GPL one.

## Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in this project by you, as defined in the Apache-2.0 license, shall be dual
licensed as above, without any additional terms or conditions.
