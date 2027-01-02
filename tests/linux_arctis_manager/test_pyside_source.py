"""Build-time choice between the distro's PySide6 and the one bundled in the venv."""
import os
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[2]
SCRIPT = ROOT / 'scripts/pyside_source.py'


def _fake_pyside(path: Path, version: str, modules=('QtCore', 'QtGui', 'QtWidgets', 'QtSvg')) -> dict:
    package = path / 'PySide6'
    package.mkdir(parents=True)
    (package / '__init__.py').write_text(f'__version__ = "{version}"\n', 'utf-8')
    for module in modules:
        (package / f'{module}.py').write_text('', 'utf-8')
    return {**os.environ, 'PYTHONPATH': str(path)}


def _run(env: dict, *args: str) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, str(SCRIPT), *args], env=env, capture_output=True, text=True, check=False)


@pytest.mark.parametrize('version, expected', [('6.8.2.1', 'system'), ('6.12.1', 'system'), ('6.6.2', 'bundled')])
def test_auto_follows_the_installed_version(tmp_path, version, expected):
    result = _run(_fake_pyside(tmp_path, version), 'auto')
    assert result.stdout.strip() == expected


def test_auto_bundles_when_a_needed_module_is_missing(tmp_path):
    env = _fake_pyside(tmp_path, '6.12.1', modules=('QtCore', 'QtGui', 'QtWidgets'))
    # An installed PySide6 further down sys.path must not fill the gap.
    assert _run(env, 'auto').stdout.strip() == 'bundled'


def test_requested_system_never_falls_back_silently(tmp_path):
    result = _run(_fake_pyside(tmp_path, '6.6.2'), 'system')
    assert result.returncode != 0
    assert result.stdout.strip() == ''


def test_requirements_leave_out_pyside():
    pytest.importorskip('tomllib')  # only system builds read it, on 3.11+
    result = _run(dict(os.environ), 'requirements', str(ROOT / 'pyproject.toml'))
    requirements = result.stdout.split()
    assert any(line.startswith('pyudev') for line in requirements)
    assert not any(line.lower().startswith('pyside6') for line in requirements)
