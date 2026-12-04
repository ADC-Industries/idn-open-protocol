# idn-link

IDN's machine link: a machine's outbound connection to its Site Manager, over QUIC or a
WebSocket, with the token join and the outbox. The IDN Node and the IDN Site Manager both
use it. It is the one way to the Site Manager from outside its LAN. On the LAN, machines
keep the site's trust connection and need no link.

Spec: spec/extensions/idn-link.md; tokens idn-site-manager.md §SM.4.4.

## Names and ports

| | |
|---|---|
| ALPN of the link | `idn-machine/1` |
| ALPN of a token join | `idn-machine-join/1` |
| QUIC | UDP 29206 on the Site Manager (`IDN_QUIC`) |
| WebSocket | `/idn/link` on the Site Manager's HTTP port (8080 by default, `IDN_HTTP`), subprotocol `idn-machine.1` |
| Enrolment tokens | `IDNJ1-…` |

The old names (`idn-industrial/1`, `idn-industrial-join/1`, `IDNI1-`) are gone, not
aliased.

## Modules

- `tls`: TLS 1.3 with the site CA's certificates on both ends, and the ALPNs.
- `transport`: QUIC, and a WebSocket carrying IDN's own TLS with yamux streams inside.
  Both look the same above this module.
- `punch`: moving a WebSocket link to QUIC by hole punching, or to a manually forwarded
  port (idn-link.md §L.4.4).
- `token`: enrolment tokens and the token join (§L.5).
- `wire`: the messages, requests and answers that cross the link (§L.6).
- `store`: store and forward on disk. The outbox holds items until the Site Manager has
  stored them (§L.6.3).
- `config`: the Node's module settings, which the Node runs and the Site Manager pushes.
- `Value`: a named value sent up the link.

The machine always opens the link and accepts no connection from outside. A machine
joins by token with `idn-node join --token IDNJ1-…`.

## Licence

MIT OR Apache-2.0.
