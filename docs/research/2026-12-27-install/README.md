# The install inventories behind tapectl 2.6.0

Five reports written on 2026-12-27 at `e8a6d140` (2.5.0), by read-only research agents, for
`docs/design/v2.6-install-plan.md` (ADR-0012 item 372). They describe what existed before
the change and are not edited afterwards. Each cites the file and line it read; a line
marked "(inferred)" was concluded, not read.

| Report | Covers |
|---|---|
| `01-first-run-fresh.md` (R1) | `scripts/first-run.sh`, the fresh install: every option, profile variable, step, root action and typed word |
| `02-upgrade-and-units.md` (R2) | `first-run.sh --upgrade`, `install-systemd.sh`, the units, `tapectl-op`, and what a bare `dpkg -i` would skip |
| `03-program-paths.md` (R3) | how the program finds its home and every path it derives; `setup` and `init`; the texts that are pinned |
| `04-tests-docs-release-rulings.md` (R4) | the tests and harnesses that hold the installer, CI and the release workflow, the docs, the rulings, and the list "must not be lost" |
| `05-packaging-research.md` (R5) | Debian packaging for a static program, from primary sources |
