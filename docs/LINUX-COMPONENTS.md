# IDN components on Linux: a guide for packages that carry them

IDN ships no package of its own (no `.deb`, no repository). An application that uses IDN
puts IDN's programs into its own package and sets them up as this guide says. The Windows
counterpart, with the reasons behind most of the steps, is
[WINDOWS-COMPONENTS.md](WINDOWS-COMPONENTS.md).

Spec: spec/extensions/idn-node.md §N.2, §N.2.1, §N.12, §N.47.4 (actions and polkit);
idn-site-manager.md §SM.2.

## 1. What a release gives you

`idn-linux-x64-VER-TAG.zip` (debug symbols apart: `idn-linux-x64-VER-TAG-symbols.zip`),
listed in the release's `SHA256SUMS`. Built on Debian 12 (glibc 2.36), so the programs run
on Debian 12, Ubuntu 24.04 and 26.04 and later. Unpacked:

```
idn-linux-x64-VER-TAG/
  bin/        idn  idn-node  idn-session  idn-codec  idn-switcher  idn-display
              idn-plugin-host  idn-aoip  idn-site-manager
              idn-release (signs your releases, section 6: a build-machine tool)
              rclone (v1.76.1 as released, MIT: cloud backup; the programs run only
              this exact file, checked by its SHA-256)
              ffmpeg  ffprobe (FFmpeg 8.1's programs: `idn`'s library probes files and
              makes thumbnails and preview copies with them)
  lib/        FFmpeg 8.1's libraries (BtbN's LGPL build), under their sonames
  plugins/    clap/IDN.clap
              vst3/IDN.vst3/Contents/x86_64-linux/IDN.so
              cwASIO/libidn_asio.so
  share/      idn-site-manager.service, idn-site-manager.env (samples),
              idn-session.desktop (the helper's autostart entry),
              50-idn-node.rules (the polkit rule, for reading; the Node writes its own)
  docs/       this guide, WINDOWS-COMPONENTS.md, the programs' read-mes
  DEPENDS.txt the Debian package names the programs need (dpkg-shlibdeps)
  LICENSE-MIT  LICENSE-APACHE  NOTICE  BUILD.txt
```

Install `bin/` and `lib/` side by side (e.g. `/usr/lib/<product>/idn/bin` and
`/usr/lib/<product>/idn/lib`): the programs look for FFmpeg in `$ORIGIN/../lib` first.
Links from `/usr/bin` are fine. Your package's `Depends:` should carry `DEPENDS.txt`'s
list and `systemd`. Among them: `libodbc2` (unixODBC) for `idn-node`, whose SQL module
connects through ODBC (the database's own ODBC driver is the site's to install), and
`libpcsclite1` for `idn-release` alone (a package without `idn-release` may leave it
out; signing with a YubiKey also needs the `pcscd` service on that machine). The names are Debian 12's: in a
`.deb`'s `Depends:` they hold on Ubuntu 24.04 and later too (`libasound2` is provided by
`libasound2t64` there), but a script that runs `apt-get install` by name needs the
`t64` name on those releases.

`idn-session` and `idn-codec` load FFmpeg from `lib/`: the helper's remote support
captures the user's real screen with it (FFmpeg's `x11grab`: an X11 session).
`idn` runs `bin/ffmpeg` and `bin/ffprobe` for its media library (the folder beside it
first, then the `PATH`): without them, files are listed without their details,
thumbnails or preview copies, and are looked at again once the programs are there.
`idn-node` itself needs no FFmpeg.

No OBS plugin is in the release: an application that offers one builds it on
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

It writes and enables everything the Node needs, pointing at the program as it was run:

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
Node starts on its defaults). A `node.xml` from an earlier build is not read.

## 3. The per-user helper, `idn-session`

At every log-in, from `/etc/xdg/autostart/idn-session.desktop` (`share/` has it; set
`Exec=` to your path). No window, no icon. It runs the session's services, answers the
API's lists and shows notices with `notify-send`. One runs per session: a second waits
while the first runs. A user can turn it off for themselves (`idn session --no-autostart`).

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

Each answers with an exit code and one line. The SQL module's ODBC needs unixODBC
(`libodbc2`, in `DEPENDS.txt`; the release's `idn-node` is built with the `odbc`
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
stopping `idn-node.service` ends it: hand the install to something of your own outside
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
