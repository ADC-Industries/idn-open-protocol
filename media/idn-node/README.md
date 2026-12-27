# IDN Node

One service per machine that holds the machine's IDN site identity, with an HTTP API on
`localhost` (design: spec/extensions/idn-node.md, roadmap R.13; docs/MEDIA-API.md). It has
no pages: the application that carries it is its UI.

Without it, every IDN program on a machine (the presentation server, the OBS plugin,
the tools) keeps its own key, its own enrolment with the site authority and its own
passphrase. With it, the machine is enrolled once, the passphrase is set once, and the
programs connect through the Node:

- **Keys stay in the Node.** Programs get certificates and ask the Node to sign their TLS
  handshakes (it signs nothing else). The device key, the passphrase and the `link/1` key
  never leave the service's state directory.
- **Media stays in the programs.** They send and receive video and audio themselves, as
  without the Node.
- **The library still works alone** for machines without the Node, embedded receivers
  and custom software.

## Install

Linux (systemd), as root:

```
sudo idn-node service install
```

creates group `idn` and account `idn-node`, writes `/etc/systemd/system/idn-node.service`,
starts it, and adds the user who ran `sudo` to group `idn` (log out and in again). Add
other accounts that run IDN programs (a presentation server's service user) with
`usermod -aG idn ACCOUNT`. State: `/var/lib/idn-node`; socket: `/run/idn-node/node.sock`.

The per-user helper on a Linux desktop: `idn-session`, no window and no icon (IDN has no
UI; the UI is the carrying application's, which can embed the same agent). The carrying
package starts it at every log-in (`/etc/xdg/autostart/idn-session.desktop`,
docs/LINUX-COMPONENTS.md); a copy installed by hand adds it once per user (not as root):

```
idn session --autostart
```

(`--no-autostart` hides both entries again). It runs this session's services (sound,
screens, webcams, the switcher and desk when set to run here), tells the Node the
programs with sound, the displays and the encoders here, and shows notices: another
computer asking to link, the site to confirm, waiting for approval. One runs a session; a
second waits.

Windows: IDN has no installer of its own; the application that carries IDN installs the
Node as docs/WINDOWS-COMPONENTS.md says (the files, the service, the folders' permissions,
the firewall, the plug-ins and drivers, a silent setup and the uninstall). The service
starts the per-user helper `idn-session` in the active session (as the logged-in user for
the session's services and notices, which are message boxes; `idn-session --desktop` with
the service's token on the login screen and the secure desktop, for remote support).

By hand, as administrator:

```
idn-node.exe service install
```

registers and starts the service "IDN Node" (or, when it exists, points it at this copy and
restarts it). State: `%ProgramData%\IDN Node` (SYSTEM and
administrators only); pipe `\\.\pipe\idn-node` (SYSTEM, administrators and interactive
users; network logons refused).

Without installing (a lab machine, or no administrator rights): `idn-node run --user`
keeps everything in your own directories and listens on your own endpoint.

`idn-node service uninstall` removes the service; the state directory (the machine's key and site
membership) stays.

## Use

```
idn-node status                  # name, site, enrolment, connected programs
idn-node set server=192.168.1.10 # join the site on that Discovery Server
idn-node set passphrase=-        # the site passphrase (at least 8 characters), read from standard input
idn-node code                    # the pairing code while the server's operator approves
idn-node set name=BOOTH-PC require=true interface=192.168.1.20
idn-node set lan-password=-      # turn on the API on the network (https, port 29201)
```

The API (`http://127.0.0.1:29200/api/v1/`) gives the machine, the programs connected to
the Node with their outputs and inputs, the sources on the network, the site options in
effect and a log, and changes the settings. A session comes from a one-time token (the
IPC request `panel_token`), so other programs and web pages on the machine can't reach
it.

Programs find the Node by themselves: the tools use it when neither `--passphrase` nor
`--trust-dir` is given (`--no-node` to opt out); one that sends sound or pictures waits
until the Node answers, never sending unencrypted because the Node started later; the OBS plugin has "Use the IDN Node", on
by default. In your own program:

```rust
let node = idn_open_protocol::node::Node::connect("My app")?;
let publisher = Publisher::new(PublisherConfig {
    secure: Some(node.secure_config()),
    link: Some(node.link_config()),
    ..Default::default()
})?;
```

**Listening on phones**: the API's `listen` settings (or `idn-node set
"listen-channels=English=BOOTH (Mixer); Español=BOOTH (Mixer)|ch=39"`) offers those sources'
sound to phones on this network over WHEP on `http://THIS-MACHINE:29216/` (an API, no
page: the page phones open and its QR code come from the embedding application). The Node
runs it from start-up.

**Simple mode's PIN**: the PIN an embedding application's simple mode asks for (to leave it at the
switcher and the mixer), one for the machine, kept here (`idn-node set panel-pin=2468`;
empty: just the button). The Site Manager can set it too, and hold it (then it is refused
here).

`IDN_NODE=/path/to/socket` (or a pipe name) points programs at a particular Node;
`IDN_NODE=off` keeps them standalone.

## Video settings for the machine

The video settings (the API's `video`) set, for every IDN program on the machine: threads per
picture, two pictures decoding at once, how outputs send to IDN receivers (automatic,
the GPU only on request, CPU only, the GPU for all) and how H.264/HEVC is decoded
(automatic, GPU, CPU). Unset, each has its usual default. A program's own setting wins
(the OBS plugin's settings default to "the machine's setting"). From a terminal:

```
idn-node set video-threads=6 video-encoding=cpu    # an empty value: back to the default
```

The IDN Site Manager changes them too ("Change settings" on a machine). They apply at
once to the threads, and to inputs, decoders and outputs started afterwards.

## Audio routing

Programs offer routable sound receivers through the Node (`idn-audio recv --routable
"Stage monitors"`), and outputs with sound are listed as transmitters. Routes (receiver
channel ← transmitter channel) are kept by the Node in `routes.xml`, so they survive
restarts, and are made from the IDN Site Manager's routing matrix (anyone with the site
password) or on the machine:

```
idn-node routes                                   # this machine's transmitters and receivers
idn-node route "Stage monitors" 1 "FOH (Desk)" 13  # channel 1 <- Desk channel 13
idn-node route "Stage monitors" 1 -               # clear it
```

Channels count from 1. See spec/extensions/idn-routing.md.

## Managing machines over the network

Headless receivers are managed from another computer, without logging in to them:

- **At a site with an IDN Site Manager** (the Discovery Server started with
  `--trust-dir`, see below): a new machine with the Node installed finds the site on the
  network by itself and asks to join. In the embedding application (the Site Manager has
  no panel of its own: the application uses its API, `https://<server>:29202/api/v1/`,
  logged in with the site password), a volunteer checks the new machine's name, address
  and code and approves it. From then on the application shows every machine with its
  programs, and changes its name,
  network interface, "require encryption" and its LAN password. For receivers that can't show their
  pairing code, give them the site passphrase (`idn-node set passphrase=-`), or join
  them with an enrolment token (`idn-node join --token IDNJ1-…`): they then check the Site Manager's proof of it and join without approval.
- **Without a Site Manager**: set a LAN password on the machine (`idn-node set
  lan-password=-`, or through the API) and its API is also served at
  `https://<machine>:29201/api/v1/` for anyone with that password.

The LAN API and the Site Manager's API use self-signed certificates: the browser (or
the embedding application) warns once; compare the fingerprint it shows with the one in the server's console
or the Node's log.

`idn-node set auto-site=false` stops a machine from looking for a site by itself.

**Several sites** (idn-node.md §N.43): a machine remembers every site it joins, one
active at a time. `idn-node sites` lists them (and any program holding the auto-switch);
`idn-node switch NAME` and `idn-node forget NAME` take a site's name, id or slot. The
auto-switch (to the one other remembered site found when the active one is out of reach)
is set with:

```
idn-node set sites-auto-switch=off     # or on (the default)
idn-node set sites-switch-after=300    # seconds out of reach first, 10-86400 (120)
idn-node set sites-max=4               # joined sites remembered, 1-64 (8)
```

These are the command line's names. In the IPC `set` message, the Site Manager and the
API the same settings are `sites.auto_switch`, `sites.switch_after` and `sites.max`.

### The IDN Site Manager

```
idn-site-manager --trust-dir /var/lib/idn-site --panel-password-file /root/site-password
```

runs the Discovery Server, the site authority and its API (`--panel-port`, default
29202; administered from the embedding application), the link for machines outside the
LAN (HTTP 8080, QUIC 29206; spec/extensions/idn-site-manager.md §SM.2) and announces the
site on the network
(`--no-announce` to stop that). The site password can also be set or changed on its
console (`panel-password TEXT`) or through the API. Anyone with it can approve, deny and
revoke machines and change their settings and the site's options.

The Site Manager's functions below are the embedding application's pages (through the
Site Manager's API).

**Every setting, copies, templates**: the Site Manager has no UI of its own; its
API gives an application each machine's settings as one form of everything it runs
(sound bridges, screens, the site link, AES67, listening on phones, captions, services,
video, clock, simple mode: `GET /api/v1/settings_schema`, `GET
/api/v1/machine_settings?fingerprint=…`, `POST /api/v1/apply {to, settings}`).
`POST /api/v1/copy_settings {from, to, groups?}` sends the groups chosen to one or many
machines; `POST /api/v1/template {name, settings}` keeps named sets of settings for the
site, and `POST /api/v1/apply_template {name, to}` applies one to machines whenever you
like (a machine's own keys, `captions.gpu` among them, are never copied nor kept in a
template; docs/MEDIA-API.md). The site options stay as they are.

**Updates**: IDN has no update product of its own. The application that installed IDN on a
machine (its carrier) registers itself as root / an administrator before the service
starts and after each install (`idn-node update carrier PRODUCT --key HEX --run "COMMAND
{package}" --installed-version V`, or a program hosting the Node names its product), uploads its
own signed release (`.idnrelease`, made with `tools/idn-release`) to the Site Manager and
sends it to the machines it carries, now or at their next start — one machine first, the
rest once its install is done. Each machine checks the release's signature itself (IDN's
keys and its carrier's), fetches the package, and runs the carrier's command with it;
*Roll back* hands the carrier the package installed before. A machine with no carrier
takes no releases.

**Logs and crash reports**: every IDN program keeps a log (`logs/` in its state
directory) and writes a crash report if it crashes. The Node collects them and, in a
site, sends crash reports to the Site Manager by itself (over the machine's link when it is
away from the site's network; of a report over 256 KB, its last 256 KB); the Site Manager lists them
(in the embedding application, through its API) and asks any machine for its logs, to read or download.
They stay on the site's own server.

**Backup**: the Site Manager's backup (from the embedding application, or its API's
`backup`) downloads the
site (its keys, machines and options) in one file, locked with a passphrase you choose; keep both safe. A new Site
Manager restored from it (from the embedding application, before any machine joins; or
`idn-site-manager restore FILE`) takes the old one's place, and every machine reconnects
by itself. On the console: `backup FILE`.

## The link, the local API for programs and the modules

Every Node also carries the link to its Site Manager (QUIC first, a WebSocket through a
tunnel otherwise; outbound only), the local API for the machine's own programs on
`http://127.0.0.1:29208/` and the modules (spec/extensions/idn-node.md §N.44–§N.48). Their
files are in the Node's state folder: the outbox, `api.token`, `node.toml` (the one
settings document: the Node's own settings and the modules', §N.45), `modules/*.toml`,
`secrets.toml`, and what the Site Manager pushes (`pushed/*.toml`; pushed files can't name
actions, make Modbus points writable or add SQL connections).

The machine has one name. A person's (`idn-node set name=…`, or `name` in `node.toml`) goes
to every site it joins; one a site gave it (its Site Manager's, or its token's at the join)
is that site's only: kept with that site, and not offered to another. With neither, it goes
by its computer's name, which never takes the place of the name a site has for it, and which
is not written in `node.toml`.

Change the Node's own settings with `idn-node set` or the local API. A hand edit of
`node.toml` (the Node stopped) is undone at the next change of site: after the first start
the file is made again from `own.toml`, beside it, at each join, switch and leave, so edit
that one too. (The modules' tables, `[mqtt]`, `[files]`, …, are in `node.toml` alone.)

Setup from an installer, as root / administrator, each answering with an exit code and
one line (docs/WINDOWS-COMPONENTS.md section 12):

```
idn-node service install
idn-node join --token IDNJ1-…          (an enrolment token, or - or @FILE; or join CODE)
idn-node secret set sql_password --stdin
idn-node module set plc plc.toml       (modules/plc.toml, checked first)
idn-node module on plc
```

Every module is **off** until turned on (`enabled = true`, or `module on`):

```toml
[health]
enabled = true
processes = ["batching.exe"]
[health.files]               # a file's size and its volume's free space
batch = "D:\\SQL\\Batch.mdf"

[[modbus]]
enabled = true
name = "plc"
address = "192.168.1.50:502"
[[modbus.points]]
name = "silo/3/level"        # value plc/silo/3/level
address = 100
scale = 0.1

[[http]]
enabled = true
name = "weather"
url = "https://api.example.com/now"
headers = { Authorization = "Bearer ${secret:weather_key}" }
values = [ { name = "outside/temp_c", pointer = "/current/temp" } ]

[[action]]                   # only in the machine's own files; Linux: /etc/idn-node/actions.toml
name = "export"
run = ["powershell.exe", "-NoProfile", "-File", "C:\\scripts\\export.ps1", "{customer}"]
params = { customer = "[A-Z0-9]{1,10}" }
```

Also `[mqtt]` (the local MQTT endpoint, bridged to the site), `[remote]` (remote support
through the Site Manager), `[sql]` (read-only ODBC queries, run in `idn-node sql-worker`
processes as the connection's identity; off Windows with the `odbc` feature) and
`[[webhook]]`. `examples/modbus_sim` is a Modbus device for trying it; `idn-fake-machine`
is a link with no modules for an application's tests; `idn-session --desktop` is the
desktop worker the Windows service keeps on the interactive desktop for remote support.

Large files and live streams over the link (spec/extensions/idn-link.md §L.9), in the
machine's own `node.toml`; these tables are set by the whole document (`PUT
/settings/files/node`), not `PUT /settings/node`:

```toml
[files]                      # files/out (offered to the site), files/in (received)
max_gb = 16                  # the largest file
keep_gb = 50                 # all of files/; a new file beyond it is refused
max_rate = 20000000          # BYTES per second each way (20 MB/s); none by default

[streams]
max = 64                     # streams over the link at once
idle_s = 1800                # a stream with no bytes for this long ends

[[service]]                  # a service of this machine the site may open
name = "preview"
target = "127.0.0.1:8090"

[[forward]]                  # a loopback port here to a service of the site's
listen = "127.0.0.1:29280"
service = "web"
```

## Who can use it

Any program running as a user the operating system lets in (Linux and macOS: group
`idn`; Windows: interactive users) acts with the machine's identity, including its
administrator role if the machine has one. With **Ask before a new
program uses this machine's identity** (`approve-programs=on`), a new program waits
until it is approved (`program-allow=PATH`, or through the API).

## Build

`cargo build --release -p idn-node`; for Windows `cargo build --release --target
x86_64-pc-windows-gnu -p idn-node` (MinGW-w64, see the workspace's `.cargo/config.toml`).

Licensing: MIT OR Apache-2.0.
