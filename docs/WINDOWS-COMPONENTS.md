# IDN components on Windows: a guide for installers that carry them

IDN ships source and build steps, nothing built. It has no installer, no signed files
and no driver kit. An application that uses IDN builds the parts it needs from the
tagged source (section 16), signs them with its own certificate (section 17), and
installs, registers and removes them with its own installer, under its own name, as this
guide says. Everything here can be done by a script; nothing needs a window or a click.
Section 18 lists what IDN leaves to you. The Linux counterpart is
[LINUX-COMPONENTS.md](LINUX-COMPONENTS.md).

The spec behind it: spec/extensions/idn-node.md §N.2 (the service and its state), §N.2.1
(setup commands), §N.12 (components), §N.12.2 (the per-user helper), §N.37 (drivers),
§N.48.2 (remote support at the login screen); idn-site-manager.md §SM.2 (running the Site
Manager).

Supported: 64-bit Windows 10 and 11. The virtual sound card needs Windows 11 (build 22000
or later); everything else runs on both.

## 1. Source, and the folder the programs expect

IDN is libraries. A release carries no built programs (its assets are the napi tarball, the
browser Voice library's tarball, the Android libraries and `SHA256SUMS`). Pin a tag, build
what you carry from that tagged
source (section 16 has the commands), and lay the folder out as below. The folder layout
and the file names are what the Node and the programs expect, whoever built them:

```
<your folder>/
  bin/                      the program folder: install it as one folder
    idn-node.exe            the Node: service, setup commands, drivers
    idn-session.exe         the per-user helper (started by the service, section 4;
                            needs FFmpeg)
    idn.exe                 the command line: tools, sound cards, the mixing desk
    idn-codec.exe           compressed video, capture, streaming (needs FFmpeg)
    idn-switcher.exe        the video switcher (needs FFmpeg)
    idn-display.exe         outputs on a display, the virtual camera's source
    idn-plugin-host.exe     the desk's CLAP/VST3 plugins, out of process
    idn-aoip.exe            the network audio device (Dante-compatible equipment, unofficial)
    idn-site-manager.exe    the Site Manager, for the one machine that runs the site
    idn-release.exe         signs your product's releases (section 15): a tool for your
                            build machine, not needed on the machines you install to
    idn_asio.dll            the ASIO driver (registered, section 8)
    idn_camera.dll          the virtual camera's media source (registered, section 8)
    dxcompiler.dll          Microsoft's DXC shader compiler, with dxcompiler-LICENSE.txt
    rclone.exe              rclone v1.76.1 as released (MIT): Drive and SMB destinations; run only if it
                            is this exact file (checked by its SHA-256)
    drivers\display\        VirtualDrivers' Virtual Display Driver: you fetch its release
                            (MIT, signed by its maker; section 13)
    drivers\audio\          VirtualDrivers' Virtual Audio Driver: the same (section 13)
  ffmpeg/                   FFmpeg 8.1 (BtbN's LGPL build): copy into bin\ (section 10)
  audio-plugins/            IDN.clap and IDN.vst3, laid out as Common Files (section 9)
  LICENSE-MIT  LICENSE-APACHE  NOTICE   (from the source)
```

Helper programs are found by name, beside the Node: `idn-session.exe`, `idn-aoip.exe`,
`idn-codec.exe`, `idn-switcher.exe`, `idn-display.exe`, `idn-plugin-host.exe`, `rclone.exe`,
`ffmpeg.exe`, `ffprobe.exe` and `drivers\`. Keep these names and the folder layout. A
program that carries IDN's helpers in its own executable starts them through it instead
(docs/HOSTING.md, section 6, "Helpers in your own executable"): then `idn.exe`,
`idn-node.exe`, `idn-session.exe`, `idn-switcher.exe`, `idn-display.exe`,
`idn-plugin-host.exe` and `idn-aoip.exe` are left out, and your executable takes their
place in `bin\`. The rest
stays beside it: `idn-codec.exe` (never carried that way), `rclone.exe`, FFmpeg's files,
`dxcompiler.dll`, the two DLLs of section 8 and `drivers\`.

`bin\` is the one folder the service runs from. Keep its files together: the Node looks
for `idn-session.exe`, `idn-aoip.exe` and `drivers\` beside itself, and the programs load
the FFmpeg DLLs and `dxcompiler.dll` from beside themselves.

The licences: IDN is MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`; third-party code
built in is listed in `NOTICE`). FFmpeg
is LGPL (its `LICENSE.txt`, from the FFmpeg folder, to be installed beside the DLLs as
`FFmpeg-LICENSE.txt`). DXC is LLVM/NCSA. Each driver folder carries its `LICENSE.txt`.
Ship these with the files.

## 2. The program folder and its permissions

Install `bin\` to a folder of your product's, e.g. `%ProgramFiles%\<Product>\IDN`. The
service runs `idn-node.exe` from it as SYSTEM, so **only SYSTEM and administrators may
write there**: a folder a user could write (anything outside Program Files, such as
`D:\IDN`) would let any user replace `idn-node.exe` or a DLL it loads and run as SYSTEM.
Set its access list whole, owner first (a folder a user made before stays theirs
otherwise):

```bat
icacls "%DIR%" /setowner *S-1-5-32-544 /T /C /Q
icacls "%DIR%" /reset /Q
icacls "%DIR%" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F *S-1-5-32-545:(OI)(CI)RX /Q
icacls "%DIR%\*" /reset /T /C /Q
```

That is: owner Administrators (`S-1-5-32-544`), inheritance off, SYSTEM (`S-1-5-18`) full,
Administrators full, Users (`S-1-5-32-545`) read and execute; everything inside inherits
it. `/reset` first matters: `/grant:r` alone leaves a user's own entry in place.

Before replacing files on an upgrade, stop what holds them (section 14, steps 3–4), then
run `idn-node service install` again: it points the service at the new program and
starts it.

## 3. The service

| | |
|---|---|
| Name | `idn-node` (display name "IDN Node") |
| Program | `"<bin>\idn-node.exe" service` |
| Account | LocalSystem |
| Start | automatic |
| On failure | restart after 5 s, three times; the count resets after a day; also when a start fails and the service reports itself stopped with an error (not only on a crash) |
| State | `%ProgramData%\IDN Node` |

Register it with the Node itself, as administrator:

```bat
"<bin>\idn-node.exe" service install
```

It creates the service as above (or, when it exists, stops it, waits up to 30 s and sets
its whole configuration to the table again: this `idn-node.exe`, the display name, the
LocalSystem account, automatic start, no dependencies; an account, start type or
argument you changed is reset), sets the failure actions and description, makes the
state folder private (below) and starts the service. An installer that registers the
service with settings of its own registers it itself (below) and doesn't run `service
install` on an upgrade. Exit code 0 and one line on success;
non-zero and the reason on standard error otherwise.

To register it yourself instead (an installer framework with its own service support),
match the table: own process, `binPath= "\"<bin>\idn-node.exe\" service"`, `start= auto`,
LocalSystem, and

```bat
sc.exe failure idn-node reset= 86400 actions= restart/5000/restart/5000/restart/5000
sc.exe failureflag idn-node 1
```

`idn-node service uninstall` stops it (waiting) and deletes it; the state folder stays.

Keep the service name `idn-node`: the setup commands that reach the running Node
(section 12) check that the program on the local API's port is that service's. The
display name and the description may be your product's; register the service yourself
to set them (`service install` puts "IDN Node" back each time it runs).

### The service as your own program

A product that ships one executable carries the Node program in it as the helper
`idn-node` (docs/HOSTING.md, section 6), and that executable is the service's program.
Its command line is your program with your helper flag, `idn-node` and `service`, not
`idn-node.exe`:

```
binPath= "\"<bin>\your-program.exe\" --your-flag idn-node service"
```

At its start your program does, in this order:

1. `idn_common::paths::set_helper_program(<your program>, <your helper flag>)`, so the
   Node starts its helpers through your program. The service manager starts the service
   with nothing in its environment that says so: this comes before anything else.
2. If it was started as a helper, run that helper and exit (docs/HOSTING.md, section 6).
   The helper `idn-node` is `idn_node::program::main_at`: with `service` it runs the Node
   as the `idn-node` service does (LocalSystem, the state in `%ProgramData%\IDN Node`,
   the local API on 127.0.0.1:29208). The service starts the session agent through your
   program in each user's session.

`"<your program>" --your-flag idn-node service install`, as administrator, does what
`idn-node service install` does, with your program as the service's program (the
command line above); so does `idn_node::service::install()` called from your program.
`… idn-node service uninstall` (or `idn_node::service::uninstall()`) removes it. Or
register it yourself as above, with the table's settings and the same name.

Everything else in this guide is the same, with your program in place of `idn-node.exe`
and of the helpers: the folder's access list (section 2), the firewall rule (section 7),
the processes to end (section 14). The helpers run as your program with the helper's
name in their arguments (`"<your program>" --your-flag idn-session …`).

A program that runs a service of its own (its own name and settings) and starts the Node
inside it with `idn_node::host::start` (docs/HOSTING.md, section 3) sets
`Config::service` to true and `place` to `Place::system()`; with
`Config::local_api` left at `None` (the default of `Config::hosted`) there is no local
API, so the setup commands of section 12 can't reach it (use the `Handle`'s calls) and
no desktop worker is started: remote support can't show or drive the screen (section 4).

`%ProgramData%\IDN Node` holds the machine's key, its site membership, its settings
(`node.toml`, one document: the Node's own settings and the modules'; change it with
`idn-node set`, `idn-node module …` or the local API, by hand only while the service is
stopped, and after the first start the Node's own keys in `own.toml` beside it too:
`node.toml` is made again from that at each join, switch and leave, and an edit of
`node.toml` alone is undone then; a `node.xml` from an earlier build is not read; `name` is in it only when the
machine was given one, else it goes by its computer's name), the local API's token
(`api.token`), secrets and the link's unsent items. It is **SYSTEM's and
administrators' only**, not inherited from ProgramData (whose default lets every user
read it, which would hand any user the whole local API). `idn-node service install` sets
this, and the service sets it again at every start; an installer that makes the folder
first should give it the same list:

```bat
icacls "%ProgramData%\IDN Node" /setowner *S-1-5-18 /T /C /Q
icacls "%ProgramData%\IDN Node" /reset /Q
icacls "%ProgramData%\IDN Node" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F /Q
icacls "%ProgramData%\IDN Node\*" /reset /T /C /Q
```

Nothing in it is for users: the desktop worker the service launches (below) gets a
one-time secret in its own environment at each launch, and the Node takes the worker only
with that secret and from that process. Don't grant anything more on the state folder.

## 4. The per-user helper, `idn-session`

`idn-session.exe` beside `idn-node.exe` (or your program with `idn-session` as the
helper's name, section 3). **The service starts it**, in two roles. It has no window and
no icon.

- **the session agent**: one in every session someone is logged on in, as that session's
  user, on the session's default desktop; started for a new log-on within seconds, again
  when it ends, and ended at log-off. Only an agent whose session is in use (at the
  console or over Remote Desktop; not one switched away from) runs the session's services
  (sound bridges, screen and webcam captures, the switcher and the desk when set to run
  here); every agent answers the lists the API asks for (programs' sound, displays,
  encoders) and shows notices (waiting for approval with the pairing code, a computer
  asking to link) as a message box;
- **the desktop worker** (`idn-session --desktop`): one, in the active console session,
  on whichever desktop has the input, started again after a log-on, a log-off or a fast
  user switch; the user's token on their desktop, a SYSTEM token (winlogon's) on the
  login screen and the secure desktop (Ctrl+Alt+Del, administrator prompts): screen
  capture, input, the question before a session, its notice bar and chat for remote
  support. It proves itself to the Node with the one-time secret the service puts in its
  environment (`IDN_WORKER_SECRET`); a second worker is refused while one is connected.

**No `Run` key**: the installer doesn't start it at log-on, and should delete any
`HKLM\Software\Microsoft\Windows\CurrentVersion\Run` value an older setup left for it.
When the service stops, it ends the helper.

**What a user's own program can read.** The local API's token is in the state folder,
which users can't read (section 3); a tray or status program running as a user who isn't
an administrator is a plain client of the Node instead
(`idn_open_protocol::node::Node::connect`, then `status()`; no approval needed to read).
The `<status>` element it gets carries, besides the settings, the membership and the
services: `<site_link slot state transport error queued queued_bytes dropped
limit_bytes/>` while the link runs for the active site (the outbox's items waiting, their
bytes, items dropped over the limit, the limit in bytes), and `<sql>` with one `<query
name state last_run_ms last_ok_ms rows/>` per query while the SQL module runs any
(`state`: `starting`, `ok`, `unavailable`, `timeout`, `error`, `waiting`, `refused`). A
query's error text, its SQL, parameters, connection and rows are not in it; they stay on
the local API's `GET /status`. `idn_open_protocol::node::status::{SiteLink, SqlQuery}`
read both from the element.

The one exception is a machine with no service (its operator may not install one): there
the carrying application starts `idn-session.exe` at each log-on itself, and the helper
starts that user's own Node (`idn-node run --user`, state in `%LOCALAPPDATA%\IDN Node`),
so each user has a site identity of their own. Don't do this where the service is
installed. The helper starts that Node from `idn-node.exe` beside itself, or through
your program when it carries the helpers (`"<your program>" --your-flag idn-node run
--user`).

## 5. Remote support at the login screen (optional)

Remote support (spec idn-site-manager.md §SM.10) can show and drive the login screen and
UAC prompts. To send Ctrl+Alt+Del there the Node calls `SendSAS`, which Windows allows a
service only when this policy value is 1:

```
HKLM\Software\Microsoft\Windows\CurrentVersion\Policies\System
  SoftwareSASGeneration  REG_DWORD  1   (1 = services may)
```

Set it only if your product offers remote support at the login screen, and **save what
was there first** (the value, or that there was none) in your own registry key, once (an
upgrade must not save your 1 as "before"). The uninstaller puts it back (section 14).
Without it, remote support works on the desktop but can't send Ctrl+Alt+Del.

Whether a session needs the person at the machine to accept is the site's setting
(`remote.unattended`, off by default: they are asked first), not the installer's.

## 6. The `idn` group

Programs of the members of the local group `idn` share pictures and sound with each other
through memory (a service's programs included), read and write; others use the network
between them. Make it before the service's first start (the service looks for it):

```bat
"<bin>\idn-node.exe" group-setup
```

It makes the group when missing and adds the user signed in at the console (not the
account the installer runs as: an administrator's under UAC, SYSTEM's when silent). Other
users join with `net localgroup idn NAME /add` and sign in again. A non-zero exit is not
fatal: programs of different accounts then use the network. `idn-node group-remove`
removes the group, only if `group-setup` made it.

## 7. Firewall

One inbound rule per program that takes connections, for private and domain networks:

```bat
netsh advfirewall firewall add rule name="IDN: idn-node" dir=in action=allow profile=private,domain program="<bin>\idn-node.exe" enable=yes
```

for each of these programs: **`idn`, `idn-node`, `idn-codec`, `idn-switcher`,
`idn-display`, `idn-aoip`, `idn-site-manager`** (the last only where the Site Manager
runs). Delete a rule of the same name first, so a reinstall
doesn't add a second.

Two more, for an audio network's own card: such a network has no gateway, so Windows
calls it "unidentified" and puts it on the public profile. Allow these there, **from the
local subnet only** (a café's Wi-Fi is public too):

```bat
netsh advfirewall firewall add rule name="IDN: idn-aoip (audio network)" dir=in action=allow profile=public remoteip=localsubnet program="<bin>\idn-aoip.exe" enable=yes
netsh advfirewall firewall add rule name="IDN: idn-node (audio network)" dir=in action=allow profile=public remoteip=localsubnet protocol=udp localport=319,320 program="<bin>\idn-node.exe" enable=yes
```

The second is the site clock's PTP (UDP 319 and 320), so the clock can follow the audio
network's leader. With an OBS plugin built on IDN installed (section 9), OBS receives and
sends through it:

```bat
netsh advfirewall firewall add rule name="IDN: OBS Studio" dir=in action=allow profile=private,domain program="<OBS>\bin\64bit\obs64.exe" enable=yes
```

Ports, for reference (spec/extensions/idn-ports.md lists all): the Node's API on
127.0.0.1:29200, its LAN API 29201 (HTTPS, only once a LAN password is set or the machine
is in a site), the local API for programs 127.0.0.1:29208; the Site Manager's in section
11.

## 8. ASIO driver and virtual camera

Both are user-mode COM DLLs that you build from the source (section 16): no kernel part,
no INF, no WDK. Carry each only if your product uses it:

- `idn_asio.dll`, the ASIO driver: for products whose users record or mix in ASIO
  programs (a DAW, a video mixer) and want IDN's sound there. Those programs load it into their
  own process.
- `idn_camera.dll`, the virtual camera's media source: for products that show an IDN
  output as a camera in other programs (video calls). Windows 11's Frame Server loads it
  for the IDN virtual camera, which `idn-display` creates.

Put them in `bin\` and register them there, as administrator:

```bat
"%SystemRoot%\System32\regsvr32.exe" /s "<bin>\idn_asio.dll"
"%SystemRoot%\System32\regsvr32.exe" /s "<bin>\idn_camera.dll"
```

Each writes its own path into the registry, so register the copy in its final folder,
and again if it moves. What they write:

- `idn_asio.dll`: the COM class `HKCR\CLSID\{35676BB1-B34F-4615-929E-85FC4BD40D3B}`
  (`InprocServer32` = the DLL, `ThreadingModel` `Both`) and the ASIO entry
  `HKLM\SOFTWARE\ASIO\IDN` (values `CLSID` and `Description`). A key "IDN" that another
  driver holds is refused, not written over.
- `idn_camera.dll`: `HKLM\SOFTWARE\Classes\CLSID\{6EB55C36-2402-46E0-89C1-D28956A21F23}`
  ("IDN Camera"; `InprocServer32` = the DLL, `ThreadingModel` `Both`). With a class id and a
  name of your own (below), those instead.

`idn_asio.dll` puts "IDN" in every ASIO program's list of drivers. While the IDN Node doesn't
answer, the program's outputs are not on the network and its inputs are silent; both join by
themselves once it does (`IDN_NODE=off` in the program's environment: outputs only,
unencrypted). More instances are
`idn asio register "IDN 2"` (administrator); `regsvr32 /u` takes off every name of IDN's
driver, those instances included. `regsvr32 /u` on `idn_camera.dll` deletes its key.
The virtual camera itself lasts only while `idn-display` runs it: nothing of it is left
to remove.

**A camera of your product's own.** Windows finds the camera's DLL by its class id, and one
class id has one registration on a PC. Two products that both carry the camera with IDN's
default id share it: the one installed last serves both, and uninstalling either takes the
camera from the other. So give yours its own, with two settings in the environment of the
build (no change to IDN's source):

| Build setting | What it is | Default |
|---|---|---|
| `IDN_CAMERA_CLSID` | the class id, `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}` (the braces may be left out) | `{6EB55C36-2402-46E0-89C1-D28956A21F23}` |
| `IDN_CAMERA_NAME` | the camera's name as programs list it, and the class's description in the registry: 1 to 64 characters, no control characters | `IDN Camera` |

- **Make an id of your own, once**, and keep it for all your versions: `[guid]::NewGuid()` in
  PowerShell, `uuidgen` on Linux. Never use the default id with another name (the build warns:
  only the name would differ, the registration would still be shared), nor another product's id.
- **Build both sides with the same settings**: `idn_camera.dll` and whatever carries
  `idn-display` (`idn-display.exe`, or your own executable, docs/HOSTING.md section 6). Set
  them for the whole build, as in section 16. A value that can't be used stops the build and says
  why; a changed one builds what depends on it again.
- **Register and remove** it as above, with your copy of the DLL; it knows its own id:

  ```bat
  "%SystemRoot%\System32\regsvr32.exe" /s "<bin>\idn_camera.dll"
  "%SystemRoot%\System32\regsvr32.exe" /u /s "<bin>\idn_camera.dll"
  ```

  The first writes `HKLM\SOFTWARE\Classes\CLSID\<your id>`, the second deletes that key and no
  other. Remove with the DLL you registered, before you delete or replace it with one of
  another id: a DLL built with another id doesn't remove the old one's key.
- **Two products on one PC**, each with its own id: both cameras are in the programs' lists,
  each shows its own product's pictures (the memory the pictures go through is named after
  the id too), both can run at once, and uninstalling one leaves the other working.

`idn-display --virtual-camera --camera-name NAME` gives the camera another name for that run.
The class id can't be given at run time: the DLL has to be built with it. The name alone
doesn't make a second camera: for each id there is one memory in a session, so run one
`--virtual-camera` at a time for each product. The switcher starts its camera with the
build's name.

## 9. Plugins other programs load

**OBS Studio**: IDN builds no OBS plugin for you. An application that offers one builds it
on `media/idn-plugin-kit` (the framework, MIT OR Apache-2.0, with no host's API in it),
with `media/idn-obs` as the example (an IDN Source and an IDN Output for OBS, with
`media/idn-obs-loader`, which loads the build that fits the running OBS's FFmpeg), and
ships it under its own name and licence: a plugin linking OBS is GPL-2.0-or-later. Their
read-mes say how to build and rename it.
OBS plugins go in `<OBS>\obs-plugins\64bit\` (and their own files in
`<OBS>\data\obs-plugins\NAME\`); `<OBS>` is the folder OBS's installer records
(`HKLM\SOFTWARE\OBS Studio`, default value), else `%ProgramFiles%\obs-studio`. OBS must
be closed while its plugin folder changes.

**Audio editors** (IDN Send and IDN Return, CLAP and VST3; one library): `audio-plugins\`
mirrors `%CommonProgramFiles%` (`C:\Program Files\Common Files`):

- `audio-plugins\CLAP\IDN.clap` to `%CommonProgramFiles%\CLAP\IDN.clap`;
- `audio-plugins\VST3\IDN.vst3\Contents\x86_64-win\IDN.vst3` to
  `%CommonProgramFiles%\VST3\IDN.vst3\Contents\x86_64-win\IDN.vst3`.

## 10. FFmpeg 8

`idn-codec.exe`, `idn-switcher.exe` and `idn-session.exe` (the helper, for remote
support's screen capture) link FFmpeg 8.1:
BtbN's LGPL shared build (no GPL parts), pinned. Copy every file of the unpacked FFmpeg's `bin\` (the DLLs,
`avcodec-62.dll` among them, and `ffmpeg.exe`, `ffprobe.exe`) into the program folder's `bin\`, and its
`LICENSE.txt` as `bin\FFmpeg-LICENSE.txt`. **Without the DLLs those three programs don't
start at all** (Windows refuses a program whose DLLs are missing): no helper means no
sound bridges, captures or notices in the user's session and no remote support. The
Node, the Site Manager, `idn` and the rest run without them. `idn-codec.exe` is the media
worker too (docs/HOSTING.md, section 6): without it the desk exports WAV only, and a library
has no file details, thumbnails or preview copies. `ffmpeg.exe` and `ffprobe.exe` are needed
for IDN Data's video downloads alone (yt-dlp joins a video and its sound with them): leave
them out where nothing is downloaded. In short: ship FFmpeg.

Take exactly this file and check it:

```
https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-09-30-13-08/ffmpeg-n8.1.3-9-g29e619e767-win64-lgpl-shared-8.1.zip
SHA-256 3E47BDA1607740550141E37C0E49D1E5182B34699F15ADFD137EE266D346811A
```

and copy its `bin\*.dll`, `bin\ffmpeg.exe`, `bin\ffprobe.exe` and `LICENSE.txt`. Download
and unpack it inside the program folder (only administrators can write there), not in a
user's temporary folder, where another program of the user's could swap the files between
the check and the copy.

## 11. The Site Manager (the one machine that runs the site)

Only one machine of a site runs the Site Manager. Two ways on Windows:

- **Run by the Node** (an application's box, say): `idn-node set sitemanager-on=true`, then the
  site password through the environment, never the command line:
  `set IDN_NODE_INPUT=<password>` and `idn-node set sitemanager-password=-` (at least 8
  characters). The Node runs it from boot as one of its services. Its folder is
  `%ProgramData%\IDN Site Manager`, beside the Node's state, SYSTEM's and administrators'
  only; the service may need a few seconds after its start before it answers, so retry
  for up to 15 s.
- **As its own service** (a server): `idn-site-manager.exe service`, LocalSystem, start
  automatic, the same failure actions as the Node's (section 3); its folder
  `%ProgramData%\IDN Site Manager` with the state folder's access list (section 3; one that
  couldn't be set, a link or junction there among them, is a line in its log), and
  its settings in `settings.env` there (`KEY=value` lines, read at start: `IDN_HTTP`,
  `IDN_QUIC`, `IDN_PUBLIC_URLS`, `IDN_MQTT`, `IDN_API_KEY`, …; the command line and the
  environment win over it, idn-site-manager.md §SM.2.6). One firewall rule for `idn-site-manager.exe` (section 7).

Not both on one machine (the same ports). Its ports: 5959 (discovery and the site's trust
connections), 29202 (the HTTPS API on the LAN, `/api/v1/`), 29203 TCP (Voice over HTTPS),
29206 UDP (the site's door: the machines' link and Voice over QUIC), 8080 (HTTP: the link API
`/api/…`, the link's WebSocket `/idn/link`, `/mqtt`, a screen session's WebSocket), 1883 (MQTT, when
the broker is on). A Node that runs the Site Manager, or whose hosting program runs one beside it, puts its own local MQTT endpoint on
127.0.0.1:1885 instead of 1883. Beside a Site Manager run as its own service, give the
Node's endpoint 1885 yourself (`[mqtt] loopback = "127.0.0.1:1885"` in the Node's
`node.toml`): on Windows its loopback bind on 1883 succeeds next to the broker's and
takes the machine's own clients from it.

The site's folder holds its CA. **Keep it on uninstall** unless the user asks: without it
every machine of the site has to join a new site.

## 12. Setting up without a window

Each step answers with an exit code (0: done) and a one-line result; run as administrator
(the installer's elevated context, or SYSTEM when silent). A typical silent install:

1. Copy `bin\` and the FFmpeg files (sections 1, 2, 10); set the folder's access list.
2. `idn-node group-setup` (section 6).
3. Optional: save and set `SoftwareSASGeneration` (section 5).
4. Register your product as the Node's carrier **before the service starts**, so the
   Site Manager delivers your releases to this machine (section 15):
   `idn-node update carrier your-product --key HEX --run "\"C:\Program Files\Your
   Product\update.exe\" /S {package}" --installed-version 1.4.0` (elevated; written to
   the Node's state directly, no service needed).
5. `idn-node service install` (section 3, which starts it), or register the service
   yourself and start it.
6. Firewall rules (section 7); `regsvr32` the two DLLs (section 8); plugins (section 9).
7. Optional, Windows 11 (build 22000 or later) only: the virtual sound card,
   `idn-node driver install audio` (section 13).
8. Join the site, one of:
   - `idn-node join --token IDNJ1-…` (an enrolment token from the Site Manager: for
     machines nobody will visit again). It waits for the service, up to 30 s. `--token -` reads
     it from standard input and `--token @FILE` from a file (neither shows in process
     listings); `join` alone takes `IDN_JOIN_TOKEN`.
   - `idn-node join CODE` (a join code), or approval at the Site Manager (nothing to run
     here).
9. Secrets a module needs, from standard input, never on a command line:
   `echo %SQL_PASSWORD%| idn-node secret set sql.password --stdin` (better: pipe from your
   installer's own memory).
10. A module's settings file, checked before it is taken, then switched on:
   `idn-node module set sql C:\path\sql.toml` and `idn-node module on sql`. Modules are
   off (`enabled = false`) until turned on; a connection string names its secret, never
   holds it.
`idn-node secret`, `module` and `join --token` talk to the running service's local API
(127.0.0.1:29208, its own token); `--state DIR` and `--api ADDRESS:PORT` point them
elsewhere. The same calls are on the local API for a program that configures the machine
later (spec idn-node.md §N.46). The files they write stay in the state folder, for backup
and restore.

`idn-node status` shows the Node, its site and its services; `idn doctor` checks the
machine.

These commands are the `idn-node` program's. A product whose own executable carries the
Node program (section 3) runs them as `"<your program>" --your-flag idn-node COMMAND …`
(`idn node …` through it does the same). The service and the
drivers also have calls in the library, to run from your own program as administrator:
`idn_node::service::install()` and `uninstall()` (section 3),
`idn_node::drivers::win::install(&idn_node::drivers::AUDIO)` and `remove(…)`
(section 13).

## 13. Drivers

IDN has no kernel driver and no driver source of its own. The two Windows drivers it
uses are VirtualDrivers' (MIT), and you take them from their maker:

- **Virtual Display Driver**, release 25.7.23 (IddCx, a user-mode display driver):
  virtual screens, screens with nothing plugged in. For products that make virtual
  screens (`idn-node virtual-screen …` or the Node's API).
- **Virtual Audio Driver**, release 25.7.14 (a kernel-mode audio driver: a speaker and a
  microphone): IDN's virtual sound card. For products whose IDN Microphone must show up
  as a microphone in other programs. Its INF is for Windows 11 (build 22000 and later);
  on Windows 10 there is no virtual microphone (ASIO and loopback capture still work).

Download each release from its maker, check its files against the pins in section 16
(`scripts/windows-kit.sha256`), and lay them out unchanged in `bin\drivers\display\` and
`bin\drivers\audio\`, each with its `LICENSE.txt`. Both releases come signed by their
maker (the SignPath Foundation) and install with test mode off. Don't change any file
of a driver package: its catalog's signature covers them all. If you build either driver
yourself, or change it, you sign it yourself (section 17).

The Node installs them from `drivers\<folder>\` in IDN's programs folder (beside
`idn-node.exe` or your program, or `host::Config::programs_dir`). It makes a
root-enumerated device with the INF's hardware id and gives it the driver:

| Driver | Folder | INF | Hardware id | Class |
|---|---|---|---|---|
| Virtual Display Driver | `drivers\display` | `MttVDD.inf` | `Root\MttVDD` | Display |
| Virtual Audio Driver | `drivers\audio` | `VirtualAudioDriver.inf` | `ROOT\VirtualAudioDriver` | MEDIA |

- **Virtual Display Driver**: installed with the first virtual screen and removed with
  the last. Nothing to do at install. The Node keeps the driver's settings,
  `vdd_settings.xml`, where the driver reads them: in the folder named by
  `HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver` value `VDDPATH`, else
  `C:\VirtualDisplayDriver` (made from the package's copy, SYSTEM's and administrators',
  users may read).
- **Virtual Audio Driver**: `idn-node driver install audio` (administrator; or the API,
  while the IDN Microphone is on). Programs then pick "Virtual Mic Driver". Ask the user
  before installing it in an interactive setup; skip it on Windows 10. It is installed
  when the key `HKLM\SYSTEM\CurrentControlSet\Services\VirtualAudioDriver` exists.

`idn-node driver status` lists both; `idn-node driver install display|audio|all` installs;
`idn-node driver remove all` removes every device and takes the packages out of Windows'
driver store (their `oemNN.inf`). A package the store won't let go is noted in
`driver-store-display.txt` or `driver-store-audio.txt` in the Node's state folder and
tried again by the next removal. An install may ask for a restart: the command says so.

The Node never fetches or updates a driver. A new driver release reaches your machines
only in your installer: remove the old one (`idn-node driver remove …`), then install
the new one.

## 14. Uninstalling

As administrator, in this order (each step tolerates "not there"):

1. Put `SoftwareSASGeneration` back as saved (delete the value if there was none), if you
   set it.
2. `idn-node driver remove all` (the virtual screens' and sound card's devices and
   packages).
3. `net stop idn-node` (waits; a killed service would be restarted by its failure
   actions), then `idn-node service uninstall`.
4. End what may still run from `bin\`: `taskkill /F /IM` for `idn-session.exe`,
   `idn-node.exe`, `idn.exe`, `idn-codec.exe`, `idn-switcher.exe`, `idn-display.exe`,
   `idn-plugin-host.exe`, `idn-aoip.exe` (and `idn-site-manager.exe` after stopping its
   service, `sc.exe delete idn-site-manager`). Where your program carries the helpers,
   they run as your program: end every copy of it, and `idn-codec.exe`.
5. `idn-node group-remove`.
6. Delete the firewall rules (section 7).
7. `regsvr32 /s /u` both DLLs (section 8).
8. Remove the plugins (section 9; files in use, by a running audio editor, at the next
   restart).
9. Delete `bin\` and the `HKLM\…\Run` value an older setup may have left for the helper.
10. Delete the display driver's settings folder (section 13, `C:\VirtualDisplayDriver`
    unless `VDDPATH` names another) if your product made it and no other program uses
    that driver.

**Kept unless the user asks:** `%ProgramData%\IDN Node` (the machine's identity and site
membership: installed again, the machine is still a member and needs no new approval) and
`%ProgramData%\IDN Site Manager` (the site). When removing the machine's identity, tell
the user to revoke the machine at the Site Manager too.

After an uninstall nothing of IDN runs: no service, no `idn-session.exe`, no driver
device. Nothing of IDN is left in the registry: no service key, no `HKCR\CLSID\…` or
`HKLM\SOFTWARE\ASIO\…` entry of section 8, no `Run` value; `SoftwareSASGeneration` is as
it was. The driver store holds no `MttVDD.inf` or `VirtualAudioDriver.inf` package
(`pnputil /enum-drivers` lists none).

Order matters: remove the drivers (step 2) and unregister the DLLs (step 7) while the
program that does it and the DLLs are still there, before step 9 deletes `bin\`. A
product whose own program carries the Node program runs the `idn-node` commands of these
steps through it (`"<your program>" --your-flag idn-node service uninstall`), or makes
steps 2 and 3 with the calls of section 12.

## 15. Updates

IDN has no update product of its own. The Site Manager delivers **your** product's signed
release to the site's machines (idn-site-manager.md §SM.9): rollout, pins, rollback; the
Node checks the release against your key and runs your install command to apply it.

1. Make a release key (`idn-release card-keygen` on a YubiKey, or `idn-release keygen
   FILE`) and sign each release with your product's name: `idn-release make --card
   --product your-product --version 1.5.0 --package windows-x86_64=YourSetup.exe …`.
   `idn-release pubkey` prints the key's public half (64 hex digits).
2. At install, as an elevated administrator, **before the service starts** (before
   `idn-node service install`, which starts it; on an upgrade, with the service
   stopped), register your product as the Node's carrier:

   ```
   idn-node update carrier your-product --key HEX --run "\"C:\Program Files\Your Product\update.exe\" /S {package}" --installed-version 1.4.0
   ```

   `{package}` becomes the downloaded package's path (required), `{version}` the
   release's version. There is no shell: the command is split on spaces, double quotes
   keeping a path with spaces whole. None of IDN's own secrets (`IDN_API_KEY`,
   `IDN_SITE_PASSWORD`, …) is in its environment. `idn-node update carrier` alone shows the
   registration; `--clear` removes it (the machine then takes no releases). It is
   written straight to `update-carrier.json` in `%ProgramData%\IDN Node` (SYSTEM's and
   administrators' only), with or without the service; an unelevated run is refused. The
   local API only reads it (`GET /update/carrier`): no program but an administrator
   registers a command the Node runs as LocalSystem.
3. The Site Manager trusts your key for your product's releases only:
   `IDN_RELEASE_KEYS=your-product:HEX` in its environment, or `PUT /api/releases/keys
   {"keys": [{"product": "your-product", "key": "HEX"}]}` on a Site Manager reached over
   the link.
4. Your installer runs unattended over an existing install, keeping the choices made at
   the first install (the audio plugins only where they were installed, and so on). The Node
   (LocalSystem) starts the command detached, so your installer may stop and replace the
   `idn-node` service; at its end, before it starts the service again, it registers again
   with the new `--installed-version`, which tells the Node the install went in
   (otherwise the Node decides at its next start, by your registered version and IDN's
   build). A command that exits non-zero, or an install not decided within an hour
   (`IDN_UPDATE_INSTALL_TIMEOUT_S`), is recorded failed. At that timeout the Node doesn't
   stop your command (an installer stopped half-way is worse): it only stops waiting and
   takes new offers, so a command that can hang must give up by itself. The command's
   output is in
   `%ProgramData%\IDN Node\updates\carrier.log`.
5. *Roll back* hands your command the package of the release installed before (the Node
   keeps it), so your installer takes an older version over a newer one too.

A product that embeds the Node in its own process instead (`host::Config::product`,
`release_key`) installs its releases itself (`host::on_host_release`); it registers
nothing.

## 16. Building the programs you carry

Pin a tag and build from its source. Windows programs are cross-compiled from Linux with
MinGW (`x86_64-pc-windows-gnu`); building natively on Windows isn't covered. Everything
IDN builds, the ASIO driver and the virtual camera included, builds with the tools
below: no Windows Driver Kit, no Visual Studio, no ASIO SDK. The commands
below are the ones `scripts/package.sh` runs; the program list and which programs use
which features are in `scripts/programs.sh`.

**Tools:** Rust (stable) with `rustup target add x86_64-pc-windows-gnu`, MinGW-w64 and
`mingw-w64-tools` (`gendef`, `x86_64-w64-mingw32-dlltool`), `curl`, `unzip`. The captions'
GPU code builds against the Vulkan headers and `glslc` (Ubuntu: `glslc`, `libvulkan-dev`):
copy the headers (`vulkan/`, `vk_video/`) into a folder of their own and point
`Vulkan_INCLUDE_DIR` at it, so MinGW doesn't see `/usr/include`. Set `IDN_BUILD` to your
build's tag (it is shown in the programs' version line).

**The kit.** What isn't in the repository goes in one folder, the kit
(`scripts/setup-windows-kit.sh` makes the FFmpeg parts, default `build-kit/windows`;
`IDN_KIT` names another). Needed for the programs:

- `ffmpeg/`: FFmpeg 7.1.1 headers and MinGW import libraries made from OBS 32.1.0's own
  FFmpeg DLLs (the script does this). The main build's `idn-ffmpeg` library binds to it;
  none of the programs built against it loads FFmpeg.
- `ffmpeg8-dl/`: FFmpeg 8.1 as BtbN built it, unpacked: the exact file in section 10
  (`ffmpeg-n8.1.3-9-g29e619e767-win64-lgpl-shared-8.1`, the LGPL shared build). The
  programs that load FFmpeg build against it and run with its DLLs.
- `dxc/x/` (Microsoft's DXC, release v1.9.2609) and `vdd/x/`, `vad/x/` (the two
  VirtualDrivers drivers, as released; section 13). The script doesn't fetch these:
  unpack each release there yourself. Their files are checked against
  `scripts/windows-kit.sha256`, whose lines are the pins (a file that differs stops the
  build). The pins for the files the programs carry:

```
0689e2fee0a1c9df8662a59680469f24e2a3ad7ce6bbbcc9284f7a83172bfc59  dxc/x/bin/x64/dxcompiler.dll
729615317e28dd03907e46f0fc3b5e88f7853cee61d1a1471d2749335516b46f  dxc/x/LICENSE-LLVM.txt
62ba3a5acc061d880d77b7046ed5d5df2b9be27caa3610d9976928b50c70e627  vad/x/LICENSE.txt
6f6cc136628ce881de12156a96e70b3b27a991cc52561d79d2f6e7d13df8233e  vad/x/Virtual Audio Driver/VirtualAudioDriver.inf
646317270884b1052219a1f97c9d455f07dc7ff92beaecf9b79bcbbb855dde7a  vad/x/Virtual Audio Driver/VirtualAudioDriver.sys
f741cf334fadc0d3d6532b40500375d940dc39be3e0d7c4b9701818ed848f9dd  vad/x/Virtual Audio Driver/virtualaudiodriver.cat
c2285c867ddc9b88f43b4f8fa2c77a9eec66207166c1217b37353a2ccd62ac03  vdd/x/LICENSE.txt
c9ca837f57a98fbd43bc416a7f535a95843626e7759eaf85cf0cd7ce334dbb05  vdd/x/VirtualDisplayDriver/MttVDD.dll
550d211fe481e74dfe3f9d724ed78be48b3a9113405965d683d9373e8d672f5d  vdd/x/VirtualDisplayDriver/MttVDD.inf
08a0093fc9b2e32b287a6f8a77ca4de0a31830d29fc33d2b13a918dc859468f6  vdd/x/VirtualDisplayDriver/mttvdd.cat
edb2501d6d5da17f66d15d4b97a6f4a3f0d8963165ac4a6a6259d95118288020  vdd/x/VirtualDisplayDriver/vdd_settings.xml
```

(`scripts/windows-kit.sha256` also pins OBS's files, which only an OBS plugin needs.)
FFmpeg 8.1's zip itself is checked against SHA-256
`3e47bda1607740550141e37c0e49d1e5182b34699f15adfd137ee266d346811a`.

**Programs.** Each row is one program's own crate and features; add
`--target x86_64-pc-windows-gnu`. In one cargo run every program gets the features turned on for the others, so the
programs that need FFmpeg or the GPU are built in runs of their own, as below. So are
`idn_asio.dll` and the audio plugin: other programs load them, they carry no sound card code,
and in a run with a program that opens sound cards they would get it.

| Program | Command | FFmpeg |
|---|---|---|
| `idn-node.exe` | `cargo build --release -p idn-node` | none |
| `idn-site-manager.exe` | `cargo build --release -p idn-site-manager --features postgres` | none |
| `idn.exe` | `cargo build --release -p idn-cli` | none |
| `idn-plugin-host.exe` | `cargo build --release -p idn-plugin-host` | none |
| `idn-aoip.exe` | `cargo build --release -p idn-aoip` | none |
| `idn-release.exe` | `cargo build --release -p idn-release` | none |
| `idn_asio.dll` | `cargo build --release -p idn-asio` | none |
| `idn_camera.dll` | `cargo build --release -p idn-camera-source` (with `IDN_CAMERA_CLSID` and `IDN_CAMERA_NAME` for a camera of your own, section 8) | none |
| `IDN.clap`, `IDN.vst3` (one library, `idn_audio_plugins.dll`, copied under both names) | `cargo build --release -p idn-audio-plugins` | none |
| `idn-display.exe` | `cargo build --release -p idn-display` (with the same two settings as `idn_camera.dll`) | none |
| `idn-codec.exe` | `cargo build --release -p idn-ffmpeg --features gpu,sound --bins` | 8.1 |
| `idn-switcher.exe` | `cargo build --release -p idn-switcher --bins` | 8.1 |
| `idn-session.exe` | `cargo build --release -p idn-node --features capture --bin idn-session` | 8.1 |

For a virtual camera of your product's own, set its id and name before all of the runs, so
that every program built has the same ones (section 8; with your own id, not this one):

```sh
export IDN_CAMERA_CLSID='{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}'
export IDN_CAMERA_NAME='Your Product Camera'
```

The runs `scripts/package.sh` makes:

```sh
# 1. the main build (FFmpeg 7.1 import libraries, from the kit)
FFMPEG_DIR=$K/ffmpeg cargo build --release --target x86_64-pc-windows-gnu \
  -p idn-node -p idn-site-manager -p idn-open-protocol -p idn-ffmpeg -p idn-audio \
  -p idn-mixer -p idn-plugin-host -p idn-cli -p idn-camera-source -p idn-aoip \
  -p idn-release --bins --lib \
  --features idn-site-manager/postgres
# 2. the display, on the GPU
cargo build --release --target x86_64-pc-windows-gnu -p idn-display --bins
# 3. the ASIO driver and the audio plugin, one run each (no sound card code in them)
cargo build --release --target x86_64-pc-windows-gnu -p idn-asio --lib
cargo build --release --target x86_64-pc-windows-gnu -p idn-audio-plugins --lib
# 4. what loads FFmpeg 8.1, in a target folder of its own
F8=$K/ffmpeg8-dl/ffmpeg-n8.1.3-9-g29e619e767-win64-lgpl-shared-8.1
CARGO_TARGET_DIR=target/win-ffmpeg8 FFMPEG_DIR=$F8 cargo build --release \
  --target x86_64-pc-windows-gnu -p idn-ffmpeg --features gpu,sound --bins
CARGO_TARGET_DIR=target/win-ffmpeg8 FFMPEG_DIR=$F8 cargo build --release \
  --target x86_64-pc-windows-gnu -p idn-switcher --bins
CARGO_TARGET_DIR=target/win-ffmpeg8 FFMPEG_DIR=$F8 cargo build --release \
  --target x86_64-pc-windows-gnu -p idn-node --features capture --bin idn-session
```

Take `idn-codec.exe`, `idn-switcher.exe` and `idn-session.exe` from the FFmpeg 8.1 target
folder (`target/win-ffmpeg8/x86_64-pc-windows-gnu/release/`) and every other program from
the main one: the main build's copies of those three do not load FFmpeg 8.1. `idn.exe`,
`idn-node.exe` and the rest run without FFmpeg. The Node is built without the `capture`
feature on purpose: only the per-user helper links FFmpeg (the service in session 0 can't
capture).

**The Node alone.** An installer that carries only the Node, as the service, needs only
`idn-node.exe`: `scripts/build-node-windows.sh [OUT]` builds it as above (release, no
features, `--locked`) in a target folder of its own (`target/node-windows`), copies it to
`OUT` (default `./out/node-windows`) with a `SHA256SUMS` and prints its SHA-256. It needs
Rust with the `x86_64-pc-windows-gnu` target and MinGW-w64; not the kit, FFmpeg or the
Vulkan headers. Set `IDN_BUILD` to your build's tag. Register the service as in sections 3
and 6.

**Helpers in your own executable.** Your program depends on the crates of the helpers it
carries (docs/HOSTING.md, section 6, lists their calls) and links what they link.
Carrying the switcher (`idn-switcher`), or the session agent with remote support's
screen capture (`idn-node` with its `capture` feature), means building your program
against FFmpeg 8.1 as in run 4 above (`FFMPEG_DIR` set to it) and shipping FFmpeg's DLLs
beside it (section 10). When your program is also the service (section 3), the service
then loads them too: it is the same file. `idn-codec.exe` is built as above either way.

**rclone** (Google Drive, SMB shares and other rclone remotes, for cloud backup and for
the stores on them; a folder or an S3 store needs none) is rclone's own release, not built: version `v1.76.1`,
`rclone-v1.76.1-windows-amd64.zip`, its zip checked against rclone's signed `SHA256SUMS`
and the `rclone.exe` inside against the SHA-256 pinned in `core/idn-rclone/src/lib.rs`
(`RCLONE_VERSION` and `PINNED`, one hash per platform). The programs run no other rclone:
Windows (`windows-x86_64`):

```
a85e45ea173c71fba29698c784a2af6173a3baafc522e67b409c3de6c4ad80c7
```

Put `rclone.exe` in `bin\`.

**Laying the folder out.** `bin\`: the programs, the two DLLs, `dxcompiler.dll` (from
`dxc/x/bin/x64/`) with `dxcompiler-LICENSE.txt` (`dxc/x/LICENSE-LLVM.txt`), `rclone.exe`,
`drivers\display\` (the files of `vdd/x/VirtualDisplayDriver/` and `vdd/x/LICENSE.txt`)
and `drivers\audio\` (the files of `vad/x/Virtual Audio Driver/` and `vad/x/LICENSE.txt`).
`audio-plugins\CLAP\IDN.clap` and
`audio-plugins\VST3\IDN.vst3\Contents\x86_64-win\IDN.vst3` are copies of
`idn_audio_plugins.dll`. `ffmpeg\`: FFmpeg 8.1's `bin\*.dll`, `ffmpeg.exe`, `ffprobe.exe`
and `LICENSE.txt` (section 10).

**Debug symbols.** To keep them apart, for each program and DLL (and the plug-in), with
the MinGW tools: `x86_64-w64-mingw32-objcopy --only-keep-debug FILE FILE.debug`, then
`x86_64-w64-mingw32-strip --strip-debug --strip-unneeded FILE`, then
`x86_64-w64-mingw32-objcopy --add-gnu-debuglink=FILE.debug FILE` (run in the folder
of the `.debug` file). Keep the `.debug` files for each build.

## 17. What you sign

IDN gives you no signed file: you sign what you build, with your own certificate, before
your installer packs it. Sign after the debug symbols are split off (section 16): any
change to a signed file breaks its signature. Timestamp each signature, so it stays valid
after your certificate expires. What Windows asks for depends on the kind of file:

| File | What it is | What Windows asks |
|---|---|---|
| your program, `idn-node.exe` and the other programs, the service among them | user-mode programs | Windows runs them unsigned, as a service too. Sign them with an Authenticode code-signing certificate anyway: SmartScreen, Smart App Control and a company's application control may warn about or block unsigned programs. |
| `idn_asio.dll`, `idn_camera.dll`, `IDN.clap`, `IDN.vst3` | user-mode DLLs other programs load (COM classes, plug-ins) | Not drivers to Windows: no driver signing. Sign them as you sign your programs. |
| Virtual Audio Driver (`VirtualAudioDriver.sys`, `.inf`, `.cat`) | a kernel-mode driver package | Windows 10 and 11 load a new kernel-mode driver only with Microsoft's signature (attestation or WHQL signing through Microsoft's hardware program) while Secure Boot is on. The maker's release has its signature: ship it unchanged. A copy you build or change needs Microsoft's signature again, under your own account. Check Microsoft's current driver signing rules. |
| Virtual Display Driver (`MttVDD.dll`, `.inf`, `.cat`) | a user-mode (IddCx) driver package | Installed through Plug and Play, so its catalog must be signed. The maker's release is: ship it unchanged. For a copy you build, check Microsoft's current driver signing rules for user-mode driver packages. |
| `dxcompiler.dll`, FFmpeg's files, `rclone.exe` | other makers' files | Ship them as released. Never sign `rclone.exe`: signing changes the file, and the programs run only the copy whose SHA-256 is pinned (section 16). |

Your installer and uninstaller are yours to sign as well.

## 18. What IDN does not do

- **No installer.** No setup program, no MSI, no uninstaller. Your installer does
  sections 2 to 14 and your uninstaller section 14.
- **No built or signed files.** A release carries no programs, DLLs or drivers (section
  1) and no signed driver kit. You build from the tag (section 16) and sign (section 17).
- **No driver of its own, no driver updates.** The Node installs and removes the two
  drivers you put in `drivers\` (section 13). It never downloads, updates or replaces a
  driver.
- **No updates of its own.** The Site Manager delivers your product's releases, and your
  installer applies them (section 15).
- **Nothing registered by itself.** The service, the COM classes, the ASIO entries, the
  firewall rules, the group and the registry value of section 5 exist only when your
  installer, or a command it runs, makes them.
