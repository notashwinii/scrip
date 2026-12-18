package com.ashwini.scrip

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.widget.Toast

/**
 * The Quick Settings tile's silent half: no UI, no list entry, no task of its own.
 *
 * It waits for window focus (Android only lets the focused app read the clipboard), reads text or
 * an image through [ClipboardRead] once, and hands it to the same process-wide [ShareInbox] a
 * share uses. Then it opens Scrip, which lists what arrived and saves it only after the person
 * confirms: the tile never adds anything on its own.
 *
 * There is nothing to show for a copy marked sensitive, or an empty clipboard, so those just say
 * so in a toast and finish.
 */
class ClipboardActivity : Activity() {
    private var handed = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // An activity recreated from saved state already handed its clip over.
        if (savedInstanceState != null) {
            handed = true
            finish()
        }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || handed) return
        handed = true
        handOver()
    }

    private fun handOver() {
        when (val outcome = ClipboardRead.read(this)) {
            is ClipboardRead.Outcome.Text -> {
                ShareInbox.receiveClipboard(outcome.text, null)
                openApp()
            }
            is ClipboardRead.Outcome.Image -> {
                ShareInbox.receiveClipboard(null, outcome.uri)
                openApp()
            }
            ClipboardRead.Outcome.Sensitive -> say(R.string.tile_sensitive)
            ClipboardRead.Outcome.Empty -> say(R.string.tile_empty)
        }
        finish()
    }

    /** Opens Scrip so the person sees what arrived and confirms it. */
    private fun openApp() {
        try {
            val intent = Intent(this, MainActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            startActivity(intent)
            say(R.string.tile_sent)
        } catch (_: Exception) {
            say(R.string.tile_failed)
        }
    }

    private fun say(message: Int) {
        try {
            Toast.makeText(applicationContext, message, Toast.LENGTH_SHORT).show()
        } catch (_: Exception) {
            // A toast failing is no reason to crash the activity.
        }
    }
}
