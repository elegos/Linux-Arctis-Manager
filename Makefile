# ── Directory variables (override with make PREFIX=/usr install) ───────────────
PREFIX     ?= /usr/local
BINDIR     ?= $(PREFIX)/bin
LIBDIR     ?= $(PREFIX)/lib
LIBEXECDIR ?= $(PREFIX)/libexec
DATADIR    ?= $(PREFIX)/share
SYSTEMD_USER_DIR ?= $(PREFIX)/lib/systemd/user

# Derived paths
DEVICE_CONFIGS_DIR  := $(DATADIR)/linux-arctis-manager/devices
LAM_DATADIR         := $(DATADIR)/linux-arctis-manager
VENVDIR             := $(LIBDIR)/linux-arctis-manager/venv
DESKTOP_DIR         := $(DATADIR)/applications
DESKTOP_FILES       := $(wildcard src/linux_arctis_manager/desktop/*.desktop)

# Two icons of the same mark: a coloured one for the launcher and windows, which
# nothing recolours, and a monochrome "-symbolic" one for panels and trays, which
# the desktop recolours to match.
ICON_SRC            := src/linux_arctis_manager/gui/images/app_icon.svg
LAUNCHER_ICON_SRC   := src/linux_arctis_manager/gui/images/launcher_icon.svg
ICON_DIR            := $(DATADIR)/icons/hicolor/scalable/apps

# A standalone copy of the translation files, outside the venv's site-packages
# (whose path is Python-version-dependent), so non-Python UIs — e.g. the
# Plasma widget in packaging/plasma6/ — have a stable path to read them from.
LANG_DIR            := $(LAM_DATADIR)/lang
LANG_FILES          := $(wildcard src/linux_arctis_manager/lang/*.ini)

# KDE Plasma 6 widget (plasmoid). Installed on every distro (harmless on a
# non-Plasma system, same as shipping a .desktop file); ships as its own
# package on all three distros (Fedora subpackage, Debian binary package,
# Arch split package — see packaging/fedora/linux-arctis-manager.spec,
# packaging/debian/control, packaging/arch/PKGBUILD).
PLASMOID_ID         := name.giacomofurlan.arctismanager
PLASMOID_SRC_DIR    := packaging/plasma6/$(PLASMOID_ID)
PLASMOID_DEST_DIR   := $(DATADIR)/plasma/plasmoids/$(PLASMOID_ID)

# The Plasma widget can't read LANG_DIR (or any file://) at runtime — Plasma's
# applet QML engine blocks XMLHttpRequest local file reads outright ("Set
# QML_XHR_ALLOW_FILE_READ to 1", not something a packaged app gets to ask a
# user's desktop session for). So instead of reading lang/*.ini at runtime,
# each one is compiled into a QML JS module the widget statically `.import`s
# (contents/code/i18n.js) — module imports aren't subject to that sandbox.
# Generated, not committed (see .gitignore), same as SERVICE_*_OUT above.
PLASMOID_LANG_DIR   := $(PLASMOID_SRC_DIR)/contents/code/lang
PLASMOID_LANG_JS    := $(patsubst src/linux_arctis_manager/lang/%.ini,$(PLASMOID_LANG_DIR)/%.js,$(LANG_FILES))

# GNOME Shell extension. Same "own package on all three distros" shape as
# the Plasma widget above.
GNOME_EXT_ID        := arctis-manager@giacomofurlan.name
GNOME_EXT_SRC_DIR   := packaging/gnome-shell/$(GNOME_EXT_ID)
GNOME_EXT_DEST_DIR  := $(DATADIR)/gnome-shell/extensions/$(GNOME_EXT_ID)

# Optional WirePlumber policy script backing the "hide_physical_sink"
# General setting (GH #67) — see daemon/engine/src/sink_visibility.rs and
# the script itself for why this must be an always-loaded script rather
# than something toggled at runtime. Harmless to install unconditionally:
# it's a no-op unless the setting is on and a device is connected, and does
# nothing at all if WirePlumber itself isn't installed.
#
# The script lives under wireplumber's own script search path (same as its
# built-in scripts, e.g. client/access-default.lua) in a "lam" subdirectory
# of our own, and is registered as an always-loaded component via a small
# wireplumber.conf.d/ drop-in — WirePlumber does NOT scan main.lua.d for
# arbitrary scripts on its own (that was the 0.4.x layout; 0.5+ only loads
# scripts explicitly declared as `wireplumber.components` entries).
WIREPLUMBER_SCRIPT      := packaging/wireplumber/sink-visibility.lua
WIREPLUMBER_SCRIPTS_DIR := $(DATADIR)/wireplumber/scripts/lam
WIREPLUMBER_CONF        := packaging/wireplumber/51-lam-sink-visibility.conf
WIREPLUMBER_CONF_DIR    := $(DATADIR)/wireplumber/wireplumber.conf.d

# ── Build tools ────────────────────────────────────────────────────────────────
CARGO            ?= cargo
UV               ?= uv

# Canonical python3 path, not whatever alias PATH happens to resolve first.
# `python3 -m venv` bakes the literal path it was invoked as into the venv's
# interpreter symlink, unresolved. On merged-/usr systems /usr/sbin is a
# symlink to /usr/bin, so `/usr/sbin/python3` (which PATH lists first: see
# /etc/profile's sbin-before-bin order) is harmless there — but on a
# non-merged system (an install upgraded from before Fedora's UsrMove, still
# carrying a real separate /usr/sbin) that path doesn't exist, so a venv
# built in a merged-/usr container ships a dangling symlink on install.
# readlink -f collapses that to the real /usr/bin/python3.X, which exists
# identically either way.
PYTHON3 ?= $(shell readlink -f $$(command -v python3))
CONTAINER_ENGINE ?= $(shell command -v podman 2>/dev/null || echo docker)

# ── Container build variables ──────────────────────────────────────────────────
# Base image for container-build-{rpm,debian-deb,ubuntu-deb} (each has its own default).
# CURRENT_VERSION=1 builds on this machine's own release instead, read from
# /etc/os-release (e.g. on Fedora 45: fedora:45), so the package matches the
# system it is going to be installed on.
HOST_ID         := $(shell . /etc/os-release 2>/dev/null && echo $$ID)
HOST_VERSION_ID := $(shell . /etc/os-release 2>/dev/null && echo $$VERSION_ID)
# $(call host_image,<distro id>,<image>): <image> if this host is that distro
# with a version, else a clear error.
host_image = $(if $(and $(filter $(1),$(HOST_ID)),$(HOST_VERSION_ID)),$(2),$(error CURRENT_VERSION=1 needs a $(1) host with a VERSION_ID in /etc/os-release (this one is '$(HOST_ID)' '$(HOST_VERSION_ID)'); pass BASE_IMAGE= instead))
BASE_SLUG        = $(shell echo '$(BASE_IMAGE)' | tr -cd 'a-z0-9.')
CONTAINER_DIR   := packaging/containers
DIST_DIR        := dist

# Container builds run as an unprivileged user whose UID matches the host's, so
# the bind-mounted dist/ stays writable (and its files stay yours). Rootless
# podman needs keep-id to map that UID straight through.
CONTAINER_UID   ?= $(shell u=$$(id -u); [ $$u -eq 0 ] && echo 1000 || echo $$u)
CONTAINER_GID   ?= $(shell g=$$(id -g); [ $$g -eq 0 ] && echo 1000 || echo $$g)
CONTAINER_RUN_FLAGS := --user $(CONTAINER_UID):$(CONTAINER_GID) $(if $(findstring podman,$(CONTAINER_ENGINE)),--userns=keep-id)

# Sentinel files: Make uses these as proxies for "base image is built locally".
# Delete the sentinel (or run container-refresh-arch) to force an OS update + dep rebuild.
_SENTINEL_ARCH   := .container-base-arch

# ── Build inputs / outputs ─────────────────────────────────────────────────────
MANIFEST   := daemon/Cargo.toml
HELPER_BIN := daemon/target/release/lam-hidraw-helper
DAEMON_BIN := daemon/target/release/lam-daemon

SERVICE_HELPER_IN  := packaging/systemd/user/lam-hidraw-helper.service.in
SERVICE_DAEMON_IN  := packaging/systemd/user/lam-daemon.service.in
SERVICE_HELPER_OUT := packaging/systemd/user/lam-hidraw-helper.service
SERVICE_DAEMON_OUT := packaging/systemd/user/lam-daemon.service

GUI_WRAPPER_IN  := packaging/scripts/lam-gui.in
GUI_WRAPPER_OUT := packaging/scripts/lam-gui

# Where the GUI takes PySide6 from: "system" (the distro's package, seen by the
# venv), "bundled" (pip installs it into the venv) or "auto" (system when
# $(PYTHON3) can use it). Package recipes pass it explicitly. The choice is
# recorded in $(VENVDIR)/pyside-source.
PYSIDE ?= auto

# The RNNoise LADSPA plugin (noise cancellation): "system" leaves it to the
# distro's package, "bundled" builds it (cmake, C++) and installs it under
# $(LIBDIR)/linux-arctis-manager/ladspa, "auto" builds it only when the system
# has none and cmake is available.
RNNOISE ?= auto
RNNOISE_BUILD := packaging/build/rnnoise

DEVICE_YAMLS := $(wildcard daemon/device-configs/*.yaml)

.PHONY: build build-rnnoise build-python sync-version generate-services generate-gui-wrapper generate-plasmoid-lang \
        install install-core install-lang install-plasmoid install-gnome-extension install-python uninstall enable disable \
        container-build-rpm container-build-debian-deb container-build-ubuntu-deb container-build-pkg container-build-all \
        container-refresh-arch container-refresh-all \
        desktop-test \
        help

# ── Default target ─────────────────────────────────────────────────────────────
help:
	@echo "Targets:"
	@echo "  build              Build Rust release binaries (pass PREFIX= to bake the data dir)"
	@echo "  build-python       Alias: checks uv lockfile is up to date"
	@echo "  install            Build + install everything (requires sudo for setcap)"
	@echo "  install-core       Daemon, helper, GUI, services, desktop entries (no Plasma widget)"
	@echo "  install-lang       Just the standalone translation files (for install-plasmoid/install-gnome-extension)"
	@echo "  install-plasmoid   Just the KDE Plasma widget"
	@echo "  install-gnome-extension  Just the GNOME Shell extension"
	@echo "  install-python     Install Python venv + lam-gui wrapper (called by install-core)"
	@echo "  uninstall          Remove installed files"
	@echo "  enable             Enable and start user services (no sudo needed)"
	@echo "  disable            Stop and disable user services"
	@echo ""
	@echo "Variables (defaults shown):"
	@echo "  PREFIX=$(PREFIX)"
	@echo "  BINDIR=$(BINDIR)"
	@echo "  LIBDIR=$(LIBDIR)"
	@echo "  LIBEXECDIR=$(LIBEXECDIR)"
	@echo "  DATADIR=$(DATADIR)"
	@echo "  SYSTEMD_USER_DIR=$(SYSTEMD_USER_DIR)"
	@echo "  UV=$(UV)"
	@echo "  DESTDIR (empty by default; used by packaging tools for staged installs)"
	@echo ""
	@echo "Container build targets (Docker/Podman):"
	@echo "  container-build-rpm    Build RPM on Fedora (BASE_IMAGE=fedora:latest) → dist/"
	@echo "  container-build-debian-deb  Build .deb on Debian (BASE_IMAGE=debian:stable-slim) → dist/"
	@echo "  container-build-ubuntu-deb  Build .deb on Ubuntu (BASE_IMAGE=ubuntu:26.04) → dist/"
	@echo "  container-build-pkg    Build .pkg.tar.zst inside Arch container → dist/"
	@echo "  container-build-all    Build all three package formats"
	@echo "  desktop-test           Screenshot tests on desktop environments (DE=, XEPHYR=1) → dist/desktop-tests/"
	@echo "  container-refresh-arch   Force OS update in the Arch base image"
	@echo ""
	@echo "Container variables (defaults shown):"
	@echo "  CONTAINER_ENGINE=$(CONTAINER_ENGINE)"
	@echo "  CURRENT_VERSION=1  build rpm/deb on this machine's own release (from /etc/os-release)"

# ── Build ──────────────────────────────────────────────────────────────────────
# Link with mold when present *and* the C compiler can drive it (-fuse-ld=mold
# needs gcc >= 12 / clang), otherwise keep the default linker: the distro
# recipes don't require mold, so it stays an opt-in speed-up.
MOLD_USABLE := $(shell echo 'int main(void){return 0;}' | $(or $(CC),cc) -x c - -fuse-ld=mold -o /dev/null 2>/dev/null && echo yes)
ifeq ($(MOLD_USABLE),yes)
build: export RUSTFLAGS := $(RUSTFLAGS) -C link-arg=-fuse-ld=mold
endif
build: build-rnnoise
	LAM_DATADIR=$(LAM_DATADIR) $(CARGO) build --release --manifest-path $(MANIFEST)

build-rnnoise:
	mode=$(RNNOISE); \
	if [ $$mode = auto ]; then \
		mode=system; \
		if ! ls /usr/lib*/ladspa/*rnnoise_ladspa.so /usr/local/lib*/ladspa/*rnnoise_ladspa.so 2>/dev/null | grep -q .; then \
			if command -v cmake >/dev/null; then mode=bundled; \
			else echo "warning: no RNNoise plugin and no cmake to build it: noise cancellation will be unavailable"; fi; \
		fi; \
	fi; \
	case $$mode in \
		bundled) [ -f $(RNNOISE_BUILD)/librnnoise_ladspa.so ] || scripts/build-rnnoise-ladspa.sh $(RNNOISE_BUILD) ;; \
		system) rm -rf $(RNNOISE_BUILD) ;; \
		*) echo "unknown RNNOISE=$$mode" >&2; exit 2 ;; \
	esac

build-python:
	$(UV) sync --frozen --no-dev

$(HELPER_BIN) $(DAEMON_BIN): build

# ── Generate service files from templates ─────────────────────────────────────
# Declared .PHONY even though they produce real files: these outputs are
# gitignored build artefacts, and packaging tarballs (COPY . . / tar czf with
# no .dockerignore) can carry a stale one in with an mtime that ties or beats
# .in's, which makes mtime-based rebuilding skip regeneration and ship a
# wrong hardcoded path (e.g. a leftover /usr/local from a prior `make
# install-core` run without PREFIX=). .PHONY forces the sed to rerun every
# time regardless of what's already on disk.
generate-services: $(SERVICE_HELPER_OUT) $(SERVICE_DAEMON_OUT)

.PHONY: $(SERVICE_HELPER_OUT) $(SERVICE_DAEMON_OUT)

$(SERVICE_HELPER_OUT): $(SERVICE_HELPER_IN) Makefile
	sed \
		-e 's|@LIBEXECDIR@|$(LIBEXECDIR)|g' \
		-e 's|@BINDIR@|$(BINDIR)|g' \
		$< > $@

$(SERVICE_DAEMON_OUT): $(SERVICE_DAEMON_IN) Makefile
	sed \
		-e 's|@LIBEXECDIR@|$(LIBEXECDIR)|g' \
		-e 's|@BINDIR@|$(BINDIR)|g' \
		$< > $@

# ── Generate GUI wrapper script from template ──────────────────────────────────
generate-gui-wrapper: $(GUI_WRAPPER_OUT)

$(GUI_WRAPPER_OUT): $(GUI_WRAPPER_IN) Makefile
	sed -e 's|@VENVDIR@|$(VENVDIR)|g' $< > $@
	chmod +x $@

# ── Generate the Plasma widget's bundled translation modules ──────────────────
# JSON-encoding the raw .ini text (rather than reparsing it into a JS object
# here) keeps i18n.js's existing _parseIni() as the one place that interprets
# the format — this step's only job is getting the text past the sandbox.
generate-plasmoid-lang: $(PLASMOID_LANG_JS)

$(PLASMOID_LANG_DIR)/%.js: src/linux_arctis_manager/lang/%.ini Makefile
	install -dm755 $(PLASMOID_LANG_DIR)
	python3 -c "import json, sys; \
		text = open(sys.argv[1], encoding='utf-8').read(); \
		open(sys.argv[2], 'w', encoding='utf-8').write('.pragma library\nvar TEXT = ' + json.dumps(text) + '\n')" \
		$< $@

# uv_build (pyproject.toml's build backend) requires a static `version =`
# field — it has no dynamic/file-sourced version support (unlike the Rust
# side's build.rs reading VERSION directly) — so keep pyproject.toml in sync
# by patching it from the same VERSION file right before it's built, instead
# of relying on someone remembering to bump both.
sync-version:
	sed -i 's/^version = .*/version = "$(shell cat VERSION)"/' pyproject.toml

# ── Install Python venv + GUI wrapper ─────────────────────────────────────────
# Plain stdlib venv + pip, not uv: uv itself isn't packaged (or isn't
# packaged under that name) on every distro, which turns "is uv on this
# machine" into its own per-distro compatibility problem — exactly the kind
# of thing this step exists to avoid. venv (python3-venv on Debian/Ubuntu)
# and pip are universal. pyproject.toml's build-system backend is still
# uv_build, but that's fetched by pip's own build isolation on demand, not a
# system-wide `uv` binary — unaffected by this.
install-python: generate-gui-wrapper sync-version
	install -dm755 $(DESTDIR)$(dir $(VENVDIR))
	$(PYTHON3) -m venv --clear $(DESTDIR)$(VENVDIR)
	# activate/activate.{csh,fish,nu,bat} bake in an absolute VIRTUAL_ENV path
	# at creation time (here, the DESTDIR buildroot) and are never sourced —
	# lam-gui invokes $(VENVDIR)/bin/python3 directly. Left in place, rpmbuild's
	# check-buildroot fails the package: the buildroot path leaks into an
	# installed file. pyvenv.cfg's `command =` line (Python 3.11+, records
	# the exact `python -m venv <path>` invocation) leaks the same buildroot
	# path and is just as cosmetic — nothing reads it back at runtime.
	# `python3 -m venv` links bin/python3 to the generic /usr/bin/python3 when
	# invoked that way. That name floats: after the distro moves python3 to a
	# newer minor (or when a package built for one release is installed on the
	# next), the venv's site-packages (lib/python3.X) no longer matches and
	# every import fails. Pin it to the exact interpreter that built the venv.
	ln -sf "$$(readlink -f $(PYTHON3))" $(DESTDIR)$(VENVDIR)/bin/python3
	rm -f $(DESTDIR)$(VENVDIR)/bin/activate*
	sed -i '/^command = /d' $(DESTDIR)$(VENVDIR)/pyvenv.cfg
	$(DESTDIR)$(VENVDIR)/bin/pip install --disable-pip-version-check -q --upgrade pip
	# In system mode the venv stays isolated while pip runs, so that nothing the
	# build machine happens to have installed counts as a satisfied dependency;
	# it is opened to the system packages only afterwards.
	mode=$$($(PYTHON3) -I scripts/pyside_source.py $(PYSIDE)) || exit 1; \
	echo "PySide6 source: $$mode"; \
	echo "$$mode" > $(DESTDIR)$(VENVDIR)/pyside-source; \
	pip="$(DESTDIR)$(VENVDIR)/bin/pip install --disable-pip-version-check -q"; \
	if [ "$$mode" = system ]; then \
		$(PYTHON3) -I scripts/pyside_source.py requirements pyproject.toml > $(DESTDIR)$(VENVDIR)/requirements.txt && \
		$$pip -r $(DESTDIR)$(VENVDIR)/requirements.txt && \
		$$pip --no-deps . && \
		rm $(DESTDIR)$(VENVDIR)/requirements.txt && \
		sed -i 's/^include-system-site-packages = .*/include-system-site-packages = true/' $(DESTDIR)$(VENVDIR)/pyvenv.cfg; \
	else \
		$$pip .; \
	fi
ifdef DESTDIR
	# Whole-file, not just the shebang line: a long enough buildroot path
	# pushes pip's generated console-script shebang past the kernel's ~127
	# byte limit, and pip falls back to a `#!/bin/sh` + `'''exec' <path> ...`
	# wrapper with the interpreter path on line 2, not line 1.
	find $(DESTDIR)$(VENVDIR)/bin -maxdepth 1 -type f \
		-exec sed -i "s|$(DESTDIR)||g" {} \;
endif
	install -Dm755 $(GUI_WRAPPER_OUT) $(DESTDIR)$(BINDIR)/lam-gui
	# The system PySide6 runs on the system Qt: its plugins are the right ones.
	if [ "$$(cat $(DESTDIR)$(VENVDIR)/pyside-source)" = system ]; then \
		sed -i '/#103/d; /^unset QT_PLUGIN_PATH$$/d' $(DESTDIR)$(BINDIR)/lam-gui; \
	fi

# ── Install ────────────────────────────────────────────────────────────────────
# Split into granular targets so packaging recipes that ship each of these
# as its own binary package (Fedora subpackages, Debian control stanzas,
# Arch split packages) can install just the piece they need. `install`
# (below) runs all of them, unchanged for a plain from-source
# `sudo make install`. install-lang is its own target (not folded into
# install-plasmoid) because both the Plasma widget and the GNOME extension
# need it, and a package manager won't let two sibling packages both own
# the same file.
install-lang:
	install -dm755 $(DESTDIR)$(LANG_DIR)
	install -Dm644 $(LANG_FILES) -t $(DESTDIR)$(LANG_DIR)/

install-plasmoid: generate-plasmoid-lang
	# cp -a, not `install -Dm644 -t`, because it's a nested tree
	# (contents/ui, contents/config, contents/code) rather than a flat file
	# list.
	install -dm755 $(DESTDIR)$(PLASMOID_DEST_DIR)
	cp -a $(PLASMOID_SRC_DIR)/. $(DESTDIR)$(PLASMOID_DEST_DIR)/

install-gnome-extension:
	install -dm755 $(DESTDIR)$(GNOME_EXT_DEST_DIR)
	cp -a $(GNOME_EXT_SRC_DIR)/. $(DESTDIR)$(GNOME_EXT_DEST_DIR)/
	# GSettings.new() (this.getSettings() in extension.js/prefs.js) loads
	# the extension's *bundled* schema from its own schemas/ dir — compiled
	# to binary here, at install time. No system-wide schema install or
	# %post scriptlet involved, unlike a schema meant to be shared/looked up
	# from /usr/share/glib-2.0/schemas/.
	glib-compile-schemas $(DESTDIR)$(GNOME_EXT_DEST_DIR)/schemas

# SKIP_PYTHON=1 leaves the venv + lam-gui wrapper out: the prebuilt release
# tarball (scripts/build-release-tarball.sh) ships a hash-pinned requirements
# lock + wheel instead, and scripts/install.sh builds the venv on the target
# (a venv bakes absolute paths, so it can't be built once and relocated).
install-core: build generate-services $(if $(SKIP_PYTHON),,install-python)
	# Daemon binary
	install -Dm755 $(DAEMON_BIN) $(DESTDIR)$(BINDIR)/lam-daemon
	# Privileged helper
	install -Dm755 $(HELPER_BIN) $(DESTDIR)$(LIBEXECDIR)/lam-hidraw-helper
	# RNNoise plugin, when this build ships its own
	if [ -d $(RNNOISE_BUILD) ]; then \
		install -Dm755 $(RNNOISE_BUILD)/librnnoise_ladspa.so -t $(DESTDIR)$(LIBDIR)/linux-arctis-manager/ladspa/ && \
		install -m644 $(RNNOISE_BUILD)/LICENSE.* $(RNNOISE_BUILD)/COPYING.* $(DESTDIR)$(LIBDIR)/linux-arctis-manager/ladspa/; \
	fi
	# Device config YAML files
	install -dm755 $(DESTDIR)$(DEVICE_CONFIGS_DIR)
	install -Dm644 $(DEVICE_YAMLS) -t $(DESTDIR)$(DEVICE_CONFIGS_DIR)/
	# Systemd user service units
	install -Dm644 $(SERVICE_HELPER_OUT) $(DESTDIR)$(SYSTEMD_USER_DIR)/lam-hidraw-helper.service
	install -Dm644 $(SERVICE_DAEMON_OUT)  $(DESTDIR)$(SYSTEMD_USER_DIR)/lam-daemon.service
	# Desktop entries
	install -dm755 $(DESTDIR)$(DESKTOP_DIR)
	install -Dm644 $(DESKTOP_FILES) -t $(DESTDIR)$(DESKTOP_DIR)/
	# hicolor icon theme entry (app launcher/window + Plasma panel/tray)
	install -dm755 $(DESTDIR)$(ICON_DIR)
	install -Dm644 $(LAUNCHER_ICON_SRC) $(DESTDIR)$(ICON_DIR)/arctis-manager.svg
	install -Dm644 $(ICON_SRC) $(DESTDIR)$(ICON_DIR)/arctis-manager-symbolic.svg
	# Optional WirePlumber policy script for "hide_physical_sink"
	install -Dm644 $(WIREPLUMBER_SCRIPT) $(DESTDIR)$(WIREPLUMBER_SCRIPTS_DIR)/sink-visibility.lua
	install -Dm644 $(WIREPLUMBER_CONF) $(DESTDIR)$(WIREPLUMBER_CONF_DIR)/51-lam-sink-visibility.conf
ifndef DESTDIR
	# Apply DAC capability to the installed helper binary.
	# Must run after the final copy; packaging tools handle this in post-install hooks.
	chown root:root $(LIBEXECDIR)/lam-hidraw-helper
	setcap cap_dac_override+eip $(LIBEXECDIR)/lam-hidraw-helper
	@echo ""
	@echo "Installation complete.  To activate:"
	@echo "  make enable"
endif

install: install-core install-lang install-plasmoid install-gnome-extension

# ── Uninstall ──────────────────────────────────────────────────────────────────
uninstall:
	-systemctl --user stop  lam-daemon.service lam-hidraw-helper.service 2>/dev/null
	-systemctl --user disable lam-daemon.service lam-hidraw-helper.service 2>/dev/null
	rm -f $(DESTDIR)$(BINDIR)/lam-daemon
	rm -f $(DESTDIR)$(BINDIR)/lam-gui
	rm -f $(DESTDIR)$(LIBEXECDIR)/lam-hidraw-helper
	rm -f $(DESTDIR)$(SYSTEMD_USER_DIR)/lam-hidraw-helper.service
	rm -f $(DESTDIR)$(SYSTEMD_USER_DIR)/lam-daemon.service
	rm -f $(addprefix $(DESTDIR)$(DESKTOP_DIR)/,$(notdir $(DESKTOP_FILES)))
	rm -f $(DESTDIR)$(ICON_DIR)/arctis-manager.svg
	rm -f $(DESTDIR)$(ICON_DIR)/arctis-manager-symbolic.svg
	rm -f $(DESTDIR)$(WIREPLUMBER_CONF_DIR)/51-lam-sink-visibility.conf
	rm -rf $(DESTDIR)$(WIREPLUMBER_SCRIPTS_DIR)
	rm -rf $(DESTDIR)$(DEVICE_CONFIGS_DIR)
	rm -rf $(DESTDIR)$(LANG_DIR)
	rm -rf $(DESTDIR)$(PLASMOID_DEST_DIR)
	rm -rf $(DESTDIR)$(GNOME_EXT_DEST_DIR)
	rm -rf $(DESTDIR)$(LIBDIR)/linux-arctis-manager
	-systemctl --user daemon-reload 2>/dev/null
	-systemctl --user restart wireplumber 2>/dev/null

# ── Service management (non-root, for direct installs) ─────────────────────────
enable:
	systemctl --user daemon-reload
	systemctl --user enable --now lam-hidraw-helper.service lam-daemon.service

disable:
	systemctl --user stop    lam-daemon.service lam-hidraw-helper.service
	systemctl --user disable lam-daemon.service lam-hidraw-helper.service

# ── Desktop environment tests (screenshots, see docs/desktop-testing.md) ───────
#   make desktop-test                 every desktop
#   make desktop-test DE=cinnamon     only one (cinnamon, gnome, kde)
#   make desktop-test XEPHYR=1        watch the X11 desktops in a Xephyr window
DE ?= all
desktop-test:
	CONTAINER_ENGINE=$(CONTAINER_ENGINE) tests/desktop/run.sh $(if $(XEPHYR),--xephyr) $(DE)

# ── Container build (Docker / Podman) ─────────────────────────────────────────
#
# Base images contain the updated OS + build deps and are cached locally as
# named images.  The sentinel files let Make track whether the base is built
# without re-running docker build on every invocation.
#
# Flow for each distro:
#   1. sentinel target  → builds (or reuses) the named base image
#   2. container-build-* → builds a fresh image FROM the base, COPYs source,
#      produces the package, then runs it to copy artifacts into dist/
#
# To force a full OS re-update (e.g. after a month):
#   make container-refresh-arch

$(DIST_DIR):
	mkdir -p $(DIST_DIR)

# ── Base image sentinels ───────────────────────────────────────────────────────
$(_SENTINEL_ARCH): $(CONTAINER_DIR)/arch.base.dockerfile
	$(CONTAINER_ENGINE) build \
		-f $< -t lam-builder-base-arch $(CONTAINER_DIR)
	@touch $@

# ── Force-refresh targets ──────────────────────────────────────────────────────
container-refresh-arch:
	rm -f $(_SENTINEL_ARCH)
	$(MAKE) $(_SENTINEL_ARCH)

container-refresh-all: container-refresh-arch

# ── Package build targets ──────────────────────────────────────────────────────
# Real Fedora image, build deps read from the spec's BuildRequires. Override with
#   make container-build-rpm BASE_IMAGE=fedora:44
#   make container-build-rpm CURRENT_VERSION=1     (this machine's own release)
container-build-rpm: BASE_IMAGE ?= $(if $(CURRENT_VERSION),$(call host_image,fedora,fedora:$(HOST_VERSION_ID)),fedora:latest)
container-build-rpm: | $(DIST_DIR)
	$(CONTAINER_ENGINE) build \
		--build-arg BASE_IMAGE=$(BASE_IMAGE) \
		--build-arg BUILDER_UID=$(CONTAINER_UID) \
		--build-arg BUILDER_GID=$(CONTAINER_GID) \
		-f $(CONTAINER_DIR)/fedora.build.dockerfile \
		-t lam-builder-rpm-$(BASE_SLUG) .
	$(CONTAINER_ENGINE) run --rm $(CONTAINER_RUN_FLAGS) \
		-v "$(CURDIR)/$(DIST_DIR):/out:z" \
		lam-builder-rpm-$(BASE_SLUG)

# Real distro image, build deps read from debian/control: same recipe as the
# CI workflow (.github/workflows/build-pkg.yaml). Override the image with
#   make container-build-debian-deb BASE_IMAGE=debian:trixie-slim
#   make container-build-ubuntu-deb BASE_IMAGE=ubuntu:26.04
# or CURRENT_VERSION=1 to match this machine's own release.
container-build-debian-deb: BASE_IMAGE ?= $(if $(CURRENT_VERSION),$(call host_image,debian,debian:$(HOST_VERSION_ID)-slim),debian:stable-slim)
container-build-ubuntu-deb: BASE_IMAGE ?= $(if $(CURRENT_VERSION),$(call host_image,ubuntu,ubuntu:$(HOST_VERSION_ID)),ubuntu:26.04)
container-build-debian-deb container-build-ubuntu-deb: | $(DIST_DIR)
	$(CONTAINER_ENGINE) build \
		--build-arg BASE_IMAGE=$(BASE_IMAGE) \
		--build-arg DEB_SLUG=$(BASE_SLUG) \
		--build-arg BUILDER_UID=$(CONTAINER_UID) \
		--build-arg BUILDER_GID=$(CONTAINER_GID) \
		-f $(CONTAINER_DIR)/deb.build.dockerfile \
		-t lam-builder-deb-$(BASE_SLUG) .
	$(CONTAINER_ENGINE) run --rm $(CONTAINER_RUN_FLAGS) \
		-v "$(CURDIR)/$(DIST_DIR):/out:z" \
		lam-builder-deb-$(BASE_SLUG)

container-build-pkg: $(_SENTINEL_ARCH) | $(DIST_DIR)
	$(CONTAINER_ENGINE) build \
		--build-arg BUILDER_UID=$(CONTAINER_UID) \
		--build-arg BUILDER_GID=$(CONTAINER_GID) \
		-f $(CONTAINER_DIR)/arch.build.dockerfile \
		-t lam-builder-arch .
	$(CONTAINER_ENGINE) run --rm $(CONTAINER_RUN_FLAGS) \
		-v "$(CURDIR)/$(DIST_DIR):/out:z" \
		lam-builder-arch

container-build-all: container-build-rpm container-build-debian-deb container-build-ubuntu-deb container-build-pkg
