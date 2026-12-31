# Microdroid

Lightweight **Android 11 (API 30)** runtime with a **Blood** (`v0.0.26`) host/control plane and **Rust** core (`tinydroid-core` + `microdroid-ffi`), gradually migrating core modules to pure Blood via C ABI (`ABI v10`, Strangler Fig pattern).

No QEMU, no KVM, no Android Studio, no Appium — **~6–25 MB RSS** in headless mode.

## Features

- **Native Linux Window (`--window`, default):** Dynamic `libSDL2-2.0.so.0` (Wayland + X11), 48 kHz stereo audio, drag-and-drop APK install, and async multi-threaded FFmpeg (`libavcodec.so.63`) H.264/HEVC video decoding.
- **Browser Mode (`--serve [PORT]`, default `8765`):** Pure-Blood HTTP/WebSocket (RFC 6455) screen server with streaming APK upload.
- **Pure-Blood MCP Server (`--mcp`):** Stdio JSON-RPC 2.0 server with **17 tools** for AI agents:
  `android_list_apps`, `android_screenshot`, `android_ui_tree` (compact by default), `android_tap`, `android_tap_text`, `android_swipe`, `android_key`, `android_text`, `android_home`, `android_back`, `android_open_app`, `android_install_apk`, `android_inspect_apk`, `android_logcat`, `android_ram_status`, `android_trim_ram`, `android_wait`.
- **Headless CLI Daemon & `ctl` Client (`--daemon [PORT]`, default `8766`):** `adb`-like one-shot terminal control with seamless cross-app `exec` inheriting the listener socket.
- **Pre-flight APK Inspector (`--inspect FILE`):** Pure-Blood ZIP/APK/XAPK/APKM `arm64-v8a` compatibility checker.
- **In-Process RAM Compressor (`cold.rs`):** Packs untouched memory pages for minimal RSS.
- **Rust → Blood Strangler Fig Progress:**
  - `host-blood/`: Pure-Blood CLI, HTTP/WS server, SHA-1/Base64, ZIP/APK inspector, MCP server, daemon/ctl client.
  - `host-blood/src/certs.blood` (Slice 6): `core/src/certs.rs` (APK Sig Block v2/v3 + PKCS#7 DER) ported to Blood and called from Rust at runtime via `@export`.

## Build

Requires Rust (`cargo`), Blood (`v0.0.26`), Clang/GCC, and optionally SDL2 (`libSDL2-2.0.so.0`) + FFmpeg (`libavcodec.so.63`) at runtime.

```bash
# 1. Build Rust C ABI library (quick profile = opt-level 3, no fat LTO)
cargo build --profile quick -p microdroid-ffi
cp target/quick/libmicrodroid_ffi.a host-blood/vendor/lib/libmicrodroid_ffi.a

# 2. Check, lint, test, and build the Blood host
cd host-blood
blood check && blood lint && blood test
blood build --release main -o ../target/quick/microdroid
```

## Usage

```bash
# Native Linux window (Wayland / X11)
./target/quick/microdroid --sys ./image --net

# Browser mode (http://localhost:8765)
./target/quick/microdroid --sys ./image --serve --net

# Inspect APK compatibility without booting
./target/quick/microdroid --inspect app.apk

# Headless CLI daemon + one-shot control
./target/quick/microdroid --sys ./image --daemon --net &
./target/quick/microdroid ctl apps
./target/quick/microdroid ctl open com.example.app
./target/quick/microdroid ctl ui
./target/quick/microdroid ctl tap "For You"
./target/quick/microdroid ctl shot screen.png
./target/quick/microdroid ctl ram
./target/quick/microdroid ctl trim
./target/quick/microdroid ctl stop
```

### MCP Client Config (`--mcp`)

```json
{
  "mcpServers": {
    "microdroid": {
      "command": "/path/to/microdroid/target/quick/microdroid",
      "args": ["--sys", "/path/to/microdroid/image", "--mcp", "--net"]
    }
  }
}
```

## License & Attribution

Microdroid is based on [Tinydroid](https://github.com/zhinea/tinydroid) and distributed under the **PolyForm Noncommercial License 1.0.0**. See [LICENSE](LICENSE) and [NOTICE](NOTICE) for full terms and third-party notices.
