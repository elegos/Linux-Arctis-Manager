"""The lam-gui wrappers must keep the system Qt plugins away from the venv's Qt (#103)."""
import os
import re
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[2]


def _from_template(tmp_path: Path, venv: Path) -> Path:
    wrapper = tmp_path / 'lam-gui'
    template = (ROOT / 'packaging/scripts/lam-gui.in').read_text('utf-8')
    wrapper.write_text(template.replace('@VENVDIR@', str(venv)), 'utf-8')
    wrapper.chmod(0o755)
    return wrapper


def _from_install_sh(tmp_path: Path, venv: Path) -> Path:
    script = (ROOT / 'scripts/install.sh').read_text('utf-8')
    function = re.search(r'^write_gui_wrapper\(\) \{.*?^\}$', script, re.M | re.S)
    assert function
    env = {**os.environ, 'BINDIR': str(tmp_path), 'LIBDIR': str(venv.parent)}
    subprocess.run(['sh', '-c', f'track() {{ :; }}\n{function.group()}\nwrite_gui_wrapper'], env=env, check=True)
    return tmp_path / 'lam-gui'


@pytest.mark.parametrize('make_wrapper', [_from_template, _from_install_sh])
def test_wrapper_drops_qt_plugin_path(tmp_path: Path, make_wrapper):
    venv = tmp_path / 'lib' / 'venv'
    python = venv / 'bin' / 'python3'
    python.parent.mkdir(parents=True)
    python.write_text('#!/bin/sh\necho "${QT_PLUGIN_PATH-unset}" "$@"\n', 'utf-8')
    python.chmod(0o755)

    wrapper = make_wrapper(tmp_path, venv)
    env = {**os.environ, 'QT_PLUGIN_PATH': '/usr/lib64/qt6/plugins'}
    result = subprocess.run([str(wrapper), '--systray'], env=env, capture_output=True, text=True, check=True)

    assert result.stdout.split() == ['unset', '-m', 'linux_arctis_manager.scripts.gui', '--systray']
