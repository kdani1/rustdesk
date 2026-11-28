package com.carriez.flutter_hbb

/**
 * Quest + physical mouse (Bluetooth / USB) + a game on the host that hides and locks the pointer
 * (FPS mouse look): the remote page follows the host's Misc.pointer_captured the way the Windows
 * desktop viewer's "automatic game mode" does (relative_mouse_model.dart). Dart decides that
 * capture is wanted (host captured, option on, mouse present, ...; QuestInputModel); this object
 * asks Android for pointer capture on the FlutterView and, while it holds it, turns the
 * SOURCE_MOUSE_RELATIVE events into relative mouse messages sent straight to Rust through
 * FFI.sendQuestMouse (src/client/mouse_jni.rs): moves (raw deltas), button down/up, wheel notches.
 * The method channel is only used for state ("quest_mouse" devices / capture).
 *
 * Only a physical mouse counts: an input device with SOURCE_MOUSE that is external (API 29+),
 * not virtual and not an Oculus/Meta device (vendor 0x2833: the laser / controllers / the
 * gamepad-mode pad). Every device is logged once with the reason it was accepted or rejected,
 * and every device seen in pointer events (tag QuestMouse).
 *
 * Ways out of a capture:
 *  - the host releases the pointer (Dart: wanted = false, "host released");
 *  - Ctrl+Alt, as on the desktop (the key that completes the chord and its up are consumed;
 *    Dart then waits for the next false -> true edge from the host, "escape");
 *  - the Meta button / system UI / another window taking focus: the system drops the capture.
 *    It is not re-requested on focus alone; a physical-mouse press inside the remote view (the
 *    rect Dart reports) while the host is still captured takes it again, and that press is not
 *    sent. The toolbar stays reachable with the mouse;
 *  - the menu toggle, the mouse disconnecting, the page closing, game mode.
 *
 * Buttons held on the host when the capture ends always get their up first.
 */

import android.app.Activity
import android.content.Context
import android.hardware.input.InputManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import ffi.FFI
import io.flutter.embedding.android.FlutterActivity
import io.flutter.plugin.common.MethodChannel

object QuestMouseCapture {
    private const val TAG = "QuestMouse"

    /** requestPointerCapture without onPointerCaptureChanged(true) within this long = refused. */
    private const val GRANT_MS = 700L

    /** A re-entry press that came before the window focus counts for this long. */
    private const val FOCUS_CLICK_MS = 600L

    /** A summary line this often while captured. */
    private const val STATS_MS = 5000L

    /** Oculus / Meta: controllers, laser and the virtual gamepad of gamepad mode. */
    private const val META_VENDOR = 0x2833

    // MotionEvent.BUTTON_* -> MOUSE_BUTTON_* on the wire (src/common.rs; same values).
    private val BUTTONS = intArrayOf(
        MotionEvent.BUTTON_PRIMARY, 0x01,
        MotionEvent.BUTTON_SECONDARY, 0x02,
        MotionEvent.BUTTON_TERTIARY, 0x04,
        MotionEvent.BUTTON_BACK, 0x08,
        MotionEvent.BUTTON_FORWARD, 0x10,
    )
    private const val BUTTON_MASK = 0x1F

    private val main = Handler(Looper.getMainLooper())
    private var act: Activity? = null
    private var channel: () -> MethodChannel? = { null }
    private var im: InputManager? = null
    private var listener: InputManager.InputDeviceListener? = null

    /** Device ids of the physical mice, and their names. */
    private val mouseIds = HashMap<Int, String>()
    private val loggedDevices = HashSet<Int>()
    private val seenPointerDevices = HashSet<Int>()
    private val seenCapturedDevices = HashSet<Int>()
    private var reportedPresent: Boolean? = null
    private var reportedNames = ""

    private var wanted = false       // Dart: the host is captured and everything else allows it
    private var sid: String? = null
    private var rect: IntArray? = null // remote view in window px: left, top, right, bottom
    private var hasFocus = false
    private var requested = false    // requestPointerCapture sent, no answer yet
    private var refused = false      // the last request was not granted: no click re-entry
    @Volatile
    var captured = false
        private set
    private var pending = false      // wanted, capture dropped by the system: a click re-enters
    private var swallowing = false   // the re-entry press: its rest of the gesture is consumed
    private var swallowMask = 0      // buttons held since before the capture: never sent
    private var lastButtons = 0      // buttons the host has as down (from captured events)
    private var preButtons = 0       // the mouse's buttons as last seen outside capture
    private var escapeUpKey = -1     // the Ctrl/Alt key whose up must be consumed
    private var focusClickAt = -1_000_000L // a re-entry press came while the window had no focus
    private var view: View? = null
    private var listenerViews = ArrayList<View>()

    // Sub-unit remainders.
    private var fracX = 0f
    private var fracY = 0f
    private var wheelX = 0f
    private var wheelY = 0f

    // Stats for the periodic summary.
    private var stEvents = 0
    private var stMsgs = 0
    private var stIgnored = 0
    private var stDx = 0L
    private var stDy = 0L
    private var lastRc = Int.MIN_VALUE
    private var capturedAt = 0L
    private var wheelLogs = 0

    private val grantTimeout = Runnable {
        if (!requested || captured) return@Runnable
        Log.w(TAG, "pointer capture not granted within $GRANT_MS ms (focus=$hasFocus)")
        requested = false
        refused = true
        swallowing = false
        // Withdraw the request: a grant arriving later would capture with no listener.
        try {
            (view ?: flutterView())?.releasePointerCapture()
        } catch (t: Throwable) {
            Log.w(TAG, "releasePointerCapture: $t")
        }
        clearListener()
        report(false, "refused")
    }

    private val stats = object : Runnable {
        override fun run() {
            if (!captured) return
            Log.i(
                TAG, "captured ${(SystemClock.uptimeMillis() - capturedAt) / 1000}s: events=$stEvents " +
                    "sent=$stMsgs ignored=$stIgnored sumDx=$stDx sumDy=$stDy rc=$lastRc buttons=$lastButtons"
            )
            stEvents = 0; stMsgs = 0; stIgnored = 0; stDx = 0; stDy = 0
            main.postDelayed(this, STATS_MS)
        }
    }

    val present: Boolean get() = mouseIds.isNotEmpty()
    val apiAvailable: Boolean get() = Build.VERSION.SDK_INT >= Build.VERSION_CODES.O

    /** MainActivity.onCreate on a Quest. [ch] is read when needed (the channel comes later). */
    fun init(a: Activity, ch: () -> MethodChannel?) {
        act = a
        channel = ch
        if (im != null) return
        val m = a.getSystemService(Context.INPUT_SERVICE) as? InputManager ?: return
        im = m
        val l = object : InputManager.InputDeviceListener {
            override fun onInputDeviceAdded(id: Int) = rescan("added $id")
            override fun onInputDeviceRemoved(id: Int) {
                loggedDevices.remove(id)
                rescan("removed $id")
            }
            override fun onInputDeviceChanged(id: Int) {
                loggedDevices.remove(id)
                rescan("changed $id")
            }
        }
        m.registerInputDeviceListener(l, main)
        listener = l
        Log.i(TAG, "init sdk=${Build.VERSION.SDK_INT} pointerCaptureApi=$apiAvailable")
        rescan("init")
    }

    fun release() {
        releaseCapture("page closed")
        wanted = false
        pending = false
        listener?.let { im?.unregisterInputDeviceListener(it) }
        listener = null
        im = null
        act = null
        view = null
        reportedPresent = null
    }

    // ---------------------------------------------------------------- devices

    private fun rescan(why: String) {
        val m = im ?: return
        val found = HashMap<Int, String>()
        for (id in m.inputDeviceIds) {
            val d = m.getInputDevice(id) ?: continue
            val reason = rejectReason(d)
            if (reason == null) found[id] = d.name
            if (loggedDevices.add(id)) {
                val ext = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) d.isExternal.toString() else "?"
                Log.i(
                    TAG, "device id=$id name='${d.name}' vendor=0x${Integer.toHexString(d.vendorId)} " +
                        "product=0x${Integer.toHexString(d.productId)} sources=0x${Integer.toHexString(d.sources)} " +
                        "external=$ext virtual=${d.isVirtual} -> ${reason ?: "PHYSICAL MOUSE"}"
                )
            }
        }
        // A known mouse that only changed (not removed) stays a mouse while captured or asked
        // for: its sources flip during pointer capture.
        if (captured || requested) {
            for ((id, name) in mouseIds) {
                if (!found.containsKey(id) && m.getInputDevice(id) != null) found[id] = name
            }
        }
        val changed = found.keys != mouseIds.keys
        mouseIds.clear()
        mouseIds.putAll(found)
        if (changed) Log.i(TAG, "mice ($why): ${mouseIds.values.joinToString().ifEmpty { "none" }}")
        reportDevices()
        if (mouseIds.isEmpty() && (captured || requested)) releaseCapture("mouse removed")
        if (mouseIds.isEmpty()) pending = false
    }

    /** Null when [d] is a physical mouse, else why not. */
    private fun rejectReason(d: InputDevice): String? {
        // While captured, Android reconfigures the mouse to SOURCE_MOUSE_RELATIVE (and drops
        // SOURCE_MOUSE): counting only SOURCE_MOUSE made the captured mouse look "removed", the
        // capture was released, the mouse came back, and the capture looped (measured on Quest 3).
        if (!d.supportsSource(InputDevice.SOURCE_MOUSE) &&
            !d.supportsSource(InputDevice.SOURCE_MOUSE_RELATIVE)
        ) return "no mouse source"
        if (d.isVirtual) return "virtual"
        if (d.vendorId == META_VENDOR) return "Oculus/Meta vendor"
        val n = d.name.lowercase()
        if (n.contains("virtual") || n.contains("oculus") || n.contains("uinput")) return "name"
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && !d.isExternal) return "not external"
        return null
    }

    private fun reportDevices() {
        val p = mouseIds.isNotEmpty()
        val names = mouseIds.values.sorted().joinToString(", ")
        if (reportedPresent == p && reportedNames == names) return
        val ch = channel() ?: return
        reportedPresent = p
        reportedNames = names
        ch.invokeMethod("quest_mouse", mapOf("k" to "devices", "present" to p, "names" to names))
    }

    private fun report(on: Boolean, reason: String) {
        channel()?.invokeMethod("quest_mouse", mapOf("k" to "capture", "on" to on, "reason" to reason))
    }

    // ---------------------------------------------------------------- Dart

    /**
     * Method "quest_mouse_capture" {on, sid, rect: [l, t, r, b] window px, reason}. Returns
     * {api, present} (and re-sends the device state, which Dart may have missed at start).
     */
    fun setWanted(args: Map<*, *>?): Map<String, Any> {
        val on = args?.get("on") as? Boolean ?: false
        (args?.get("sid") as? String)?.let { sid = it }
        (args?.get("rect") as? List<*>)?.let { l ->
            if (l.size == 4) rect = IntArray(4) { (l[it] as? Number)?.toInt() ?: 0 }
        }
        val reason = args?.get("reason") as? String ?: "off"
        if (on && !wanted) {
            wanted = true
            refused = false
            Log.i(TAG, "wanted on sid=$sid rect=${rect?.joinToString()} focus=$hasFocus mice=${mouseIds.size}")
            tryCapture("auto")
        } else if (!on && wanted) {
            wanted = false
            pending = false
            swallowing = false
            Log.i(TAG, "wanted off ($reason)")
            releaseCapture(reason)
        }
        reportedPresent = null
        reportDevices()
        return mapOf("api" to apiAvailable, "present" to present)
    }

    // ---------------------------------------------------------------- capture

    private fun flutterView(): View? = act?.findViewById<View>(FlutterActivity.FLUTTER_VIEW_ID)

    private fun tryCapture(via: String) {
        if (!wanted || captured || requested) return
        val a = act
        val v = flutterView()
        val block = when {
            !apiAvailable -> "no pointer capture API"
            a == null || v == null -> "no view"
            mouseIds.isEmpty() -> "no mouse"
            sid == null -> "no session"
            GameMode.active -> "game mode"
            !hasFocus -> "no focus"
            else -> null
        }
        if (block != null) {
            pending = block == "no focus"
            Log.i(TAG, "capture ($via) not requested: $block${if (pending) ", waits for a click" else ""}")
            return
        }
        v!!
        pending = false
        requested = true
        v.requestFocus()
        setListener(v)
        Log.i(
            TAG, "request capture ($via) focus=$hasFocus viewFocused=${v.isFocused} " +
                "current=${a!!.window.currentFocus?.javaClass?.simpleName}"
        )
        v.requestPointerCapture()
        view = v
        main.removeCallbacks(grantTimeout)
        main.postDelayed(grantTimeout, GRANT_MS)
    }

    private fun setListener(v: View) {
        clearListener()
        val l = View.OnCapturedPointerListener { _, ev -> handle(ev) }
        val views = linkedSetOf(v)
        act?.window?.currentFocus?.let { views.add(it) }
        for (x in views) {
            x.setOnCapturedPointerListener(l)
            listenerViews.add(x)
        }
    }

    private fun clearListener() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        for (x in listenerViews) x.setOnCapturedPointerListener(null)
        listenerViews.clear()
    }

    /** Activity.onPointerCaptureChanged. */
    fun onPointerCaptureChanged(has: Boolean) {
        Log.i(TAG, "onPointerCaptureChanged $has requested=$requested captured=$captured focus=$hasFocus")
        if (has) {
            main.removeCallbacks(grantTimeout)
            if (captured) return
            if (!wanted || !requested) {
                // Turned off while the request was on its way, or granted after the timeout
                // (its listener is gone): let it go.
                Log.i(TAG, "grant dropped (${if (!wanted) "not wanted" else "after timeout"})")
                requested = false
                try {
                    (view ?: flutterView())?.releasePointerCapture()
                } catch (t: Throwable) {
                    Log.w(TAG, "releasePointerCapture: $t")
                }
                return
            }
            requested = false
            captured = true
            // A re-entry press is not sent; a press made before the auto capture was sent the
            // normal way, so the host has it down and must get its up from here.
            lastButtons = if (swallowing) 0 else preButtons and BUTTON_MASK
            swallowMask = if (swallowing) swallowMask else 0
            swallowing = false
            fracX = 0f; fracY = 0f; wheelX = 0f; wheelY = 0f
            stEvents = 0; stMsgs = 0; stIgnored = 0; stDx = 0; stDy = 0
            capturedAt = SystemClock.uptimeMillis()
            seenCapturedDevices.clear()
            main.removeCallbacks(stats)
            main.postDelayed(stats, STATS_MS)
            Log.i(TAG, "captured: hostButtons=$lastButtons swallowed=$swallowMask")
            report(true, "granted")
        } else {
            if (!captured) return
            // Not asked by us: Meta button, system UI or another window took focus.
            endCapture("focus lost")
            if (wanted) pending = true
        }
    }

    private fun releaseCapture(reason: String) {
        main.removeCallbacks(grantTimeout)
        if (!captured && !requested) return
        requested = false
        try {
            (view ?: flutterView())?.releasePointerCapture()
        } catch (t: Throwable) {
            Log.w(TAG, "releasePointerCapture: $t")
        }
        if (captured) endCapture(reason) else clearListener()
    }

    private fun endCapture(reason: String) {
        captured = false
        main.removeCallbacks(stats)
        // Nothing may stay held on the host.
        for (i in BUTTONS.indices step 2) {
            val bit = BUTTONS[i]
            if ((lastButtons and bit) != 0 && (swallowMask and bit) == 0) send(1, BUTTONS[i + 1], 0)
        }
        lastButtons = 0
        swallowMask = 0
        preButtons = 0
        clearListener()
        Log.i(TAG, "capture ended ($reason) after ${(SystemClock.uptimeMillis() - capturedAt) / 1000}s")
        report(false, reason)
    }

    fun onWindowFocusChanged(focus: Boolean) {
        hasFocus = focus
        if (wanted || captured) Log.i(TAG, "window focus $focus captured=$captured pending=$pending")
        // The re-entry press is what gave this window focus: take the capture now.
        if (focus && wanted && pending && !captured && !requested &&
            SystemClock.uptimeMillis() - focusClickAt < FOCUS_CLICK_MS
        ) {
            focusClickAt = -1_000_000L
            tryCapture("click, then focus")
        }
    }

    // ---------------------------------------------------------------- events

    private fun send(kind: Int, a: Int, b: Int) {
        val s = sid ?: return
        val rc = try {
            FFI.sendQuestMouse(s, kind, a, b)
        } catch (e: UnsatisfiedLinkError) {
            -100
        }
        stMsgs++
        if (rc != lastRc) {
            Log.i(TAG, "host send rc=$rc (kind=$kind)")
            lastRc = rc
        }
    }

    /** Captured (relative) events from the focused view. */
    private fun handle(ev: MotionEvent): Boolean {
        if (!captured) return true
        val dev = ev.deviceId
        if (seenCapturedDevices.add(dev)) {
            Log.i(
                TAG, "captured events from device $dev '${ev.device?.name}' source=0x${Integer.toHexString(ev.source)} " +
                    "tool=${ev.getToolType(0)} ${if (mouseIds.containsKey(dev)) "sent" else "IGNORED (not a physical mouse)"}"
            )
        }
        stEvents++
        if (!mouseIds.containsKey(dev) || !ev.isFromSource(InputDevice.SOURCE_MOUSE_RELATIVE)) {
            stIgnored++
            return true
        }
        when (ev.actionMasked) {
            MotionEvent.ACTION_MOVE, MotionEvent.ACTION_HOVER_MOVE -> {
                var x = fracX + ev.x
                var y = fracY + ev.y
                for (i in 0 until ev.historySize) {
                    x += ev.getHistoricalX(i)
                    y += ev.getHistoricalY(i)
                }
                val dx = x.toInt()
                val dy = y.toInt()
                fracX = x - dx
                fracY = y - dy
                if (dx != 0 || dy != 0) {
                    stDx += dx
                    stDy += dy
                    send(0, dx, dy)
                }
            }
            MotionEvent.ACTION_SCROLL -> {
                // Wire: + = up, as AXIS_VSCROLL. Horizontal: the Dart path sends -1 for a Flutter
                // scroll to the right (+AXIS_HSCROLL), so it is negated.
                wheelY += ev.getAxisValue(MotionEvent.AXIS_VSCROLL)
                wheelX -= ev.getAxisValue(MotionEvent.AXIS_HSCROLL)
                val wx = wheelX.toInt()
                val wy = wheelY.toInt()
                wheelX -= wx
                wheelY -= wy
                if (wx != 0 || wy != 0) {
                    if (wheelLogs < 6) { wheelLogs++; Log.i(TAG, "wheel x=$wx y=$wy (v=${ev.getAxisValue(MotionEvent.AXIS_VSCROLL)} h=${ev.getAxisValue(MotionEvent.AXIS_HSCROLL)})") }
                    send(2, wx, wy)
                }
            }
        }
        val state = ev.buttonState and BUTTON_MASK
        val changed = state xor lastButtons
        if (changed != 0) {
            for (i in BUTTONS.indices step 2) {
                val bit = BUTTONS[i]
                if ((changed and bit) == 0) continue
                val down = (state and bit) != 0
                if ((swallowMask and bit) != 0) {
                    if (!down) swallowMask = swallowMask and bit.inv()
                    continue
                }
                send(1, BUTTONS[i + 1], if (down) 1 else 0)
            }
            lastButtons = state
        }
        return true
    }

    /** dispatchKeyEvent, first. Ctrl+Alt ends a capture, as on the desktop. */
    fun onKey(e: KeyEvent): Boolean {
        if (escapeUpKey != -1 && e.keyCode == escapeUpKey && e.action == KeyEvent.ACTION_UP) {
            escapeUpKey = -1
            return true
        }
        if (!captured || e.action != KeyEvent.ACTION_DOWN) return false
        val k = e.keyCode
        val modifier = k == KeyEvent.KEYCODE_CTRL_LEFT || k == KeyEvent.KEYCODE_CTRL_RIGHT ||
            k == KeyEvent.KEYCODE_ALT_LEFT || k == KeyEvent.KEYCODE_ALT_RIGHT
        if (!modifier) return false
        val m = e.metaState
        if ((m and KeyEvent.META_CTRL_ON) == 0 || (m and KeyEvent.META_ALT_ON) == 0) return false
        Log.i(TAG, "Ctrl+Alt: capture off")
        escapeUpKey = k
        releaseCapture("escape")
        return true
    }

    /**
     * dispatchTouchEvent / dispatchGenericMotionEvent, first. Tracks the mouse's buttons outside
     * capture, and takes a press inside the remote view as the re-entry click (consumed).
     */
    fun onPointer(ev: MotionEvent): Boolean {
        val dev = ev.deviceId
        val isMouse = mouseIds.containsKey(dev)
        if (seenPointerDevices.add(dev)) {
            Log.i(
                TAG, "pointer events from device $dev '${ev.device?.name}' source=0x${Integer.toHexString(ev.source)} " +
                    "tool=${ev.getToolType(0)} physicalMouse=$isMouse"
            )
        }
        if (!isMouse) return false
        val action = ev.actionMasked
        if (swallowing) {
            // A mouse sends ACTION_BUTTON_RELEASE before ACTION_UP: only the UP (or CANCEL) ends
            // the gesture. The swallowed press never reached the host, so no up is owed for it.
            if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
                swallowing = false
                preButtons = 0
            }
            return true
        }
        if (!captured) preButtons = ev.buttonState
        if (!(wanted && pending && !captured && !requested && !refused)) return false
        if (action != MotionEvent.ACTION_DOWN && action != MotionEvent.ACTION_BUTTON_PRESS) return false
        if (GameMode.active) return false
        val r = rect ?: return false
        val x = ev.x.toInt()
        val y = ev.y.toInt()
        if (x < r[0] || y < r[1] || x >= r[2] || y >= r[3]) return false
        Log.i(TAG, "re-entry click at $x,$y buttons=${ev.buttonState} focus=$hasFocus")
        swallowing = true
        swallowMask = (ev.buttonState and BUTTON_MASK).let { if (it == 0) MotionEvent.BUTTON_PRIMARY else it }
        if (!hasFocus) {
            // The window focus usually follows this press: onWindowFocusChanged requests it.
            focusClickAt = SystemClock.uptimeMillis()
            return true
        }
        tryCapture("click")
        if (!requested) {
            swallowing = false
            swallowMask = 0
            return false
        }
        return true
    }
}
