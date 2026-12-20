#!/bin/sh
# Smoke-test the release binaries on the distributions eix claims to support.
#
# Usage: scripts/compat.sh [BINDIR]
#
# BINDIR defaults to target/release and must contain `eix` and `eixd`. Set
# EIX_COMPAT_IMAGES to override the container list. Requires docker or podman.

set -eu

BINDIR=${1:-target/release}
IMAGES=${EIX_COMPAT_IMAGES:-"ubuntu:22.04 ubuntu:26.04 debian:13 fedora:44 gentoo/stage3:latest"}

ENGINE=
for candidate in docker podman; do
	if command -v "$candidate" >/dev/null 2>&1; then
		ENGINE=$candidate
		break
	fi
done
if [ -z "$ENGINE" ]; then
	printf 'docker or podman is required to run the compatibility check\n' >&2
	exit 1
fi
if [ ! -x "$BINDIR/eix" ] || [ ! -x "$BINDIR/eixd" ]; then
	printf 'no eix/eixd in %s (run `make build-release` first)\n' "$BINDIR" >&2
	exit 1
fi
BINDIR=$(cd "$BINDIR" && pwd)

# Guard the glibc floor. Rust emits hard DT_VERNEED entries even for weak libc
# symbols, so a binary built on a newer host silently refuses to start on the
# older distributions we claim to support. `sort -V` is GNU/POSIX-ish and is
# only reached when objdump produced a version list, i.e. on ELF targets.
CEILING=${EIX_COMPAT_GLIBC:-2.35}
if command -v objdump >/dev/null 2>&1; then
	for bin in eix eixd; do
		ver=$(objdump -T "$BINDIR/$bin" 2>/dev/null |
			grep -o 'GLIBC_[0-9.]*' | sed 's/^GLIBC_//' | sort -Vu | tail -n 1)
		[ -n "$ver" ] || continue
		if [ "$ver" != "$(printf '%s\n%s\n' "$ver" "$CEILING" | sort -Vu | head -n 1)" ]; then
			printf '%s needs glibc %s, above the supported floor %s\n' \
				"$bin" "$ver" "$CEILING" >&2
			printf 'build on an older glibc (ubuntu-22.04) instead\n' >&2
			exit 1
		fi
		printf 'glibc floor: %s needs %s (<= %s)\n' "$bin" "$ver" "$CEILING"
	done
fi

# Runs inside the container: start the daemon, create a session, read it back.
# No network is needed; the configured provider points at a closed port.
SMOKE=$(
	cat <<'EOF'
set -eu
root=/tmp/eix-smoke
mkdir -p "$root/data" "$root/home" "$root/proj"
cd "$root/proj"
export HOME="$root/home"
printf '[providers.local]\ndefault = true\nbase_url = "http://127.0.0.1:1/v1"\nmodel = "smoke"\n' > "$root/config.toml"

/eix/eixd --socket "$root/socket" --data-dir "$root/data" --config "$root/config.toml" >"$root/daemon.log" 2>&1 &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT

i=0
while [ ! -S "$root/socket" ]; do
	i=$((i + 1))
	if [ "$i" -gt 100 ]; then
		printf 'daemon did not start:\n' >&2
		cat "$root/daemon.log" >&2
		exit 1
	fi
	sleep 0.1
done

run() {
	/eix/eix --socket "$root/socket" --data-dir "$root/data" --config "$root/config.toml" "$@"
}

run ls >/dev/null
run new --name smoke >/dev/null
run ls | grep -q smoke
run status | grep -q 'eixd'

version=$( (ldd --version 2>/dev/null || true) | head -n 1)
printf '  ok%s\n' "${version:+ ($version)}"
EOF
)

fail=0
for image in $IMAGES; do
	printf '==> %s\n' "$image"
	if ! "$ENGINE" run --rm --network none -v "$BINDIR:/eix:ro" "$image" sh -c "$SMOKE"; then
		printf 'FAILED: %s\n' "$image" >&2
		fail=1
	fi
done

if [ "$fail" -ne 0 ]; then
	printf '\ncompatibility check failed\n' >&2
fi
exit "$fail"
