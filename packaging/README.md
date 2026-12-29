# packaging/

What a tapectl release is installed from: a `.deb`, and a tarball for a host
without dpkg. The design is `docs/design/v2.6-install-plan.md`, sections 3, 4
and 7; how an operator uses the result is `docs/install.md`.

| Path | What it is |
|---|---|
| `tree/` | the files the package installs that exist only for it, laid out as installed: the wrapper `tapectl-op`, the units and timers, the scheduled wrappers, the tmpfiles rule, `build-gnu-tar.sh` |
| `debian/control.in` | the control file; `build.sh` fills in the version and the size |
| `debian/preinst`, `postinst`, `prerm`, `postrm` | the maintainer scripts, POSIX sh |
| `tarball/install.sh`, `uninstall.sh` | the same install without dpkg: they copy the tree and run the four scripts in dpkg's order |
| `build.sh` | makes both files from one tree |

```bash
packaging/build.sh --binary PATH --version X.Y.Z --out DIR [--age-dir DIR]
```

It builds no program: `PATH` is the release's static one, and its `--version`
must say `X.Y.Z`. It needs `docs/releases/X.Y.Z.md`, `dpkg-deb`, and either
network access or `--age-dir` for the pinned `age`. The pins are read from
`src/crypto/heir_age.rs`. Set `SOURCE_DATE_EPOCH` for files that are the same
byte for byte.

The rest of the package comes from elsewhere in the repository: the man pages
(`docs/man/`), the completion (the program prints it), the docs and release
notes, `contrib/hosts/*.toml` as examples, and the rehearsal suite
(`scripts/lifecycle-suite.sh`, `mhvtl-device.sh`, `lib/tape-lock.sh`).

Rules the maintainer scripts keep:

- They ask nothing, touch no tape and use no network. `preinst` only refuses.
- They never remove a key, a catalog, a config, a log or a backup.
- They enable no unit: `tapectl setup --system` does, when the archive exists.
- They start tapectl as the service user, never as root.

Tests, all in plain `cargo test`: `tests/packaging_units.rs` and
`packaging_wrapper.rs` (the tree), `packaging_scripts.rs` (the maintainer
scripts over a temporary root and stub tools), `packaging_tree.rs` (the built
files, and the tarball's installer).
