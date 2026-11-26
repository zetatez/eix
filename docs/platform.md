# Platforms

eix runs on Linux, macOS and — experimentally — Windows. This page covers what
differs per platform; installation and configuration are in
[usage.md](usage.md) and [config.md](config.md).

## Linux / macOS

These are the primary, supported platforms. Linux and macOS share the same
features: a Unix domain socket protected by `0600`, a bubblewrap sandbox on
Linux for `exec_command`, and the terminal and desktop frontends.

Install with the package for your distribution, the release binary, or
`cargo build --release`. See [usage.md](usage.md) for the install paths, the
config location (`~/.config/eix/config.toml`) and the data directory
(`~/.local/share/eix`).

## Windows (experimental)

Windows support is functional but not yet at parity. Binaries are published as
a zip; an Inno Setup installer is produced when `iscc` is available.

- **Run from the zip.** Unzip anywhere and start `eix-desktop.exe` for the
  window, or `eix.exe` for the terminal UI. No installation step is required.
- **Installer (optional).** When the release includes
  `eix-<version>-setup-x86_64.exe`, run it; it installs to
  `%LOCALAPPDATA%\Programs\eix` per-user (`PrivilegesRequired=lowest`) and adds a
  Start-menu shortcut to the desktop client.
- **Daemon.** The frontends start `eixd.exe` on demand from the same folder. To
  run it as an auto-start service instead, use an administrator shell:
  `eixd.exe --install-service`; remove it with `sc stop eixd` then
  `eixd.exe --uninstall-service`.
- **Paths.** Data lives in `%LOCALAPPDATA%\eix` (`dirs::data_local_dir()`), and
  configuration in `%USERPROFILE%\.config\eix\config.toml`
  (`dirs::home_dir()/.config/eix`). `EIX_DATA_DIR`, `EIX_CONFIG_DIR` and
  `EIX_CONFIG` override those, exactly as on Unix.
- **Local build.** From a checkout, run
  `pwsh -File scripts/build-windows.ps1` (add `-Test` to run the test suite);
  it writes the three executables to `target\release`.

### Known limits on Windows

- **No sandbox isolation.** `exec_command` is not confined: there is no file or
  network isolation on Windows, so `eix doctor` reports a warning and the
  desktop footer shows `iso —`.
- **Pipe security is the DACL.** The local transport is a named pipe whose
  access is governed by its default DACL (the creating user and administrators)
  rather than the `0600` mode bits a Unix socket uses. A remote or
  service-account peer is admitted by that DACL, which is why the TCP path keeps
  its own token check.
