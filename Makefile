# eix workspace shortcuts. `make` lists targets plus host details.
#
#   make build            debug build
#   make release          release build + native package for this distro
#   make dist             every package format this host can build
#   make dist-glibc       build in a glibc-old container, then package
#   make compat           smoke-test the release binaries on supported distros
#   make test             all workspace tests
#   make eval             eval entry: selftest -> offline smoke -> real (RUN_EVAL=1) -> doctor
#   make run ARGS=doctor  run eix with arguments
#   make run-desktop      run the desktop client (requires a display)
#   make install          optimized build, then install to ~/.local/bin
#   make clean            remove build and packaging artifacts
#
# Packaging is distribution-aware: `ID`/`ID_LIKE` from /etc/os-release picks
# the native format (pacman, .deb, .rpm, tarball), and
# `make dist-linux DIST_FORMATS="deb rpm tar"` overrides what gets built.

CARGO ?= cargo
CARGO_TARGET_DIR ?= target
export CARGO_TARGET_DIR

# Local installs use release optimizations without LTO, with parallel codegen
# and incremental compilation for fast edit/build cycles. Packaging keeps the
# plain release profile.
INSTALL_PROFILE ?= local
INSTALL_TARGET_DIR = $(CARGO_TARGET_DIR)/$(INSTALL_PROFILE)

PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin
# Packaging passes DESTDIR to redirect the whole install tree; a normal
# `make install` leaves it empty.
DESTDIR ?=
ARGS ?=
DIST_DIR ?= dist
STAGE_DIR = $(DIST_DIR)/stage
RPM_BUILDDIR = $(abspath $(DIST_DIR))/rpm
MAKEPKG_BUILDDIR = $(abspath $(DIST_DIR))/makepkg

# The workspace version stays a placeholder (`0.0.0`); a release tags a commit
# (`v0.1.0`) and this derives the package version from the tag. Without a tag
# (local `make dist`), fall back to Cargo.toml so the target still works.
VERSION ?= $(or \
	$(shell git describe --tags --abbrev=0 2>/dev/null | sed 's/^v//'), \
	$(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1))
UNAME_S := $(shell uname -s 2>/dev/null || echo unknown)
UNAME_M := $(shell uname -m 2>/dev/null || echo unknown)

# Termux reports Linux but has no X11/Wayland session. eix-desktop's winit
# dependency then resolves to android-activity, which requires the Android NDK
# and its native-activity feature, so the desktop client cannot build there.
# Every target that would build it skips it on an Android host.
UNAME_O := $(shell uname -o 2>/dev/null || echo unknown)
ANDROID_HOST := $(if $(or $(filter Android,$(UNAME_O)),$(TERMUX_VERSION)),1)
DESKTOP_UNSUPPORTED = printf 'eix-desktop needs X11/Wayland and cannot build on Android (Termux)\n' >&2; exit 1;
PACKAGING_UNSUPPORTED = printf 'packaging installs eix-desktop, which cannot build on Android (Termux); use `make install`\n' >&2; exit 1;

# Relinking the two large binaries dominates an incremental install build, and
# lld is several times faster than the default GNU linker. Use it for the local
# profile when present; `make install NO_LLD=1` opts out.
ifeq ($(INSTALL_PROFILE),local)
  ifeq ($(UNAME_S),Linux)
    ifneq ($(strip $(NO_LLD)),)
      INSTALL_RUSTFLAGS :=
    else ifneq ($(shell command -v ld.lld 2>/dev/null),)
      INSTALL_RUSTFLAGS := $(strip $(RUSTFLAGS) -C link-arg=-fuse-ld=lld)
    endif
  endif
endif
INSTALL_BUILD_ENV = $(strip $(if $(strip $(INSTALL_RUSTFLAGS)),RUSTFLAGS='$(strip $(INSTALL_RUSTFLAGS))'))

# Artifact names use host labels (x86_64/arm64/armv7); Debian, RPM, and the
# Homebrew formula keep their own spellings. Unknown keys map to themselves,
# so a new architecture still builds before its aliases are added here.
pkg_x86_64  := x86_64
pkg_amd64   := x86_64
pkg_aarch64 := arm64
pkg_armv7l  := armv7
deb_x86_64  := amd64
deb_armv7   := armhf
rpm_arm64   := aarch64
rpm_armv7   := armv7hl
brew_x86_64 := EixX8664
brew_arm64  := EixArm64
brew_armv7  := EixArmv7
os_Linux    := linux
os_Darwin   := macos

# $(call table,prefix,key) -> $(prefix_key), falling back to the key itself.
table = $(or $($(1)_$(2)),$(2))

PKG_ARCH   := $(call table,pkg,$(UNAME_M))
DEB_ARCH   := $(call table,deb,$(PKG_ARCH))
RPM_ARCH   := $(call table,rpm,$(PKG_ARCH))
BREW_CLASS := $(or $(brew_$(PKG_ARCH)),Eix)
OS_NAME    := $(or $(os_$(UNAME_S)),$(shell printf '%s' '$(UNAME_S)' | tr '[:upper:]' '[:lower:]'))

ARCHIVE      = $(DIST_DIR)/eix-$(VERSION)-$(OS_NAME)-$(PKG_ARCH).tar.gz
DEB_FILE     = $(DIST_DIR)/eix_$(VERSION)_$(PKG_ARCH).deb
BREW_FORMULA = $(DIST_DIR)/eix-$(PKG_ARCH).rb

ifeq ($(UNAME_S),Darwin)
MACOSX_DEPLOYMENT_TARGET ?= 11.0
export MACOSX_DEPLOYMENT_TARGET
endif

# Distribution family from ID/ID_LIKE; derivatives match through ID_LIKE
# (Mint -> debian, Rocky -> rhel, Manjaro -> arch).
OS_RELEASE := $(wildcard /etc/os-release)
osrel = $(if $(OS_RELEASE),$(shell . $(OS_RELEASE) 2>/dev/null && printf '%s' "$$$(1)"))
DISTRO_ID := $(call osrel,ID)
DISTRO_LIKE := $(call osrel,ID_LIKE)
DISTRO_NAME := $(call osrel,PRETTY_NAME)
fam_arch := arch manjaro endeavouros artix garuda
fam_deb := debian ubuntu
fam_rpm := fedora rhel centos rocky almalinux ol amzn suse opensuse sles
DISTRO_FORMAT := $(or $(firstword $(foreach f,arch deb rpm, \
	$(if $(filter $(fam_$(f)),$(DISTRO_ID) $(DISTRO_LIKE)),$(f)))),tar)
NATIVE_FORMAT := $(if $(filter Darwin,$(UNAME_S)),darwin,$(DISTRO_FORMAT))
DIST_FORMATS ?=

# Oldest glibc a release artifact must run on. Empty on musl; `make dist-glibc`
# is the portable path when this is empty or newer than the floor. Keep the
# floor in sync with README.md and packaging/rpm/eix.spec.in.
LIBC_VERSION := $(shell getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $$2}')
GLIBC_FLOOR ?= 2.35
GLIBC_IMAGE ?= ubuntu:22.04
GLIBC_TARGET_DIR ?= $(abspath $(CARGO_TARGET_DIR))/glibc
GLIBC_CACHE ?= eix-glibc-build

# Used only when `rpmbuild` is missing on the host.
RPM_IMAGE ?= fedora:latest

# `make dist-glibc` packages the container build; it must not rebuild on the
# host (that would replace the portable binaries with host-glibc ones).
SKIP_BUILD ?=
BUILD_DEPS = $(if $(SKIP_BUILD),,build-release)

# The application-menu entry. eix ships no icon set, so nothing is staged under
# `icons/` and there is no icon cache to refresh: the desktop environment draws
# the entry with its own default icon.
DESKTOP_ENTRY := assets/eix.desktop

# $(call stage-launcher,share_dir): install the application-menu entry.
#
# The entry ships with the repository, so a missing one is a hard error instead
# of a silent skip: an install must never claim it added a menu entry it left
# out. There is no icon to check for, and none to install.
stage-launcher = $(if $(wildcard $(DESKTOP_ENTRY)),, $(error missing $(DESKTOP_ENTRY))) \
	install -Dm0644 '$(DESKTOP_ENTRY)' '$(1)/applications/eix.desktop'; \
	command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database '$(1)/applications' >/dev/null 2>&1 || true

# $(call stage,bin_dir,doc_dir[,share_dir]): install release binaries, docs, and
# (when share_dir is given) the application-menu entry into a tree. eix-desktop
# is staged only where it builds, so a staging tree never claims a binary the
# build could not produce.
stage = install -m 0755 '$(CARGO_TARGET_DIR)/release/eix' '$(1)/eix' \
	&& install -m 0755 '$(CARGO_TARGET_DIR)/release/eixd' '$(1)/eixd' \
	$(if $(ANDROID_HOST),,&& install -m 0755 '$(CARGO_TARGET_DIR)/release/eix-desktop' '$(1)/eix-desktop') \
	&& install -m 0644 README.md docs/DESIGN.md '$(2)/' \
	$(if $(3),&& $(call stage-launcher,$(3)))

# $(call unstage,dir): drop a staging tree, then the shared parent if empty.
unstage = rm -rf '$(1)'; rmdir '$(STAGE_DIR)' 2>/dev/null || true

.DEFAULT_GOAL := help

.PHONY: help build build-install build-release build-glibc test run build-desktop run-desktop \
	install-desktop deps install release package android-packaging-guard \
	package-arch package-deb package-rpm package-darwin package-tar \
	eval eval-selftest eval-offline eval-real eval-doctor eval-verify \
	compat compat-glibc dist dist-linux dist-glibc clean
# eval entry: selftest (no network) -> offline smoke -> real (RUN_EVAL=1) -> doctor.
PYTHON ?= python3
RUN_EVAL ?=
EVAL_TASKS ?=

# Every packaging path installs eix-desktop, so a package built on an Android
# host would either fail late or ship two binaries while claiming three. Refuse
# before the build starts, the way build-desktop already does.
android-packaging-guard:
	$(if $(ANDROID_HOST),$(PACKAGING_UNSUPPORTED))

help: ## Show this help
	@printf 'Usage: make [target]\n\nTargets:\n'
	@awk 'BEGIN {FS = ":.*##"} /^[a-z0-9-]+:.*##/ {printf "  make %-15s %s\n", $$1, $$2}' $(MAKEFILE_LIST)
	@printf '\nVersion: %s\nHost: %s %s\nArtifacts: %s\nInstall prefix: %s\n' \
		'$(VERSION)' '$(OS_NAME)' '$(PKG_ARCH)' '$(abspath $(DIST_DIR))' '$(PREFIX)'
	@printf 'Distro: %s [%s]\n' '$(or $(DISTRO_NAME),unknown)' '$(or $(DISTRO_ID),n/a)'
	@printf 'GLIBC: %s (supported floor %s)\n' '$(or $(LIBC_VERSION),n/a)' '$(GLIBC_FLOOR)'
	@printf 'Native package: %s\n' '$(NATIVE_FORMAT)'
	@printf 'Portable build: %s via `make dist-glibc`\n' '$(GLIBC_IMAGE)'

build: ## Build debug binaries (eix, eixd, eix-desktop)
	$(CARGO) build --workspace $(if $(ANDROID_HOST),--exclude eix-desktop)

build-release: ## Build release binaries (also used by packaging)
	$(CARGO) build --workspace --release --locked $(if $(ANDROID_HOST),--exclude eix-desktop)

build-install: ## Build the install binaries (eix + eixd + eix-desktop)
	@# Show what the build directory costs before it grows again. Printing only:
	@# nothing here deletes a cache, and a missing directory is not an error.
	@if [ -d '$(INSTALL_TARGET_DIR)/incremental' ]; then \
		printf 'target: %s total, %s in %s/incremental before this build\n' \
			"$$(du -sh '$(CARGO_TARGET_DIR)' 2>/dev/null | cut -f1)" \
			"$$(du -sh '$(INSTALL_TARGET_DIR)/incremental' 2>/dev/null | cut -f1)" \
			'$(INSTALL_TARGET_DIR)'; \
	else \
		printf 'target: %s total before this build (no incremental cache for %s)\n' \
			"$$(du -sh '$(CARGO_TARGET_DIR)' 2>/dev/null | cut -f1)" '$(INSTALL_PROFILE)'; \
	fi
	$(INSTALL_BUILD_ENV) $(CARGO) build --profile $(INSTALL_PROFILE) --locked \
		-p eix-tui -p eixd $(if $(ANDROID_HOST),,-p eix-desktop)

test: ## Run all workspace tests
	$(CARGO) test --workspace $(if $(ANDROID_HOST),--exclude eix-desktop)

eval: ## Eval entry: selftest -> offline smoke -> real (RUN_EVAL=1) -> doctor
	@$(MAKE) --no-print-directory eval-selftest
	@$(MAKE) --no-print-directory eval-offline
	@if [ -n '$(RUN_EVAL)' ]; then \
		$(MAKE) --no-print-directory eval-real; \
	else \
		printf 'eval: skip real eval (set RUN_EVAL=1 to run it; needs provider credentials and binaries)\n'; \
	fi
	@$(MAKE) --no-print-directory eval-doctor

eval-selftest: ## Eval selftest: harness unit tests, reference solutions, task metadata
	@$(PYTHON) evals/agent/test_score.py
	@$(PYTHON) evals/agent/test_tasks.py
	@if [ -f evals/agent/test_verify_references.py ]; then \
		$(PYTHON) evals/agent/test_verify_references.py; \
	else \
		printf 'eval-selftest: skip test_verify_references.py (missing)\n'; \
	fi
	@if [ -f evals/agent/verify_references.py ]; then \
		$(PYTHON) evals/agent/verify_references.py $(if $(strip $(EVAL_TASKS)),--tasks '$(EVAL_TASKS)'); \
	else \
		printf 'eval-selftest: skip verify_references.py (missing)\n'; \
	fi

eval-offline: ## Eval offline smoke (offline_eval.py if present)
	@if [ -f evals/agent/offline_eval.py ]; then \
		$(PYTHON) evals/agent/offline_eval.py; \
	else \
		printf 'eval-offline: skip offline_eval.py (missing)\n'; \
	fi

eval-real: ## Eval real run (needs provider credentials; RUN_EVAL=1)
	@if [ -f evals/agent/run_eval.py ]; then \
		$(PYTHON) evals/agent/run_eval.py $(if $(EVAL_TASKS),--tasks '$(EVAL_TASKS)'); \
	else \
		printf 'eval-real: skip run_eval.py (missing)\n'; \
	fi

eval-doctor: ## Eval diagnostics: eix doctor (if installed)
	@if command -v eix >/dev/null 2>&1; then \
		eix doctor; \
	else \
		printf 'eval-doctor: skip eix doctor (eix not on PATH)\n'; \
	fi

eval-verify: ## Eval reference solutions (verify_references.py)
	@$(PYTHON) evals/agent/verify_references.py $(if $(strip $(EVAL_TASKS)),--tasks '$(EVAL_TASKS)')

run: ## Run the eix TUI (ARGS="..." for CLI flags)
	$(CARGO) run -p eix-tui --bin eix -- $(ARGS)

build-desktop: ## Build the desktop client (eix-desktop)
	$(if $(ANDROID_HOST),$(DESKTOP_UNSUPPORTED))
	$(CARGO) build -p eix-desktop

run-desktop: ## Run the desktop client (ARGS="..." for CLI flags)
	$(CARGO) run -p eix-desktop -- $(ARGS)

install-desktop: ## Install eix-desktop to PREFIX/bin (release build)
	$(if $(ANDROID_HOST),$(DESKTOP_UNSUPPORTED))
	$(CARGO) build -p eix-desktop --release --locked
	@mkdir -p '$(BINDIR)'
	install -m 0755 '$(CARGO_TARGET_DIR)/release/eix-desktop' '$(BINDIR)/eix-desktop'
	@printf 'installed eix-desktop to %s\n' '$(BINDIR)'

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
	printf 'build tools present on %s\n' '$(or $(DISTRO_NAME),this host)'

release: package ## Build release and package for this OS/arch

install: build-install ## Install eix/eixd/eix-desktop to PREFIX/bin
	@mkdir -p '$(DESTDIR)$(BINDIR)'
	install -m 0755 '$(INSTALL_TARGET_DIR)/eix' '$(DESTDIR)$(BINDIR)/eix'
	install -m 0755 '$(INSTALL_TARGET_DIR)/eixd' '$(DESTDIR)$(BINDIR)/eixd'
	@if [ -z '$(ANDROID_HOST)' ]; then \
		install -m 0755 '$(INSTALL_TARGET_DIR)/eix-desktop' '$(DESTDIR)$(BINDIR)/eix-desktop'; \
		$(call stage-launcher,$(DESTDIR)$(PREFIX)/share); \
		printf 'installed eix, eixd and eix-desktop to %s (menu entry in %s/applications)\n' '$(BINDIR)' '$(PREFIX)/share'; \
	else \
		printf 'installed eix and eixd to %s (eix-desktop skipped: needs X11/Wayland)\n' '$(BINDIR)'; \
	fi

package: android-packaging-guard glibc-note package-$(NATIVE_FORMAT) ## Build the native package for this OS/arch

# Warn (never fail) when packaging against a newer glibc than the supported
# floor: the binaries work here, but not on the oldest distributions.
glibc-note:
	@if [ '$(UNAME_S)' = Linux ] && [ -z '$(SKIP_BUILD)' ] && [ -n '$(LIBC_VERSION)' ]; then \
		newest=$$(printf '%s\n%s\n' '$(LIBC_VERSION)' '$(GLIBC_FLOOR)' | sort -V | tail -n 1); \
		if [ "$$newest" != '$(GLIBC_FLOOR)' ]; then \
			printf 'note: host glibc %s is newer than the supported floor %s.\n' '$(LIBC_VERSION)' '$(GLIBC_FLOOR)'; \
			printf '      Artifacts built here may not start on older distributions;\n'; \
			printf '      `make dist-glibc` builds against %s instead.\n' '$(GLIBC_IMAGE)'; \
		fi; \
	fi

package-arch: android-packaging-guard $(BUILD_DEPS) ## Build an Arch Linux package with makepkg
	@command -v makepkg >/dev/null 2>&1 || { \
		printf 'makepkg not found (Arch Linux only)\n' >&2; exit 1; \
	}
	@mkdir -p '$(DIST_DIR)' '$(MAKEPKG_BUILDDIR)'
	BUILDDIR='$(MAKEPKG_BUILDDIR)' PKGDEST='$(abspath $(DIST_DIR))' makepkg -f --noconfirm
	@printf 'Arch package: %s\n' "$$(ls -t '$(DIST_DIR)'/*.pkg.tar.* | head -n 1)"

package-deb: android-packaging-guard $(BUILD_DEPS) ## Build a Debian/Ubuntu .deb for this arch
	@command -v dpkg-deb >/dev/null 2>&1 || { \
		printf 'dpkg-deb not found (install dpkg or run on Debian/Ubuntu)\n' >&2; exit 1; \
	}
	@rm -rf '$(STAGE_DIR)/deb'
	@mkdir -p '$(STAGE_DIR)/deb/DEBIAN' '$(STAGE_DIR)/deb/usr/bin' \
		'$(STAGE_DIR)/deb/usr/share/doc/eix'
	$(call stage,$(STAGE_DIR)/deb/usr/bin,$(STAGE_DIR)/deb/usr/share/doc/eix)
	$(call stage-launcher,$(STAGE_DIR)/deb/usr/share)
	@printf 'Package: eix\nVersion: %s\nArchitecture: %s\nMaintainer: eix contributors <noreply@github.com>\nDepends: libc6 (>= %s), libgcc-s1\nSection: devel\nPriority: optional\nDescription: Coding agent with a multi-session TUI\n eix is a daemon-backed coding agent with a native multi-session TUI\n and a Neovim frontend.\n' \
		'$(VERSION)' '$(DEB_ARCH)' '$(GLIBC_FLOOR)' > '$(STAGE_DIR)/deb/DEBIAN/control'
	@chmod 0644 '$(STAGE_DIR)/deb/DEBIAN/control'
	dpkg-deb --root-owner-group --build '$(STAGE_DIR)/deb' '$(DEB_FILE)'
	@$(call unstage,$(STAGE_DIR)/deb)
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

package-tar: android-packaging-guard $(BUILD_DEPS) ## Build a portable tar.gz for this OS/arch
	@mkdir -p '$(DIST_DIR)'
	@rm -rf '$(STAGE_DIR)/tar' '$(ARCHIVE)'
	@mkdir -p '$(STAGE_DIR)/tar/eix-$(VERSION)'
	$(call stage,$(STAGE_DIR)/tar/eix-$(VERSION),$(STAGE_DIR)/tar/eix-$(VERSION),$(STAGE_DIR)/tar/eix-$(VERSION)/share)
	@tar -czf '$(ARCHIVE)' -C '$(STAGE_DIR)/tar' 'eix-$(VERSION)'
	@$(call unstage,$(STAGE_DIR)/tar)
	@printf 'Portable archive: %s\n' '$(ARCHIVE)'

package-darwin: ## Build Darwin/macOS tar.gz + Homebrew binary formula
	@[ "$(UNAME_S)" = "Darwin" ] || { \
		printf 'macOS packages must be built on macOS (current host: %s)\n' '$(UNAME_S)' >&2; exit 1; \
	}
	@$(MAKE) --no-print-directory package-tar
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

dist: ## Build every package format this host can build
	@case '$(UNAME_S)' in \
		Linux) $(MAKE) --no-print-directory dist-linux ;; \
		Darwin) $(MAKE) --no-print-directory package-darwin ;; \
		*) printf 'unsupported OS: %s\n' '$(UNAME_S)' >&2; exit 1 ;; \
	esac

dist-linux: glibc-note
	@set -e; formats='$(DIST_FORMATS)'; \
	if [ -z "$$formats" ]; then \
		formats='tar'; \
		for want in arch:makepkg deb:dpkg-deb rpm:rpmbuild; do \
			name=$${want%%:*}; tool=$${want#*:}; \
			if command -v $$tool >/dev/null 2>&1; then \
				formats="$$name $$formats"; \
			else \
				printf 'skipping %s (no %s)\n' "$$name" "$$tool"; \
			fi; \
		done; \
	fi; \
	for format in $$formats; do \
		printf '==> %s\n' "$$format"; \
		$(MAKE) --no-print-directory package-$$format; \
	done; \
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

clean: ## Remove build and packaging artifacts
	$(CARGO) clean
	rm -rf '$(DIST_DIR)' ./src ./pkg
	rm -f ./*.pkg.tar.*
