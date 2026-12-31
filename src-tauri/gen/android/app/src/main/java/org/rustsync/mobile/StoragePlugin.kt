package org.rustsync.mobile

import android.app.Activity
import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.Intent
import android.graphics.Bitmap
import android.media.MediaMetadataRetriever
import android.util.Base64
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.Settings
import android.provider.DocumentsContract
import android.webkit.MimeTypeMap
import androidx.activity.result.ActivityResult
import androidx.core.content.FileProvider
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import com.journeyapps.barcodescanner.ScanOptions
import com.journeyapps.barcodescanner.ScanIntentResult
import android.content.pm.PackageManager
import java.io.ByteArrayOutputStream
import java.io.File
import java.util.concurrent.Executors

@InvokeArg
internal class ImportArgs {
    var dismiss: String? = null
    var ticket: String? = null
    var directory: String = ""
}

@InvokeArg
internal class SyncScheduleArgs {
    var enabled: Boolean = false
}

@InvokeArg
internal class OpenFileArgs {
    lateinit var path: String
}

@TauriPlugin
class StoragePlugin(private val host: Activity) : Plugin(host) {
    @Command
    fun scheduleSync(invoke: Invoke) {
        val enabled = invoke.parseArgs(SyncScheduleArgs::class.java).enabled
        if (SyncJob.configure(host, enabled)) invoke.resolve(JSObject())
        else invoke.reject("系统未能安排后台同步")
    }

    private val localNetwork = "android.permission.ACCESS_LOCAL_NETWORK"
    private var requestedNetwork = false

    @Command
    fun networkPermission(invoke: Invoke) {
        // Earlier systems do not know this permission. On API 37 even a
        // compatibility grant for target 36 can be revoked in Settings.
        val supported = Build.VERSION.SDK_INT >= 37
        invoke.resolve(JSObject().apply {
            put("supported", supported)
            put("granted", !supported || host.checkSelfPermission(localNetwork) == PackageManager.PERMISSION_GRANTED)
        })
    }

    @Command
    fun manageNetwork(invoke: Invoke) {
        host.runOnUiThread {
            try {
                if (Build.VERSION.SDK_INT >= 37 && host.applicationInfo.targetSdkVersion >= 37 &&
                    !requestedNetwork && host.checkSelfPermission(localNetwork) != PackageManager.PERMISSION_GRANTED) {
                    requestedNetwork = true
                    (host as MainActivity).requestNetworkAccess(localNetwork)
                } else {
                    host.startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                        Uri.parse("package:" + host.packageName)))
                }
                invoke.resolve(JSObject())
            } catch (_: Exception) {
                invoke.reject("请在系统设置中打开 RustSync 的应用权限。")
            }
        }
    }

    @Command
    fun scanInvitation(invoke: Invoke) {
        host.runOnUiThread {
            if (!host.packageManager.hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY)) {
                invoke.reject("这台设备没有摄像头，请手动粘贴共享码。")
                return@runOnUiThread
            }
            val options = ScanOptions().setDesiredBarcodeFormats(ScanOptions.QR_CODE)
                .setPrompt("将另一台设备的共享二维码放入框内")
                .setBeepEnabled(false)
                .setOrientationLocked(false)
            try {
                startActivityForResult(invoke, options.createScanIntent(host), "afterScan")
            } catch (_: Exception) {
                invoke.reject("无法打开相机，请手动粘贴共享码。")
            }
        }
    }

    @ActivityCallback
    fun afterScan(invoke: Invoke, result: ActivityResult) {
        val scan = ScanIntentResult.parseActivityResult(result.resultCode, result.data)
        if (scan.contents == null && host.checkSelfPermission(android.Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            invoke.reject("未获得相机权限。请在系统设置中允许使用相机，或手动粘贴共享码。")
        } else {
            invoke.resolve(JSObject().apply { put("code", scan.contents ?: "") })
        }
    }

    private val covers = Executors.newSingleThreadExecutor()
    private val imports = Executors.newSingleThreadExecutor()

    @Command
    fun incomingFiles(invoke: Invoke) {
        val args = invoke.parseArgs(ImportArgs::class.java)
        host.runOnUiThread {
            val activity = host as MainActivity
            if (args.dismiss == activity.incoming?.first) activity.incoming = null
            val result = JSObject()
            activity.incoming?.let { (ticket, items) ->
                result.put("ticket", ticket)
                result.put("count", items.size)
            }
            invoke.resolve(result)
        }
    }

    @Command
    fun stageFiles(invoke: Invoke) {
        val ticket = invoke.parseArgs(ImportArgs::class.java).ticket
        host.runOnUiThread {
            if (ticket != null) {
                val items = (host as MainActivity).incoming
                if (items == null || ticket != items.first) invoke.reject("分享内容已变化，请重新确认")
                else copyFiles(invoke, items.second)
            } else try {
                val picker = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                    addCategory(Intent.CATEGORY_OPENABLE)
                    type = "*/*"
                    putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                }
                startActivityForResult(invoke, picker, "afterFiles")
            } catch (_: ActivityNotFoundException) {
                invoke.reject("无法打开系统文件选择器")
            }
        }
    }

    @ActivityCallback
    fun afterFiles(invoke: Invoke, result: ActivityResult) {
        val data = result.data
        val files = if (result.resultCode != Activity.RESULT_OK) emptyList() else
            data?.clipData?.let { clip -> (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri } }
                ?: listOfNotNull(data?.data)
        copyFiles(invoke, files.distinct())
    }

    private fun copyFiles(invoke: Invoke, items: List<Uri>) {
        val args = invoke.parseArgs(ImportArgs::class.java)
        imports.execute {
            try {
                val resolver = host.contentResolver
                val names = org.json.JSONArray()
                items.forEachIndexed { index, uri ->
                    require(uri.scheme == "content" && uri.authority != "${host.packageName}.fileprovider")
                    val column = android.provider.OpenableColumns.DISPLAY_NAME
                    val name = resolver.query(uri, arrayOf(column), null, null, null)?.use {
                        if (it.moveToFirst()) it.getString(0) else null
                    } ?: error("缺少文件名")
                    // Provider names never become staging paths.
                    val output = File(args.directory, index.toString())
                    resolver.openInputStream(uri)?.use { input ->
                        output.outputStream().use { input.copyTo(it) }
                    } ?: error("无法打开文件")
                    names.put(name)
                }
                val result = JSObject()
                result.put("names", names)
                invoke.resolve(result)
            } catch (_: Exception) {
                invoke.reject("无法读取分享文件，请检查文件访问权限和剩余空间后重试")
            }
        }
    }

    @Command
    fun videoCover(invoke: Invoke) {
        val path = invoke.parseArgs(OpenFileArgs::class.java).path
        covers.execute {
            try {
                val retriever = MediaMetadataRetriever()
                val frame = try {
                    File(path).inputStream().use { retriever.setDataSource(it.fd) }
                    if (Build.VERSION.SDK_INT >= 27) {
                        retriever.getScaledFrameAtTime(-1, MediaMetadataRetriever.OPTION_CLOSEST_SYNC, 512, 512)
                    } else {
                        @Suppress("DEPRECATION")
                        android.media.ThumbnailUtils.createVideoThumbnail(path,
                            android.provider.MediaStore.Video.Thumbnails.MINI_KIND)
                    }
                } finally {
                    retriever.release()
                } ?: error("No frame")
                val bytes = ByteArrayOutputStream()
                try {
                    check(frame.compress(Bitmap.CompressFormat.JPEG, 82, bytes))
                } finally {
                    frame.recycle()
                }
                val result = JSObject()
                result.put("jpeg", Base64.encodeToString(bytes.toByteArray(), Base64.NO_WRAP))
                invoke.resolve(result)
            } catch (_: Exception) {
                invoke.reject("无法提取视频封面")
            }
        }
    }

    private fun allowed() =
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.R && Environment.isExternalStorageManager()

    private fun root() = Environment.getExternalStorageDirectory()

    @Command
    fun openFile(invoke: Invoke) {
        val file = File(invoke.parseArgs(OpenFileArgs::class.java).path)
        if (!file.isFile || !file.canRead()) {
            invoke.reject("文件不存在或无法读取，请重新同步或检查存储权限。")
            return
        }
        host.runOnUiThread {
            try {
                val uri = FileProvider.getUriForFile(host, "${host.packageName}.fileprovider", file)
                val type = MimeTypeMap.getSingleton()
                    .getMimeTypeFromExtension(file.extension.lowercase()) ?: "*/*"
                val view = Intent(Intent.ACTION_VIEW).apply {
                    setDataAndType(uri, type)
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                }
                host.startActivity(Intent.createChooser(view, "打开方式"))
                invoke.resolve()
            } catch (_: ActivityNotFoundException) {
                invoke.reject("没有可打开此文件的应用。")
            } catch (_: RuntimeException) {
                invoke.reject("无法将文件交给其他应用，请检查存储权限。")
            }
        }
    }

    @Command
    fun access(invoke: Invoke) {
        val result = JSObject()
        if (allowed()) result.put("root", root().absolutePath)
        invoke.resolve(result)
    }

    @Command
    fun storagePermission(invoke: Invoke) {
        val status = JSObject()
        status.put("supported", Build.VERSION.SDK_INT >= Build.VERSION_CODES.R)
        status.put("granted", allowed())
        invoke.resolve(status)
    }

    @Command
    fun manageStorage(invoke: Invoke) {
        host.runOnUiThread {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) storagePermission(invoke)
            else requestAccess(invoke, "afterManageStorage")
        }
    }

    @ActivityCallback
    fun afterManageStorage(invoke: Invoke, result: ActivityResult) {
        storagePermission(invoke)
    }

    @Command
    fun chooseFolder(invoke: Invoke) {
        host.runOnUiThread {
            when {
                Build.VERSION.SDK_INT < Build.VERSION_CODES.R ->
                    invoke.reject("手机文件夹需要 Android 11 或更高版本。仍可输入名称使用应用内文件夹。")
                allowed() -> openPicker(invoke)
                else -> AlertDialog.Builder(host)
                    .setTitle("允许访问手机文件夹？")
                    .setMessage("同步需要读取、写入和重命名文件。请在系统设置中开启 RustSync 的“所有文件访问权限”。该权限覆盖共享存储，只有你选定并确认的文件夹会参与同步。")
                    .setPositiveButton("前往设置") { _, _ -> requestAccess(invoke) }
                    .setNegativeButton("取消") { _, _ -> invoke.resolve(JSObject()) }
                    .setOnCancelListener { invoke.resolve(JSObject()) }
                    .show()
            }
        }
    }

    private fun requestAccess(invoke: Invoke, callback: String = "afterSettings") {
        val intent = Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
            Uri.parse("package:" + host.packageName))
        try {
            try {
                startActivityForResult(invoke, intent, callback)
            } catch (_: ActivityNotFoundException) {
                startActivityForResult(invoke, Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION), callback)
            }
        } catch (_: RuntimeException) {
            invoke.reject("无法打开系统设置。请在手机设置的特殊应用权限中允许 RustSync 访问所有文件。")
        }
    }

    @ActivityCallback
    fun afterSettings(invoke: Invoke, result: ActivityResult) {
        // Settings activities may report RESULT_CANCELED even after a successful grant.
        if (allowed()) openPicker(invoke)
        else invoke.reject("未获得所有文件访问权限。你仍可输入名称使用应用内文件夹。")
    }

    private fun openPicker(invoke: Invoke) {
        val picker = Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).apply {
            putExtra(Intent.EXTRA_LOCAL_ONLY, true)
        }
        try {
            startActivityForResult(invoke, picker, "afterPicker")
        } catch (_: ActivityNotFoundException) {
            invoke.reject("无法启动系统文件夹选择器，请启用系统“文件”应用。")
        }
    }

    @ActivityCallback
    fun afterPicker(invoke: Invoke, result: ActivityResult) {
        val uri = result.data?.data
        if (result.resultCode != Activity.RESULT_OK || uri == null) {
            invoke.resolve(JSObject())
            return
        }
        if (!allowed()) {
            invoke.reject("访问权限已关闭，请重新授权。")
            return
        }

        // SAF identifiers are provider-specific. Never interpret arbitrary URI paths
        // as filesystem paths. The sync engine uses direct, writable local paths.
        val directory = runCatching { localDirectory(uri) }.getOrNull()
        if (directory == null) {
            invoke.reject("请选择手机内部存储中可读写的子文件夹。暂不支持云盘、虚拟目录和系统目录。")
            return
        }
        val selected = JSObject()
        selected.put("path", directory.absolutePath)
        invoke.resolve(selected)
    }

    private fun localDirectory(uri: Uri): File? {
        if (uri.scheme != "content" || !DocumentsContract.isTreeUri(uri)) return null
        val id = DocumentsContract.getTreeDocumentId(uri)
        val root = root().canonicalFile
        val folder = when (uri.authority) {
            "com.android.externalstorage.documents" -> {
                if (!id.startsWith("primary:")) return null
                val name = id.removePrefix("primary:")
                if (name.split('/').any { it.isEmpty() || it == "." || it == ".." }) return null
                File(root, name)
            }
            "com.android.providers.downloads.documents" -> {
                if (!id.startsWith("raw:")) return null
                File(id.removePrefix("raw:"))
            }
            else -> return null
        }
        if (!folder.absolutePath.startsWith(root.path + "/") ||
            folder.canonicalFile != folder || !folder.isDirectory ||
            !folder.canRead() || !folder.canWrite()) return null
        return folder
    }
}
