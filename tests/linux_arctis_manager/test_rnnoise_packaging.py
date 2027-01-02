"""The RNNoise LADSPA plugin: a dependency where the distro has it, shipped with LAM elsewhere."""
import re
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[2]


def _read(path: str) -> str:
    return (ROOT / path).read_text('utf-8')


@pytest.mark.parametrize('recipe', [
    'packaging/arch/PKGBUILD', 'packaging/arch/PKGBUILD-git', 'packaging/containers/arch.local.PKGBUILD',
])
def test_arch_depends_on_the_distro_plugin(recipe: str):
    content = _read(recipe)
    assert "'noise-suppression-for-voice'" in content
    assert 'make build PREFIX=/usr RNNOISE=system' in content
    assert re.search(r'make install-core .*RNNOISE=system', content)


def test_fedora_bundles_the_plugin():
    spec = _read('packaging/fedora/linux-arctis-manager.spec')
    assert re.search(r'^make build .*RNNOISE=bundled', spec, re.M)
    assert re.search(r'^make install .*RNNOISE=bundled', spec, re.M)
    assert re.search(r'^BuildRequires:\s+cmake$', spec, re.M)


def test_debian_family_bundles_the_plugin():
    assert re.search(r'^export RNNOISE := bundled$', _read('packaging/debian/rules'), re.M)
    assert re.search(r'^\s+cmake,$', _read('packaging/debian/control'), re.M)


def test_release_tarball_carries_the_plugin_to_install_sh():
    assert 'RNNOISE=bundled' in _read('scripts/build-release-tarball.sh')
    assert re.search(r'replace_dir "\$SRC/ladspa" "\$LIBDIR/ladspa"', _read('scripts/install.sh'))
