"""Every package must declare the licence in LICENSE and the public contact address."""
import re
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[2]


@pytest.mark.parametrize('path, declaration', [
    ('pyproject.toml', r'^license = "GPL-3\.0-only"$'),
    ('daemon/Cargo.toml', r'^license = "GPL-3\.0-only"$'),
    ('packaging/fedora/linux-arctis-manager.spec', r'^License:\s+GPL-3\.0-only AND BSD-3-Clause$'),
    ('packaging/arch/PKGBUILD', r"^license=\('GPL-3\.0-only'\)$"),
    ('packaging/arch/PKGBUILD-git', r"^license=\('GPL-3\.0-only'\)$"),
    ('packaging/containers/arch.local.PKGBUILD', r"^license=\('GPL-3\.0-only'\)$"),
    ('packaging/debian/copyright', r'^License: GPL-3\.0-only$'),
    ('packaging/plasma6/name.giacomofurlan.arctismanager/metadata.json', r'"License": "GPL-3\.0-only"'),
])
def test_declares_gpl3(path: str, declaration: str):
    assert re.search(declaration, (ROOT / path).read_text('utf-8'), re.M)


@pytest.mark.parametrize('path', [
    'daemon/Cargo.toml',
    'packaging/arch/PKGBUILD',
    'packaging/arch/PKGBUILD-git',
    'packaging/debian/changelog',
    'packaging/debian/control',
    'packaging/debian/copyright',
    'packaging/fedora/linux-arctis-manager.spec',
])
def test_uses_public_contact(path: str):
    assert 'accenture.com' not in (ROOT / path).read_text('utf-8')
