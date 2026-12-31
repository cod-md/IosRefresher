package io.github.souitouiop.iloader.platform

import android.content.Context
import android.net.LocalServerSocket
import android.net.LocalSocket
import android.os.ParcelFileDescriptor
import android.os.Process
import android.util.Log
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.File
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

sealed interface RootStatus {
    data object Checking : RootStatus
    data class KernelSuActive(val version: String) : RootStatus
    data class GenericRootActive(val detail: String) : RootStatus
    data class Unavailable(val reason: String) : RootStatus
}

data class UsbDeviceEntry(
    val usbfsPath: String,
    val productId: Int,
    val serial: String,
    val productName: String,
)

/**
 * KernelSU-first USB host bridge.
 *
 * Uses root (`su`) to scan `/sys/bus/usb/devices` for Apple iOS/iPadOS devices
 * (`05ac:1290..12af` / `05ac:1901..1905`) without Android's USB permission dialog,
 * launches the bundled `libksu_usb_helper.so` binary as root to open `/dev/bus/usb/BBB/DDD`,
 * claim the usbmux interface, and pass the open fd over an abstract Unix socket via `SCM_RIGHTS`.
 */
class KernelSuUsbHost(
    context: Context,
    private val sink: UsbSink,
) {
    private val context = context.applicationContext
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val mutex = Mutex()
    private val nonce = AtomicInteger(0)

    private val openFds = HashMap<String, ParcelFileDescriptor>()
    private val _rootStatus = MutableStateFlow<RootStatus>(RootStatus.Checking)
    val rootStatus: StateFlow<RootStatus> = _rootStatus.asStateFlow()

    private val _detectedUsb = MutableStateFlow<List<UsbDeviceEntry>>(emptyList())
    val detectedUsb: StateFlow<List<UsbDeviceEntry>> = _detectedUsb.asStateFlow()

    private var watchJob: Job? = null

    fun isRootActive(): Boolean =
        _rootStatus.value is RootStatus.KernelSuActive || _rootStatus.value is RootStatus.GenericRootActive

    fun start() {
        if (watchJob?.isActive == true) return
        watchJob = scope.launch {
            checkRoot()
            if (isRootActive()) {
                rescan()
                while (isActive) {
                    delay(2500)
                    if (isRootActive()) {
                        rescan()
                    }
                }
            }
        }
    }

    suspend fun recheckAndStart(): RootStatus {
        val status = checkRoot()
        if (isRootActive()) {
            rescan()
            if (watchJob?.isActive != true) {
                watchJob = scope.launch {
                    while (isActive) {
                        delay(2500)
                        if (isRootActive()) {
                            rescan()
                        }
                    }
                }
            }
        }
        return status
    }

    fun stop() {
        watchJob?.cancel()
        watchJob = null
        scope.launch {
            mutex.withLock {
                openFds.keys.toList().forEach { detachLocked(it) }
            }
        }
    }

    suspend fun checkRoot(): RootStatus = withContext(Dispatchers.IO) {
        val status = runCatching {
            val idOut = runSu("id", timeoutSec = 8)
            if (idOut == null || !idOut.contains("uid=0")) {
                return@runCatching RootStatus.Unavailable(
                    "Grant root access to Ios Refresher in KernelSU Manager (falling back to standard USB).",
                )
            }
            val ksuProbe = runSu(
                "if [ -x /data/adb/ksu/bin/ksud ]; then /data/adb/ksu/bin/ksud -V 2>/dev/null || echo KSU; " +
                    "elif su -V >/dev/null 2>&1; then su -v 2>/dev/null || su -V 2>/dev/null; " +
                    "else echo ROOT; fi",
                timeoutSec = 5,
            )?.trim().orEmpty()
            val helperExists = File(context.applicationInfo.nativeLibraryDir, HELPER_NAME).exists()
            if (!helperExists) {
                Log.w(TAG, "$HELPER_NAME missing in ${context.applicationInfo.nativeLibraryDir}")
            }
            if (ksuProbe.contains("ksu", ignoreCase = true) ||
                ksuProbe.contains("KernelSU", ignoreCase = true) ||
                runSu("[ -d /data/adb/ksu ] && echo YES", timeoutSec = 4)?.contains("YES") == true
            ) {
                val label = ksuProbe.ifEmpty { "KernelSU" }.take(32)
                RootStatus.KernelSuActive(label)
            } else {
                RootStatus.GenericRootActive(ksuProbe.ifEmpty { "su" }.take(32))
            }
        }.getOrElse { err ->
            RootStatus.Unavailable(err.message ?: "Root check failed")
        }
        _rootStatus.value = status
        status
    }

    suspend fun rescan(): Unit = mutex.withLock {
        if (!isRootActive()) {
            _detectedUsb.value = emptyList()
            return@withLock
        }
        val entries = scanAppleUsbDevices()
        _detectedUsb.value = entries

        val currentPaths = entries.map { it.usbfsPath }.toSet()
        // Detach any device that was unplugged
        openFds.keys.filter { it !in currentPaths }.forEach { path ->
            detachLocked(path)
        }
        // Attach newly plugged Apple devices
        for (entry in entries) {
            if (!openFds.containsKey(entry.usbfsPath)) {
                attachWithHelperLocked(entry)
            }
        }
    }

    fun onDeviceDetachedHint() {
        scope.launch {
            if (isRootActive()) rescan()
        }
    }

    private fun detachLocked(path: String) {
        sink.detachUsbDevice(path)
        openFds.remove(path)?.let { pfd ->
            runCatching { pfd.close() }
        }
        Log.i(TAG, "detached root USB device $path")
    }

    private suspend fun scanAppleUsbDevices(): List<UsbDeviceEntry> = withContext(Dispatchers.IO) {
        val script = """
            for d in /sys/bus/usb/devices/*; do
              [ -r "${'$'}d/idVendor" ] || continue
              vid=$(cat "${'$'}d/idVendor" 2>/dev/null)
              [ "${'$'}vid" = "05ac" ] || continue
              pid=$(cat "${'$'}d/idProduct" 2>/dev/null)
              bus=$(cat "${'$'}d/busnum" 2>/dev/null)
              dev=$(cat "${'$'}d/devnum" 2>/dev/null)
              [ -n "${'$'}bus" ] && [ -n "${'$'}dev" ] || continue
              ser=$(cat "${'$'}d/serial" 2>/dev/null | tr '\t\r\n' '   ')
              prod=$(cat "${'$'}d/product" 2>/dev/null | tr '\t\r\n' '   ')
              printf '%s\t%s\t%s\t%s\t%s\n' "${'$'}bus" "${'$'}dev" "${'$'}pid" "${'$'}ser" "${'$'}prod"
            done
        """.trimIndent()
        val output = runSu(script, timeoutSec = 6) ?: return@withContext emptyList()
        buildList {
            for (line in output.lineSequence()) {
                val parts = line.split('\t')
                if (parts.size < 3) continue
                val bus = parts[0].trim().toIntOrNull() ?: continue
                val dev = parts[1].trim().toIntOrNull() ?: continue
                val pid = parts[2].trim().toIntOrNull(16) ?: continue
                if (!isMuxPid(pid)) continue
                val serial = parts.getOrNull(3)?.trim().orEmpty()
                val product = parts.getOrNull(4)?.trim().orEmpty().ifEmpty { "Apple Device" }
                val path = "/dev/bus/usb/%03d/%03d".format(bus, dev)
                add(UsbDeviceEntry(path, pid, serial, product))
            }
        }
    }

    private suspend fun attachWithHelperLocked(entry: UsbDeviceEntry) = withContext(Dispatchers.IO) {
        val helper = File(context.applicationInfo.nativeLibraryDir, HELPER_NAME)
        if (!helper.exists()) {
            Log.w(TAG, "Root helper missing at ${helper.path}")
            return@withContext
        }

        val sockName = "iosrefresher_usb_${Process.myPid()}_${nonce.incrementAndGet()}"
        var server: LocalServerSocket? = null
        var client: LocalSocket? = null
        var helperProc: java.lang.Process? = null
        try {
            server = LocalServerSocket(sockName)
            val safePath = shellQuote(entry.usbfsPath)
            val safeSerial = shellQuote(entry.serial)
            val cmd = "${shellQuote(helper.path)} ${shellQuote(sockName)} $safePath $safeSerial"
            helperProc = ProcessBuilder("su", "-c", cmd)
                .redirectErrorStream(true)
                .start()

            // Wait for helper connection in a short loop so accept doesn't block forever.
            val accepted = acceptWithTimeout(server, timeoutMs = 4500)
            if (accepted == null) {
                Log.w(TAG, "Timed out waiting for $HELPER_NAME on ${entry.usbfsPath}")
                helperProc.destroyForcibly()
                return@withContext
            }
            client = accepted
            client.soTimeout = 4000

            val input = client.inputStream
            val lineBytes = ByteArrayOutputStream()
            val buf = ByteArray(1024)
            while (true) {
                val read = input.read(buf)
                if (read <= 0) break
                val nl = (0 until read).firstOrNull { buf[it] == '\n'.code.toByte() } ?: -1
                if (nl >= 0) {
                    lineBytes.write(buf, 0, nl)
                    break
                } else {
                    lineBytes.write(buf, 0, read)
                    if (lineBytes.size() > 8192) break
                }
            }
            val jsonText = lineBytes.toString(Charsets.UTF_8.name()).trim()
            if (jsonText.isEmpty()) {
                Log.w(TAG, "Empty response from $HELPER_NAME for ${entry.usbfsPath}")
                return@withContext
            }
            val json = JSONObject(jsonText)
            if (!json.optBoolean("ok", false)) {
                Log.w(TAG, "$HELPER_NAME failed for ${entry.usbfsPath}: ${json.optString("error")}")
                return@withContext
            }

            val fds = client.ancillaryFileDescriptors
            val rawFd = fds?.firstOrNull()
            if (rawFd == null) {
                Log.w(TAG, "No USB file descriptor received from $HELPER_NAME")
                return@withContext
            }

            // Duplicate into a self-owned ParcelFileDescriptor before closing the socket.
            val dupedPfd = ParcelFileDescriptor.dup(rawFd)
            try {
                sink.attachUsbDevice(
                    fd = dupedPfd.fd,
                    serial = json.optString("serial", entry.serial).ifEmpty { entry.serial },
                    productId = json.optInt("productId", entry.productId),
                    epIn = json.optInt("epIn"),
                    epOut = json.optInt("epOut"),
                    maxPacketOut = json.optInt("maxPacketOut", 512),
                    name = entry.usbfsPath,
                )
                openFds[entry.usbfsPath] = dupedPfd
                Log.i(TAG, "Attached Apple device via KernelSU root: ${entry.usbfsPath} (${entry.productName})")
            } catch (t: Throwable) {
                runCatching { dupedPfd.close() }
                Log.w(TAG, "sink.attachUsbDevice failed for ${entry.usbfsPath}", t)
            }
        } catch (t: Throwable) {
            Log.w(TAG, "Root USB attach failed for ${entry.usbfsPath}", t)
        } finally {
            runCatching { client?.close() }
            runCatching { server?.close() }
            runCatching { helperProc?.waitFor(2, TimeUnit.SECONDS) }
            runCatching { helperProc?.destroy() }
        }
    }

    private fun acceptWithTimeout(server: LocalServerSocket, timeoutMs: Long): LocalSocket? {
        var result: LocalSocket? = null
        val t = Thread {
            result = runCatching { server.accept() }.getOrNull()
        }
        t.start()
        t.join(timeoutMs)
        if (t.isAlive) {
            runCatching { server.close() }
            t.join(250)
        }
        return result
    }

    private fun runSu(command: String, timeoutSec: Long): String? = runCatching {
        val proc = ProcessBuilder("su", "-c", command)
            .redirectErrorStream(false)
            .start()
        val finished = proc.waitFor(timeoutSec, TimeUnit.SECONDS)
        if (!finished) {
            proc.destroyForcibly()
            return@runCatching null
        }
        if (proc.exitValue() != 0) return@runCatching null
        proc.inputStream.bufferedReader().use { it.readText() }
    }.getOrNull()

    private fun shellQuote(s: String): String = "'" + s.replace("'", "'\\''") + "'"

    private fun isMuxPid(pid: Int): Boolean =
        pid in 0x1290..0x12af || pid in 0x1901..0x1905

    private companion object {
        const val TAG = "iosrefresher-ksu"
        const val HELPER_NAME = "libksu_usb_helper.so"
    }
}
