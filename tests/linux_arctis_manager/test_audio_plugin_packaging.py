"""The packages must pull in the SWH LADSPA plugins the software EQ needs, and the hints must be installable."""
import re
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[2]


@pytest.mark.parametrize('recipe, declaration', [
    ('packaging/debian/control', r'^Recommends:.*\bswh-plugins\b'),
    ('packaging/fedora/linux-arctis-manager.spec', r'^Recommends:\s+ladspa-swh-plugins$'),
    ('packaging/arch/PKGBUILD', r"^\s*depends=\(.*'libcap'.*'swh-plugins'"),
    ('packaging/arch/PKGBUILD-git', r"^\s*depends=\(.*'libcap'.*'swh-plugins'"),
    ('packaging/containers/arch.local.PKGBUILD', r"^\s*depends=\(.*'libcap'.*'swh-plugins'"),
])
def test_package_declares_swh_plugins(recipe: str, declaration: str):
    assert re.search(declaration, (ROOT / recipe).read_text('utf-8'), re.M)


def test_rnnoise_hints_name_no_unavailable_package():
    ini = (ROOT / 'src/linux_arctis_manager/lang/en.ini').read_text('utf-8')
    # Debian and Ubuntu do not package the RNNoise LADSPA plugin at all.
    assert 'ladspa-plugin-rnnoise' not in ini
    # Arch ships it in the official "extra" repository, not in the AUR.
    assert re.search(r'^nc_rnnoise_install_arch = sudo pacman -S noise-suppression-for-voice\b', ini, re.M)
