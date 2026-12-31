# Ios Refresher

Android (ARM64) app powered by **KernelSU root** to recognize iOS/iPadOS devices over a USB cable, sign in to your Apple ID / iCloud account (with 2FA & Anisette V3), inspect installed apps, and refresh sideloaded apps right from your Android phone.

## Features

- **KernelSU Root USB Bridge** (`libksu_usb_helper.so`): Scans `/sys/bus/usb/devices/*` for Apple `usbmux` devices as root via KernelSU `su`, opens `/dev/bus/usb/BBB/DDD`, claims the `usbmux` interface, and passes the open file descriptor back to the app over an abstract Unix socket using `SCM_RIGHTS`. No Android USB permission dialog required.
  - Falls back cleanly to standard Android `UsbManager` if root is not granted.
- **iOS / iPadOS USB Recognition & Pairing**: Detects plugged-in iPhones/iPads, handles the Trust prompt, and shows device name and OS version.
- **Apple ID / iCloud Login**: Real SRP authentication + Anisette V3 + 2FA, with credentials/state protected by Android Keystore AES-GCM.
- **Installed Apps & One-Tap Refresh**: Lists installed user apps via `installation_proxy` (highlighting developer-signed/sideloaded apps first) and maintains a local `.ipa` cache keyed by Bundle ID (`IpaCacheStore`).
  - Tap **Refresh** on a cached app or **Refresh All Cached** to re-sign and reinstall in place while keeping app data.
- **Management Tools**: SideStore / LiveContainer+SideStore installers, pairing file management, signing certificates, App IDs, Anisette server selector, and in-app logs.

## Requirements

- Android device (ARM64) with **KernelSU** root (recommended; standard Android USB fallback also works)
- USB **data** cable + OTG adapter (if needed)
- Apple ID with two-factor authentication
- The `.ipa` files for the apps you want to refresh

## How to Use

1. Download the APK from [Releases](https://github.com/cod-md/IosRefresher/releases) and install it.
2. Open **KernelSU Manager** and grant root access to **Ios Refresher** (`com.codmd.iosrefresher`).
3. Open **Ios Refresher** and verify the **KernelSU Root** card shows active.
4. Sign in under **Account** with your Apple ID and enter your 2FA code.
5. Connect your iPhone or iPad using a USB data cable, unlock it, and tap **Trust** (enter passcode if prompted).
6. Select your device under **Devices** — **Installed Apps & Refresh** loads automatically.
7. Because non-jailbroken iOS does not allow extracting already-installed decrypted `.ipa` files, tap **Attach IPA** once for each app you want to keep refreshed. It is cached locally by Bundle ID and installed/refreshed right away.
8. Before the 7-day expiry, plug your iOS device back in and tap **Refresh** (per app) or **Refresh All Cached**.

## Important Notes

- **Free Apple ID limits:** Apps expire after **7 days** (up to **3** active sideloaded apps at a time). Re-signing over the same Bundle ID preserves app data.
- **Anisette server:** Login uses a third-party HTTPS Anisette V3 server (configurable in Settings).
- **Hardware testing:** Built and packaged automatically via GitHub Actions (`ubuntu-24.04` with Android SDK 37, NDK `28.2.13676358`, and Rust `aarch64-linux-android`). Physical KernelSU USB and Apple ID refresh behavior should be verified on your own devices; check **Settings → View Logs** if anything needs troubleshooting.

## Credits & License

Built on top of [iloader](https://github.com/nab138/iloader) by nab138, via [iloader-android](https://github.com/nonenovus-dot/iloader-android) and [iloader-android-fixed](https://github.com/bhaskarsn/iloader-android-fixed). Not affiliated with or endorsed by Apple or the upstream authors. See `LICENSE` and `LICENSE-BRANDING` for license terms.
