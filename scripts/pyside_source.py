#!/usr/bin/env python3
"""Decide where the packaged GUI takes PySide6 from. Used by the Makefile.

    pyside_source.py auto|system|bundled   print "system" or "bundled"
    pyside_source.py requirements FILE     dependencies of pyproject.toml FILE without PySide6

Run it with the interpreter the venv is built from: "system" means that
interpreter can import a recent enough PySide6 with every module the GUI uses.
"""
import importlib
import re
import sys

MINIMUM = (6, 8)
MODULES = ('QtCore', 'QtGui', 'QtWidgets', 'QtSvg')


def system_problem() -> str | None:
    """Why the interpreter's own PySide6 cannot be used, or None if it can."""
    try:
        version = importlib.import_module('PySide6').__version__
        for module in MODULES:
            importlib.import_module(f'PySide6.{module}')
    except ImportError as error:
        return str(error)
    if tuple(int(part) for part in version.split('.')[:2]) < MINIMUM:
        return f'PySide6 {version} is older than {".".join(map(str, MINIMUM))}'
    return None


def requirements(pyproject: str) -> list[str]:
    import tomllib  # Python 3.11+, which every distro with a usable PySide6 has

    with open(pyproject, 'rb') as file:
        dependencies = tomllib.load(file)['project']['dependencies']
    return [line for line in dependencies if not re.match(r'(?i)pyside6\b', line)]


def main(argv: list[str]) -> int:
    match argv:
        case ['requirements', pyproject]:
            print('\n'.join(requirements(pyproject)))
        case ['bundled']:
            print('bundled')
        case ['auto']:
            print('bundled' if system_problem() else 'system')
        case ['system']:
            if problem := system_problem():
                print(f'system PySide6 requested but unusable: {problem}', file=sys.stderr)
                return 1
            print('system')
        case _:
            print(__doc__, file=sys.stderr)
            return 2
    return 0


if __name__ == '__main__':
    raise SystemExit(main(sys.argv[1:]))
