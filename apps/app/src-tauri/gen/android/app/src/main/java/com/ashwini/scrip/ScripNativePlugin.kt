package com.ashwini.scrip

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.OpenableColumns
import android.provider.Settings
import android.webkit.WebView
import android.widget.Toast
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

@InvokeArg
class UriArgs {
    lateinit var uri: String
}

@InvokeArg
class ToastArgs {
    lateinit var text: String
}

@InvokeArg
class UrlArgs {
    lateinit var url: String
}

/**
 * The Android half of Scrip's native side (the Rust half is `src/android.rs`).
 *
 * It only collects and describes: what other apps share through the share sheet
 * (ACTION_SEND / ACTION_SEND_MULTIPLE) waits here until the Rust side takes it, which decides
 * what to keep (only `content://` streams from other apps, size limits, safe names) and reads
 * the streams itself through the content resolver. It also describes picked content URIs,
 * opens web links, shows toasts and reports the device's name.
 */
@TauriPlugin
class ScripNativePlugin(private val activity: Activity) : Plugin(activity) {
    private sealed class Shared {
        data class Text(val text: String) : Shared()
        data class Stream(val uri: Uri) : Shared()
    }

    private val pending = mutableListOf<Shared>()

    override fun load(webView: WebView) {
        // A share that started the app arrives here; one that was already taken before the
        // activity was re-created from saved state must not be taken again.
        if (!MainActivity.restored) receive(activity.intent)
    }

    override fun onNewIntent(intent: Intent) {
        receive(intent)
    }

    private fun receive(intent: Intent?) {
        if (intent == null) return
        // Reopened from recents: the share was already taken when it first arrived.
        if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return
        // A share always names its type (the intent filters match on it); one without is not
        // a share.
        if (intent.type.isNullOrEmpty()) return
        val shared = when (intent.action) {
            Intent.ACTION_SEND -> listOfNotNull(
                intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.let { Shared.Text(it.toString()) },
                streamExtra(intent)?.let { Shared.Stream(it) },
            )
            Intent.ACTION_SEND_MULTIPLE -> {
                val texts = intent.getCharSequenceArrayListExtra(Intent.EXTRA_TEXT)
                    ?.map { Shared.Text(it.toString()) }
                    ?: listOfNotNull(
                        intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.let { Shared.Text(it.toString()) }
                    )
                texts + streamsExtra(intent).map { Shared.Stream(it) }
            }
            else -> emptyList()
        }
        // Only content handed over by another app: never a file:// path, never this app's own
        // content (the Rust side checks both again, with its own parser).
        val received = shared.filterNot {
            it is Shared.Stream && (it.uri.scheme != "content" || isOwn(it.uri))
        }
        if (received.isEmpty()) return
        synchronized(pending) { pending.addAll(received) }
        // Taken: the activity keeps this intent, and must not hand the share over twice.
        intent.action = Intent.ACTION_MAIN
        intent.removeExtra(Intent.EXTRA_TEXT)
        intent.removeExtra(Intent.EXTRA_STREAM)
    }

    /** Whether `uri` is served by one of this app's own providers (authority as Android reads it). */
    private fun isOwn(uri: Uri): Boolean {
        val authority = uri.authority?.substringAfterLast('@')?.substringBefore(':')?.lowercase()
            ?: return false
        val own = activity.packageName.lowercase()
        return authority == own || authority.startsWith("$own.")
    }

    private fun streamExtra(intent: Intent): Uri? =
        if (Build.VERSION.SDK_INT >= 33) {
            intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableExtra(Intent.EXTRA_STREAM)
        }

    private fun streamsExtra(intent: Intent): List<Uri> =
        if (Build.VERSION.SDK_INT >= 33) {
            intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)
        }?.filterNotNull() ?: emptyList()

    /** What the provider says about a content URI: display name, size and type, when known. */
    private fun describe(uri: Uri): JSObject {
        val entry = JSObject()
        entry.put("kind", "stream")
        entry.put("uri", uri.toString())
        // Only content URIs are queried; the Rust side refuses anything else anyway.
        if (uri.scheme != "content") return entry
        try {
            activity.contentResolver.query(
                uri,
                arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
                null,
                null,
                null,
            )?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val name = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (name >= 0 && !cursor.isNull(name)) entry.put("name", cursor.getString(name))
                    val size = cursor.getColumnIndex(OpenableColumns.SIZE)
                    if (size >= 0 && !cursor.isNull(size)) entry.put("size", cursor.getLong(size))
                }
            }
        } catch (e: Exception) {
            // Described by its URI alone.
        }
        try {
            activity.contentResolver.getType(uri)?.let { entry.put("mime", it) }
        } catch (e: Exception) {
            // No type.
        }
        return entry
    }

    /** Everything shared since the last call, oldest first; each item is handed over once. */
    @Command
    fun takeShared(invoke: Invoke) {
        val taken = synchronized(pending) {
            val copy = pending.toList()
            pending.clear()
            copy
        }
        val entries = JSArray()
        for (item in taken) {
            when (item) {
                is Shared.Text -> {
                    val entry = JSObject()
                    entry.put("kind", "text")
                    entry.put("text", item.text)
                    entries.put(entry)
                }
                is Shared.Stream -> entries.put(describe(item.uri))
            }
        }
        val result = JSObject()
        result.put("entries", entries)
        invoke.resolve(result)
    }

    @Command
    fun describe(invoke: Invoke) {
        val args = invoke.parseArgs(UriArgs::class.java)
        invoke.resolve(describe(Uri.parse(args.uri)))
    }

    @Command
    fun toast(invoke: Invoke) {
        val args = invoke.parseArgs(ToastArgs::class.java)
        activity.runOnUiThread {
            Toast.makeText(activity, args.text, Toast.LENGTH_SHORT).show()
        }
        invoke.resolve()
    }

    /** Opens a web link in the browser. The Rust side lets only http(s) links through. */
    @Command
    fun openUrl(invoke: Invoke) {
        val args = invoke.parseArgs(UrlArgs::class.java)
        val uri = Uri.parse(args.url)
        if (uri.scheme != "http" && uri.scheme != "https") {
            invoke.reject("only http and https links open")
            return
        }
        try {
            val intent = Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE)
            activity.startActivity(intent)
            invoke.resolve()
        } catch (e: Exception) {
            invoke.reject("no app can open this link")
        }
    }

    /** The name the person gave the phone (Settings > About), and its maker and model. */
    @Command
    fun deviceName(invoke: Invoke) {
        val result = JSObject()
        try {
            Settings.Global.getString(activity.contentResolver, Settings.Global.DEVICE_NAME)
                ?.let { result.put("name", it) }
        } catch (e: Exception) {
            // Maker and model will do.
        }
        result.put("manufacturer", Build.MANUFACTURER)
        result.put("model", Build.MODEL)
        invoke.resolve(result)
    }
}
