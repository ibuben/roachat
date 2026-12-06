package org.roachat.app

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.Plugin
import java.io.File

@InvokeArg
class OpenArgs {
  lateinit var path: String
}

@InvokeArg
class UrlArgs {
  lateinit var url: String
}

/** Opens a file from the chat in another app (gallery, PDF viewer, ...). */
@TauriPlugin
class FileOpenerPlugin(private val activity: Activity) : Plugin(activity) {
  @Command
  fun open(invoke: Invoke) {
    val args = invoke.parseArgs(OpenArgs::class.java)
    val file = File(args.path)
    // Only files the app put in its own cache (FileProvider exposes the cache dir).
    if (!file.canonicalPath.startsWith(activity.cacheDir.canonicalPath + File.separator)) {
      invoke.reject("not a shared file")
      return
    }
    try {
      val uri = FileProvider.getUriForFile(activity, "${activity.packageName}.fileprovider", file)
      val ext = file.extension.lowercase()
      val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "application/octet-stream"
      val view = Intent(Intent.ACTION_VIEW)
        .setDataAndType(uri, mime)
        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
      activity.startActivity(view)
      invoke.resolve()
    } catch (e: ActivityNotFoundException) {
      invoke.reject("no app can open this file")
    } catch (e: Exception) {
      invoke.reject(e.toString())
    }
  }

  /** Opens a web link from a message in the browser (the app asked the user first). */
  @Command
  fun openUrl(invoke: Invoke) {
    val args = invoke.parseArgs(UrlArgs::class.java)
    val uri = Uri.parse(args.url)
    if ((uri.scheme != "http" && uri.scheme != "https") || uri.host.isNullOrEmpty()) {
      invoke.reject("only http and https links open")
      return
    }
    try {
      activity.startActivity(Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE))
      invoke.resolve()
    } catch (e: ActivityNotFoundException) {
      invoke.reject("no app can open this link")
    } catch (e: Exception) {
      invoke.reject(e.toString())
    }
  }
}
