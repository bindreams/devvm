"""Markers of the tests that need one build platform's tools; deselect the other platform's with `-m`."""


def pytest_configure(config):
    config.addinivalue_line("markers", "macos: needs the macOS build tools (clang, codesign, otool) and uv")
    config.addinivalue_line("markers", "msys2: needs an MSYS2 shell (cygpath)")
