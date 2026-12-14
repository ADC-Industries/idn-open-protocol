// The IDN display library's test app: the screen full of the feed, its status in a
// corner. Driven from adb for lab checks:
//   adb shell am start -n org.idn.android.demo/.DemoActivity \
//       --es name "Lobby left" --es source "HOST (Program)"
//   … --es token IDNJ1-…   (join by token)    … --es code 482913 (join by code)
//   … --ez ask true        (ask to join; approve at the Site Manager)
// Every event is logged (adb logcat -s IDN).

package org.idn.android.demo

import android.app.Activity
import android.graphics.Color
import android.os.Bundle
import android.util.Log
import android.view.Gravity
import android.view.SurfaceView
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.TextView
import org.idn.android.IdnConfig
import org.idn.android.IdnDisplay
import java.io.File

class DemoActivity : Activity() {
    private var display: IdnDisplay? = null
    private var lock: android.net.wifi.WifiManager.MulticastLock? = null
    private lateinit var status: TextView
    private lateinit var card: TextView

    override fun onCreate(saved: Bundle?) {
        super.onCreate(saved)
        val root = FrameLayout(this)
        val surface = SurfaceView(this)
        root.addView(surface, FrameLayout.LayoutParams(-1, -1))
        card = TextView(this).apply {
            textSize = 48f; setTextColor(Color.WHITE); gravity = Gravity.CENTER
            setBackgroundColor(Color.BLACK)
        }
        root.addView(card, FrameLayout.LayoutParams(-1, -1))
        status = TextView(this).apply {
            textSize = 14f; setTextColor(Color.WHITE); setBackgroundColor(0x80000000.toInt())
            setPadding(16, 8, 16, 8)
        }
        root.addView(status, FrameLayout.LayoutParams(-2, -2, Gravity.TOP or Gravity.START))
        setContentView(root)

        val m = resources.displayMetrics
        val mode = getDisplay()!!.mode
        lock = IdnDisplay.multicastLock(this)
        val d = try {
            IdnDisplay.start(IdnConfig(
                name = intent.getStringExtra("name") ?: "Android display",
                stateDir = File(filesDir, "idn"),
                width = mode.physicalWidth.takeIf { it > 0 } ?: m.widthPixels,
                height = mode.physicalHeight.takeIf { it > 0 } ?: m.heightPixels,
                refreshHz = mode.refreshRate.toDouble(),
                discoveryServer = intent.getStringExtra("server"),
            ))
        } catch (e: Exception) {
            card.text = "IDN: ${e.message}"
            Log.e(TAG, "start", e)
            return
        }
        display = d
        Log.i(TAG, "IDN display ${IdnDisplay.version()}, codecs ${IdnDisplay.hardwareCodecs()}")
        d.attach(surface)
        d.setListener { e ->
            Log.i(TAG, e.toString())
            when (e.optString("t")) {
                "status" -> {
                    val s = e.getJSONObject("status")
                    val st = s.optJSONObject("stats")
                    status.text = "${s.optString("state")} ${s.optString("reason")}  " +
                        "${st?.optDouble("fps")} fps  ${st?.optLong("dropped")} dropped"
                }
                "show" -> {
                    val showing = e.optString("showing")
                    card.visibility = if (showing == "feed" || showing == "last") android.view.View.GONE else android.view.View.VISIBLE
                    card.text = if (showing == "logo") "IDN" else ""
                    // The logo turned as the picture is.
                    card.rotation = if (showing == "logo") e.optInt("rotation", 0).toFloat() else 0f
                }
                "identify" -> {
                    val lines = e.getJSONArray("lines")
                    card.text = (0 until lines.length()).joinToString("\n") { lines.getString(it) }
                    card.rotation = 0f
                    card.visibility = android.view.View.VISIBLE
                    card.postDelayed({ card.text = "" }, (e.optDouble("seconds", 5.0) * 1000).toLong())
                }
                "place" -> {
                    val p = e.getJSONArray("picture")
                    surface.layoutParams = FrameLayout.LayoutParams(p.getDouble(2).toInt(), p.getDouble(3).toInt()).also {
                        it.leftMargin = p.getDouble(0).toInt(); it.topMargin = p.getDouble(1).toInt()
                    }
                }
                "thumbnail_wanted" -> d.thumbnail(e.getLong("id"), e.getInt("width"))
                "site" -> e.optJSONObject("trust")?.let { t ->
                    if (t.optString("state") == "pending") card.text = "Approve at the Site Manager:\n${t.optString("code")}"
                }
            }
        }
        // (Joining talks to the network: off the main thread.)
        val token = intent.getStringExtra("token")
        val code = intent.getStringExtra("code")
        val ask = intent.getBooleanExtra("ask", false)
        val source = intent.getStringExtra("source")
        Thread {
            try {
                token?.let { d.joinWithToken(it) }
                code?.let { d.joinWithCode(it) }
                if (ask) d.askToJoin()
                source?.let { d.feed(it) }
            } catch (e: Exception) {
                Log.e(TAG, "command", e)
                runOnUiThread { card.text = "IDN: ${e.message}" }
            }
        }.start()
    }

    override fun onDestroy() {
        // (Closing waits for the network to let go: off the main thread.)
        val d = display
        display = null
        val l = lock
        Thread {
            d?.close()
            l?.release()
        }.start()
        super.onDestroy()
    }

    companion object {
        const val TAG = "IDN"
    }
}
