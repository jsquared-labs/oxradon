# Changelog

Each release's changes. An entry is written when its version is released, and the release
workflow publishes it as the GitHub release notes.

## 0.1.1 - 2026-12-05

The error reported for a file Python itself rejects now matches radon's in more cases. Output
for files that parse is unchanged.

- A file that ends inside backslash continuation lines names the same line as radon's error
  ([#1](https://github.com/jsquared-labs/oxradon/issues/1)).
- An f-string or t-string conversion error, such as `f"{x!z}"` or `f"{x!:}"`, has CPython's
  wording, and wins over a later error inside the same string, as in radon
  ([#1](https://github.com/jsquared-labs/oxradon/issues/1)).
- A name with non-ASCII characters that normalizes to `None`, `True` or `False`, such as
  `Ｎｏｎｅ = 1`, makes the file an error, as in radon, instead of being analyzed
  ([#7](https://github.com/jsquared-labs/oxradon/issues/7)).
- radon's license notice moves to its own file, `LICENSE-radon`, beside oxradon's `LICENSE`.
  Both ship in the crate and the wheels.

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
