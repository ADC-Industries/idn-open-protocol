# IDN Data

Fetches things for the site (spec/extensions/idn-data.md, roadmap R.22). Now: **data
feeds** — a Google Sheet, a CSV, TSV, JSON or XML file or address, an RSS feed — each read
every so often and sent as the text-only source "HOST (Data: NAME)". In the switcher, a
title's data picks the feed by name and shows its rows.

- Run by the IDN Node when its setting `data.on` is on (set on the Node's API, or by the
  Site Manager), or by hand: `idn data` (`idn-data --port 29212 --no-node`).
- With the machine's IDN Node the feeds have its site's encryption. While that Node doesn't
  answer the program waits for it, says so once, sends no feed and serves no API. On a
  machine without a Node, `--no-node` (or `IDN_NODE=off`) sends the feeds unencrypted.
- An API only, no UI of its own (the embedding application is the UI): `http://127.0.0.1:29212/api/v1/` on
  that machine. A client logs in with the IDN Node's one-time token (`GET /?t=TOKEN`, the
  Node's `data_panel` request), which gives a session cookie; then `GET /api/v1/state`
  (`?after=VERSION` waits for a change) and `POST /api/v1/<command>`: `feed_add`,
  `feed_set`, `feed_remove`, `feed_read` (read now), `preview` (an address read once, to
  see its rows before adding it). The feeds are kept in `feeds.json` in the state
  directory. A read-only token sees where a feed is read from by its scheme and host alone
  (a key may be in the rest of the address).
- A Google Sheet must be shared with "anyone with the link" (or published to the web).

**Video downloads**: `formats` looks a link up (YouTube, Vimeo, most sites, or a file's
address); `download` takes 1080p (the default), best up to 4K, best available, sound only,
or one of the video's own formats; the MP4 goes to the media folder (`--media`). yt-dlp is
fetched from its GitHub releases the first time (checked against the release's checksums)
and checked weekly; an update that fails a check, or can't note in `tools/yt-dlp.signed`
that nothing older is to be taken after it, leaves the one there in use.
`--yt-dlp PROGRAM` uses the system's instead. yt-dlp joins picture
and sound with FFmpeg's programs (`ffmpeg` and `ffprobe`, beside `idn` or on the `PATH`);
nothing else needs them: the library's thumbnails, preview copies and files' details are made
by the media worker (`idn-codec` beside `idn`, a process of its own; docs/HOSTING.md,
section 6). A download is stopped over `IDN_DATA_DOWNLOAD_MAX_GB` (64; 0: no limit) and once less
than `IDN_DATA_DOWNLOAD_KEEP_FREE_GB` (2) would be free. It never reaches this machine itself,
wherever its link leads (`--local-feeds` allows it). Only download what the church has the rights to play.

**To another machine**: with the IDN Node, downloads go to the Node's media folder
(Windows: Public Videos\IDN Media; Linux: /var/lib/idn-media), and each file there can
be sent to another machine of the site (`send`); its Node keeps it in its own media
folder.

**The library**: `GET /api/v1/library`, `thumb`, `proxy` (an item's preview copy), `POST
/api/v1/upload`, and the commands `lib_item` (title, tags), `lib_move`, `lib_delete`,
`lib_trash`, `lib_restore`, `lib_previews`, `lib_folder`, `lib_folder_remove`; for downloads
also `download_cancel`, `download_forget` and `yt_dlp_update` (yt-dlp brought up to date
now). `GET /api/v1/audit`: who changed what, newest first.
The library's list holds the items whose files are here. While a restore still brings
others back, its `coming` (`{of, here, coming, owed_bytes}`) says how many are on their way;
without one there is no `coming`.
