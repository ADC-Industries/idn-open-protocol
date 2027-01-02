// IDN in-ear monitoring on Android: the Kotlin API over the native library
// (libidn_iem_android.so). A musician's phone takes the desk's IEM flow, mixes it by the
// musician's own mix (saved on the desk, changed from here or by the sound person) and
// plays it on the phone's output with AAudio in its low-latency mode; or the app plays
// it with its own output through render(). Spec: idn-iem.md §I.8; the C ABI's
// documentation (media/idn-iem/README.md) says the same in more detail.

package org.idn.iem

import android.content.Context
import android.net.wifi.WifiManager
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.locks.ReentrantReadWriteLock
import kotlin.concurrent.read
import kotlin.concurrent.write

/** A failed call: the C ABI's code (`IDN_IEM_…`, negative), its kind (`token_refused`,
 *  `no_mix`, `closed`, …) and why. */
class IdnIemException(val code: Int, val kind: String, message: String) : Exception(message)

/** How the flow reaches the phone. */
enum class IdnIemTransport(internal val code: Int) {
    /** Multicast when the desk sends it and it arrives, unicast otherwise. */
    AUTO(0),
    UNICAST(1),
    MULTICAST(2),
}

/** What the phone connects with. */
data class IdnIemConfig(
    /** The desk, `HOST[:PORT]` (no port: 29215 over HTTPS with a trusted certificate). */
    val desk: String,
    /** A site token for the desk: `iem:<mix>` (or several, `iem:<mix>,<mix>`), `read`. */
    val token: String,
    /** The mix to play; null: the token's (its first of several). */
    val mix: String? = null,
    val transport: IdnIemTransport = IdnIemTransport.AUTO,
    /** A certificate to pin, DER: the site CA's (then give [machine] too) or the desk's. */
    val caDer: ByteArray? = null,
    /** Or the desk's certificate's SHA-256 fingerprint, hex. */
    val caSha256: String? = null,
    /**
     * With the site CA pinned: the fingerprint of the desk's machine, hex, as the site lists
     * it. Null: any machine of the site is taken for the desk, and sent the token.
     */
    val machine: String? = null,
    /**
     * Without a certificate, plain HTTP to another machine too. Unsafe: the token and the
     * session's keys cross the network in clear. For a network of your own under test, or a
     * tunnel that encrypts; else a desk that isn't this machine is refused.
     */
    val plain: Boolean = false,
    /**
     * What is allowed for the network in the first seconds (ms), a frame of 5 ms counted in.
     * After them it is learned. Null: the library's (15).
     */
    val bufferMs: Double? = null,
    /**
     * How long the network is waited for: "auto", as learned; "ceiling", the same but never
     * longer than [netWaitMs]; "fixed", always exactly [netWaitMs]. What comes later is
     * covered. Null: the library's ("ceiling").
     */
    val netWait: String? = null,
    /** The figure for [netWait] "ceiling" and "fixed" (ms, 0 to 1000); null: 95. */
    val netWaitMs: Int? = null,
    /** How long a connect may take in all (ms); null: 5 s. */
    val connectTimeoutMs: Long? = null,
    /**
     * How much of the wait for the network is waited on top, percent (0 to 50), never less
     * than 0.3 ms: a
     * packet a little later than was learned is still heard. Null: the library's (5).
     */
    val netSafetyPct: Int? = null,
) {
    // (The keys are the native library's `Config` fields: a Rust test reads them here.)
    internal fun toJson(): String {
        val j = JSONObject()
            .put("desk", desk)
            .put("token", token)
            .put("transport", transport.name.lowercase())
        mix?.let { j.put("mix", it) }
        caSha256?.let { j.put("ca_sha256", it) }
        machine?.let { j.put("machine", it) }
        if (plain) j.put("plain", true)
        bufferMs?.let { j.put("buffer_ms", it) }
        netWait?.let { j.put("net_wait", it) }
        netWaitMs?.let { j.put("net_wait_ms", it) }
        netSafetyPct?.let { j.put("net_safety_pct", it) }
        connectTimeoutMs?.let { j.put("connect_timeout_ms", it) }
        return j.toString()
    }
}

/** One of the mixes the phone may play. */
data class IdnIemMix(val id: String, val name: String)

/**
 * A musician's mix on this phone. [connect] blocks (up to the connect timeout): call it
 * off the main thread. Every method is safe from any thread; after [close] they throw
 * an [IdnIemException] of kind `closed`.
 */
class IdnIem private constructor(
    private var handle: Long,
    private val multicastLock: WifiManager.MulticastLock?,
) : AutoCloseable {
    // (Calls hold it to read; close() to write: the handle is never freed under a call.)
    private val lock = ReentrantReadWriteLock()
    @Volatile private var listener: ((JSONObject) -> Unit)? = null
    @Volatile private var events: Thread? = null

    companion object {
        init {
            System.loadLibrary("idn_iem_android")
        }

        /** The library's version. */
        @JvmStatic fun version(): String = nativeVersion() ?: ""

        /**
         * Connects to the desk and starts the session. With a [context], a Wi-Fi
         * multicast lock is held while connected (multicast needs it on Android; the app
         * then needs `CHANGE_WIFI_MULTICAST_STATE`, which the library's manifest adds).
         */
        @JvmStatic
        @JvmOverloads
        fun connect(config: IdnIemConfig, context: Context? = null): IdnIem {
            val lock = context?.let {
                val wifi = it.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager?
                wifi?.createMulticastLock("idn-iem")?.apply {
                    setReferenceCounted(false)
                    acquire()
                }
            }
            try {
                return IdnIem(nativeConnect(config.toJson(), config.caDer), lock)
            } catch (e: Throwable) {
                lock?.release()
                throw e
            }
        }

        @JvmStatic private external fun nativeVersion(): String?
        @JvmStatic private external fun nativeConnect(config: String, caDer: ByteArray?): Long
        @JvmStatic private external fun nativeFree(h: Long)
        @JvmStatic private external fun nativePlay(h: Long)
        @JvmStatic private external fun nativeStopPlaying(h: Long)
        @JvmStatic private external fun nativeRender(h: Long, buf: FloatArray, frames: Int): Int
        @JvmStatic private external fun nativeMix(h: Long): String?
        @JvmStatic private external fun nativeMixes(h: Long): String?
        @JvmStatic private external fun nativeChannels(h: Long): String?
        @JvmStatic private external fun nativeStatus(h: Long): String?
        @JvmStatic private external fun nativeMeters(h: Long): String?
        @JvmStatic private external fun nativeSetLevel(h: Long, ch: Int, db: Float)
        @JvmStatic private external fun nativeSetPan(h: Long, ch: Int, pan: Float)
        @JvmStatic private external fun nativeSetMute(h: Long, ch: Int, on: Boolean)
        @JvmStatic private external fun nativeSetSolo(h: Long, ch: Int, on: Boolean)
        @JvmStatic private external fun nativeSetInMix(h: Long, ch: Int, on: Boolean)
        @JvmStatic private external fun nativeSetMaster(h: Long, db: Float)
        @JvmStatic private external fun nativeSetMix(h: Long, id: String)
        @JvmStatic private external fun nativeSetMeters(h: Long, on: Boolean)
        @JvmStatic private external fun nativeSetToken(h: Long, token: String)
        @JvmStatic private external fun nativeSetTransport(h: Long, transport: Int)
        @JvmStatic private external fun nativeSetOutputLatencyMs(h: Long, ms: Float)
        @JvmStatic private external fun nativeNextEvent(h: Long, timeoutMs: Int): String?
    }

    private fun <T> call(f: (Long) -> T): T = lock.read {
        if (handle == 0L) throw IdnIemException(-18, "closed", "closed")
        f(handle)
    }

    /** Plays the mix on the phone's output (AAudio, low latency) until [stopPlaying].
     *  Throws an [IdnIemException] of kind `output` when there is none to open. */
    fun play() = call { nativePlay(it) }

    fun stopPlaying() = call { nativeStopPlaying(it) }

    /**
     * For an app with its own audio output instead of [play]: fills [buf] with [frames]
     * frames of the mix, stereo interleaved float at 48 kHz, from the output's callback, at
     * its pace: what is heard [setOutputLatencyMs] from now. Returns the frames written.
     */
    fun render(buf: FloatArray, frames: Int = buf.size / 2): Int = call { nativeRender(it, buf, frames) }

    /** The mix as played (`{"id","name","master_db","channels":{…},"talkback"?}`), or
     *  null before the desk's state came. */
    fun mix(): JSONObject? = call { nativeMix(it) }?.let { JSONObject(it) }

    /** The mixes it may play: its token's, or every mix for a `read` token. */
    fun mixes(): List<IdnIemMix> {
        val a = JSONArray(call { nativeMixes(it) } ?: "[]")
        return (0 until a.length()).map {
            val m = a.getJSONObject(it)
            IdnIemMix(m.getString("id"), m.optString("name", m.getString("id")))
        }
    }

    /** Plays another of [mixes] at once, without reconnecting. */
    fun setMix(id: String) = call { nativeSetMix(it, id) }

    /** The flow's channels: `[{"id","name","color","pair","side","talkback"?}]`. */
    fun channels(): JSONArray = JSONArray(call { nativeChannels(it) } ?: "[]")

    /** How it goes: connected, transport, buffer_ms, loss_pct, latency_ms, playing, … While
     *  the phone's sound output is lost, `error` says why (`playing` stays true: it is
     *  opened again as soon as it can be). `clock` is `"not_believed"` while the desk's
     *  clock can't be right (`clock_off_ms`: how old its times are, less than 0: ahead;
     *  `way_or_clock_ms`, if there: it may be a network slower than that instead).
     *  `output` is what the phone gave [play] for its sound, null while there is none:
     *  `{"sharing": "exclusive" | "shared", "performance": "low_latency" | "none" |
     *  "power_saving", "slow", "burst_frames", "burst_ms", "buffer_ms"}`. `slow` true: this
     *  phone has no low-latency sound output, worth telling the musician. */
    fun status(): JSONObject = JSONObject(call { nativeStatus(it) } ?: "{}")

    /** The desk's and the phone's own meters (on after [setMeters]`(true)`). */
    fun meters(): JSONObject = JSONObject(call { nativeMeters(it) } ?: "{}")

    fun setMeters(on: Boolean) = call { nativeSetMeters(it, on) }

    /** A channel's level, dB (−144 off … +10): heard at once, saved on the desk. */
    fun setLevel(channel: Int, db: Float) = call { nativeSetLevel(it, channel, db) }

    /** A channel's pan, −1 left … +1 right (a pair's balance). */
    fun setPan(channel: Int, pan: Float) = call { nativeSetPan(it, channel, pan) }

    fun setMute(channel: Int, on: Boolean) = call { nativeSetMute(it, channel, on) }

    fun setSolo(channel: Int, on: Boolean) = call { nativeSetSolo(it, channel, on) }

    /** A channel into the mix (at 0 dB, centre) or out of it. */
    fun setInMix(channel: Int, on: Boolean) = call { nativeSetInMix(it, channel, on) }

    /** The mix's master level, dB. */
    fun setMaster(db: Float) = call { nativeSetMaster(it, db) }

    /** A new token, before the old one expires. */
    fun setToken(token: String) = call { nativeSetToken(it, token) }

    fun setTransport(t: IdnIemTransport) = call { nativeSetTransport(it, t.code) }

    /** With [render]: how long after a call what it fills is heard (ms). Said before the first
     *  call, and again when it changes; counted in the status's latency. */
    fun setOutputLatencyMs(ms: Float) = call { nativeSetOutputLatencyMs(it, ms) }

    /**
     * Events as they happen (`{"type": "connected" | "disconnected" | "transport" |
     * "push_connected" | "push_disconnected" | "mix_changed" | "channels_changed" |
     * "error", …}`; their fields: media/idn-iem/README.md, "Events"), on a thread of the
     * library's; null: none.
     */
    fun setListener(l: ((JSONObject) -> Unit)?) {
        listener = l
        if (l != null && events == null) {
            synchronized(this) {
                if (events == null) {
                    events = Thread({ eventLoop() }, "idn-iem-events").apply {
                        isDaemon = true
                        start()
                    }
                }
            }
        }
    }

    private fun eventLoop() {
        while (true) {
            val e = lock.read {
                if (handle == 0L) return
                nativeNextEvent(handle, 200)
            } ?: continue
            try {
                listener?.invoke(JSONObject(e))
            } catch (_: Exception) {
                // (The app's listener failing doesn't end the events.)
            }
        }
    }

    /** Stops the sound and ends the session. */
    override fun close() {
        lock.write {
            if (handle != 0L) {
                nativeFree(handle)
                handle = 0L
            }
        }
        val t = events
        if (t != null && t != Thread.currentThread()) t.join(1000)
        multicastLock?.let { if (it.isHeld) it.release() }
    }
}
