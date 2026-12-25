package com.unrealjune.ursa.core

import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.provider.Settings
import expo.modules.kotlin.exception.CodedException
import expo.modules.kotlin.functions.Coroutine
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import uniffi.ursa_ffi.AccountKeys
import uniffi.ursa_ffi.JoinListener
import uniffi.ursa_ffi.LibraryItem
import uniffi.ursa_ffi.OfferListener
import uniffi.ursa_ffi.PoolNode
import uniffi.ursa_ffi.ProgressListener
import uniffi.ursa_ffi.ShareLinkInfo
import uniffi.ursa_ffi.ShareRequest
import uniffi.ursa_ffi.Status
import uniffi.ursa_ffi.UploadRequest
import uniffi.ursa_ffi.UrsaCore
import uniffi.ursa_ffi.UrsaException
import java.io.File

/** A core failure, with the core's own message for the screen. */
class UrsaCoreException(message: String) : CodedException("ERR_URSA", message, null)

/**
 * The Ursa core for the app: [UrsaCore] (Rust, through UniFFI) plus what only Android can do —
 * turning a content URI into a file the core can read, thumbnails, and the MediaStore.
 *
 * The account root never touches this module's storage: the app keeps it in the Keystore
 * (expo-secure-store) and hands it to [init].
 */
class UrsaCoreModule : Module() {
  private val core: UrsaCore by lazy { UrsaCore() }

  private val context: Context
    get() = appContext.reactContext ?: throw UrsaCoreException("the app context is gone")

  /** Turns core errors into JS errors carrying the core's message. */
  private suspend fun <T> call(block: suspend () -> T): T =
    try {
      block()
    } catch (e: UrsaException) {
      throw UrsaCoreException(e.message ?: "Ursa failed")
    }

  private suspend fun upload(uri: String, meta: Map<String, Any?>, task: String, staged: Boolean): Map<String, Any?> {
    // Copying out of the gallery and drawing the thumbnail happen here, before the core sees the
    // file; the time goes back with the result so the app's upload log can show it.
    val preparing = System.nanoTime()
    val prepared = withContext(Dispatchers.IO) { Media.prepare(context, Uri.parse(uri), meta) }
    val prepareMs = (System.nanoTime() - preparing) / 1_000_000.0
    try {
      val request =
        UploadRequest(
          path = prepared.path,
          name = prepared.name,
          mime = prepared.mime,
          createdMs = prepared.createdMs,
          modifiedMs = prepared.modifiedMs,
          width = prepared.width?.toUInt(),
          height = prepared.height?.toUInt(),
          thumbPath = prepared.thumbPath,
          dir = meta["dir"] as? String,
        )
      return call {
        val item = if (staged) core.uploadStaged(request, progress(task)) else core.upload(request, progress(task))
        item.toMap() + ("prepareMs" to prepareMs)
      }
    } finally {
      withContext(Dispatchers.IO) { prepared.cleanup() }
    }
  }

  private fun progress(task: String) =
    object : ProgressListener {
      override fun onProgress(done: ULong, total: ULong) {
        WorkService.moved()
        sendEvent("onProgress", mapOf("task" to task, "done" to done.toDouble(), "total" to total.toDouble()))
      }
    }

  /**
   * Someone else's file in the cache, fetched once into `files/<key>`. The core names what it
   * writes, so it goes to a folder of its own first, and a download cut short is never taken for
   * the file.
   */
  private suspend fun borrowed(key: String, name: String, fetch: suspend (String) -> List<String>): String {
    val dir = File(context.cacheDir, "files/${key.replace(Regex("[^A-Za-z0-9-]"), "-")}").apply { mkdirs() }
    val out = File(dir, Media.safeName(name))
    if (!out.exists()) {
      val part = File(dir, "part-${System.nanoTime()}").apply { mkdirs() }
      try {
        val got = call { fetch(part.absolutePath) }.firstOrNull() ?: throw UrsaCoreException("the file is gone")
        if (!File(got).renameTo(out) && !out.exists()) throw UrsaCoreException("could not keep $name")
      } finally {
        part.deleteRecursively()
      }
    }
    return Uri.fromFile(out).toString()
  }

  private fun deviceName(): String =
    Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME)?.takeIf { it.isNotBlank() }
      ?: "${Build.MANUFACTURER.replaceFirstChar { it.uppercase() }} ${Build.MODEL}"

  override fun definition() = ModuleDefinition {
    Name("UrsaCore")

    Events("onProgress", "onLinkCode", "onLinkRequest", "onLinkConfirm")

    AsyncFunction("init") Coroutine { accountKey: String?, relays: List<String>, relayToken: String? ->
      val dir = File(context.filesDir, "ursa").apply { mkdirs() }
      call { core.init(dir.absolutePath, accountKey, relays, relayToken, deviceName(), "android").toMap() }
    }

    AsyncFunction("shutdown") Coroutine { -> call { core.shutdown() } }

    Function("configureTelemetry") { endpoint: String, instanceId: String, version: String ->
      core.configureTelemetry(endpoint, instanceId, version)
    }

    Function("flushTelemetry") { core.flushTelemetry() }

    AsyncFunction("status") Coroutine { -> call { core.status().toMap() } }

    AsyncFunction("refresh") Coroutine { -> call { core.refresh().toMap() } }

    AsyncFunction("createAccount") Coroutine { name: String -> call { core.createAccount(name).toMap() } }

    AsyncFunction("recoverPhrase") Coroutine { phrase: String -> call { core.recoverPhrase(phrase).toMap() } }

    AsyncFunction("recoverKeyFile") Coroutine { uri: String, passphrase: String ->
      val json = withContext(Dispatchers.IO) {
        context.contentResolver.openInputStream(Uri.parse(uri))?.use { it.readBytes().decodeToString() }
          ?: throw UrsaCoreException("could not read the key file")
      }
      call { core.recoverKeyFile(json, passphrase).toMap() }
    }

    AsyncFunction("linkJoin") Coroutine { code: String ->
      val listener = object : JoinListener {
        override fun onConfirm(code: String) = sendEvent("onLinkConfirm", mapOf("code" to code))
      }
      call { core.linkJoin(code, listener).toMap() }
    }

    AsyncFunction("linkOffer") Coroutine { ->
      val listener = object : OfferListener {
        override fun onCode(code: String) = sendEvent("onLinkCode", mapOf("code" to code))

        override fun onRequest(name: String, platform: String, confirm: String) =
          sendEvent("onLinkRequest", mapOf("name" to name, "platform" to platform, "code" to confirm))
      }
      call { core.linkOffer(listener) }
    }

    AsyncFunction("linkDecide") Coroutine { accept: Boolean -> call { core.linkDecide(accept) } }

    AsyncFunction("linkCancel") Coroutine { -> call { core.linkCancel() } }

    AsyncFunction("pool") Coroutine { -> call { core.pool().map { it.toMap() } } }

    AsyncFunction("claimNode") Coroutine { link: String, label: String -> call { core.claimNode(link, label) } }

    AsyncFunction("forgetNode") Coroutine { nodeId: String -> call { core.forgetNode(nodeId) } }

    AsyncFunction("invite") Coroutine { -> call { core.invite() } }

    AsyncFunction("befriend") Coroutine { invite: String, quotaGb: Double ->
      call {
        val f = core.befriend(invite, quotaGb.toLong().toULong())
        mapOf("accountId" to f.accountId, "name" to f.name, "nodes" to f.nodes.toInt())
      }
    }

    AsyncFunction("recoveryPhrase") Coroutine { -> call { core.recoveryPhrase() } }

    /** Writes the key file into this app's cache and returns its path, for the share sheet. */
    AsyncFunction("exportKeyFile") Coroutine { passphrase: String ->
      val json = call { core.keyFile(passphrase) }
      withContext(Dispatchers.IO) {
        val dir = File(context.cacheDir, "export").apply { mkdirs() }
        val f = File(dir, "ursa-account.ursa-key")
        f.writeText(json)
        Uri.fromFile(f).toString()
      }
    }

    AsyncFunction("list") Coroutine { -> call { core.list().map { it.toMap() } } }

    /** Every folder and every file, with each file's folder. */
    AsyncFunction("tree") Coroutine { ->
      call {
        val t = core.tree()
        mapOf(
          "folders" to t.folders.map { mapOf("id" to it.id, "parent" to it.parent, "name" to it.name, "path" to it.path) },
          "files" to t.files.map { it.toMap() },
        )
      }
    }

    /** Changes the tree in one library change; `editsJson` as `ursa_client::Edit` reads it. Resolves with the folders it made. */
    AsyncFunction("edit") Coroutine { editsJson: String -> call { core.edit(editsJson) } }

    AsyncFunction("thumb") Coroutine { fileId: String -> call { Uri.fromFile(File(core.thumb(fileId))).toString() } }

    /**
     * Uploads a file:// or content:// URI. A content URI is copied to the cache first, since
     * the core reads paths. `meta` may carry name, mime, createdMs, width and height.
     */
    AsyncFunction("upload") Coroutine { uri: String, meta: Map<String, Any?>, task: String ->
      upload(uri, meta, task, staged = false)
    }

    /** Uploads without writing the library entry; `commitUploads` writes a batch of them at once. */
    AsyncFunction("uploadStaged") Coroutine { uri: String, meta: Map<String, Any?>, task: String ->
      upload(uri, meta, task, staged = true)
    }

    /** Writes every staged upload into the library in one change; resolves with how many. */
    AsyncFunction("commitUploads") Coroutine { -> call { core.commitUploads().toInt() } }

    /** Long work is running: keep going with the app off screen, and say so in a notification. */
    Function("workRunning") { title: String, done: Int, total: Int, upload: Boolean ->
      WorkService.show(context, title, done, total, upload)
    }

    Function("workStopped") { WorkService.stop(context) }

    /**
     * Resolves after `ms`, once there is a network. For waiting between tries: JavaScript timers
     * do not run while the app is off screen.
     */
    AsyncFunction("waitForNetwork") Coroutine { ms: Double ->
      delay(ms.toLong())
      WorkService.awaitNetwork(context)
    }

    /**
     * Keeps read access to picked documents. Without this it ends with the activity that picked
     * them, so swiping the app away would fail the rest of the queue.
     */
    Function("keepAccess") { uris: List<String> ->
      for (uri in uris) {
        try {
          context.contentResolver.takePersistableUriPermission(Uri.parse(uri), Intent.FLAG_GRANT_READ_URI_PERMISSION)
        } catch (_: SecurityException) {
          // The provider does not offer it: readable for as long as the activity lives.
        }
      }
    }

    Function("releaseAccess") { uri: String ->
      try {
        context.contentResolver.releasePersistableUriPermission(Uri.parse(uri), Intent.FLAG_GRANT_READ_URI_PERMISSION)
      } catch (_: SecurityException) {
        // It was never kept.
      }
    }

    /** Downloads into the cache (once) and returns the file's URI, for viewing or sharing. */
    AsyncFunction("download") Coroutine { fileId: String, name: String, task: String ->
      val dir = File(context.cacheDir, "files/$fileId").apply { mkdirs() }
      val out = File(dir, Media.safeName(name))
      if (!out.exists()) {
        call { core.download(fileId, out.absolutePath, progress(task)) }
      }
      Uri.fromFile(out).toString()
    }

    /** Copies a downloaded file into the shared gallery (or Downloads, for documents). */
    AsyncFunction("saveToDevice") Coroutine { fileUri: String, name: String, mime: String ->
      withContext(Dispatchers.IO) { Media.saveToDevice(context, File(Uri.parse(fileUri).path!!), name, mime) }
    }

    /** Opens a downloaded file in whatever app handles its type ("Open with"). */
    Function("open") { fileUri: String, mime: String ->
      val file = File(Uri.parse(fileUri).path!!)
      val uri = androidx.core.content.FileProvider.getUriForFile(context, "${context.packageName}.ursa.files", file)
      val intent = android.content.Intent(android.content.Intent.ACTION_VIEW)
        .setDataAndType(uri, mime.ifBlank { "*/*" })
        .addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION or android.content.Intent.FLAG_ACTIVITY_NEW_TASK)
      try {
        context.startActivity(android.content.Intent.createChooser(intent, null).addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK))
      } catch (_: android.content.ActivityNotFoundException) {
        throw UrsaCoreException("No app on this phone opens ${mime.ifBlank { "this file" }}")
      }
    }

    AsyncFunction("delete") Coroutine { fileId: String ->
      call { core.delete(fileId) }
      File(context.cacheDir, "files/$fileId").deleteRecursively()
      Unit
    }

    /** Several files in one library change: one index upload and one head save for all of them. */
    AsyncFunction("deleteMany") Coroutine { fileIds: List<String> ->
      call { core.deleteMany(fileIds) }
      fileIds.forEach { File(context.cacheDir, "files/$it").deleteRecursively() }
      Unit
    }

    /** The account's share links, newest first. */
    AsyncFunction("shares") Coroutine { -> call { core.shares().map { it.toMap() } } }

    /** Makes a share link; `request` as `ShareRequest` in index.ts. */
    AsyncFunction("share") Coroutine { request: Map<String, Any?> ->
      val share =
        ShareRequest(
          fileIds = (request["fileIds"] as? List<*>)?.filterIsInstance<String>() ?: emptyList(),
          folderIds = (request["folderIds"] as? List<*>)?.filterIsInstance<String>() ?: emptyList(),
          name = request["name"] as? String ?: "",
          expiresInMs = (request["expiresInMs"] as? Number)?.toLong() ?: throw UrsaCoreException("the link needs an expiry"),
          uses = (request["uses"] as? Number)?.toInt()?.toUInt(),
          passphrase = (request["passphrase"] as? String)?.takeIf { it.isNotEmpty() },
          gatewayOnly = request["gatewayOnly"] as? Boolean ?: false,
          albumIds = (request["albumIds"] as? List<*>)?.filterIsInstance<String>() ?: emptyList(),
        )
      call { core.share(share).toMap() }
    }

    /** Stops a share link everywhere it can, and forgets it. */
    AsyncFunction("stopShare") Coroutine { id: String ->
      call {
        val r = core.stopShare(id)
        mapOf("gateway" to r.gateway, "homeNodes" to r.homeNodes.toInt(), "nodes" to r.nodes.toInt())
      }
    }

    // Someone else's share link. JSON as `ursa_client::links` writes it.
    AsyncFunction("openLink") Coroutine { url: String, passphrase: String? -> call { core.openLink(url, passphrase) } }

    AsyncFunction("closeLink") Coroutine { linkId: String -> call { core.closeLink(linkId) } }

    AsyncFunction("linkThumb") Coroutine { linkId: String, file: Int ->
      call { Uri.fromFile(File(core.linkThumb(linkId, file.toUInt()))).toString() }
    }

    AsyncFunction("downloadLinkFile") Coroutine { linkId: String, file: Int, name: String, task: String ->
      borrowed("link-$linkId-$file", name) { dir -> core.downloadLink(linkId, listOf(file.toUInt()), dir, progress(task)) }
    }

    AsyncFunction("importLink") Coroutine { linkId: String, files: List<Int>, dir: String?, task: String ->
      call { imported(core.importLink(linkId, files.map { it.toUInt() }, dir, progress(task))) }
    }

    // Albums. JSON as `ursa_client::albums` writes it.
    AsyncFunction("albums") Coroutine { -> call { core.albumsJson() } }

    AsyncFunction("album") Coroutine { albumId: String -> call { core.albumJson(albumId) } }

    AsyncFunction("syncAlbums") Coroutine { -> call { core.syncAlbumsJson() } }

    AsyncFunction("createAlbum") Coroutine { name: String, fileIds: List<String> -> call { core.createAlbum(name, fileIds) } }

    AsyncFunction("renameAlbum") Coroutine { albumId: String, name: String -> call { core.renameAlbum(albumId, name) } }

    AsyncFunction("deleteAlbum") Coroutine { albumId: String -> call { core.deleteAlbum(albumId) } }

    AsyncFunction("setAlbumCover") Coroutine { albumId: String, fileId: String? -> call { core.setAlbumCover(albumId, fileId) } }

    AsyncFunction("addToAlbum") Coroutine { albumId: String, fileIds: List<String> -> call { core.addToAlbum(albumId, fileIds) } }

    AsyncFunction("removeFromAlbum") Coroutine { albumId: String, fileIds: List<String> ->
      call { core.removeFromAlbum(albumId, fileIds) }
    }

    AsyncFunction("setAlbumMembers") Coroutine { albumId: String, membersJson: String ->
      call { core.setAlbumMembers(albumId, membersJson) }
    }

    AsyncFunction("joinAlbum") Coroutine { albumId: String -> call { core.joinAlbum(albumId) } }

    AsyncFunction("leaveAlbum") Coroutine { albumId: String -> call { core.leaveAlbum(albumId) } }

    AsyncFunction("albumThumb") Coroutine { albumId: String, key: String ->
      call { Uri.fromFile(File(core.albumThumb(albumId, key))).toString() }
    }

    AsyncFunction("downloadAlbumFile") Coroutine { albumId: String, key: String, name: String, task: String ->
      borrowed("album-$key", name) { dir -> core.downloadAlbum(albumId, listOf(key), dir, progress(task)) }
    }

    AsyncFunction("importAlbum") Coroutine { albumId: String, keys: List<String>, dir: String?, task: String ->
      call { imported(core.importAlbum(albumId, keys, dir, progress(task))) }
    }

    // Invite links to albums, for people who aren't friends.
    AsyncFunction("createAlbumLink") Coroutine { albumId: String, role: String, expiresInMs: Double, uses: Int?, approve: Boolean ->
      call { core.createAlbumLink(albumId, role, expiresInMs.toLong(), uses?.toUInt(), approve) }
    }

    AsyncFunction("albumLinks") Coroutine { albumId: String -> call { core.albumLinksJson(albumId) } }

    AsyncFunction("stopAlbumLink") Coroutine { linkId: String -> call { core.stopAlbumLink(linkId) } }

    AsyncFunction("answerAlbumRequest") Coroutine { albumId: String, account: String, accept: Boolean ->
      call { core.answerAlbumRequest(albumId, account, accept) }
    }

    AsyncFunction("peekAlbumLink") Coroutine { link: String -> call { core.peekAlbumLinkJson(link) } }

    AsyncFunction("askForAlbum") Coroutine { link: String -> call { core.askForAlbum(link) } }

    AsyncFunction("cancelAlbumAsk") Coroutine { id: String -> call { core.cancelAlbumAsk(id) } }

    /** The gateway new links are made with; null: none is set up. */
    AsyncFunction("shareGateway") Coroutine { -> call { core.shareGateway() } }

    /** Sets the gateway for new links, after checking it answers; null: the built-in one. */
    AsyncFunction("setShareGateway") Coroutine { url: String? -> call { core.setShareGateway(url) } }

    AsyncFunction("repair") Coroutine { task: String ->
      call {
        val r = core.repair(progress(task))
        mapOf(
          "files" to r.files.toDouble(),
          "objectsChecked" to r.objectsChecked.toDouble(),
          "objectsRebuilt" to r.objectsRebuilt.toDouble(),
          "unrecoverable" to r.unrecoverable,
        )
      }
    }

    /** The storage report (protection, capacity, usage) as the core's JSON; `k`/`n` add a shape to the choices. */
    AsyncFunction("storage") Coroutine { k: Int?, n: Int? ->
      call { core.storageJson(k?.toUShort(), n?.toUShort()) }
    }

    /** Chooses the code for the account's files; both null: automatic. */
    AsyncFunction("setProtection") Coroutine { k: Int?, n: Int? ->
      call { core.setProtection(k?.toUShort(), n?.toUShort()) }
    }

    /** Moves every file to the chosen protection, with progress on `task`. */
    AsyncFunction("recode") Coroutine { task: String ->
      call {
        val r = core.recode(progress(task))
        mapOf(
          "files" to r.files.toDouble(),
          "recodedFiles" to r.recodedFiles.toDouble(),
          "objectsRecoded" to r.objectsRecoded.toDouble(),
          "shardsDeleted" to r.shardsDeleted.toDouble(),
          "failures" to r.failures,
        )
      }
    }

    AsyncFunction("setGive") Coroutine { bytes: Double -> call { core.setGive(bytes.toLong().toULong()) } }

    /** Deletes pieces nothing uses that are older than `graceHours` (null: the core's default). */
    AsyncFunction("collectGarbage") Coroutine { graceHours: Double? ->
      call {
        val r = core.collectGarbage(graceHours)
        mapOf(
          "nodesSwept" to r.nodesSwept.toDouble(),
          "nodesSkipped" to r.nodesSkipped.toDouble(),
          "deleted" to r.deleted.toDouble(),
          "bytesFreed" to r.bytesFreed.toDouble(),
          "keptYoung" to r.keptYoung.toDouble(),
        )
      }
    }

    AsyncFunction("signOut") Coroutine { ->
      call { core.signOut() }
      File(context.cacheDir, "files").deleteRecursively()
      Unit
    }
  }
}

private fun AccountKeys.toMap() =
  mapOf("accountId" to accountId, "accountKey" to accountKey, "relays" to relays, "relayToken" to relayToken)

private fun Status.toMap() =
  mapOf(
    "deviceId" to deviceId,
    "hasAccount" to hasAccount,
    "accountId" to accountId,
    "name" to name,
    "openError" to openError,
    "devices" to devices.map {
      mapOf(
        "deviceId" to it.deviceId,
        "name" to it.name,
        "platform" to it.platform,
        "addedMs" to it.addedMs.toDouble(),
        "thisDevice" to it.thisDevice,
      )
    },
    "homeNodes" to homeNodes.map { mapOf("id" to it.id, "label" to it.label) },
    "friends" to friends.map { mapOf("accountId" to it.accountId, "name" to it.name, "nodes" to it.nodes.toInt()) },
  )

private fun LibraryItem.toMap() =
  mapOf(
    "fileId" to fileId,
    "name" to name,
    "size" to size.toDouble(),
    "mime" to mime,
    "createdMs" to createdMs.toDouble(),
    "modifiedMs" to modifiedMs.toDouble(),
    "addedMs" to addedMs.toDouble(),
    "width" to width?.toInt(),
    "height" to height?.toInt(),
    "hasThumb" to hasThumb,
    "dir" to dir,
    "path" to path,
  )

private fun PoolNode.toMap() =
  mapOf(
    "id" to id,
    "label" to label,
    "owner" to owner,
    "reachable" to reachable,
    "path" to path,
    "role" to role,
    "usedBytes" to usedBytes?.toDouble(),
    "quotaBytes" to quotaBytes?.toDouble(),
    "version" to version,
    "backend" to backend,
    "error" to error,
  )

private fun ShareLinkInfo.toMap() =
  mapOf(
    "id" to id,
    "url" to url,
    "name" to name,
    "createdMs" to createdMs.toDouble(),
    "expiresMs" to expiresMs.toDouble(),
    "uses" to uses?.toInt(),
    "passphrase" to passphrase,
    "files" to files.toInt(),
    "bytes" to bytes.toDouble(),
    "madeOn" to madeOn,
    "expired" to expired,
    "direct" to direct,
  )

/** What Android knows about a file that the core does not. */
internal object Media {
  class Prepared(
    val path: String,
    val name: String?,
    val mime: String?,
    val createdMs: Long?,
    val modifiedMs: Long?,
    val width: Int?,
    val height: Int?,
    val thumbPath: String?,
    private val temp: List<File>,
  ) {
    fun cleanup() = temp.forEach { it.delete() }
  }

  private const val THUMB_LONG_SIDE = 640

  fun safeName(name: String): String = name.replace(Regex("[/\\\\:*?\"<>|\\x00-\\x1f]"), "_").ifBlank { "file" }

  fun prepare(context: Context, uri: Uri, meta: Map<String, Any?>): Prepared {
    val temp = mutableListOf<File>()
    var name = meta["name"] as? String
    var mime = meta["mime"] as? String
    val file: File
    if (uri.scheme == "file") {
      file = File(uri.path!!)
      name = name ?: file.name
    } else {
      context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
        if (c.moveToFirst()) name = name ?: c.getString(0)
      }
      mime = mime ?: context.contentResolver.getType(uri)
      val dir = File(context.cacheDir, "upload").apply { mkdirs() }
      file = File.createTempFile("up-", "-" + safeName(name ?: "file"), dir)
      temp += file
      context.contentResolver.openInputStream(uri)?.use { input -> file.outputStream().use { input.copyTo(it) } }
        ?: throw UrsaCoreException("could not read $uri")
    }
    if (mime == null) {
      mime = android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase())
    }
    var width = (meta["width"] as? Number)?.toInt()
    var height = (meta["height"] as? Number)?.toInt()
    val modified = (meta["modifiedMs"] as? Number)?.toLong() ?: file.lastModified().takeIf { it > 0 }
    var created = (meta["createdMs"] as? Number)?.toLong()

    var thumbPath: String? = null
    if (mime != null && (mime.startsWith("image/") || mime.startsWith("video/"))) {
      try {
        val size = android.util.Size(THUMB_LONG_SIDE, THUMB_LONG_SIDE)
        val bmp = if (mime.startsWith("image/")) {
          android.media.ThumbnailUtils.createImageThumbnail(file, size, null)
        } else {
          android.media.ThumbnailUtils.createVideoThumbnail(file, size, null)
        }
        val out = File(File(context.cacheDir, "upload").apply { mkdirs() }, "thumb-${System.nanoTime()}.jpg")
        out.outputStream().use { bmp.compress(android.graphics.Bitmap.CompressFormat.JPEG, 82, it) }
        bmp.recycle()
        temp += out
        thumbPath = out.absolutePath
      } catch (_: Exception) {
        // No thumbnail: the gallery shows a placeholder.
      }
      if (mime.startsWith("image/")) {
        if (width == null || height == null) {
          val o = android.graphics.BitmapFactory.Options().apply { inJustDecodeBounds = true }
          android.graphics.BitmapFactory.decodeFile(file.absolutePath, o)
          if (o.outWidth > 0) {
            width = o.outWidth
            height = o.outHeight
          }
        }
        if (created == null) created = exifTaken(file)
      } else if (width == null || height == null || created == null) {
        android.media.MediaMetadataRetriever().use { r ->
          try {
            r.setDataSource(file.absolutePath)
            val w = r.extractMetadata(android.media.MediaMetadataRetriever.METADATA_KEY_VIDEO_WIDTH)?.toIntOrNull()
            val h = r.extractMetadata(android.media.MediaMetadataRetriever.METADATA_KEY_VIDEO_HEIGHT)?.toIntOrNull()
            val rot = r.extractMetadata(android.media.MediaMetadataRetriever.METADATA_KEY_VIDEO_ROTATION)?.toIntOrNull() ?: 0
            if (width == null && w != null && h != null) {
              width = if (rot % 180 == 0) w else h
              height = if (rot % 180 == 0) h else w
            }
          } catch (_: Exception) {
          }
        }
      }
    }
    return Prepared(file.absolutePath, name, mime, created ?: modified, modified, width, height, thumbPath, temp)
  }

  private fun exifTaken(file: File): Long? =
    try {
      val exif = android.media.ExifInterface(file.absolutePath)
      exif.dateTimeOriginal.takeIf { it > 0 } ?: exif.dateTime.takeIf { it > 0 }
    } catch (_: Exception) {
      null
    }

  fun saveToDevice(context: Context, file: File, name: String, mime: String): String {
    val resolver = context.contentResolver
    val (collection, dir) = when {
      mime.startsWith("image/") -> MediaStore.Images.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY) to "Pictures/Ursa"
      mime.startsWith("video/") -> MediaStore.Video.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY) to "Movies/Ursa"
      else -> MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY) to "Download/Ursa"
    }
    val values = ContentValues().apply {
      put(MediaStore.MediaColumns.DISPLAY_NAME, name)
      put(MediaStore.MediaColumns.MIME_TYPE, mime)
      put(MediaStore.MediaColumns.RELATIVE_PATH, dir)
      put(MediaStore.MediaColumns.IS_PENDING, 1)
    }
    val uri = resolver.insert(collection, values) ?: throw UrsaCoreException("could not save $name")
    resolver.openOutputStream(uri)?.use { out -> file.inputStream().use { it.copyTo(out) } }
    values.clear()
    values.put(MediaStore.MediaColumns.IS_PENDING, 0)
    resolver.update(uri, values, null, null)
    return uri.toString()
  }
}

private fun imported(done: uniffi.ursa_ffi.Imported): Map<String, Any> =
  mapOf("added" to done.items.size, "already" to done.already.toInt())
