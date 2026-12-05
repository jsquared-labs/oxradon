# Changelog

Each release's changes. An entry is written when its version is released, and the release
workflow publishes it as the GitHub release notes.

## 0.1.0 - 2026-11-16

The first release.

- All four of radon 6.0.1's commands, `cc`, `hal`, `raw` and `mi`, with all their flags.
- radon's configuration: `radon.cfg`, `setup.cfg`, `pyproject.toml`, `~/.radon.cfg` and
  `RADONCFG`.
- Output identical to radon 6.0.1 on Python 3.14.10, apart from the differences listed in
  [COMPATIBILITY.md](https://github.com/jsquared-labs/oxradon/blob/main/COMPATIBILITY.md),
  checked byte for byte on the Python standard library and eight popular packages.
- 25x to 776x faster than radon on the benchmark in the README.
- Wheels on PyPI for Linux (x86-64 and ARM, glibc and musl) and macOS (Apple silicon and
  Intel), and the crate on crates.io (`cargo install oxradon`, Rust 1.97 or newer). There is no
  Windows build.
