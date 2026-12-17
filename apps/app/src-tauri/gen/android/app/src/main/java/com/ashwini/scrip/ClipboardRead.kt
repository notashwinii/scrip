package com.ashwini.scrip

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.net.Uri
import android.os.PersistableBundle

/**
 * What the clipboard holds, read without touching content Android or another app marked as a
 * secret.
 *
 * Android 10 and later only let the focused app read the clipboard, and since Android 12 reading
 * it can show the system's paste toast. Reading the primary clip's *description* is enough to
 * refuse a sensitive copy without any of that: the description is metadata, not content.
 *
 * Whether a copy is sensitive is a flag the copying app sets ("All apps must do this, regardless
 * of the targeted API level"), so a copy Scrip wrote itself is skipped here too. The constant is
 * API 33's `ClipDescription.EXTRA_IS_SENSITIVE`, whose value is public and stable.
 */
internal object ClipboardRead {
    /** The value of `ClipDescription.EXTRA_IS_SENSITIVE`, usable below API 33. */
    const val EXTRA_IS_SENSITIVE = "android.content.extra.IS_SENSITIVE"

    /** Longest clipboard text handed over; longer text is not a clip. */
    const val MAX_TEXT_CHARS = 1024 * 1024

    sealed class Outcome {
        data class Text(val text: String) : Outcome()
        data class Image(val uri: Uri, val mime: String) : Outcome()

        /** Android or the copying app marked it sensitive; nothing was read. */
        data object Sensitive : Outcome()

        /** Nothing Scrip can send. */
        data object Empty : Outcome()
    }

    /** Marks `clip` as sensitive, as Android asks every app that writes the clipboard to do. */
    fun markSensitive(clip: ClipData) {
        val extras = PersistableBundle()
        extras.putBoolean(EXTRA_IS_SENSITIVE, true)
        clip.description.setExtras(extras)
    }

    fun read(context: Context): Outcome {
        val manager = context.getSystemService(ClipboardManager::class.java) ?: return Outcome.Empty
        val description = manager.primaryClipDescription ?: return Outcome.Empty
        if (isSensitive(description)) return Outcome.Sensitive
        val clip = manager.primaryClip ?: return Outcome.Empty
        if (clip.itemCount == 0) return Outcome.Empty

        // Text first, as the desktop watcher does: a copy usually has one or the other.
        for (index in 0 until clip.itemCount) {
            val text = clip.getItemAt(index).text?.toString()
            if (!text.isNullOrBlank()) {
                return if (text.length > MAX_TEXT_CHARS) Outcome.Empty else Outcome.Text(text)
            }
        }
        // Then an image, if any item is a content URI whose provider calls it one. Scrip's own
        // images are skipped through the provider authority: they are what Scrip put there.
        for (index in 0 until clip.itemCount) {
            val uri = clip.getItemAt(index).uri ?: continue
            if (uri.scheme != "content" || ShareInbox.isOwn(uri, context.packageName)) continue
            val mime = mimeOf(context, uri, description, index) ?: continue
            if (!mime.startsWith("image/")) continue
            return Outcome.Image(uri, mime)
        }
        return Outcome.Empty
    }

    private fun isSensitive(description: ClipDescription): Boolean = try {
        description.extras?.getBoolean(EXTRA_IS_SENSITIVE) == true
    } catch (_: Exception) {
        false
    }

    /** What the item claims to be: its provider's type, else the clip description's. */
    private fun mimeOf(
        context: Context,
        uri: Uri,
        description: ClipDescription,
        index: Int,
    ): String? {
        val resolved = try {
            context.contentResolver.getType(uri)
        } catch (_: Exception) {
            null
        }
        if (!resolved.isNullOrBlank()) return resolved
        return if (index < description.mimeTypeCount) description.getMimeType(index) else null
    }

    /** The file extension matching an image type; the Rust side reads the name it asked for. */
    fun extensionFor(mime: String): String =
        when (mime.substringBefore(';').trim().lowercase()) {
            "image/png" -> "png"
            "image/jpeg" -> "jpg"
            "image/gif" -> "gif"
            "image/webp" -> "webp"
            "image/avif" -> "avif"
            "image/heic" -> "heic"
            "image/svg+xml" -> "svg"
            "image/bmp" -> "bmp"
            "image/tiff" -> "tiff"
            else -> "img"
        }
}
