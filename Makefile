# eix workspace shortcuts.
#
#   make                  # show help (including detected distro and glibc)
#   make build            # debug build
#   make release          # release build + native package for this distro
#   make dist             # every package format this host can build
#   make dist-glibc       # build in a glibc-old container, then package
#   make compat           # smoke-test the binaries on supported distros
#   make test             # all workspace tests
#   make run ARGS=doctor  # run eix with arguments
#   make install          # install to ~/.local/bin (PREFIX overridable)
#   make clean            # clean build and packaging artifacts
#
# Package selection is distribution-aware: `ID`/`ID_LIKE` from
# /etc/os-release chooses the native format (pacman on Arch, .deb on
# Debian/Ubuntu, .rpm on Fedora/RHEL/openSUSE, tarball anywhere else), and
# `make dist-linux DIST_FORMATS="deb rpm tar"` overrides what gets built.

CARGO ?= cargo
CARGO_TARGET_DIR ?= target
export CARGO_TARGET_DIR

PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin
ARGS ?=
DIST_DIR ?= dist
STAGE_DIR = $(DIST_DIR)/stage
MAKEPKG_BUILDDIR = $(abspath $(DIST_DIR))/makepkg

VERSION ?= $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)

UNAME_S := $(shell uname -s 2>/dev/null || echo unknown)
UNAME_M := $(shell uname -m 2>/dev/null || echo unknown)

# Distribution facts. `ID_LIKE` covers derivatives (Linux Mint → ubuntu debian,
# Rocky → rhel centos fedora, Manjaro → arch), so `make package` picks the
# format the distribution actually uses instead of the first tool on PATH.
OS_RELEASE := $(wildcard /etc/os-release)
DISTRO_ID := $(if $(OS_RELEASE),$(shell . $(OS_RELEASE) 2>/dev/null && printf '%s' "$$ID"))
DISTRO_LIKE := $(if $(OS_RELEASE),$(shell . $(OS_RELEASE) 2>/dev/null && printf '%s' "$$ID_LIKE"))
DISTRO_NAME := $(if $(OS_RELEASE),$(shell . $(OS_RELEASE) 2>/dev/null && printf '%s' "$$PRETTY_NAME"))
DISTRO_KEYS := $(DISTRO_ID) $(DISTRO_LIKE)
# Empty on musl; `make dist-glibc` is the portable path when this is empty or
# newer than GLIBC_FLOOR.
LIBC_VERSION := $(shell getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $$2}')

# Normalize host architecture for artifact names and Debian control files.
PKG_ARCH := $(if $(filter x86_64 amd64,$(UNAME_M)),x86_64,$(if $(filter aarch64 arm64,$(UNAME_M)),arm64,$(if $(filter armv7l armv7,$(UNAME_M)),armv7,$(UNAME_M))))
DEB_ARCH := $(if $(filter x86_64 amd64,$(UNAME_M)),amd64,$(if $(filter aarch64 arm64,$(UNAME_M)),arm64,$(if $(filter armv7l armv7,$(UNAME_M)),armhf,$(UNAME_M))))
OS_NAME := $(if $(filter Linux,$(UNAME_S)),linux,$(if $(filter Darwin,$(UNAME_S)),macos,$(shell echo '$(UNAME_S)' | tr '[:upper:]' '[:lower:]')))

ifeq ($(UNAME_S),Darwin)
MACOSX_DEPLOYMENT_TARGET ?= 11.0
export MACOSX_DEPLOYMENT_TARGET
endif

ARCHIVE = $(DIST_DIR)/eix-$(VERSION)-$(OS_NAME)-$(PKG_ARCH).tar.gz
BREW_FORMULA = $(DIST_DIR)/eix-$(PKG_ARCH).rb
BREW_CLASS := $(if $(filter x86_64,$(PKG_ARCH)),EixX8664,$(if $(filter arm64,$(PKG_ARCH)),EixArm64,$(if $(filter armv7,$(PKG_ARCH)),EixArmv7,Eix)))
# Artifact names use host labels (x86_64/arm64); DEBIAN/control keeps Debian
# architecture names (amd64/arm64/armhf) so dpkg accepts the package.
DEB_FILE = $(DIST_DIR)/eix_$(VERSION)_$(PKG_ARCH).deb
# RPM spells arm64/armv7 its own way.
RPM_ARCH := $(if $(filter x86_64,$(PKG_ARCH)),x86_64,$(if $(filter arm64,$(PKG_ARCH)),aarch64,$(if $(filter armv7,$(PKG_ARCH)),armv7hl,$(PKG_ARCH))))
RPM_BUILDDIR = $(abspath $(DIST_DIR))/rpm
# Used only when `rpmbuild` is missing on the host.
RPM_IMAGE ?= fedora:latest

# Oldest glibc a release artifact must run on. Keep in sync with README.md and
# packaging/rpm/eix.spec.in. `make dist-glibc` builds inside GLIBC_IMAGE so the
# ELF version requirements stay at or below this floor.
GLIBC_FLOOR ?= 2.35
GLIBC_IMAGE ?= ubuntu:22.04
GLIBC_TARGET_DIR ?= $(abspath $(CARGO_TARGET_DIR))/glibc
GLIBC_CACHE ?= eix-glibc-build

# Native package format, and the formats `make dist-linux` builds by default
# (empty = every format whose tooling is installed, plus the tarball).
DISTRO_FORMAT := $(if $(filter arch manjaro endeavouros artix garuda,$(DISTRO_KEYS)),arch, \
	$(if $(filter debian ubuntu,$(DISTRO_KEYS)),deb, \
	$(if $(filter fedora rhel centos rocky almalinux ol amzn suse opensuse sles,$(DISTRO_KEYS)),rpm,tar)))
NATIVE_FORMAT := $(if $(filter Darwin,$(UNAME_S)),darwin,$(DISTRO_FORMAT))
DIST_FORMATS ?=

# `make dist-glibc` reuses its container build; it must not rebuild on the host
# (that would overwrite the portable binaries with host-glibc ones).
SKIP_BUILD ?=
BUILD_DEPS = $(if $(SKIP_BUILD),,build-release)

.DEFAULT_GOAL := help

.PHONY: help build build-release build-glibc test run deps install release package \
	package-arch package-deb package-rpm package-darwin package-brew package-tar \
	compat compat-glibc glibc-note dist dist-linux dist-darwin dist-glibc clean

help: ## Show this help
	@printf 'Usage: make [target]\n\nTargets:\n'
	@awk 'BEGIN {FS = ":.*##"} /^[a-z0-9-]+:.*##/ {printf "  make %-15s %s\n", $$1, $$2}' $(MAKEFILE_LIST)
	@printf '\nVersion: %s\nHost: %s %s\nArtifacts: %s\nInstall prefix: %s\n' \
		'$(VERSION)' '$(OS_NAME)' '$(PKG_ARCH)' '$(abspath $(DIST_DIR))' '$(PREFIX)'
	@printf 'Distro: %s [%s]\n' '$(if $(DISTRO_NAME),$(DISTRO_NAME),unknown)' '$(or $(DISTRO_ID),n/a)'
	@printf 'GLIBC: %s (supported floor %s)\n' '$(or $(LIBC_VERSION),n/a)' '$(GLIBC_FLOOR)'
	@printf 'Native package: %s\n' '$(NATIVE_FORMAT)'
	@printf 'Portable build: %s via `make dist-glibc`\n' '$(GLIBC_IMAGE)'

build: ## Build debug binaries (eix + eixd)
	$(CARGO) build --workspace

build-release: ## Build release binaries (workspace)
	$(CARGO) build --workspace --release --locked

test: ## Run all workspace tests
	$(CARGO) test --workspace

run: ## Run the eix TUI (ARGS="..." for CLI flags)
	$(CARGO) run -p eix-tui --bin eix -- $(ARGS)

deps: ## Check build tools and print this distribution's install command
	@missing=''; \
	for tool in cargo cc make tar git; do \
		command -v $$tool >/dev/null 2>&1 || missing="$$missing $$tool"; \
	done; \
	if [ -n "$$missing" ]; then \
		printf 'missing tools:%s\n' "$$missing"; \
		case '$(DISTRO_FORMAT)' in \
			arch) printf 'install with: sudo pacman -S --needed base-devel rust git\n' ;; \
			deb)  printf 'install with: sudo apt install build-essential rustc cargo git\n' ;; \
			rpm)  printf 'install with: sudo dnf install gcc make rust cargo git\n' ;; \
			*)    printf 'install: a C toolchain, rust/cargo, make, tar, and git\n' ;; \
		esac; \
		printf 'optional: bubblewrap (command sandbox)\n'; \
		exit 1; \
	fi; \
	printf 'build tools present on %s\n' '$(if $(DISTRO_NAME),$(DISTRO_NAME),this host)'

release: package ## Build release and package for this OS/arch

install: build-release ## Build release and install eix/eixd to PREFIX/bin
	@mkdir -p '$(BINDIR)'
	install -m 0755 '$(CARGO_TARGET_DIR)/release/eix' '$(BINDIR)/eix'
	install -m 0755 '$(CARGO_TARGET_DIR)/release/eixd' '$(BINDIR)/eixd'
	@printf 'installed eix and eixd to %s\n' '$(BINDIR)'

package: glibc-note package-$(NATIVE_FORMAT) ## Build the native package for this OS/arch

# Warn (never fail) when packaging on a host whose glibc is newer than the
# supported floor: the binaries will still work here, but not on the oldest
# distributions. `make dist-glibc` is the portable path.
glibc-note:
	@if [ '$(UNAME_S)' = Linux ] && [ -z '$(SKIP_BUILD)' ] && [ -n '$(LIBC_VERSION)' ]; then \
		newest=$$(printf '%s\n%s\n' '$(LIBC_VERSION)' '$(GLIBC_FLOOR)' | sort -V | tail -n 1); \
		if [ "$$newest" != '$(GLIBC_FLOOR)' ]; then \
			printf 'note: host glibc %s is newer than the supported floor %s.\n' '$(LIBC_VERSION)' '$(GLIBC_FLOOR)'; \
			printf '      Artifacts built here may not start on older distributions;\n'; \
			printf '      `make dist-glibc` builds against %s instead.\n' '$(GLIBC_IMAGE)'; \
		fi; \
	fi

package-arch: $(BUILD_DEPS) ## Build an Arch Linux package with makepkg
	@command -v makepkg >/dev/null 2>&1 || { \
		printf 'makepkg not found (Arch Linux only)\n' >&2; exit 1; \
	}
	@mkdir -p '$(DIST_DIR)' '$(MAKEPKG_BUILDDIR)'
	BUILDDIR='$(MAKEPKG_BUILDDIR)' PKGDEST='$(abspath $(DIST_DIR))' makepkg -f --noconfirm
	@printf 'Arch package: %s\n' "$$(PKGDEST='$(abspath $(DIST_DIR))' makepkg --packagelist | head -n 1)"

package-deb: $(BUILD_DEPS) ## Build a Debian/Ubuntu .deb for this arch
	@command -v dpkg-deb >/dev/null 2>&1 || { \
		printf 'dpkg-deb not found (install dpkg or run on Debian/Ubuntu)\n' >&2; exit 1; \
	}
	@rm -rf '$(STAGE_DIR)/deb'
	@mkdir -p '$(STAGE_DIR)/deb/DEBIAN' \
		'$(STAGE_DIR)/deb/usr/bin' \
		'$(STAGE_DIR)/deb/usr/share/doc/eix'
	install -m 0755 '$(CARGO_TARGET_DIR)/release/eix' '$(STAGE_DIR)/deb/usr/bin/eix'
	install -m 0755 '$(CARGO_TARGET_DIR)/release/eixd' '$(STAGE_DIR)/deb/usr/bin/eixd'
	install -m 0644 README.md '$(STAGE_DIR)/deb/usr/share/doc/eix/README.md'
	install -m 0644 DESIGN.md '$(STAGE_DIR)/deb/usr/share/doc/eix/DESIGN.md'
	@printf 'Package: eix\nVersion: %s\nArchitecture: %s\nMaintainer: eix contributors <noreply@github.com>\nDepends: libc6 (>= 2.35), libgcc-s1\nSection: devel\nPriority: optional\nDescription: Coding agent with a multi-session TUI\n eix is a daemon-backed coding agent with a native multi-session TUI\n and a Neovim frontend.\n' \
		'$(VERSION)' '$(DEB_ARCH)' > '$(STAGE_DIR)/deb/DEBIAN/control'
	@chmod 0644 '$(STAGE_DIR)/deb/DEBIAN/control'
	dpkg-deb --root-owner-group --build '$(STAGE_DIR)/deb' '$(DEB_FILE)'
	@rm -rf '$(STAGE_DIR)/deb'
	@rmdir '$(STAGE_DIR)' 2>/dev/null || true
	@printf 'Debian package: %s\n' '$(DEB_FILE)'

package-rpm: package-tar ## Build a Fedora/RHEL RPM (rpmbuild, or a Fedora container)
	@rm -rf '$(RPM_BUILDDIR)'
	@mkdir -p '$(RPM_BUILDDIR)/BUILD' '$(RPM_BUILDDIR)/RPMS' \
		'$(RPM_BUILDDIR)/SOURCES' '$(RPM_BUILDDIR)/SPECS' '$(RPM_BUILDDIR)/SRPMS'
	@cp '$(ARCHIVE)' '$(RPM_BUILDDIR)/SOURCES/eix-$(VERSION).tar.gz'
	@sed -e 's|@VERSION@|$(VERSION)|g' -e 's|@RPM_ARCH@|$(RPM_ARCH)|g' \
		packaging/rpm/eix.spec.in > '$(RPM_BUILDDIR)/SPECS/eix.spec'
	@if command -v rpmbuild >/dev/null 2>&1; then \
		rpmbuild --define '_topdir $(RPM_BUILDDIR)' -bb '$(RPM_BUILDDIR)/SPECS/eix.spec' >/dev/null; \
	elif command -v docker >/dev/null 2>&1 || command -v podman >/dev/null 2>&1; then \
		engine=$$(command -v docker || command -v podman); \
		"$$engine" run --rm -e HOST_UID=$$(id -u) -e HOST_GID=$$(id -g) \
			-v '$(RPM_BUILDDIR):/rpm' '$(RPM_IMAGE)' \
			bash -c 'dnf install -y -q rpm-build >/dev/null 2>&1 && rpmbuild --define "_topdir /rpm" -bb /rpm/SPECS/eix.spec; s=$$?; chown -Rh $$HOST_UID:$$HOST_GID /rpm 2>/dev/null; exit $$s' >/dev/null; \
	else \
		printf 'rpmbuild not found (install rpm, or run on Fedora/RHEL)\n' >&2; exit 1; \
	fi
	@cp '$(RPM_BUILDDIR)'/RPMS/*/*.rpm '$(DIST_DIR)/'
	@rm -rf '$(RPM_BUILDDIR)'
	@printf 'RPM package: %s\n' "$$(ls '$(DIST_DIR)'/*.rpm | tail -n 1)"

package-tar: $(BUILD_DEPS) ## Build a portable tar.gz for this OS/arch
	@mkdir -p '$(DIST_DIR)'
	@rm -rf '$(STAGE_DIR)/tar' '$(ARCHIVE)'
	@mkdir -p '$(STAGE_DIR)/tar/eix-$(VERSION)'
	install -m 0755 '$(CARGO_TARGET_DIR)/release/eix' '$(STAGE_DIR)/tar/eix-$(VERSION)/eix'
	install -m 0755 '$(CARGO_TARGET_DIR)/release/eixd' '$(STAGE_DIR)/tar/eix-$(VERSION)/eixd'
	install -m 0644 README.md '$(STAGE_DIR)/tar/eix-$(VERSION)/README.md'
	install -m 0644 DESIGN.md '$(STAGE_DIR)/tar/eix-$(VERSION)/DESIGN.md'
	tar -czf '$(ARCHIVE)' -C '$(STAGE_DIR)/tar' 'eix-$(VERSION)'
	@rm -rf '$(STAGE_DIR)/tar'
	@rmdir '$(STAGE_DIR)' 2>/dev/null || true
	@printf 'Portable archive: %s\n' '$(ARCHIVE)'

package-darwin: ## Build Darwin/macOS tar.gz + Homebrew binary formula
	@[ "$(UNAME_S)" = "Darwin" ] || { \
		printf 'macOS packages must be built on macOS (current host: %s)\n' '$(UNAME_S)' >&2; exit 1; \
	}
	@$(MAKE) package-tar
	@command -v shasum >/dev/null 2>&1 || command -v sha256sum >/dev/null 2>&1 || { \
		printf 'shasum or sha256sum is required to build the Homebrew formula\n' >&2; exit 1; \
	}
	@sha=$$(if command -v sha256sum >/dev/null 2>&1; then \
		sha256sum '$(ARCHIVE)' | awk '{print $$1}'; \
	else \
		shasum -a 256 '$(ARCHIVE)' | awk '{print $$1}'; \
	fi); \
	sed -e 's|@CLASS@|$(BREW_CLASS)|g' \
		-e 's|@VERSION@|$(VERSION)|g' \
		-e 's|@TARBALL@|$(notdir $(ARCHIVE))|g' \
		-e "s|@SHA256@|$$sha|g" \
		packaging/homebrew/eix.rb.in > '$(BREW_FORMULA)'; \
	if command -v ruby >/dev/null 2>&1; then ruby -c '$(BREW_FORMULA)'; fi; \
	printf 'macOS package: %s\nHomebrew formula: %s\nInstall: brew install --formula %s\n' \
		'$(ARCHIVE)' '$(BREW_FORMULA)' '$(BREW_FORMULA)'

package-brew: package-darwin
	@:

dist: ## Build every package format this host can build
	@case "$(UNAME_S)" in \
		Linux) $(MAKE) dist-linux ;; \
		Darwin) $(MAKE) dist-darwin ;; \
		*) printf 'unsupported OS: %s\n' "$(UNAME_S)" >&2; exit 1 ;; \
	esac

dist-linux: glibc-note
	@set -e; \
	formats='$(DIST_FORMATS)'; \
	skipped=''; \
	if [ -z "$$formats" ]; then \
		formats='tar'; \
		if command -v makepkg >/dev/null 2>&1 && command -v pacman >/dev/null 2>&1; then \
			formats="arch $$formats"; \
		else skipped="$$skipped arch (makepkg)"; fi; \
		if command -v dpkg-deb >/dev/null 2>&1; then \
			formats="deb $$formats"; \
		else skipped="$$skipped deb (dpkg-deb)"; fi; \
		if command -v rpmbuild >/dev/null 2>&1; then \
			formats="rpm $$formats"; \
		else skipped="$$skipped rpm (rpmbuild)"; fi; \
	fi; \
	for format in $$formats; do \
		printf '==> %s\n' "$$format"; \
		$(MAKE) --no-print-directory package-$$format; \
	done; \
	if [ -n "$$skipped" ]; then \
		printf 'skipped, tooling missing:%s\n' "$$skipped"; \
	fi; \
	printf 'artifacts in %s:\n' '$(abspath $(DIST_DIR))'; \
	ls -1 '$(DIST_DIR)' | grep -E '\.(deb|rpm|tar\.gz|pkg\.tar\.[a-z]+)$$' | sed 's/^/  /' || true

build-glibc: ## Build release binaries against GLIBC_FLOOR (docker/podman)
	@engine=$$(command -v docker || command -v podman); \
	if [ -z "$$engine" ]; then \
		printf 'docker or podman is required for `make build-glibc`\n' >&2; exit 1; \
	fi; \
	mkdir -p '$(GLIBC_TARGET_DIR)'; \
	"$$engine" run --rm \
		-e HOST_UID=$$(id -u) -e HOST_GID=$$(id -g) -e CARGO_TARGET_DIR=/out \
		-v '$(CURDIR):/src:ro' -v '$(GLIBC_TARGET_DIR):/out' \
		-v '$(GLIBC_CACHE)-cargo:/root/.cargo' -v '$(GLIBC_CACHE)-rustup:/root/.rustup' \
		-w /src '$(GLIBC_IMAGE)' bash -c 'set -e; \
			export PATH=/root/.cargo/bin:$$PATH; \
			if ! command -v cc >/dev/null 2>&1 || ! command -v curl >/dev/null 2>&1; then \
				apt-get update -qq >/dev/null; \
				apt-get install -y -qq curl build-essential git ca-certificates >/dev/null; \
			fi; \
			if ! command -v cargo >/dev/null 2>&1; then \
				curl -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal >/dev/null; \
			fi; \
			set +e; cargo build --release --workspace --locked; s=$$?; set -e; \
			chown -Rh $$HOST_UID:$$HOST_GID /out 2>/dev/null || true; \
			exit $$s'

dist-glibc: build-glibc ## Build Linux packages from the GLIBC_FLOOR binaries
	@$(MAKE) --no-print-directory dist-linux SKIP_BUILD=1 \
		CARGO_TARGET_DIR='$(GLIBC_TARGET_DIR)' \
		DIST_FORMATS='$(or $(DIST_FORMATS),deb rpm tar)'

compat: build-release ## Smoke-test the release binaries on supported distributions
	@scripts/compat.sh '$(CARGO_TARGET_DIR)/release'

compat-glibc: build-glibc ## Smoke-test the GLIBC_FLOOR binaries on supported distributions
	@scripts/compat.sh '$(GLIBC_TARGET_DIR)/release'

dist-darwin: package-darwin
	@:

clean: ## Remove build and packaging artifacts
	$(CARGO) clean
	rm -rf '$(DIST_DIR)' ./src ./pkg
	rm -f ./*.pkg.tar.*
