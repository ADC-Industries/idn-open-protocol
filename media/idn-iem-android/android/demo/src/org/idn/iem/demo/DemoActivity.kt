// The IDN in-ear monitoring library's test app: connects to a desk, plays the mix on
// the device's output, shows and logs how it goes once a second, and switches mixes.
// Not a product. Driven from adb:
//
//   adb shell am start -n org.idn.iem.demo/.DemoActivity \
//     --es desk 10.0.2.2:29215 --es token idn1.… [--es mix drums] \
//     [--es ca_sha256 HEX] [--es transport unicast]
//   adb shell am start -n org.idn.iem.demo/.DemoActivity --es set_mix keys
//   adb shell am start -n org.idn.iem.demo/.DemoActivity --ez close true
//   adb logcat -s idn-iem-demo
//
// Each second it logs `status {json}` (the library's status); events as
// `event {json}`; failures as `error kind: message`.

package org.idn.iem.demo

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.widget.LinearLayout
import android.widget.TextView
import org.idn.iem.IdnIem
import org.idn.iem.IdnIemConfig
import org.idn.iem.IdnIemException
import org.idn.iem.IdnIemTransport

class DemoActivity : Activity() {
    private val tag = "idn-iem-demo"
    private val main = Handler(Looper.getMainLooper())
    @Volatile private var iem: IdnIem? = null
    private lateinit var text: TextView

    override fun onCreate(saved: Bundle?) {
        super.onCreate(saved)
        text = TextView(this).apply { textSize = 16f }
        setContentView(LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            addView(text)
        })
        handle(intent)
        tick()
    }

    override fun onNewIntent(i: Intent) {
        super.onNewIntent(i)
        handle(i)
    }

    private fun handle(i: Intent) {
        if (i.getBooleanExtra("close", false)) {
            Thread { close() }.start()
            return
        }
        i.getStringExtra("set_mix")?.let { id ->
            Thread {
                try {
                    iem?.setMix(id)
                    Log.i(tag, "set_mix $id")
                } catch (e: IdnIemException) {
                    Log.w(tag, "error ${e.kind}: ${e.message}")
                }
            }.start()
        }
        val desk = i.getStringExtra("desk") ?: return
        val cfg = IdnIemConfig(
            desk = desk,
            token = i.getStringExtra("token") ?: "",
            mix = i.getStringExtra("mix"),
            caSha256 = i.getStringExtra("ca_sha256"),
            transport = when (i.getStringExtra("transport")) {
                "unicast" -> IdnIemTransport.UNICAST
                "multicast" -> IdnIemTransport.MULTICAST
                else -> IdnIemTransport.AUTO
            },
        )
        Thread {
            close()
            try {
                Log.i(tag, "connecting to $desk (library ${IdnIem.version()})")
                val c = IdnIem.connect(cfg, this)
                c.setListener { Log.i(tag, "event $it") }
                c.play()
                iem = c
                Log.i(tag, "playing; mixes ${c.mixes()}")
            } catch (e: IdnIemException) {
                Log.w(tag, "error ${e.kind}: ${e.message}")
            }
        }.start()
    }

    private fun close() {
        iem?.let {
            iem = null
            it.close()
            Log.i(tag, "closed")
        }
    }

    private fun tick() {
        val c = iem
        if (c != null) {
            try {
                val st = c.status()
                Log.i(tag, "status $st")
                text.text = "mix ${st.opt("mix")}\n" +
                    "mixes ${c.mixes().joinToString { it.id }}\n" +
                    "latency ${st.opt("latency_ms")} ms, buffer ${st.opt("buffer_ms")} ms, " +
                    "loss ${st.opt("loss_pct")} %\n" +
                    (if (st.optJSONObject("output")?.optBoolean("slow") == true)
                        "this phone has a slow sound output\n" else "") +
                    "$st"
            } catch (e: IdnIemException) {
                text.text = "error ${e.kind}: ${e.message}"
            }
        } else {
            text.text = "not connected (adb: --es desk HOST:PORT --es token …)"
        }
        main.postDelayed({ tick() }, 1000)
    }

    override fun onDestroy() {
        main.removeCallbacksAndMessages(null)
        Thread { close() }.start()
        super.onDestroy()
    }
}
