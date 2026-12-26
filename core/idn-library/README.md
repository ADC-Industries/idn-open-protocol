# idn-library

The site's media library: an index over a folder of files, served to the site's machines
over IDN's channel, and the client with its cache.

Spec: spec/extensions/idn-extensions.md §E.12. For users of the crate: docs/MEDIA-API.md and
docs/HOSTING.md ("A library's archive tier").

- Hosting: `server::LibraryServer::open(folder, name)`, then `serve(member)`; `close()` at the
  end. The index lies in the folder's `.library/`.
- Asking: `Library::find(member, timeout)` (`find_named`, `find_on`, `list`), over the
  machine link `node.link().library(timeout)`.
- Items kept on a machine: `cache::Cache`.

## Modules

- `index`: the items, their ids, the snapshot and journal, folders indexed from elsewhere and
  the index kept on a share.
- `server`, `kinds`: the requests over the channel, who may make them, and the work beside
  them.
- `copies` (private): files copied between disks with the index free meanwhile.
- `archive`: the tier that keeps items' bytes in a storage location.
- `sets`, `links`, `merge`, `replace`: what groups, joins and replaces items.
- `recording`, `play`, `transcripts`, `proxy`: recordings and what is made from them.
- `cache`, `stream`: a client's copies, and files read as they are asked for.
