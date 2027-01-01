# IDN components on Linux: a guide for packages that carry them

IDN ships no package of its own (no `.deb`, no repository). An application that uses IDN
puts IDN's programs into its own package and sets them up as this guide says. The Windows
counterpart, with the reasons behind most of the steps, is
[WINDOWS-COMPONENTS.md](WINDOWS-COMPONENTS.md).

Spec: spec/extensions/idn-node.md §N.2, §N.2.1, §N.12, §N.47.4 (actions and polkit);
idn-site-manager.md §SM.2.

## 1. Source, and the folder the programs expect

IDN is libraries. A release carries no built programs (its assets are the napi tarball, the
browser Voice library's tarball, the Android libraries and `SHA256SUMS`). Pin a tag, build
what you carry from that tagged source (section 9 has the commands: Debian 12, so the programs run on Debian 12, Ubuntu
24.04 and 26.04 and later), and lay the folder out as below. The layout and the file names
are what the programs expect, whoever built them:

```
<your folder>/
  bin/        idn  idn-node  idn-session  idn-codec  idn-switcher  idn-display
              idn-plugin-host  idn-aoip  idn-site-manager
              idn-release (signs your releases, section 6: a build-machine tool)
              rclone (v1.76.1 as released, MIT: Drive and SMB destinations; the programs run only
              this exact file, checked by its SHA-256)
              ffmpeg  ffprobe (FFmpeg 8.1's programs, for `idn data`'s video downloads
              only: yt-dlp joins a video and its sound with them)
  lib/        FFmpeg 8.1's libraries (BtbN's LGPL build), under their sonames
  plugins/    clap/IDN.clap
              vst3/IDN.vst3/Contents/x86_64-linux/IDN.so
              cwASIO/libidn_asio.so
  share/      idn-site-manager.service, idn-site-manager.env (samples, installer/linux),
              idn-session.desktop (the helper's autostart entry, installer/linux),
              50-idn-node.rules (the polkit rule, installer/linux, for reading; the Node
              writes its own)
  LICENSE-MIT  LICENSE-APACHE  NOTICE   (from the source)
```

Helper programs are found by name, beside the Node: `idn-session`, `idn-codec`,
`idn-switcher`, `idn-display`, `idn-plugin-host`, `idn-aoip`, `rclone`, `ffmpeg` and
`ffprobe`. Keep these names and the folder layout. A program that carries IDN's helpers in
its own executable starts them through it instead (docs/HOSTING.md, section 6, "Helpers
in your own executable"): then `idn`, `idn-node`, `idn-session`, `idn-switcher`,
`idn-display`, `idn-plugin-host` and `idn-aoip` are left out, and your executable takes
their place in `bin/`.

Install `bin/` and `lib/` side by side (e.g. `/usr/lib/<product>/idn/bin` and
`/usr/lib/<product>/idn/lib`): the programs look for FFmpeg in `$ORIGIN/../lib` first.
Links from `/usr/bin` are fine. Your package's `Depends:` should carry the list in
section 9 and `systemd`. Among them: `libodbc2` (unixODBC) for `idn-node`, whose SQL module
connects through ODBC (the database's own ODBC driver is the site's to install), and
`libpcsclite1` for `idn-release` alone (a package without `idn-release` may leave it
out; signing with a YubiKey also needs the `pcscd` service on that machine). The names are Debian 12's: in a
`.deb`'s `Depends:` they hold on Ubuntu 24.04 and later too (`libasound2` is provided by
`libasound2t64` there), but a script that runs `apt-get install` by name needs the
`t64` name on those releases.

`idn-session`, `idn-codec` and `idn-switcher` load FFmpeg from `lib/`: the helper's remote
support captures the user's real screen with it (FFmpeg's `x11grab`: an X11 session).
`idn-codec` is the media worker too (docs/HOSTING.md, section 6), which `idn` and any program
with a library starts from the programs folder: without it, files are listed without their
details, thumbnails or preview copies, and are looked at again once it is there, and the desk
exports WAV only. `bin/ffmpeg` and `bin/ffprobe` (beside `idn` first, then on the `PATH`) are
needed for video downloads alone, which yt-dlp does: leave them out where nothing is
downloaded. `idn` and `idn-node` themselves need no FFmpeg.

IDN builds no OBS plugin for you: an application that offers one builds it on
`media/idn-plugin-kit` (the framework, MIT OR Apache-2.0, media/idn-plugin-kit/README.md),
with `media/idn-obs` as the example, against each system's own OBS and FFmpeg (`cargo
build --release -p idn-obs`, media/idn-obs/README.md), and ships it under its own name
(it is GPL, as it links OBS).

Licences as on Windows: IDN MIT OR Apache-2.0 (`NOTICE` for code built in, including
IDN's modified statime 0.4.0, MIT OR Apache-2.0), FFmpeg LGPL-3.0-or-later (its licence
is in `lib/`).

## 2. The service

As root, once the files are in place:

```sh
/usr/lib/<product>/idn/bin/idn-node service install
```

It writes and enables everything the Node needs, pointing at the program as it was run.
A program that carries the Node program (docs/HOSTING.md, section 6) runs it as
`/usr/lib/<product>/bin/your-program --your-flag idn-node service install`: the files below
then name your program with your flag and `idn-node` before the Node's arguments (the
service `your-program --your-flag idn-node run`, with `IDN_HELPER_PROGRAM` and
`IDN_HELPER_ARGS` set in the unit; the virtual screen helper `… idn-node virtual-screen
apply …`; the polkit rule asks `… idn-node polkit-check`).

| File | What |
|---|---|
| `/etc/systemd/system/idn-node.service` | the service: `idn-node run` as user `idn-node`, group `idn`, extra groups `render video audio dialout`; `StateDirectory=idn-node` (`/var/lib/idn-node`, 0700), `RuntimeDirectory=idn-node`; `CAP_NET_BIND_SERVICE` only (PTP on 319/320); `LimitRTPRIO=60`; `Restart=on-failure`; `ProtectSystem=strict`, `ProtectHome=read-only`, `PrivateTmp`, `NoNewPrivileges`; `IDN_ACTIONS=/etc/idn-node/actions.toml` |
| `/etc/systemd/system/idn-vscreen.path`, `idn-vscreen.service` | the root helper that makes virtual screens the Node asks for |
| `/usr/share/polkit-1/rules.d/50-idn-node.rules` | user `idn-node` may reboot, and restart a service, only when root's actions file has an action for it (`idn-node polkit-check` answers, reading that file alone) |
| `/etc/idn-node/` | root's folder for `actions.toml`: the actions modules may run as root (owner root, not writable by group or others, else ignored) |
| `/etc/security/limits.d/95-idn.conf` | real-time priority 60 for members of `idn` (the desk's clock, plugin threads) |
| `/etc/udev/rules.d/70-idn-uinput.rules`, `/etc/modules-load.d/idn-uinput.conf` | the logged-in user may use `/dev/uinput` (remote control's keyboard and mouse) |

It also makes the system group `idn` and the system user `idn-node`, the groups the unit
names where missing (`render video audio dialout`), the media folder `/var/lib/idn-media`
(the machine's shared media files, group `idn`; not the Node's state), and adds the user who ran
`sudo` to `idn` (from their next log-in). Add other accounts that should reach the Node
with `usermod -aG idn ACCOUNT`: an installer from an app store or a desktop tool should
add the administrators logged in now, not every user. Exit code 0 on success.

`idn-node service uninstall` stops and disables the services and removes the files in
the table except `/etc/idn-node/` (root's actions file, a conffile). It leaves: that
folder, the group `idn` and the user `idn-node`, the groups it made, the user's
membership of `idn`, the state `/var/lib/idn-node` and the media folder
`/var/lib/idn-media` (section 7 says what a purge removes). Without systemd running (a
container, a chroot) skip it and say how to start it later.

The machine's settings are one document in the state folder, `/var/lib/idn-node/node.toml`
(mode 600: it holds the site's passphrase key): the Node's own settings and the modules'.
Change it with `idn-node set`, `idn-node module …` or the local API, which check it as the
Node reads it; edit it by hand only while the Node is stopped (the Node writes it whole,
comments are not kept, and one that isn't TOML is set aside as `node.toml.bad-…` and the
Node starts on the machine's own settings, `own.toml`, in the one site it remembers, the
modules' settings gone, with the problem `settings_lost` in its status; remembering several
sites, it is in none until one is chosen or left; one that is there and can't be read, its access changed or its
disk failing, is left as it is: the Node then joins no site and changes nothing until it
reads, with the problem `settings_unread` in its status). After the first start a hand edit of the
Node's own keys has to be made in `own.toml` too, beside it: `node.toml` is made again from that
at each join, switch and leave, and an edit of `node.toml` alone is undone then (the modules'
tables, `[mqtt]`, `[files]`, …, are in `node.toml` alone). A `node.xml` from an earlier build is not read. `name` is in
it only when the machine was given one (by a person, or by its active site): with none, the
machine goes by its computer's name, also once that changes. A name written there, the
computer's own too, counts as given.

## 3. The per-user helper, `idn-session`

At every log-in, from `/etc/xdg/autostart/idn-session.desktop` (`share/` has it; set
`Exec=` to your path). No window, no icon. It runs the session's services, answers the
API's lists and shows notices with `notify-send`. One runs per session: a second waits
while the first runs. A user can turn it off for themselves (`idn session --no-autostart`).

A program that carries the helpers in its own executable (docs/HOSTING.md, section 6)
puts itself in `Exec=`, with its helper flag and `idn-session`. The autostart entry, not
IDN, starts it, so it gets no `IDN_HELPER_PROGRAM` from a parent: your program sets its
helper program before it runs the helper's call (or the entry sets `IDN_HELPER_PROGRAM`
and `IDN_HELPER_ARGS`), so the session's services start through it too.

## 4. Plugins

- CLAP and VST3: `plugins/clap/IDN.clap` to `/usr/lib/clap/IDN.clap`,
  `plugins/vst3/IDN.vst3` to `/usr/lib/vst3/IDN.vst3`.
- ASIO for cwASIO hosts: `plugins/cwASIO/libidn_asio.so` to `/usr/lib/cwASIO/`, then
  `idn asio register` (lists it as "IDN" in `/etc/cwASIO`); on removal
  `idn asio unregister --all`.

## 5. Setting up without a window

As on Windows (WINDOWS-COMPONENTS.md section 12), as root:

```sh
idn-node join --token IDNJ1-…               # or: idn-node join CODE
printf '%s\n' "$PW" | idn-node secret set sql.password --stdin
idn-node module set sql /path/sql.toml
idn-node module on sql
```

`join --token -` reads the token from standard input and `--token @FILE` from a file, so it
stays out of process listings; `join` alone takes it from `IDN_JOIN_TOKEN` (`sudo` passes no
environment unless told to).

Each answers with an exit code and one line. The SQL module's ODBC needs unixODBC
(`libodbc2`, in section 9's list; build `idn-node` with the `odbc`
feature) and the database's ODBC driver registered in `/etc/odbcinst.ini`.

## 6. Updates

IDN has no update product of its own: the Site Manager delivers your product's signed
release (idn-site-manager.md §SM.9), and the Node, having checked it against your key,
runs your install command with the package. Sign each release with your product's name
(`idn-release make --product your-product …`; `idn-release pubkey` prints the key's
public half), have the Site Manager trust the key for your product
(`IDN_RELEASE_KEYS=your-product:HEX`, or `PUT /api/releases/keys {"keys": [{"product":
"your-product", "key": "HEX"}]}` over the link: a key signs its own product's releases
only), and register your product at install, as root, **before the service starts**:
before `idn-node service install` (which starts it), or with the service stopped on an
upgrade (`idn-node update carrier` writes the Node's state directly, with or without the
service; only root or the state folder's owner may; a state folder it makes is handed to
the service's user by systemd at the service's start):

```
idn-node update carrier your-product --key HEX --run "/usr/lib/your-product/idn-update {package} {version}" --installed-version 1.4.0
```

`{package}` becomes the downloaded package's path (required), `{version}` the release's
version; no shell (double quotes keep a word with spaces whole). `idn-node update carrier`
alone shows it, `--clear` removes it. The registration is `update-carrier.json` in
`/var/lib/idn-node` (mode 600, the service's user); the local API only reads it (`GET
/update/carrier`): no program but root registers a command the Node runs. The command
runs as the service's user `idn-node`, with `NoNewPrivileges`, on a read-only system, and
stopping `idn-node.service` ends it (none of IDN's own secrets, `IDN_API_KEY`,
`IDN_SITE_PASSWORD` and the like, is in its environment): hand the install to something of your own outside
the service — for example a oneshot unit of yours that runs `apt-get install -y PACKAGE`
as root, started with `systemctl start --no-block your-product-update@….service` and
allowed to user `idn-node` by a polkit rule your package installs. The package is under
`/var/lib/idn-node/updates/kept/` (readable by root). After each install, run `idn-node
update carrier … --installed-version NEW` again (before the service starts again, if your
install restarts it): that tells the Node it went in; otherwise it decides at its next
start, by the registered version and IDN's build. An install not decided within an hour
(`IDN_UPDATE_INSTALL_TIMEOUT_S`) is recorded failed, and so is one whose command exits
non-zero. At that timeout the Node doesn't stop your command (an installer stopped
half-way is worse): it only stops waiting and takes new offers, so a command that can hang
must give up by itself (a `timeout` of its own around the step that can). *Roll back* hands your command the package installed before, so it must take an
older version over a newer one too. The command's output is in
`/var/lib/idn-node/updates/carrier.log`. Where systemd isn't the system's manager (a container), a Node
running as root starts the command itself, in a session of its own.
A product that embeds the Node in its own process (`host::Config::product`) installs its
releases itself and registers nothing.

## 7. Removing

1. `idn-node service uninstall`; `idn asio unregister --all`.
2. Remove the files, the autostart entry and the plugins.
3. On a purge only: `/var/lib/idn-node` (the machine's identity), `/etc/idn-node/`, the
   user `idn-node` (`userdel idn-node`) and, when no other package uses it, the group
   `idn` (`groupdel idn`). If `/var/lib/idn-node/site-manager` exists, this machine ran
   its site: move it aside rather than deleting it (it is the whole site's trust). Keep
   the media folder `/var/lib/idn-media`: its files are the users'. Leave the system
   groups `render`, `video`, `audio` and `dialout` (other programs use them).

## 8. The Site Manager as a service

For the machine that runs the site on its own (a server, a VPS, a mini PC):
`share/idn-site-manager.service` to `/lib/systemd/system/` (or `/etc/systemd/system/`),
with `ExecStart=` set to your path, and `share/idn-site-manager.env` to
`/etc/idn-site-manager.env` (mode 640, a conffile). The unit runs it with `DynamicUser=yes`,
its state in `/var/lib/idn-site-manager`, no capabilities. Settings and ports:
idn-site-manager.md §SM.2.1, §SM.2.5. A purge that removes the site's folder removes the
site: back it up first (`idn-site-manager backup FILE`, the service stopped).

Or run it by the Node (`idn-node set sitemanager-on=true`; its folder then is
`/var/lib/idn-node/site-manager`), or in a container (installer/docker/site-manager); not
two on one machine.

## 9. Building the programs you carry

Build from the tagged source in a Debian 12 container, so the programs need no newer C
library than glibc 2.36 and run on Debian 12, Ubuntu 24.04 and 26.04 and later. The
commands are `installer/linux/build/build.sh` and `in-container.sh`, which
`scripts/package.sh` runs; the program list and which programs use which features are in
`scripts/programs.sh`.

**The builder** (`installer/linux/build/Dockerfile`): `debian:12` with
`build-essential pkg-config clang libclang-dev cmake curl ca-certificates xz-utils git
libasound2-dev libxkbcommon-dev libwayland-dev libudev-dev glslc patchelf dpkg-dev
unixodbc-dev libpcsclite-dev` (`unixodbc-dev` for the Node's SQL module, `libpcsclite-dev`
for `idn-release`), and Rust 1.99.1 (minimal profile; `scripts/install-rust.sh` runs the
installer of a named version only when its checksum is the one written there, and stops the
build while none is). The source is mounted
read-only at `/src`, cargo's home and the target folder as volumes.

**FFmpeg 8.1**, the LGPL shared build for Linux that BtbN made, pinned and checked:

```
https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-09-30-13-08/ffmpeg-n8.1.3-9-g29e619e767-linux64-lgpl-shared-8.1.tar.xz
SHA-256 d4d7b6936f492c0b866b1cb4a29a1bbae09d6a064b4ec4eb90c95bed7969535a
```

Unpacked, it is mounted at `/ffmpeg` and `FFMPEG_DIR=/ffmpeg` points the build at it. The
Vulkan headers (`vulkan/`, `vk_video/`, from `libvulkan-dev` or the Vulkan SDK) are in a
folder of their own, mounted at `/vulkan-include` (`Vulkan_INCLUDE_DIR`).

**Environment** in the container: `IDN_BUILD` (your build's tag, shown in the programs'
version line), `IDN_BUILD_DATE`, `CARGO_TARGET_DIR=/target` and

```sh
RUSTFLAGS="-C link-arg=-Wl,-rpath,\$ORIGIN/../lib:\$ORIGIN/lib -C link-arg=-Wl,--disable-new-dtags"
```

That is `DT_RPATH`, not `RUNPATH`: FFmpeg's own libraries look for each other through it
too. (`$ORIGIN/lib` is for a folder with the programs and `lib/` side by side.)

**Programs.** Each row is one program's crate and features (the same crates the full
build below makes):

| Program | Command | FFmpeg |
|---|---|---|
| `idn-node` | `cargo build --locked --release -p idn-node --features odbc --bin idn-node` | none |
| `idn-session` | `cargo build --locked --release -p idn-node --features capture --bin idn-session` | 8.1, from `lib/` |
| `idn-site-manager` | `cargo build --locked --release -p idn-site-manager --features postgres` | none |
| `idn` | `cargo build --locked --release -p idn-cli` | none |
| `idn-plugin-host` | `cargo build --locked --release -p idn-plugin-host` | none |
| `idn-aoip` | `cargo build --locked --release -p idn-aoip` | none |
| `idn-release` | `cargo build --locked --release -p idn-release` | none |
| `libidn_asio.so` | `cargo build --locked --release -p idn-asio` | none |
| `libidn_audio_plugins.so` (installed as `IDN.clap`, and as `IDN.so` inside `IDN.vst3`) | `cargo build --locked --release -p idn-audio-plugins` | none |
| `idn-codec` | `cargo build --locked --release -p idn-ffmpeg --features gpu,sound --bin idn-codec` | 8.1 |
| `idn-switcher`, `idn-display` | `cargo build --locked --release -p idn-switcher -p idn-display --features idn-ffmpeg/gpu,idn-ffmpeg/sound` | 8.1 (the switcher) |

The Node and the helper are built in runs of their own so the Node links no FFmpeg and the
helper no `libodbc`; the programs that draw on the GPU are built in a run of their own
because cargo gives every program in one run the features turned on for the others. For
the same reason `libidn_asio.so` and the audio plugin, which other programs load and which
carry no sound card code, are built one run each and left out of the others. The runs
`in-container.sh` makes:

```sh
cargo build --locked --release --workspace --exclude idn-switcher --exclude idn-display \
  --exclude idn-ffmpeg --exclude idn-plugin-kit --exclude idn-obs --exclude idn-obs-loader \
  --exclude idn-asio --exclude idn-audio-plugins \
  --features idn-site-manager/postgres
cargo build --locked --release -p idn-switcher -p idn-display -p idn-ffmpeg \
  --features idn-ffmpeg/gpu,idn-ffmpeg/sound
cargo build --locked --release -p idn-asio --lib
cargo build --locked --release -p idn-audio-plugins --lib
cargo build --locked --release -p idn-node --features odbc --bin idn-node
cargo build --locked --release -p idn-node --features capture --bin idn-session
```

(The OBS crates are left out: see section 1.) The programs are in `target/release/`; the
plug-in and driver libraries are `libidn_audio_plugins.so` and `libidn_asio.so` there.

**rclone** (Google Drive, SMB shares and other rclone remotes, for cloud backup and for
the stores on them; a folder or an S3 store needs none) is rclone's own release, not built: version `v1.76.1`,
`rclone-v1.76.1-linux-amd64.zip`, its zip checked against rclone's signed `SHA256SUMS` and
the `rclone` inside against the SHA-256 pinned in `core/idn-rclone/src/lib.rs`
(`RCLONE_VERSION` and `PINNED`, one hash per platform). The programs run no other rclone.
`linux-x86_64`:

```
61cf690cecc327eb3d9cfa0fcb2555f1a068c580ab59ae2bbd87f15ddd9c2192
```

(`linux-aarch64` is `80f1eda994a7488173c699743d6cfdb03b163ebd7ca39bb782cf0bd2bec889c0`.)
Put `rclone` in `bin/`.

**FFmpeg beside the programs.** In `lib/`: `libavcodec`, `libavformat`, `libavutil`,
`libswscale`, `libswresample`, `libavdevice` and `libavfilter` from the unpacked FFmpeg's
`lib/`, each under its soname (the file `objdump -p FILE | grep SONAME` names), and its
`LICENSE.txt` as `lib/FFmpeg-LICENSE.txt`. In `bin/`: its `ffmpeg` and `ffprobe`
(for video downloads: section 1).

**The system packages the programs need.** `dpkg-shlibdeps` over the programs and the two
libraries, with FFmpeg's libraries declared by hand (not scanned: they need only glibc
2.28, but call a few of glibc's private resolver functions, for which `dpkg-shlibdeps`
would pin glibc to the build's exact version):

```sh
mkdir -p /target/work/debian && cd /target/work
printf 'Source: idn\n\nPackage: idn\nArchitecture: amd64\n' > debian/control
printf '%s\n' 'libavcodec 62 idn' 'libavformat 62 idn' 'libavutil 60 idn' \
  'libswscale 9 idn' 'libswresample 6 idn' > debian/shlibs.local
R=/target/release
dpkg-shlibdeps -O -xidn -l/ffmpeg/lib \
  $R/idn $R/idn-node $R/idn-session $R/idn-codec $R/idn-switcher $R/idn-plugin-host \
  $R/idn-display $R/idn-aoip $R/idn-site-manager $R/idn-release \
  $R/libidn_audio_plugins.so $R/libidn_asio.so \
  | sed 's/^shlibs:Depends=//'
```

Its output is the `Depends:` list (Debian's names, with versions). The list for a build:

```
libasound2 (>= 1.1.0), libc6 (>= 2.36), libgcc-s1 (>= 4.2), libodbc2 (>= 2.3.1), libpcsclite1 (>= 1.3.0)
```

**Debug symbols.** To keep them apart, for each program and library: `objcopy
--only-keep-debug FILE FILE.debug`, `strip --strip-debug --strip-unneeded FILE`, then
`objcopy --add-gnu-debuglink=FILE.debug FILE` (run in the `.debug` file's folder).
gdb and crash readers find the symbols by that name.

## 10. The virtual camera (optional)

Only for a product that offers it: `idn-display --virtual-camera` shows a source as a webcam to
the programs of the machine. It writes to a video device of the kernel module v4l2loopback, which is
not part of IDN; nothing else needs it.

- **The module.** Debian and Ubuntu: the package `v4l2loopback-dkms` (it is built on the machine for
  each kernel, so the kernel's headers have to be there: `linux-headers-amd64` on Debian,
  `linux-headers-generic` on Ubuntu). Take it as `Suggests:` or `Recommends:`, not `Depends:`. With 0.13 or
  newer the source is only received while a program reads the camera.
- **Loading it now**, as root:

  ```sh
  modprobe v4l2loopback exclusive_caps=1 card_label="IDN Camera"
  ```

  `exclusive_caps=1`: browsers list the device as a camera only with it. `card_label`: the name they show; put your
  product's own there. (`idn-display --camera-name` and the build settings `IDN_CAMERA_NAME` and
  `IDN_CAMERA_CLSID` are for Windows: on Linux the option is refused, the settings do nothing.)
- **Loading it at each start.** Two files:

  ```sh
  echo v4l2loopback > /etc/modules-load.d/idn-camera.conf
  echo 'options v4l2loopback exclusive_caps=1 card_label="IDN Camera"' > /etc/modprobe.d/idn-camera.conf
  ```

  With the second one a plain `modprobe v4l2loopback` has the options too. They are the whole machine's: if
  another product there uses the module as well (`/etc/modprobe.d` names it already), leave its options and
  give `idn-display` the device by its path.
- **Rights.** The account that runs `idn-display` needs to write to the device (`/dev/videoN`, group
  `video`): `usermod -aG video ACCOUNT`, in force from its next sign-in or service start. A user signed in at
  the machine's own screen mostly has it without the group.
- **Secure Boot.** The kernel loads only signed modules then, and one built by DKMS is signed with a key
  of the machine's own (the machine owner key). Its public part has to be enrolled once: `mokutil --import
  FILE` (Debian: `/var/lib/dkms/mok.pub`; Ubuntu asks for a password as the package is installed and does it), then
  confirmed at the machine's screen on the next start. Until then `modprobe` says "Key was
  rejected by service".

Without the module `idn-display --virtual-camera` ends with an error that says what to install.
