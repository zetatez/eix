# Maintainer: eix contributors
pkgname=eix
pkgver=$(cd "$startdir" && git describe --tags --abbrev=0 2>/dev/null | sed 's/^v//' || sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
pkgrel=1
pkgdesc='Coding agent with a multi-session TUI and editor plugin support'
arch=('x86_64' 'aarch64')
url='https://github.com/zetatez/eix'
license=('custom')
# makepkg's -flto=auto breaks the bundled SQLite static link.
options=('!lto' '!debug')
depends=('gcc-libs' 'glibc')
makedepends=('cargo' 'rust')
optdepends=(
  'git: worktree support'
)
source=()
sha256sums=()

build() {
  cd "$startdir"
  # makepkg is not a supported path on Android: eix-desktop needs X11/Wayland.
  # Skip it the way the Makefile does so the split packages stay buildable.
  local -a exclude=()
  if [ "$(uname -o 2>/dev/null)" = Android ] || [ -n "${TERMUX_VERSION}" ]; then
    exclude=(--exclude eix-desktop)
  fi
  CARGO_TARGET_DIR="$startdir/target" cargo build --workspace --release --locked "${exclude[@]}"
}

package() {
  cd "$startdir"
  install -Dm755 "$startdir/target/release/eix" "$pkgdir/usr/bin/eix"
  install -Dm755 "$startdir/target/release/eixd" "$pkgdir/usr/bin/eixd"
  if [ -x "$startdir/target/release/eix-desktop" ]; then
    install -Dm755 "$startdir/target/release/eix-desktop" "$pkgdir/usr/bin/eix-desktop"
  fi
  install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
  install -Dm644 docs/DESIGN.md "$pkgdir/usr/share/doc/$pkgname/DESIGN.md"
  install -Dm644 docs/nvim.md "$pkgdir/usr/share/doc/$pkgname/docs/nvim.md"
  # The launcher entry ships with the sources, so a missing one is a failed
  # package. There is no icon set to install.
  install -Dm644 assets/eix.desktop "$pkgdir/usr/share/applications/eix.desktop"
}
