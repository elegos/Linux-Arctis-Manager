# Building from source

Two ways: in a **container** (recommended: nothing to install on your machine but Podman or
Docker, and the result is a real distro package) or **bare metal** with the `Makefile`.

```mermaid
flowchart LR
    src[Source checkout] --> c{Container?}
    c -- yes --> make1["make container-build-*"] --> pkg["dist/: .deb / .rpm / .pkg.tar.zst"] --> inst[Install with your package manager]
    c -- no --> make2["make build"] --> make3["sudo make install"] --> en["make enable"]
```

```bash
git clone https://github.com/elegos/Linux-Arctis-Manager.git
cd Linux-Arctis-Manager
```

## In a container (recommended)

You need `podman` (preferred) or `docker`; the `Makefile` picks whichever it finds
(`CONTAINER_ENGINE=docker` to force one). Each target builds the real package for one distro
family and drops it, with the `-lang`, `-plasma-widget` and `-gnome-extension` sub-packages, into
`dist/`:

| Target | Builds | Base image (override with `BASE_IMAGE=`) |
|---|---|---|
| `make container-build-debian-deb` | `.deb` | `debian:stable-slim` |
| `make container-build-ubuntu-deb` | `.deb` | `ubuntu:26.04` |
| `make container-build-rpm` | `.rpm` | `fedora:latest` |
| `make container-build-pkg` | `.pkg.tar.zst` | `archlinux:latest` |
| `make container-build-all` | all of the above | |

> [!IMPORTANT]
> Build on the image that matches the system you will install on. The package links against that
> distro's libraries, so a `.deb` built on Ubuntu 24.04 may not install or run on Debian.
> The simplest way is `CURRENT_VERSION=1`, which reads your own release from `/etc/os-release`
> (Fedora 45 gives `fedora:45`, Ubuntu 24.04 gives `ubuntu:24.04`). It works for the target that
> matches your distro and stops with a message for the others:
>
> ```bash
> make container-build-rpm CURRENT_VERSION=1
> ```
>
> Or pick any release explicitly:
>
> ```bash
> make container-build-rpm BASE_IMAGE=fedora:44
> make container-build-debian-deb BASE_IMAGE=debian:trixie-slim
> make container-build-ubuntu-deb BASE_IMAGE=ubuntu:26.04
> ```

Then install what you built:

```bash
sudo apt install ./dist/linux-arctis-manager_*.deb        # Debian / Ubuntu
sudo dnf install ./dist/linux-arctis-manager-*.rpm        # Fedora
sudo pacman -U dist/linux-arctis-manager-*.pkg.tar.zst    # Arch
```

and enable the services as described in [Installing](install.md).

> [!NOTE]
> The build runs as an unprivileged `builder` user inside the container, with the same UID/GID as
> you, so the files in `dist/` are yours. Root is only used to install the build dependencies, which
> come straight from the packaging recipe (`debian/control`, the RPM spec, the PKGBUILD). On
> rootless Podman the `Makefile` adds `--userns=keep-id` for this. If `dist/` already holds files
> that a previous root build created, remove them first or the copy fails with *Permission denied*.

The `.deb` and `.rpm` builds mirror the CI jobs, so what you get is what a release ships. Their
images are not cached between runs, so every run re-installs the build dependencies; only Arch keeps a
cached base image (`make container-refresh-arch` to refresh it).

### Where PySide6 comes from

The packages use the distro's own PySide6 (6.8 or newer), so the GUI follows the system's Qt theme
and style. Debian Bookworm is the exception: it has no PySide6, so its `.deb` carries the one from
PyPI inside the application's virtual environment.

The `Makefile` takes `PYSIDE=system`, `bundled` or `auto` (the default: `system` when `PYTHON3` can
import a suitable PySide6). The choice is printed during the build and recorded in
`<venv>/pyside-source`.

> [!NOTE]
> Building a `.deb` by hand with `dpkg-buildpackage`, run
> `sudo scripts/deb-pyside-build-deps.sh` first: it installs the distro's PySide6 when the archive
> has it. Without it the package bundles PySide6.

### The RNNoise plugin

Noise cancellation needs the RNNoise LADSPA plugin. The Arch packages depend on
`noise-suppression-for-voice`; the other packages and the release tarball build it from source
(`scripts/build-rnnoise-ladspa.sh`, pinned by checksum) and install it in
`<prefix>/lib/linux-arctis-manager/ladspa/`. The daemon prefers a system-wide plugin when there is
one.

The `Makefile` takes `RNNOISE=system`, `bundled` or `auto` (the default: build it when the system
has none and `cmake` is available).

## Bare metal

Fedora/Bazzite users: prefer the [COPR packages](install.md#fedora-copr). Building straight from
source with the provided `Makefile` is for everyone else.

### Prerequisites

- [`cargo`/`rustc`](https://rustup.rs/) (stable toolchain)
- [`uv`](https://docs.astral.sh/uv/getting-started/installation/)
- Python 3.10+
- `libcap` (for `setcap`), usually already installed
- Kernel headers for `hidraw`/`udev`: `libudev-dev` (Debian/Ubuntu), `systemd-devel` (Fedora),
  `udev` (Arch, already present)
- [`mold`](https://github.com/rui314/mold) linker (`mold` on Debian/Ubuntu/Fedora/Arch), with
  `gcc` ≥ 12 or `clang`. It is a declared build dependency of every package recipe; `make build`
  links with it when the C compiler can drive it and falls back to the default linker otherwise
  (e.g. gcc 11 on Ubuntu 22.04).

### Install

```bash
make build            # cargo build --release + uv sync
sudo make install     # installs binaries, systemd units, desktop entries; applies setcap
make enable           # enable + start lam-hidraw-helper and lam-daemon (no sudo)
```

`make install` accepts the usual `PREFIX`/`DESTDIR` overrides. See `make help` for the full
variable list, or the packaging recipes in `packaging/arch/PKGBUILD` and
`packaging/fedora/linux-arctis-manager.spec` for reference.

> [!WARNING]
> `PREFIX` defaults to `/usr/local`, not `/usr` (the prefix of the AUR/COPR/`.deb` packages). The
> two installs coexist on disk without file conflicts, but you end up with two separate sets of
> binaries, systemd units and desktop entries. [Uninstall](uninstall.md) one before installing the
> other rather than running both side by side.

On KDE Plasma 6 and GNOME Shell 45+, `make install` also installs the Plasma widget and the GNOME
Shell extension; see [Desktop integration](install.md#desktop-integration).
