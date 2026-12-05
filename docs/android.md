# Android Client

The Android client is a remote frontend for `eixd` running on your own computer.
The phone renders; the daemon does the work. It lives in
[`clients/android`](../clients/android), is written entirely in Rust (no Java or
Kotlin source), and is a separate Cargo workspace with its own lockfile.

## Install

The build produces an **unsigned** APK. Sign it with your own key, then install
it over `adb`:

```sh
# build (see Build below), then sign
"$ANDROID_HOME/build-tools/36.0.0/apksigner" sign --ks <keystore> \
    clients/android/dist/eix-android.apk

adb install clients/android/dist/eix-android.apk
```

`scripts/build-apk.sh` prints the exact `apksigner` line for your SDK; treat it
as the source of truth for tool paths. The package is `dev.eix.android`, the
only activity is the framework `android.app.NativeActivity`, and the app
requests `INTERNET` and nothing else. `allowBackup` is `false`, so Android never
copies the app's private files off the device.

## Build

Prerequisites (none are installed by the repository):

* Rust 1.90+ with `rustup target add aarch64-linux-android`
* Android NDK r26 or newer, exported as `ANDROID_NDK_HOME`
* Android SDK with platform `android-36` and build-tools, exported as `ANDROID_HOME`
* `cargo-ndk` 4.x: `cargo install cargo-ndk --locked`

```sh
export ANDROID_NDK_HOME=…  ANDROID_HOME=…
clients/android/scripts/build-apk.sh
```

The script runs
`cargo ndk -t arm64-v8a -p 26 -o dist/jniLibs build --release --locked`, then
links the manifest with `aapt2` (packaged from `$ANDROID_HOME/build-tools/36.0.0`)
and aligns with `zipalign`. `minSdk` is 26; `targetSdk` is 36. The crate is
`eix-android` with `[lib] name = "eix_android"` and only a `cdylib` target, so
the artifact inside the APK is `lib/arm64-v8a/libeix_android.so`. arm64 is the
only ABI the script packs. NDK and build-tools versions are whatever
`scripts/build-apk.sh` names — check that file rather than trusting a copy here.

`dist/`, `target/` and `.tooling/` are git-ignored build output.

## Connect over LAN

The client speaks HTTPS only, except for an exact loopback host. A phone on the
same LAN therefore needs the daemon behind a certificate the device trusts;
TLS verification and hostname checks stay on, and the trust store is the
WebPKI bundle shipped in the app.

1. On the computer, install and start the daemon: `make install`, then run
   `eixd`. The HTTP listener is off until you enable it in the trusted
   configuration — `[server] http` has no default, and `config.tmpl.toml`
   ships `http = "127.0.0.1:7421"` commented out:

   ```toml
   [server]
   http = "127.0.0.1:7421"
   token = "…"        # required whenever `http` is set
   ```

   Keep the bind on loopback; publish it with TLS as in the next step.
2. Expose that listener with a trusted certificate. Two options:
   * Tailscale, which issues a certificate for the machine's `ts.net` name and
     keeps the listener off the public internet:

     ```sh
     tailscale serve --bg http://127.0.0.1:7421
     ```

     That yields `https://<machine>.ts.net`.
   * Your own domain in front of a reverse proxy that terminates TLS and
     forwards to `127.0.0.1:7421`.
3. In the app, open **Connections**, add a host, and enter the HTTPS address and
   the daemon's bearer token. Point the app at the HTTPS name, never at the
   plaintext port.

Plaintext `http://` is accepted only for an exact loopback host. The legacy
USB/`adb reverse` preset (`http://127.0.0.1:7421`) is being retired in favour of
the LAN host list: connect over the network, not over a USB-forwarded port.

## Multiple hosts

Connections is a list of saved servers. Each entry is a name and a base HTTPS
address; selecting one fills the connection form, and connecting switches to
that daemon. Removing the current host disconnects it. Tokens are not part of a
saved host: a token is entered for the server you are connecting to, kept in
memory only, never written to disk and never logged. Re-entering a token is
therefore expected after switching hosts, and a token typed for one endpoint is
discarded rather than carried to another.

## Known limitations

* **Remote sessions are reduced by default.** A remote client can list, read and
  prompt sessions, but full capability — including turns in `full`-mode
  sessions — requires the local administrator to set

  ```toml
  [server]
  remote_full = true
  ```

  in the trusted configuration. The default is `false`.
* **Display 2 is not driven.** An Android `Presentation` needs a Java activity
  and `createDisplayContext`; `android-activity` 0.6.1 exposes no display API,
  so the window uses the default display only.
* **arm64 only.** The packaging script packs `arm64-v8a`; other ABIs come from
  editing the script's `abi`/`target` values.
* **No live push.** The client polls the daemon's event log incrementally; it
  does not subscribe to `GET /events`, whose stream has no resumption.
* **Formulas may render as text.** Without a graphics protocol the transcript
  falls back to a character grid for display math.

## Security constraints

* Use HTTPS on anything but loopback. Certificate and hostname verification are
  never disabled by the client.
* Keep the daemon's listener on loopback and let a TLS terminator publish it;
  do not widen `[server] tcp`/`http` to `0.0.0.0`.
* The bearer token is a full credential: it stays in memory, is never written to
  `servers.json`, `appearance.json`, the saved-instance state or a log line, and
  is only ever printed in masked form.
* `remote_full = true` widens what a remote client may do. Set it only on a
  machine and network you trust.
