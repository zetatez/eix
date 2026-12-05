#!/usr/bin/env bash
# Build, align and (optionally) sign the eix Android APK.
#
# Requires (none of which this script installs):
#   * Rust 1.90+ with the Android targets you build
#       rustup target add aarch64-linux-android
#   * Android NDK r26+ (ANDROID_NDK_HOME)
#   * Android SDK with platform android-36 and build-tools (ANDROID_HOME)
#   * cargo-ndk 4.x, optional: without it the script drives `cargo build` and
#     the NDK toolchain directly, which is what CI uses.
#
# Versions
#   EIX_ANDROID_VERSION_CODE  overrides the APK versionCode
#   EIX_ANDROID_VERSION_NAME  overrides the APK versionName
#
# Signing (all four are needed to sign; without them the APK stays unsigned)
#   EIX_ANDROID_KEYSTORE  path to the release keystore
#   EIX_ANDROID_KS_PASS   keystore password
#   EIX_ANDROID_KEY_ALIAS key alias inside the keystore
#   EIX_ANDROID_KEY_PASS  key password (defaults to EIX_ANDROID_KS_PASS)
#
# Passwords reach apksigner through the environment (`--ks-pass env:`), never
# through the command line, so they do not show up in `ps`.
#
# The crate deliberately ships no Java or Kotlin: `android.app.NativeActivity`
# loads libeix_android.so and android-activity calls `android_main`.
set -euo pipefail

here=$(cd "$(dirname "$0")/.." && pwd)
root=$(cd "$here/../.." && pwd)
lib=eix_android
api=26
target_sdk=36
out="$here/dist"
jni="$out/jniLibs"

die() {
	printf 'error: %s\n' "$*" >&2
	exit 1
}

note() {
	printf '%s\n' "$*"
}

# ---------------------------------------------------------------- toolchain --

: "${ANDROID_NDK_HOME:?set ANDROID_NDK_HOME to an NDK r26 or newer}"
: "${ANDROID_HOME:?set ANDROID_HOME to an SDK with platform android-$target_sdk and build-tools}"

[ -d "$ANDROID_NDK_HOME" ] ||
	die "ANDROID_NDK_HOME=$ANDROID_NDK_HOME is not a directory; point it at an extracted NDK"
[ -d "$ANDROID_HOME" ] ||
	die "ANDROID_HOME=$ANDROID_HOME is not a directory; point it at an Android SDK"

# Newest installed build-tools rather than a hard-coded revision.
build_tools=
for dir in "$ANDROID_HOME"/build-tools/*; do
	[ -x "$dir/aapt2" ] || continue
	if [ -z "$build_tools" ] ||
		[ "$(basename "$dir")" = "$(printf '%s\n%s\n' "$(basename "$build_tools")" "$(basename "$dir")" | sort -V | tail -1)" ]; then
		build_tools=$dir
	fi
done
[ -n "$build_tools" ] ||
	die "no build-tools with aapt2 under $ANDROID_HOME/build-tools; install one with sdkmanager 'build-tools;$target_sdk.0.0'"

aapt2="$build_tools/aapt2"
zipalign="$build_tools/zipalign"
apksigner="$build_tools/apksigner"
platform_jar="$ANDROID_HOME/platforms/android-$target_sdk/android.jar"
[ -f "$platform_jar" ] ||
	die "missing $platform_jar; install it with sdkmanager 'platforms;android-$target_sdk'"
for tool in "$aapt2" "$zipalign"; do
	[ -x "$tool" ] || die "$tool is missing or not executable"
done
command -v zip >/dev/null 2>&1 ||
	die "zip is required to place lib$lib.so under lib/<abi>/ in the APK"

toolchain=
for candidate in "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin; do
	if [ -d "$candidate" ]; then
		toolchain=$candidate
		break
	fi
done
[ -n "$toolchain" ] ||
	die "cannot find toolchains/llvm/prebuilt/*/bin inside $ANDROID_NDK_HOME"

# ------------------------------------------------------------------ versions --

version_code=${EIX_ANDROID_VERSION_CODE:-}
if [ -z "$version_code" ]; then
	if version_code=$(git -C "$root" rev-list --count HEAD 2>/dev/null); then
		[ -n "$version_code" ] || version_code=1
	else
		printf 'warning: no git history; falling back to versionCode 1\n' >&2
		version_code=1
	fi
fi
case $version_code in
'' | *[!0-9]*) die "versionCode must be a positive integer, got '$version_code'" ;;
esac
[ "$version_code" -ge 1 ] || die "versionCode must be at least 1"

version_name=${EIX_ANDROID_VERSION_NAME:-}
if [ -z "$version_name" ]; then
	# Nearest release tag wins; without tags, the crate's own version.
	if tag=$(git -C "$root" describe --tags --abbrev=0 2>/dev/null) && [ -n "$tag" ]; then
		version_name=${tag#v}
	else
		version_name=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$here/Cargo.toml" | head -1)
	fi
fi
[ -n "$version_name" ] || die "cannot derive versionName; set EIX_ANDROID_VERSION_NAME"

# --------------------------------------------------------------------- ABIs --

# arm64 is the device baseline; `-t <abi>` (repeatable) appends more.
abis=()
add_abi() {
	case $1 in
	arm64-v8a | armeabi-v7a | x86_64) ;;
	*) die "unknown ABI '$1'; expected arm64-v8a, armeabi-v7a or x86_64" ;;
	esac
	for existing in ${abis[@]+"${abis[@]}"}; do
		[ "$existing" = "$1" ] && return 0
	done
	abis+=("$1")
}
add_abi arm64-v8a
while getopts ':t:' opt; do
	case $opt in
	t) add_abi "$OPTARG" ;;
	*) die "usage: $0 [-t <abi>]...  (ABIs: arm64-v8a, armeabi-v7a, x86_64)" ;;
	esac
done

# CI and `make`-style callers cannot pass flags easily, so the same list can
# arrive as a comma- or space-separated environment value. arm64 stays the
# baseline; these are additive.
for extra in ${EIX_ANDROID_ABIS:-}; do
	add_abi "${extra//,/}"
done

triple_for() {
	case $1 in
	arm64-v8a) printf 'aarch64-linux-android' ;;
	armeabi-v7a) printf 'armv7-linux-androideabi' ;;
	x86_64) printf 'x86_64-linux-android' ;;
	esac
}

# -------------------------------------------------------------------- clean --

note "version    versionCode=$version_code versionName=$version_name"
note "abis       ${abis[*]}"
note "buildtools $(basename "$build_tools")"

rm -rf "$jni"
# Every earlier artifact this script (or a hand build) leaves behind. A stale
# `.idsig` or `-aligned.apk` next to the fresh one is how the wrong file gets
# uploaded, so the whole directory is swept rather than a fixed list.
rm -rf "$out/lib" "$out/new" "$out/libstage" "$out/cc-shim"
rm -f "$out"/*.apk "$out"/*.idsig "$out"/*.apk.sha256 "$out"/*.badging.txt
mkdir -p "$jni"

# -------------------------------------------------------------------- build --

cd "$here"
export PATH="$toolchain:$PATH"
export ANDROID_NDK_HOME

need=()
for abi in "${abis[@]}"; do
	triple=$(triple_for "$abi")
	rustup target list --installed 2>/dev/null | grep -qx "$triple" || need+=("$triple")
done
if [ ${#need[@]} -gt 0 ]; then
	die "missing Rust target(s): ${need[*]}
       install them with: rustup target add ${need[*]}"
fi

if command -v cargo-ndk >/dev/null 2>&1; then
	ndk_args=()
	for abi in "${abis[@]}"; do
		ndk_args+=(-t "$abi")
	done
	cargo ndk "${ndk_args[@]}" -p "$api" -o "$jni" build --release --locked
else
	note "cargo-ndk not found; building with the NDK toolchain directly"
	# `ring`'s cc-rs guesses the compiler name by target triple
	# (`arm-linux-androideabi-clang`), but the NDK only ships the versioned
	# `armv7a-…-26-clang`. Symlink the guessed names into a scratch bin dir and
	# put it first on PATH; the NDK itself is never modified.
	shim="$out/cc-shim"
	rm -rf "$shim"
	mkdir -p "$shim"
	# The NDK's `<triple><api>-clang` is itself a wrapper that resolves its
	# sibling `clang` via `dirname "$0"`. A symlink would therefore look for
	# `clang` next to the link, so each alias is a forwarding script using the
	# absolute path instead of a link.
	alias_for() {
		printf '#!/bin/sh\nexec "%s" "$@"\n' "$real" >"$shim/$1"
		chmod +x "$shim/$1"
	}
	for abi in "${abis[@]}"; do
		triple=$(triple_for "$abi")
		real_prefix=$triple
		[ "$abi" = armeabi-v7a ] && real_prefix=armv7a-linux-androideabi
		real="$toolchain/${real_prefix}${api}-clang"
		[ -x "$real" ] || die "missing NDK compiler $real"
		# `armv7-linux-androideabi` (rustc) and `arm-linux-androideabi`
		# (cc-rs) both need to resolve.
		alias_for "${triple}${api}-clang"
		# cc-rs strips the API level from the guessed name for the 32-bit ARM
		# triple, so the unversioned aliases are what `ring` actually probes.
		alias_for "${triple}-clang"
		if [ "$abi" = armeabi-v7a ]; then
			alias_for "arm-linux-androideabi${api}-clang"
			alias_for "arm-linux-androideabi-clang"
			alias_for "armv7a-linux-androideabi-clang"
		fi
	done
	export PATH="$shim:$PATH"
	for abi in "${abis[@]}"; do
		triple=$(triple_for "$abi")
		cc_prefix=$triple
		[ "$abi" = armeabi-v7a ] && cc_prefix=armv7a-linux-androideabi
		cc="$toolchain/${cc_prefix}${api}-clang"
		[ -x "$cc" ] || die "missing NDK compiler $cc"
		env_name=$(printf '%s' "$triple" | tr '[:lower:]-' '[:upper:]_')
		export "CC_${env_name}=$cc"
		export "AR_${env_name}=$toolchain/llvm-ar"
		export "CARGO_TARGET_${env_name}_LINKER=$cc"
		cargo build --release --locked --target "$triple"
		mkdir -p "$jni/$abi"
		cp "$here/target/$triple/release/lib$lib.so" "$jni/$abi/"
	done
fi

for abi in "${abis[@]}"; do
	[ -f "$jni/$abi/lib$lib.so" ] ||
		die "the build did not produce $jni/$abi/lib$lib.so"
done

# The compiler aliases exist only for this build; leaving them in `dist/` would
# put scratch state next to the artifact.
rm -rf "$out/cc-shim"

# ------------------------------------------------------------------- package --

unsigned="$out/eix-android-unsigned.apk"
apk="$out/eix-android.apk"

"$aapt2" link \
	-o "$unsigned" \
	-I "$platform_jar" \
	--manifest "$here/AndroidManifest.xml" \
	--min-sdk-version "$api" \
	--target-sdk-version "$target_sdk" \
	--version-code "$version_code" \
	--version-name "$version_name"

# `aapt2 link` does not package native libraries, and `-A` would put them under
# `assets/` where the loader never looks. They belong at `lib/<abi>/` inside the
# archive, added before alignment so zipalign covers them.
stage="$out/libstage"
rm -rf "$stage"
mkdir -p "$stage/lib"
for abi in "${abis[@]}"; do
	mkdir -p "$stage/lib/$abi"
	cp "$jni/$abi/lib$lib.so" "$stage/lib/$abi/"
done
# Reproducibility: `zip` records each entry's mtime and a "UT" extra field, so
# the same inputs would otherwise produce a different archive every minute.
# `aapt2` already writes 1980-01-01, the earliest DOS timestamp; stamping the
# staged files the same way and dropping extra fields (`-X`) keeps both halves
# of the archive deterministic.
(cd "$stage" &&
	find lib -exec touch -t 198001010000 {} + &&
	zip -X -q -r "$unsigned" lib)
rm -rf "$stage"

"$zipalign" -f 4 "$unsigned" "$apk"
rm -f "$unsigned"

# -------------------------------------------------------------------- sign ----

if [ -n "${EIX_ANDROID_KEYSTORE:-}" ]; then
	[ -f "$EIX_ANDROID_KEYSTORE" ] ||
		die "EIX_ANDROID_KEYSTORE=$EIX_ANDROID_KEYSTORE does not exist"
	[ -n "${EIX_ANDROID_KS_PASS:-}" ] ||
		die "EIX_ANDROID_KEYSTORE is set but EIX_ANDROID_KS_PASS is empty"
	[ -n "${EIX_ANDROID_KEY_ALIAS:-}" ] ||
		die "EIX_ANDROID_KEYSTORE is set but EIX_ANDROID_KEY_ALIAS is empty"
	[ -x "$apksigner" ] || die "$apksigner is missing or not executable"

	export EIX_ANDROID_KEY_PASS="${EIX_ANDROID_KEY_PASS:-$EIX_ANDROID_KS_PASS}"
	"$apksigner" sign \
		--ks "$EIX_ANDROID_KEYSTORE" \
		--ks-pass env:EIX_ANDROID_KS_PASS \
		--ks-key-alias "$EIX_ANDROID_KEY_ALIAS" \
		--key-pass env:EIX_ANDROID_KEY_PASS \
		"$apk"
	"$apksigner" verify --print-certs "$apk" >/dev/null ||
		die "apksigner verify rejected the signed APK"
	note "signed     yes (release keystore)"
else
	note "signed     no (EIX_ANDROID_KEYSTORE unset); this APK is unsigned and"
	note "           cannot be installed until it is signed with apksigner"
fi

# ------------------------------------------------------------------ summary --

digest=$(sha256sum "$apk" | awk '{print $1}')
printf '%s  %s\n' "$digest" "$(basename "$apk")" >"$apk.sha256"

badging="$out/eix-android.badging.txt"
"$aapt2" dump badging "$apk" >"$badging"

package_line=$(grep -m1 "^package:" "$badging" || true)
[ -n "$package_line" ] || die "aapt2 produced no package line for $apk"

note ""
note "APK        $apk"
note "SHA-256    $digest"
note "badging    $package_line"
for field in sdkVersion targetSdkVersion native-code; do
	line=$(grep -m1 "^$field:" "$badging" || true)
	[ -n "$line" ] && note "           $line"
done
note "summary    $badging"
