# idn-test-site

A whole IDN site in a test's own process, in one call: a Site Manager, IDN Nodes joined
to it and the site's media library, each on ports the system picks, in a folder of the
site's own that is removed when the site is dropped. For tests of programs that embed
IDN's crates; nothing of it belongs in a program.

```toml
[dev-dependencies]
idn-test-site = { path = "…/media/idn-test-site" }
```

```rust
use idn_test_site::TestSite;

#[test]
fn my_program_works_in_a_site() -> std::io::Result<()> {
    let site = TestSite::builder("my-test").nodes(1).library(true).start()?; // ready
    let node = site.node(0);
    let program = idn_open_protocol::node::Node::connect_to(node.endpoint(), "my-program")?;
    let token = site.token("desk", Some(node.fingerprint()), "control")?;
    let catalog = site.library()?.catalog()?;
    // … the program under test, with `program`, `token`, `site.https_api()` …
    Ok(()) // dropped: everything stopped, the folder removed
}
```

## What `start()` waits for

It returns once the site is ready, polled every 20 ms (never a fixed sleep) up to
`ready_within` (60 s by default): the Site Manager's listeners bound; every Node in the
site, connected, listed online and its first report in (settings can be pushed to it at
once); the library answering its catalog over the site's file channel. A timeout is an
error naming what wasn't ready, with each waiting Node's status and the Site Manager's
last lines.

## The builder

| Method | Default | |
|---|---|---|
| `nodes(n)` | 1 | Nodes joined to the site (`TEST-NODE-1`, …); 0 allowed |
| `library(on)` | on | the media library, served by a member of the site of its own |
| `library_file(path, bytes)` | | a file in the library's folder before it opens |
| `https_api(on)` | on | the Site Manager's API over TLS (`https_api()`: address, certificate SHA-256 to pin) |
| `http_api(on)` | off | the link component's `/api/…` over plain HTTP on loopback (`http_api()`: address, API key) |
| `node_settings(table)` | | laid over each Node's `node.toml` (`idn_test_site::toml::Table`) |
| `site_config(f)` | | any change to `idn_site_manager::host::Config` before it starts |
| `ready_within(d)` | 60 s | how long `start()` waits |

## The site

`dir()`, `site_manager()` (the in-process `idn_site_manager::host::Handle`), `authority()`,
`discovery_address()`, `https_api()`, `http_api()`, `admin_password()` (random each
time), `admin_token()` (the built-in administrator's, for the Site Manager's own API),
`token(engine, machine, scope)` (as the administrator), `token_for(user, engine, machine,
scope)` (a host program's own user: an operator at most), `nodes()` / `node(i)`,
`member(name)` (a membership of the test's own, as a program on a site machine has),
`library()`, `library_server()`, `library_dir()`, `log()`, `stop()`.

Each Node: `name()`, `fingerprint()`, `endpoint()`, `connect(app)`, `state_dir()`,
`enrollment()`, `handle()` (the in-process `idn_node::host::Handle`).

## Kept to itself

- Every listener on port 0, its port read back: no port probed and bound again later.
- Each site in its own folder (process id, a counter and the name), never
  `target/dev-state`; removed at the end, tried again while a file is still let go of.
- The Nodes' site address set before they start, their search for sites on the network
  off (`auto_site = false`), no site clock (PTP), no auto-switch to another site; only
  their own join requests approved.
- Not on mDNS, no Voice, no MQTT TCP port, no QUIC, STUN or port mapping, no Node panels
  or local API; the environment neither read for ports nor changed.

## Not here

Separate processes (a test of the `idn-node` program starts it itself), Nodes joined over
the machine link, Voice, real sound or video.
