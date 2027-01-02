// IDN display on Android: the Kotlin API over the native library (libidn_android.so).
// The device is an IDN display service with one screen (idn-display.md §D.8): an app
// hands it a Surface, it receives an IDN source and decodes H.264/HEVC in hardware
// straight to that Surface, plays the sound on the device's output, and serves the same
// display API as a desktop display box (on the network once the device is in a site).
// The app draws its own cards (not connected, identify, the logo): the events say when.

package org.idn.android

import android.content.Context
import android.graphics.Bitmap
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.view.PixelCopy
import android.view.SurfaceHolder
import android.view.SurfaceView
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.File
import java.util.concurrent.locks.ReentrantReadWriteLock
import kotlin.concurrent.read
import kotlin.concurrent.write

/** What the display starts with. */
data class IdnConfig(
    /** The device's name on the site (`Lobby left`), 1 to 64 characters. */
    val name: String,
    /** The library's own folder (keys, settings): in the app's private storage. */
    val stateDir: File,
    /** The screen's size in pixels and refresh rate. */
    val width: Int,
    val height: Int,
    val refreshHz: Double = 0.0,
    /** The media cache (files the site sends, the fallback's logo and slides); null:
     *  `stateDir/media`. */
    val cacheDir: File? = null,
    /** The hardware decoders' codecs, preferred first; null: found with
     *  [IdnDisplay.hardwareCodecs]. */
    val codecs: List<String>? = null,
    /** The site's Discovery Server (`host:port`); null: looked for on the network. */
    val discoveryServer: String? = null,
    /** The display API's port on the network (HTTPS, site tokens only); null: the
     *  library's default, IDN's display port (29223). */
    val lanPort: Int? = null,
    /** Also the open display API on this device's loopback, on this port (any app on the
     *  device could use it); null: none. */
    val localPort: Int? = null,
    /** The most the decoder is asked to take: `auto` (the sender asked for no more than
     *  the screen's size, then less, step by step, while the device can't keep up),
     *  `none` (the screen's size, whatever happens), or a fixed limit such as `2160p30`
     *  or `1080p60`. The screen's `decode_limit` setting, when the site sets one, wins.
     *  [IdnDisplay.resetDecodeLimit] forgets the steps taken. */
    val decodeLimit: String = "auto",
    /** The outbox's limit on the device, in MB: 16 to 1024; null: 64. Beyond it the
     *  oldest values go first, then the oldest messages (docs/ANDROID-OUTBOX.md). */
    val outboxMaxMb: Int? = null,
    /** How long the TV itself takes to show a picture it is given, in milliseconds (0 to
     *  500); null: 0. Android can't tell: raise it when the sound comes before the
     *  picture. */
    val screenMs: Double? = null,
    /** Whether a source whose name the site's Discovery Server doesn't have (a camera that
     *  announces itself by mDNS only) is looked for on the local network as well, and then
     *  shown without the site's encryption; null: on. `false`: only what the site's list
     *  has. A name the site has is never taken from the local network. */
    val mdnsFallback: Boolean? = null,
) {
    // (The keys are the native library's `Config` fields: a Rust test reads them here.)
    internal fun toJson(): String {
        val j = JSONObject()
            .put("name", name)
            .put("state_dir", stateDir.absolutePath)
            .put("width", width)
            .put("height", height)
            .put("refresh_hz", refreshHz)
            .put("codecs", JSONArray(codecs ?: IdnDisplay.hardwareCodecs()))
        cacheDir?.let { j.put("cache_dir", it.absolutePath) }
        discoveryServer?.let { j.put("discovery_server", it) }
        lanPort?.let { j.put("lan_port", it) }
        localPort?.let { j.put("local_port", it) }
        j.put("decode_limit", decodeLimit)
        outboxMaxMb?.let { j.put("outbox_max_mb", it) }
        screenMs?.let { j.put("screen_ms", it) }
        mdnsFallback?.let { j.put("mdns_fallback", it) }
        // The system build: an update forgets the steps the decoders took.
        j.put("fingerprint", Build.FINGERPRINT ?: "")
        return j.toString()
    }
}

/** A named value for the site (idn-link.md §L.6.2), queued with [IdnDisplay.queueValues]. */
data class IdnValue(
    /** The value's name (`lobby/visitors`); names under `health/` and `node/` are the
     *  device's own. */
    val name: String,
    /** A Number, String, Boolean, JSONObject or JSONArray. */
    val value: Any,
    /** When it was read, milliseconds since 1970; 0: now. */
    val timeMs: Long = 0,
    /** `good`, `uncertain`, `bad` or `stale`. */
    val quality: String = "good",
) {
    internal fun toJson(): JSONObject = JSONObject()
        .put("name", name)
        .put("value", value)
        .put("time_ms", timeMs)
        .put("quality", quality)
}

/**
 * A running IDN display. Start it with [start], hand it the screen's Surface with
 * [attach], give it a feed with [feed] (or let the site's display API do so), and
 * [close] it when done.
 *
 * Events come to the [Listener] on the main thread, as JSON objects with `t` (the same
 * list as docs/ANDROID.md's table and the native library's `events::EVENTS`):
 * - `show`: what to show over the picture (`feed`: nothing; `last`; `logo` with its
 *   `logo` path or none for the app's own; `black`; `slideshow` with its folder, each
 *   picture `slide_s`; `test_pattern`), `rotation` (the screen's turn, clockwise: turn
 *   the logo, slides and test pattern by it), and `reason`;
 * - `identify`: the screen's number and name (`lines`) to show large, for `seconds`;
 * - `place`: where the picture goes (`picture`, `clip`, `rotation`): lay the
 *   SurfaceView out at `picture`, clipped to `clip` (wall tiles, overscan); the decoder
 *   turns the picture itself (`rotation`), so the view is never turned;
 * - `thumbnail_wanted`: answer with [thumbnail];
 * - `status`: the screen's state (`idle`, `connecting`, `playing`, `hidden` (the feed
 *   comes, and there is no Surface for it: the app is in the background), `lost`,
 *   `fallback`), what it shows, and its figures;
 * - `site`: joining (`joined`, `left`), trust (`trust.state` as the IDN Node names it:
 *   `pending` with its `code` to show, `confirm`, `waiting`, `enrolled`, `revoked` (the
 *   site removed this device, which let go of it: join again) …), files
 *   received (`file`, `file_error`).
 *
 * Threads: any thread may call it. [joinWithCode], [joinWithToken], [askToJoin], [leave]
 * and [close] talk to the network or wait for it (seconds at worst), and [queueMessage],
 * [queueValues] and [queueFile] wait for the disk (a file while it is copied): call them
 * off the main thread.
 */
class IdnDisplay private constructor(@Volatile private var handle: Long) : AutoCloseable {

    /** Receives the display's events (on the main thread). */
    fun interface Listener {
        fun onEvent(event: JSONObject)
    }

    private val main = Handler(Looper.getMainLooper())
    /// Native calls hold it to read; [close] to write, so the native display is never
    /// freed while another thread is inside a call on it.
    private val lock = ReentrantReadWriteLock()
    @Volatile private var listener: Listener? = null
    private var pump: Thread? = null
    private var holder: SurfaceHolder? = null
    private var surfaceView: SurfaceView? = null
    private val callback = object : SurfaceHolder.Callback {
        override fun surfaceCreated(h: SurfaceHolder) {}
        override fun surfaceChanged(h: SurfaceHolder, format: Int, width: Int, height: Int) {
            withLive { nativeSetSurface(it, h.surface, width, height) }
        }
        override fun surfaceDestroyed(h: SurfaceHolder) {
            // The decoder lets go of it before Android takes it away.
            withLive { nativeSetSurface(it, null, 0, 0) }
        }
    }

    /** [block] with the native display, unless closed (then null). */
    private fun <T> withLive(block: (Long) -> T): T? =
        lock.read { handle.takeIf { it != 0L }?.let(block) }

    /** [block] with the native display; throws when closed. */
    private fun <T> withH(block: (Long) -> T): T =
        withLive(block) ?: throw IllegalStateException("IDN display closed")

    /** Events from now on go to [l] (null: none). */
    fun setListener(l: Listener?) {
        listener = l
        if (l != null && pump == null) {
            pump = Thread({
                while (true) {
                    // (A short wait: close() waits for it to let go.)
                    val ev = lock.read {
                        val h = handle
                        if (h == 0L) null else (nativeNextEvent(h, 200) ?: "")
                    } ?: break
                    if (ev.isEmpty()) continue
                    val j = try { JSONObject(ev) } catch (e: Exception) { continue }
                    main.post { listener?.onEvent(j) }
                }
            }, "idn-display-events").apply { isDaemon = true; start() }
        }
    }

    /** The screen's SurfaceView: the decoder draws on its Surface from now on. */
    fun attach(view: SurfaceView) {
        detach()
        surfaceView = view
        holder = view.holder.also {
            it.addCallback(callback)
            if (it.surface?.isValid == true) {
                val f = it.surfaceFrame
                withH { h -> nativeSetSurface(h, it.surface, f.width(), f.height()) }
            }
        }
    }

    /** No Surface any more (the decoder stops; the feed is still received). */
    fun detach() {
        holder?.removeCallback(callback)
        holder = null
        surfaceView = null
        withLive { nativeSetSurface(it, null, 0, 0) }
    }

    /** The display's mode changed (its size in pixels): the screen's size from now on.
     *  (The SurfaceView's own size is not it: the view is laid out as `place` says.) */
    fun screenSize(width: Int, height: Int) = withLive { nativeScreenSize(it, width, height) }

    /**
     * A display service command (idn-display.md §D.8.3: `feed`, `settings`, `identify`,
     * `label`, `test_pattern` …) with its body, as the network API takes it. Its answer;
     * throws [IllegalStateException] with why not.
     */
    fun command(name: String, body: JSONObject = JSONObject()): JSONObject =
        JSONObject(withH { nativeCommand(it, name, body.toString()) } ?: "{}")

    /** Forgets the steps down the decoder took under `auto`: the sender is asked for the
     *  screen's size again, and the device is judged again from there. */
    fun resetDecodeLimit() = withLive { nativeResetDecodeLimit(it) }

    /** Shows `source` (`HOST (name)`, a routing source, or `address:port`); "": nothing.
     *  Throws [IllegalStateException] as [command] does. */
    fun feed(source: String): JSONObject =
        command("feed", JSONObject().put("screen", 1).put("source", source))

    /** The screen's number and name, large, for `seconds`. Throws [IllegalStateException]
     *  as [command] does. */
    fun identify(seconds: Double = 5.0): JSONObject =
        command("identify", JSONObject().put("screen", 1).put("seconds", seconds))

    /** Joins a site with a pairing code from its Site Manager (on the same network). It
     *  returns once the code was sent: whether it was right, the `site` event's `trust`
     *  says. Throws [IllegalStateException] with why not: not six digits, no site found on
     *  the network, or the device is in a site already. Not on the main thread. */
    fun joinWithCode(code: String) = withH { nativeJoin(it, "code", code) }

    /** Joins a site with an `IDNJ1-…` join token (on the network or off-site). Throws
     *  [IllegalStateException] with why not: a bad or used token, or the Site Manager not
     *  reached (it waits up to 30 s for it). Not on the main thread. */
    fun joinWithToken(token: String) = withH { nativeJoin(it, "token", token) }

    /** Asks to join the site on this network; an administrator approves it there,
     *  comparing the code the `site` event's `trust.code` says. Throws
     *  [IllegalStateException] with why not (no site found on the network, several). Not on
     *  the main thread. */
    fun askToJoin() = withH { nativeJoin(it, "approval", "") }

    /** Leaves the site. Throws [IllegalStateException] with why not. Not on the main thread. */
    fun leave() = withH { nativeLeave(it) }

    /** `{site, service, status}`: where the device stands, the display service's
     *  state, the screen's status. */
    fun state(): JSONObject = JSONObject(withH { nativeState(it) } ?: "{}")

    /**
     * Queues a message of the app's for the Site Manager in the device's outbox
     * (docs/ANDROID-OUTBOX.md): `type` lower-case letters, digits, `.`, `-`, `_`, at most
     * 128 (not under `idn.` or `audit.`), `payload` at most 16 MiB. Its id (32 hex
     * digits) once it is on disk; throws [IllegalStateException] with why not.
     */
    fun queueMessage(type: String, payload: ByteArray): String {
        if (payload.size > MAX_PAYLOAD) {
            throw IllegalStateException("IDN outbox: payload over 16 MiB")
        }
        return withH { nativeQueueMessage(it, type, payload) } ?: throw IllegalStateException("IDN outbox: not queued")
    }

    /** [queueMessage] with a text payload (JSON, say), as UTF-8. */
    fun queueMessage(type: String, payload: String): String =
        queueMessage(type, payload.toByteArray(Charsets.UTF_8))

    /** [queueMessage] with a JSON payload. */
    fun queueMessage(type: String, payload: JSONObject): String =
        queueMessage(type, payload.toString())

    /** Queues values for the Site Manager in the outbox, as one item: its id (32 hex
     *  digits); throws [IllegalStateException] with why not. */
    fun queueValues(values: List<IdnValue>): String {
        val j = JSONArray()
        try {
            values.forEach { j.put(it.toJson()) }
        } catch (e: org.json.JSONException) {
            throw IllegalStateException("IDN outbox: ${e.message}")
        }
        return withH { nativeQueueValues(it, j.toString()) } ?: throw IllegalStateException("IDN outbox: not queued")
    }

    /**
     * Queues the file at `path` (a full path the app can read, a `File`'s absolutePath)
     * for the Site Manager, named `name`. It is copied into `stateDir` first, so it may
     * change or go afterwards; small files go inside their item, larger ones (up to
     * 16 GiB) are fetched by the Site Manager from the device. Its id (32 hex digits);
     * throws [IllegalStateException] with why not. Blocks while it is copied.
     */
    fun queueFile(name: String, path: String): String =
        withH { nativeQueueFile(it, name, path) } ?: throw IllegalStateException("IDN outbox: not queued")

    /**
     * Answers a `thumbnail_wanted` event: what the attached SurfaceView shows, `width`
     * pixels wide, as a JPEG (PixelCopy).
     */
    fun thumbnail(id: Long, width: Int) {
        val view = surfaceView
        if (view == null || view.width <= 0 || view.height <= 0 || view.holder.surface?.isValid != true) {
            withLive { nativeThumbnail(it, id, width, null, "no picture") }
            return
        }
        val w = width.coerceIn(16, view.width)
        val ht = (view.height.toLong() * w / view.width).toInt().coerceAtLeast(1)
        val bmp = Bitmap.createBitmap(w, ht, Bitmap.Config.ARGB_8888)
        val worker = HandlerThread("idn-thumbnail").apply { start() }
        try {
            PixelCopy.request(view, bmp, { result ->
                if (result == PixelCopy.SUCCESS) {
                    val out = ByteArrayOutputStream()
                    bmp.compress(Bitmap.CompressFormat.JPEG, 80, out)
                    withLive { nativeThumbnail(it, id, width, out.toByteArray(), null) }
                } else {
                    withLive { nativeThumbnail(it, id, width, null, "PixelCopy failed ($result)") }
                }
                bmp.recycle()
                worker.quitSafely()
            }, Handler(worker.looper))
        } catch (e: Exception) {
            // The Surface went between the check above and the request: answered at once
            // (the Site Manager waited for its timeout), the thread and bitmap let go.
            worker.quitSafely()
            bmp.recycle()
            withLive { nativeThumbnail(it, id, width, null, "no picture") }
        }
    }

    /** Stops everything: the feed, the site's link, the network API. Not on the main thread:
     *  it waits for them, and for a call still under way (a join by token: up to 30 s). */
    override fun close() {
        // The Surface let go on the main thread, where Android tears it down (from
        // another thread: posted there and waited for).
        if (Looper.myLooper() == Looper.getMainLooper()) {
            detach()
        } else {
            val done = java.util.concurrent.CountDownLatch(1)
            if (main.post { detach(); done.countDown() }) {
                done.await(2, java.util.concurrent.TimeUnit.SECONDS)
            }
        }
        listener = null
        // No call is inside the native display once the write lock is held.
        val h = lock.write {
            val h = handle
            handle = 0
            h
        }
        pump?.join(1000)
        pump = null
        if (h != 0L) nativeStop(h)
    }

    companion object {
        init {
            System.loadLibrary("idn_android")
        }

        /** A message's payload at most (the link's): refused here, before it is copied
         *  across. */
        private const val MAX_PAYLOAD = 16 shl 20

        /** The native library's version. */
        @JvmStatic
        fun version(): String = nativeVersion() ?: ""

        /** Starts a display. Throws [IllegalStateException] with why not. */
        @JvmStatic
        fun start(config: IdnConfig): IdnDisplay = IdnDisplay(nativeStart(config.toJson()))

        /**
         * The codecs this device decodes in hardware, preferred first (`hevc`, `h264`).
         * Software decoders don't count: they can't keep up with a feed.
         */
        @JvmStatic
        fun hardwareCodecs(): List<String> {
            val found = linkedSetOf<String>()
            val infos = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            for (want in listOf("video/hevc" to "hevc", "video/avc" to "h264")) {
                if (infos.any { !it.isEncoder && hardware(it) && it.supportedTypes.any { t -> t.equals(want.first, true) } }) {
                    found.add(want.second)
                }
            }
            return found.toList()
        }

        private fun hardware(i: MediaCodecInfo): Boolean = i.isHardwareAccelerated

        /**
         * Holds Wi-Fi multicast open (mDNS finds sources and the site): keep the lock for
         * as long as the display runs, release it after. Not needed on Ethernet.
         */
        @JvmStatic
        fun multicastLock(context: Context): WifiManager.MulticastLock {
            val wifi = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            return wifi.createMulticastLock("idn-display").apply {
                setReferenceCounted(false)
                acquire()
            }
        }

        @JvmStatic private external fun nativeVersion(): String?
        @JvmStatic private external fun nativeStart(config: String): Long
        @JvmStatic private external fun nativeStop(h: Long)
        @JvmStatic private external fun nativeSetSurface(h: Long, surface: android.view.Surface?, width: Int, height: Int)
        @JvmStatic private external fun nativeScreenSize(h: Long, width: Int, height: Int)
        @JvmStatic private external fun nativeResetDecodeLimit(h: Long)
        @JvmStatic private external fun nativeNextEvent(h: Long, timeoutMs: Int): String?
        @JvmStatic private external fun nativeCommand(h: Long, name: String, body: String): String?
        @JvmStatic private external fun nativeJoin(h: Long, how: String, value: String)
        @JvmStatic private external fun nativeLeave(h: Long)
        @JvmStatic private external fun nativeState(h: Long): String?
        @JvmStatic private external fun nativeQueueMessage(h: Long, type: String, payload: ByteArray): String?
        @JvmStatic private external fun nativeQueueValues(h: Long, values: String): String?
        @JvmStatic private external fun nativeQueueFile(h: Long, name: String, path: String): String?
        @JvmStatic private external fun nativeThumbnail(h: Long, id: Long, width: Int, jpeg: ByteArray?, error: String?)
    }
}
