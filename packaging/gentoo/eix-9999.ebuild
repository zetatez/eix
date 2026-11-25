# Copyright 2026 eix contributors
# Build recipe only: eix itself is proprietary, see LICENSE in the sources.
#
# Live (git) ebuild. Gentoo support is the plain source build plus this recipe;
# it is not exercised by upstream CI, so treat it as best effort.

EAPI=8

inherit cargo git-r3

DESCRIPTION="Daemon-backed coding agent with a multi-session TUI"
HOMEPAGE="https://github.com/zetatez/eix"
EGIT_REPO_URI="https://github.com/zetatez/eix.git"

LICENSE="all-rights-reserved"
SLOT="0"
KEYWORDS=""
PROPERTIES="live"

# `cargo_live_src_unpack` fetches crates at build time, and the upstream
# sources may not be mirrored.
RESTRICT="bindist mirror network-sandbox"

BDEPEND=">=virtual/rust-1.89.0"

src_unpack() {
	cargo_live_src_unpack
}

src_configure() {
	cargo_src_configure --release
}

src_compile() {
	cargo_src_compile
}

src_install() {
	local target="${CARGO_TARGET_DIR:-${S}/target}"
	dobin "${target}"/release/eix
	dobin "${target}"/release/eixd
	dobin "${target}"/release/eix-desktop
	insinto /usr/share/applications
	doins "${S}"/assets/eix.desktop
	local size
	for size in 16 22 24 32 48 64 128 256 512; do
		insinto "/usr/share/icons/hicolor/${size}x${size}/apps"
		newins "${S}/assets/icon/png/eix-${size}.png" eix.png
	done
	insinto /usr/share/icons/hicolor/scalable/apps
	newins "${S}"/assets/icon/eix.svg eix.svg
	einstalldocs
}
