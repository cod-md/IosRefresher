package io.github.souitouiop.iloader.data

import android.content.Context
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.util.zip.ZipFile

data class CachedIpaEntry(
    val bundleId: String,
    val name: String,
    val version: String,
    val filePath: String,
    val sizeBytes: Long,
    val lastRefreshedEpochMs: Long,
) {
    /** Approximate remaining days under Apple's 7-day free developer signing window. */
    fun daysRemainingApprox(nowMs: Long = System.currentTimeMillis()): Double {
        if (lastRefreshedEpochMs <= 0L) return -1.0
        val elapsedDays = (nowMs - lastRefreshedEpochMs) / (1000.0 * 60.0 * 60.0 * 24.0)
        return 7.0 - elapsedDays
    }
}

/**
 * Local cache of imported `.ipa` files keyed by Bundle ID so sideloaded apps on a
 * connected iOS device can be re-signed and refreshed in place with one tap.
 */
class IpaCacheStore(context: Context) {
    private val dir = File(context.filesDir, "ipa_cache").apply { mkdirs() }
    private val indexFile = File(dir, "index.json")

    @Synchronized
    fun list(): Map<String, CachedIpaEntry> {
        if (!indexFile.exists()) return emptyMap()
        return runCatching {
            val arr = JSONArray(indexFile.readText())
            val out = LinkedHashMap<String, CachedIpaEntry>()
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                val bundleId = obj.optString("bundleId").takeIf { it.isNotBlank() } ?: continue
                val path = obj.optString("filePath")
                if (path.isBlank() || !File(path).exists()) continue
                out[bundleId] = CachedIpaEntry(
                    bundleId = bundleId,
                    name = obj.optString("name", bundleId),
                    version = obj.optString("version", ""),
                    filePath = path,
                    sizeBytes = File(path).length(),
                    lastRefreshedEpochMs = obj.optLong("lastRefreshedEpochMs", 0L),
                )
            }
            out
        }.getOrDefault(emptyMap())
    }

    @Synchronized
    fun saveIpa(
        sourceFile: File,
        bundleId: String,
        name: String,
        version: String,
        refreshedNow: Boolean = false,
    ): CachedIpaEntry {
        val safeName = bundleId.replace(Regex("[^A-Za-z0-9._-]"), "_") + ".ipa"
        val dest = File(dir, safeName)
        sourceFile.copyTo(dest, overwrite = true)

        val current = list().toMutableMap()
        val prevMs = current[bundleId]?.lastRefreshedEpochMs ?: 0L
        val entry = CachedIpaEntry(
            bundleId = bundleId,
            name = name.ifBlank { bundleId },
            version = version,
            filePath = dest.path,
            sizeBytes = dest.length(),
            lastRefreshedEpochMs = if (refreshedNow) System.currentTimeMillis() else prevMs,
        )
        current[bundleId] = entry
        writeIndex(current)
        return entry
    }

    @Synchronized
    fun markRefreshed(bundleId: String, name: String? = null, version: String? = null) {
        val current = list().toMutableMap()
        val existing = current[bundleId] ?: return
        current[bundleId] = existing.copy(
            name = name?.takeIf { it.isNotBlank() } ?: existing.name,
            version = version?.takeIf { it.isNotBlank() } ?: existing.version,
            lastRefreshedEpochMs = System.currentTimeMillis(),
        )
        writeIndex(current)
    }

    @Synchronized
    fun delete(bundleId: String) {
        val current = list().toMutableMap()
        val removed = current.remove(bundleId)
        removed?.let { runCatching { File(it.filePath).delete() } }
        writeIndex(current)
    }

    private fun writeIndex(map: Map<String, CachedIpaEntry>) {
        val arr = JSONArray()
        for (e in map.values) {
            arr.put(
                JSONObject()
                    .put("bundleId", e.bundleId)
                    .put("name", e.name)
                    .put("version", e.version)
                    .put("filePath", e.filePath)
                    .put("sizeBytes", e.sizeBytes)
                    .put("lastRefreshedEpochMs", e.lastRefreshedEpochMs),
            )
        }
        val tmp = File(dir, "index.json.tmp")
        tmp.writeText(arr.toString(2))
        if (!tmp.renameTo(indexFile)) {
            indexFile.writeText(arr.toString(2))
            tmp.delete()
        }
    }

    companion object {
        /** Extracts the top-level `Payload/<App>.app/Info.plist` bytes from an `.ipa`. */
        fun extractInfoPlistBytes(ipaFile: File): ByteArray? = runCatching {
            ZipFile(ipaFile).use { zip ->
                val entries = zip.entries()
                while (entries.hasMoreElements()) {
                    val entry = entries.nextElement()
                    val name = entry.name
                    if (entry.isDirectory) continue
                    val parts = name.split('/')
                    if (parts.size == 3 &&
                        parts[0] == "Payload" &&
                        parts[1].endsWith(".app") &&
                        parts[2] == "Info.plist"
                    ) {
                        return@use zip.getInputStream(entry).use { it.readBytes() }
                    }
                }
                null
            }
        }.getOrNull()
    }
}
