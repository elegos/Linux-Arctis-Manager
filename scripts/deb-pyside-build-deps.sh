#!/bin/sh
# Debian family, run as root before dpkg-buildpackage (containers and CI):
# installs the distro's PySide6 when the archive has a recent enough one and
# prints the PYSIDE value to build with. It fails rather than guess when the
# package lists cannot be read.
set -eu

candidate() { apt-cache policy "$1" | awk '$1 == "Candidate:" && $2 != "(none)" { print $2 }'; }

[ -n "$(candidate python3)" ] || { echo "apt has no package lists, run apt-get update" >&2; exit 1; }

version=$(candidate python3-pyside6.qtcore)
if [ -n "$version" ] && dpkg --compare-versions "$version" ge 6.8; then
    apt-get -y --no-install-recommends install \
        python3-pyside6.qtcore python3-pyside6.qtgui python3-pyside6.qtwidgets python3-pyside6.qtsvg >&2
    echo system
else
    echo bundled
fi
