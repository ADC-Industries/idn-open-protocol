# The outbox on an Android device

Every machine in a site has an outbox: a queue on its own storage for what it sends to
the Site Manager (messages, values, files), kept until the Site Manager has stored each
item. A tablet that loses Wi-Fi keeps what it queued and sends it when the link is back.
This page says what the outbox guarantees, what the Android display library
(`idn-android-VER-TAG.aar`, `docs/ANDROID.md`) does with it, and how your app queues its
own items in it. The protocol: spec `idn-link.md` §L.6.

## What it guarantees

- **On disk first.** An item is written to the outbox before the call that queues it
  returns its id (128 bits, as hex). A crash or a power cut after that loses nothing.
- **Kept until stored.** It leaves the outbox only when the Site Manager answers that it
  has stored it in its inbox (or refused it for good, below). Each hop keeps what it took:
  the Site Manager keeps the item until the application behind it has it
  (`idn-site-manager.md` §SM.6; a sidecar's stream: `idn-site-manager-sidecar.md` §SC.3).
- **In order.** Items go in the order they were queued, in batches of up to 64 items or
  4 MiB, one batch at a time; the Site Manager stores them in that order.
- **At least once.** A batch cut short is sent again. The Site Manager drops repeats by
  id (for 24 h); the application deduplicates by the same id.
- **Never dropped by age.** The device's clock may jump; only the size limit removes
  anything (below).

## On Android today

The display library starts the device's link with an outbox when `IdnDisplay.start` runs.
It queues the device's own health values (CPU, memory, temperatures) there once a minute
while the device is in a site, and your app queues its own messages, values and files in
the same outbox, as a desktop program does through the IDN Node's local API (`POST
/messages`, `/values`, `/files`, `idn-node.md` §N.46). Each call returns the item's id
(32 hex digits) once the item is on disk, or throws `IllegalStateException` with why not:
a bad type or name, a payload over the limit, the display closed, the outbox or the disk
failing. They wait for the disk (a file while it is copied): call them off the main
thread.

In order:

1. `IdnDisplay.start(IdnConfig(stateDir = …, outboxMaxMb = …))`. The outbox is the file
   `stateDir/site/outbox.redb`, beside the device's key and its site; `outboxMaxMb` is its
   limit (below). Keep `stateDir` in your app's private storage and never clear it while
   the device is in a site: what waits is in there.
2. Join (`joinWithToken`, `joinWithCode`, `askToJoin`; `docs/ANDROID.md`, "Joining a
   site"). Items are sent only to the site the device is in; what your app queues before
   it joins waits for that site.
3. Queue your items:
   - `idn.queueMessage(type, payload)`: a message; `payload` a `ByteArray`, a `String`
     (sent as UTF-8) or a `JSONObject`. Types under `idn.` (the protocol's) and `audit.`
     (the device's own records) are refused.
   - `idn.queueValues(listOf(IdnValue(name, value, timeMs, quality)))`: values, as one
     item. `value` is a number, a string, a boolean, a `JSONObject` or a `JSONArray`;
     `timeMs` 0 (the default) is now; `quality` `good` (the default), `uncertain`, `bad`
     or `stale`. Names under `health/` and `node/` are the device's own and refused.
   - `idn.queueFile(name, path)`: the file at `path` (a full path your app can read, such
     as a `File`'s `absolutePath`; copy a `content://` document to your app's storage
     first), named `name` at the Site Manager. It is copied under `stateDir/site/files/`
     first, so it may change or go afterwards. A file of 64 KiB or less goes inside its
     item; a larger one is queued as an offer, and the Site Manager fetches the copy from
     the device once the link is up (resumed after drops; the copy is deleted once it has
     it, `idn-link.md` §L.9.2).
4. Read `idn.state()`: under `site.link`, `queued` (items waiting), `queued_bytes`,
   `limit_bytes`, `dropped` (items removed over the limit), `connected`,
   `enrolled` and `last_error`. Show "waiting to send" from `queued` while `connected` is
   false.
5. `idn.close()` when the app stops. What waits stays in the file for the next start.

```kotlin
// Off the main thread.
val id = idn.queueMessage("lobby.visitor", JSONObject().put("door", "north"))
idn.queueValues(listOf(IdnValue("lobby/visitors", 42), IdnValue("lobby/door", "open")))
idn.queueFile("visitors.csv", File(filesDir, "visitors.csv").absolutePath)
```

## Offline and back

- **Offline:** items wait in the outbox. The link tries again by itself, after 1 s and
  then up to every 30 s; nothing to do in your app.
- **Back:** the outbox is sent from its oldest item, batch by batch. The Site Manager
  answers each item:
  - stored, or a repeat it already has: the item leaves the outbox;
  - can't store it now: that item and the rest stay, and are sent again later;
  - refused for good: the item is dropped and logged, so one bad item can't hold up the
    queue.
- **Another site:** leaving the site, or joining another, deletes what waits: it was
  for the site it was queued under. Items queued while the device is in no site go to
  the next one.
- **The application's answer** doesn't come back to the device. An application that
  rejects an item makes it a dead letter at the Site Manager (`idn-site-manager-sidecar.md`
  §SC.3.2); the device has already let it go.

## Limits

| What | Limit | Set by |
|---|---|---|
| The outbox on the device | 64 MB by default; beyond it the oldest values go first, then the oldest messages, down to 1/32 below the limit, counted in `dropped` | `IdnConfig.outboxMaxMb`, 16 to 1024 (a desktop Node's is `[outbox] max_mb`, 1 GB by default, at least 16) |
| One item's payload | 16 MiB (a message, the values of one call, a file of 64 KiB or less inside its item) | the protocol |
| One file offered | 16 GiB; `stateDir/site/files/` (the copies waiting and the files the site sent) 50 GiB in all: a new file beyond it is refused, nothing is deleted for room | the library |
| An item's type | lower-case letters, digits, `.`, `-`, `_`; at most 128; `idn.` is the protocol's | the protocol |
| One machine's items in the Site Manager's inbox | 100 000 items or 512 MiB; past either, its oldest become dead letters (an `inbox_full` event) | `IDN_INBOX_MAX_ITEMS`, `IDN_INBOX_MAX_MB` at the Site Manager |
| Repeats dropped by id | 24 h | the Site Manager |

## Not yet

- **The in-ear monitoring library** (`docs/ANDROID-IEM.md`) has no link and no outbox.
