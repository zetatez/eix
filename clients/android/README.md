# eix for Android

Remote client for eix on the user's own computer: the phone is a frontend, the
daemon (`eixd`) runs on the PC. No Java or Kotlin source is generated: the APK's
only activity is the framework `android.app.NativeActivity`, which loads
`libeix_android.so` and calls `android_main` in `src/main.rs`.

## Layout

| Path | Purpose |
| --- | --- |
| `src/main.rs` | entry point: `android_main`, `eframe::run_native`, `ui::create_app` |
| `src/remote.rs` | blocking JSON-RPC client (`session.list`, `session.attach`, `prompt.submit`) |
| `src/ui.rs`, `src/ui/` | app state and rendering |
| `AndroidManifest.xml` | package `dev.eix.android`, `INTERNET` only, `minSdk 26` |
| `scripts/build-apk.sh` | `cargo-ndk` build + `aapt2` packaging |
| `.cargo/config.toml` | NDK linker names for the three Android targets |

TLS uses reqwest's `rustls-tls-webpki-roots`: the roots are bundled with the
app, because `rustls-native-certs` looks for OpenSSL certificate paths that
Android does not have. Certificate **and hostname verification stay on**; only
the trust store is bundled rather than read from the OS.

This directory is its own Cargo workspace (`clients/android/Cargo.toml` has an
empty `[workspace]` table): the root workspace does not list it, and Android's
target-specific dependency graph deserves its own lockfile.

## Prerequisites

None of these are installed by the repository:

* Rust 1.90+ with the target: `rustup target add aarch64-linux-android`
* Android NDK r26 or newer, exported as `ANDROID_NDK_HOME`
* Android SDK with platform `android-36` and build-tools (`aapt2`, `zipalign`,
  `apksigner`), exported as `ANDROID_HOME`
* `cargo-ndk` 4.x: `cargo install cargo-ndk --locked`

`minSdk` is 26 (set in the manifest, in `.cargo/config.toml` linker names and in
the script), because that is the API the eframe/winit Android backend supports
without compatibility shims.

## Build and sign

```sh
export ANDROID_NDK_HOME=…  ANDROID_HOME=…
clients/android/scripts/build-apk.sh
```

The script derives the identity, builds every ABI you pass, packages the native
library where Android loads it, aligns the archive and prints the digest:

* `versionCode` is the commit count (`git rev-list --count HEAD`), so the same
  tree always rebuilds to the same number; without git history it falls back to
  `1` with a warning. `versionName` is the nearest `v*` tag, else the crate
  version (`0.1.0`). `EIX_ANDROID_VERSION_CODE` / `EIX_ANDROID_VERSION_NAME`
  override both.
* The newest installed `$ANDROID_HOME/build-tools/*` revision is used, rather
  than a number copied into this document.
* `dist/jniLibs/<abi>/libeix_android.so` is added to the archive at
  `lib/<abi>/`, which is the only path `NativeActivity` loads from.
* `dist/eix-android.apk`, `dist/eix-android.apk.sha256` and
  `dist/eix-android.badging.txt` are printed at the end.

Pass all four of `EIX_ANDROID_KEYSTORE`, `EIX_ANDROID_KS_PASS`,
`EIX_ANDROID_KEY_ALIAS` and (optionally) `EIX_ANDROID_KEY_PASS` to have the
script sign with `apksigner` and verify the result. Without a keystore the APK
is left **unsigned** and the script says so; sign it yourself with `apksigner`
before installing. Passwords reach `apksigner` through the environment
(`--ks-pass env:`), never the command line. `dist/`, `target/` and `.tooling/`
are git-ignored build output.

The device used for development reports `arm64-v8a`, so arm64 is the expected
ABI; the config also names the `armeabi-v7a` and `x86_64` linkers.

## Install

Install the **signed** APK over `adb` — the build output alone is rejected by
the platform:

```sh
adb install -r dist/eix-android.apk
```

The package is `dev.eix.android`, its only activity is the framework
`android.app.NativeActivity`, and it requests `INTERNET` and nothing else.
`allowBackup` is `false`, so Android never copies the app's private files off
the device.

## Connect over LAN

The phone talks HTTPS to a daemon on your computer; the app runs no daemon of
its own. Plaintext `http://` is accepted only for an exact loopback host, so a
phone on the same network needs a certificate it trusts.

1. On the computer: `make install`, then run `eixd`. `[server] http` has no
   default, so enable it in the trusted configuration and keep it on loopback
   (`config.tmpl.toml` ships this line commented out):

   ```toml
   [server]
   http = "127.0.0.1:7421"
   token = "…"        # required whenever `http` is set
   ```
2. Publish that listener behind TLS, without widening the bind:

   ```sh
   tailscale serve --bg http://127.0.0.1:7421   # → https://<machine>.ts.net
   ```

   or put your own domain on a reverse proxy that terminates TLS and forwards
   to `127.0.0.1:7421`.
3. In the app, open **Connections**, add a host with that HTTPS address, enter
   the daemon's bearer token, and connect.

Certificate and hostname verification stay on; the trust store is the WebPKI
bundle shipped with the app. The legacy USB/`adb reverse` preset
(`http://127.0.0.1:7421`) is being retired in favour of the LAN host list.

## Host-side check

The crate builds on the development machine as well, because `android-activity`
sits under `[target.'cfg(target_os = "android")'.dependencies]` and `main.rs`
guards the entry point with `cfg(target_os = "android")`:

```sh
cd clients/android && cargo check --offline --locked
```

## API contract with the UI

`src/main.rs` calls `crate::ui::create_app(cc) -> Box<dyn eframe::App>` and
nothing else, so the UI task owns that function and the module layout.

## Multiple hosts

Connections is the only place a server is chosen: a list of saved hosts, each a
name plus a base HTTPS address, most-recently-used first, with one click to
connect. A host can be renamed, re-addressed or deleted; deleting the current
one disconnects it.

An earlier build shipped a builtin USB/`adb reverse` preset pointed at
`http://127.0.0.1:7421`. That preset is being retired and is no longer the
recommended path — this client connects over the LAN.

The token is never saved with a host. Choosing a host fills the address
field and clears the token field, because a token typed for one endpoint must
not travel to another; re-entering it after a switch is expected.

Two files are written to the activity's private data directory, which the entry
point passes in from `AndroidApp::internal_data_path()`:

| File | Holds |
| --- | --- |
| `servers.json` | profile id, name, address, the recent order |
| `appearance.json` | text scale and compact density |

Neither holds a token, a session, or transcript content. Addresses are
re-validated on load with the same policy the transport uses, so a hand-edited
file cannot introduce a credential-bearing URL; a query string is refused along
with credentials and a fragment. Both files are written atomically (temp file,
then rename), and a missing, corrupt or older-format file falls back to defaults
with a visible reason rather than failing to start.

## Known limitations

* **Remote sessions are reduced by default.** Listing, reading and prompting
  work, but a `full`-mode session stays out of reach for a remote client until
  the local administrator sets

  ```toml
  [server]
  remote_full = true
  ```

  in the trusted configuration. It defaults to `false`, no project layer can set
  it, and no RPC can turn it on.
* **Display 2 is not driven.** An Android `Presentation` is a Java API: it needs
  a `Presentation` subclass and `Activity#createDisplayContext`, reachable only
  through `JNIEnv`. This APK has no Java, and `android-activity` 0.6.1 exposes no
  display-selection API (no `Presentation`/`Display` surface), so the window
  opens on the default display. Driving it from Rust alone would mean raw JNI
  plus a Java-side view hierarchy for eframe's surface — exactly the handwritten
  Java this port avoids.
* **arm64 only.** The script packs `arm64-v8a`; another ABI means editing its
  `abi`/`target` values.
* **No live push.** The client polls the daemon's event log incrementally and
  does not subscribe to `GET /events`, whose stream has no resumption. A reply
  therefore appears on the next poll rather than token-by-token.
* **Formulas may fall back to text.** Without a graphics protocol the transcript
  draws display math as a character grid.
