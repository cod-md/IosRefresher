package io.github.souitouiop.iloader

import android.app.Application
import io.github.souitouiop.iloader.core.FakeCore
import io.github.souitouiop.iloader.core.IloaderCore
import io.github.souitouiop.iloader.core.RealCore
import io.github.souitouiop.iloader.data.IpaCacheStore
import io.github.souitouiop.iloader.data.Prefs
import io.github.souitouiop.iloader.platform.KernelSuUsbHost
import io.github.souitouiop.iloader.platform.RootStatus
import io.github.souitouiop.iloader.platform.UsbHost
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch

class IloaderApp : Application() {
    private val appScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    lateinit var prefs: Prefs
        private set

    lateinit var ipaCache: IpaCacheStore
        private set

    /** The backend: the Rust core, or [FakeCore] when built with `-PfakeCore=true`. */
    lateinit var core: IloaderCore
        private set

    /** KernelSU root USB bridge (primary). Null with [FakeCore]. */
    var kernelSuUsbHost: KernelSuUsbHost? = null
        private set

    /** Standard Android UsbManager fallback. Started only when KernelSU root is unavailable. */
    var usbHost: UsbHost? = null
        private set

    override fun onCreate() {
        super.onCreate()
        prefs = Prefs(this)
        ipaCache = IpaCacheStore(this)
        if (BuildConfig.USE_FAKE_CORE) {
            core = FakeCore()
        } else {
            val real = RealCore(this)
            core = real
            val ksu = KernelSuUsbHost(this, real)
            val fallback = UsbHost(this, real)
            kernelSuUsbHost = ksu
            usbHost = fallback
            var fallbackStarted = false
            ksu.start()
            appScope.launch {
                ksu.rootStatus.collect { status ->
                    if (status is RootStatus.Unavailable && !fallbackStarted) {
                        fallbackStarted = true
                        fallback.start()
                    }
                }
            }
        }
    }

    fun rescanUsb() {
        val ksu = kernelSuUsbHost
        if (ksu != null && ksu.isRootActive()) {
            appScope.launch { ksu.rescan() }
        } else {
            usbHost?.rescan()
        }
    }
}
