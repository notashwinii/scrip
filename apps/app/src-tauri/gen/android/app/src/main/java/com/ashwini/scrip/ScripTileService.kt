package com.ashwini.scrip

import android.app.PendingIntent
import android.content.Intent
import android.os.Build
import android.service.quicksettings.TileService

/**
 * "Send to Scrip" in the Quick Settings shade.
 *
 * Android 14 and later refuse `startActivityAndCollapse(Intent)` from an app targeting 34 or
 * later; the PendingIntent form is the documented replacement. Below that, the Intent form is
 * the one that works. The activity it starts has no UI and reads the clipboard only after this
 * tap, while it has focus ([ClipboardActivity]).
 */
class ScripTileService : TileService() {
    override fun onClick() {
        if (isLocked) {
            // The clipboard is not readable behind the lock screen; run once it is unlocked.
            unlockAndRun { openClipboard() }
        } else {
            openClipboard()
        }
    }

    private fun openClipboard() {
        val intent = Intent(this, ClipboardActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION)
        try {
            if (Build.VERSION.SDK_INT >= 34) {
                val pending = PendingIntent.getActivity(
                    this,
                    0,
                    intent,
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                )
                startActivityAndCollapse(pending)
            } else {
                @Suppress("DEPRECATION")
                startActivityAndCollapse(intent)
            }
        } catch (_: Exception) {
            // The system refused to start the activity (for example while another app is
            // pinned); tapping again is the whole recovery.
        }
    }
}
