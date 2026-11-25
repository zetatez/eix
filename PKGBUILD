# Maintainer: eix contributors
pkgname=eix
pkgver=$(sed -n 's/^version = "\(.*\)"/\1/p' "$startdir/Cargo.toml" | head -n 1)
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
  CARGO_TARGET_DIR="$startdir/target" cargo build --workspace --release --locked
}

package() {
  cd "$startdir"
  install -Dm755 "$startdir/target/release/eix" "$pkgdir/usr/bin/eix"
  install -Dm755 "$startdir/target/release/eixd" "$pkgdir/usr/bin/eixd"
  install -Dm755 "$startdir/target/release/eix-desktop" "$pkgdir/usr/bin/eix-desktop"
  install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
  install -Dm644 docs/DESIGN.md "$pkgdir/usr/share/doc/$pkgname/DESIGN.md"
  install -Dm644 docs/nvim.md "$pkgdir/usr/share/doc/$pkgname/docs/nvim.md"
  # The launcher entry and icon set ship with the sources, so a missing one is
  # a failed package rather than a silently iconless install.
  install -Dm644 assets/eix.desktop "$pkgdir/usr/share/applications/eix.desktop"
  install -Dm644 assets/icon/eix.svg "$pkgdir/usr/share/icons/hicolor/scalable/apps/eix.svg"
  for size in 16 22 24 32 48 64 128 256 512; do
    install -Dm644 "assets/icon/png/eix-$size.png" \
      "$pkgdir/usr/share/icons/hicolor/${size}x${size}/apps/eix.png"
  done
}
