// Talkback from a musician's phone through the site's IDN Voice server (idn-iem.md
// §I.8.5): the phone signs in with a site token (audience app:voice) and talks in a
// Voice talkback channel, which reaches the desk as an ordinary input. Push-to-talk
// opens the phone's microphone with AAudio (low latency; the app needs RECORD_AUDIO,
// granted by the user) or takes the app's own samples through feed().

package org.idn.iem

import org.json.JSONObject
import java.util.concurrent.locks.ReentrantReadWriteLock
import kotlin.concurrent.read
import kotlin.concurrent.write

/**
 * A talkback session. [connect] returns at once (it signs in in the background: the
 * events say when it may talk). Every method is safe from any thread.
 */
class IdnIemTalkback private constructor(private var handle: Long) : AutoCloseable {
    private val lock = ReentrantReadWriteLock()
    @Volatile private var listener: ((JSONObject) -> Unit)? = null
    @Volatile private var events: Thread? = null

    companion object {
        init {
            System.loadLibrary("idn_iem_android")
        }

        /**
         * [voice]: the Site Manager's `GET /api/v1/voice` answer; [token]: a site token
         * for `app:voice`; [channel]: the talkback channel's name (null: the site's only
         * one); [password]: a password channel's.
         */
        @JvmStatic
        @JvmOverloads
        fun connect(
            voice: JSONObject,
            token: String,
            channel: String? = null,
            password: String? = null,
            app: String? = null,
            version: String? = null,
        ): IdnIemTalkback {
            val j = JSONObject().put("voice", voice).put("token", token)
            channel?.let { j.put("channel", it) }
            password?.let { j.put("password", it) }
            app?.let { j.put("app", it) }
            version?.let { j.put("version", it) }
            return IdnIemTalkback(nativeConnect(j.toString()))
        }

        @JvmStatic private external fun nativeConnect(config: String): Long
        @JvmStatic private external fun nativeFree(h: Long)
        @JvmStatic private external fun nativePress(h: Long)
        @JvmStatic private external fun nativeRelease(h: Long)
        @JvmStatic private external fun nativeTalkStart(h: Long)
        @JvmStatic private external fun nativeTalkStop(h: Long)
        @JvmStatic private external fun nativeMicStart(h: Long)
        @JvmStatic private external fun nativeMicStop(h: Long)
        @JvmStatic private external fun nativeFeed(h: Long, pcm: FloatArray, frames: Int, rate: Int, channels: Int)
        @JvmStatic private external fun nativeStatus(h: Long): String?
        @JvmStatic private external fun nativeNextEvent(h: Long, timeoutMs: Int): String?
    }

    private fun <T> call(f: (Long) -> T): T = lock.read {
        if (handle == 0L) throw IdnIemException(-18, "closed", "closed")
        f(handle)
    }

    /**
     * Push-to-talk pressed: the microphone opens and the talk starts.
     *
     * Throws an [IdnIemException] when it can't (catch it: in a touch listener it would end
     * the app): kind `microphone` (not opened: `RECORD_AUDIO` not granted, or taken),
     * `not_allowed` (this user may not talk there), `closed`. The microphone is not left
     * open then.
     */
    fun press() = call { nativePress(it) }

    /** Push-to-talk released: the talk ends and the microphone is let go. Call it for
     *  `ACTION_CANCEL` as for `ACTION_UP`, or the microphone stays open. Throws only when
     *  closed. */
    fun release() = call { nativeRelease(it) }

    /** With the app's own microphone: the talk started and ended around [feed]. Throws an
     *  [IdnIemException] of kind `not_allowed` or `closed`. */
    fun talkStart() = call { nativeTalkStart(it) }

    fun talkStop() = call { nativeTalkStop(it) }

    /** The library's microphone on or off, apart from the talk. Throws an
     *  [IdnIemException] of kind `microphone` (not opened) or `closed`. */
    fun micStart() = call { nativeMicStart(it) }

    fun micStop() = call { nativeMicStop(it) }

    /** The app's own microphone samples ([frames] frames of [channels] interleaved at
     *  [rate]): sent while talking. */
    fun feed(pcm: FloatArray, frames: Int, rate: Int, channels: Int = 1) =
        call { nativeFeed(it, pcm, frames, rate, channels) }

    /** `{"connected","transport","channel","joined","may_talk","talking",…}` */
    fun status(): JSONObject = JSONObject(call { nativeStatus(it) } ?: "{}")

    /** Events (`{"type": "connected" | "ready" | "talking" | "refused" | "lost" |
     *  "closed" | "error" | "mic", …}`) on a thread of the library's; null: none. `mic`:
     *  the library's microphone was lost and can't be opened again (`on` false, `why`), or
     *  is back or was let go meanwhile (`on` true). */
    fun setListener(l: ((JSONObject) -> Unit)?) {
        listener = l
        if (l != null && events == null) {
            synchronized(this) {
                if (events == null) {
                    events = Thread({ eventLoop() }, "idn-iem-talkback-events").apply {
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

    /** Signs off and lets the microphone go. */
    override fun close() {
        lock.write {
            if (handle != 0L) {
                nativeFree(handle)
                handle = 0L
            }
        }
        val t = events
        if (t != null && t != Thread.currentThread()) t.join(1000)
    }
}
