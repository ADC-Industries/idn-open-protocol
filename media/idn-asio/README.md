# idn-asio

IDN as an ASIO driver on Windows, and on Linux for cwASIO hosts
(spec/extensions/idn-node.md §N.14): "IDN" in any ASIO program's list of drivers (Reaper,
Cubase, Ableton Live, vMix, …), with no sound card and no kernel driver.

- The program's **outputs** are an IDN source named after the program, `HOST (Reaper)`:
  route them anywhere in the IDN Site Manager's routing matrix (or `idn route`).
- Its **inputs** are a routable receiver of the same name on this machine's IDN Node:
  whatever is routed to it plays there, by its place on the sample timeline, each transmitter
  at a delay of its own.
- Both come with the **Node**. While it doesn't answer, the program runs with silent inputs and
  its outputs are not on the network (nothing is sent unencrypted; a line in the log says so);
  they join by themselves once it answers, also while the program plays. On a machine without
  a Node, set `IDN_NODE=off` in the program's environment: outputs only, unencrypted.
- 16 inputs and 16 outputs by default (up to 64 each), 44.1, 48 and 96 kHz, 32-bit
  float, buffers of 32 to 2048 frames (preferred 256). The driver's own high-priority
  thread is the clock.

Settings, all optional, in `%LOCALAPPDATA%\idn-open-protocol\asio.json`:

```json
{ "inputs": 8, "outputs": 32, "name": "Studio A", "latency_ms": 10 }
```

`name` defaults to the program's name; `latency_ms` is the inputs' delay (below; default:
found by itself). The program's ASIO settings button opens nothing (IDN has no pages).

Routed sound is played by its place on the sample timeline (sound that says no place has its
samples counted here). The delay is counted from the moment a sample was taken at
its source to the moment the program is given it, the program's own buffer included:

- none set: what the way needs, found and kept by itself;
- `latency_ms` in `asio.json`: exactly that (0: the lowest there can be). Set shorter than the
  way and the program's buffer need, the sound that comes too late is missing; the route's
  `playout` in the Node's status says so (`too_short`);
- the receiver's delay set in the Site Manager goes before both.

The input latency the program is told is the longest delay that plays (its buffer and
`latency_ms`, 10 without one, until something does).

## Install

The application that carries IDN installs `idn_asio.dll` beside IDN's programs and
registers it (docs/WINDOWS-COMPONENTS.md section 8). By hand, as administrator:
`regsvr32 idn_asio.dll` (and `regsvr32 /u idn_asio.dll` to remove it).

More instances (spec/extensions/asio-interface.md §A.6) on Windows: from a terminal
opened as administrator, `idn asio register "IDN 2"` adds the key
`HKLM\SOFTWARE\ASIO\IDN 2` with IDN's class id; `idn asio unregister "IDN 2"` takes it
off (`--all`: every name of IDN's driver, "IDN" too). Hosts that name the
instance (cwASIO's `kcwASIOsetInstanceName`) get its settings and source; others get the
default instance under any name. `regsvr32 /u` (uninstalling) takes off every name.

On Linux (cwASIO's conventions, spec/extensions/asio-interface.md §A.5) the driver is
`libidn_asio.so`, for any cwASIO host. The carrying package installs it in
`/usr/lib/cwASIO/` and lists it as "IDN" in `/etc/cwASIO` (docs/LINUX-COMPONENTS.md). By
hand:

```sh
sudo idn asio register            # as "IDN"
sudo idn asio register "IDN 2"    # another instance (§A.6)
idn asio list
sudo idn asio unregister --all    # every listing of IDN's driver
```

The settings file is the same `asio.json`, in `~/.local/state/idn-open-protocol` (or
`$XDG_STATE_HOME/idn-open-protocol`); the host's settings button opens nothing. Each
instance other than "IDN" has its own settings under `"instances"`, and its own source
on the network (`PROGRAM NAME`):

```json
{ "inputs": 16, "outputs": 16, "instances": { "IDN 2": { "outputs": 4 } } }
```

## Build

All Rust: the driver object and its class factory (`src/object.rs`) on IDN's own ASIO
interface definitions (`core/idn-asio-abi`, written from cwASIO's MIT headers;
spec/extensions/asio-interface.md). No Steinberg SDK and no C++: build for
`x86_64-pc-windows-gnu`; the DLL needs only Windows' own DLLs. On Linux the same object
is built with cwASIO's entry points (`src/linux.rs`) instead of COM's. Its tests run the
driver with a stand-in program (`tests/driver.rs`), as a cwASIO host sees it
(`tests/linux_cwasio.rs`), and through a Node's routing
(`media/idn-node/tests/routing.rs`).

ASIO is a trademark and software of Steinberg Media Technologies GmbH.
