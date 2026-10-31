# eix on Gentoo

Gentoo is supported by building from source; there is no binary package,
because eix is installed into a rolling glibc that any prebuilt artifact would
lag behind.

## From source

```sh
git clone https://github.com/zetatez/eix.git
cd eix
cargo build --release
install -Dm0755 target/release/eix ~/.local/bin/eix
install -Dm0755 target/release/eixd ~/.local/bin/eixd
```

Only `>=virtual/rust-1.89.0` and a C compiler are needed: SQLite is bundled and
TLS uses rustls, so there are no `dev-db/sqlite` or `dev-libs/openssl` build
dependencies.

Optional runtime helpers (not required for the agent loop):

- `dev-vcs/git` for worktrees and `ready`
- `sys-apps/bubblewrap` for the command sandbox
- `app-misc/jq` for reading `eix status --json` in scripts

## As a package

Copy the live ebuild into a local overlay:

```sh
mkdir -p /var/db/repos/local/app-misc/eix
cp packaging/gentoo/eix-9999.ebuild /var/db/repos/local/app-misc/eix/
emerge --ask app-misc/eix
```

The ebuild tracks `main` (`EGIT_REPO_URI`), so `emerge --sync` plus
`emerge -1 app-misc/eix` picks up new commits. It is a live ebuild: it needs
network access during `src_unpack`, and it is not covered by upstream CI.
