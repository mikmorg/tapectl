# tapectl documentation

Start with the [project README](../README.md) for what tapectl is. This page lists
every document in `docs/`, and the vocabulary and original design kept at the top of
the repository, grouped by what you are trying to do.

## Using tapectl

| Document | What it covers |
|---|---|
| [Walkthrough](walkthrough.md) | One complete session with real output: init, tenants, units, two tapes in two places, audit, restore, the Heir Kit, a disaster-recovery rehearsal. Each step by hand, to see how the pieces fit; to set up a machine, start at the Quick start. |
| [Concepts](concepts.md) | The model: tenants, units, collections, snapshots and versions, stage sets, volumes and cartridges, locations, copies and policy, what is on a tape. |
| [Quick start](quick-start.md) | **Start here** with one drive: install the release binary, run `tapectl setup` (it also writes the backup and audit timers, and prints the command that starts them), and write your first two copies. |
| [Install](install.md) | For a host run by a service user, like home2: the package, the guided `tapectl setup --system` step by step, the answers file, the service user, timers, reinstalling, moving hosts, [upgrading in place](install.md#10-upgrading-in-place), uninstalling. |
| [Operator guide](operator-guide.md) | Day-to-day operation: archiving, second copies, restores, tape-only units, retiring and compacting volumes, cartridge tracking, warehouse copies, the maintenance cadence. |
| [Before a unit is tape-only](before-tape-only.md) | One page: what to tick before a unit's originals may go. |
| [Configuration](configuration.md) | Every `config.toml` key with its default, the per-unit `.tapectl-unit.toml`, archive sets and policy resolution, environment variables. |
| [Keys and recovery](keys-and-recovery.md) | Primary, backup and escrow keys; who can decrypt what; the Heir Kit; restoring with tapectl, with only a key and a tape, and rebuilding a lost catalog. |
| [Troubleshooting](troubleshooting.md) | What to do after each exit code, how confirmation works, and every refusal you are likely to meet — what it means and what to do. |
| [Command reference](cli/README.md) | Every command, subcommand and flag, generated from the binary's own definitions. |
| [Man pages](man/README.md) | The same reference as `man` pages (`man -l docs/man/tapectl.1`). The package installs them, with bash completion for `tapectl` and `tapectl-op`. |
| [Release notes](releases/) | What each release changes for an operator: on-tape format, catalog migrations, exit codes, config keys, known open items ([1.1.0](releases/1.1.0.md), [1.1.1](releases/1.1.1.md), [1.1.2](releases/1.1.2.md), [1.2.0](releases/1.2.0.md), [1.3.0](releases/1.3.0.md), [1.4.0](releases/1.4.0.md), [1.5.0](releases/1.5.0.md), [1.6.0](releases/1.6.0.md), [1.7.0](releases/1.7.0.md), [1.7.1](releases/1.7.1.md), [1.7.2](releases/1.7.2.md), never tagged on its own and contained in [1.8.0](releases/1.8.0.md), [1.8.1](releases/1.8.1.md), [1.9.0](releases/1.9.0.md), which renamed some commands and flags, [1.9.1](releases/1.9.1.md), which adds `tapectl setup` and a static release binary, [1.9.2](releases/1.9.2.md), the SQLite inside it updated, [2.0.0](releases/2.0.0.md), Layout Version 3, with no upgrade from 1.x, [2.1.0](releases/2.1.0.md), a new RESTORE.sh and `volume unretire`, [2.1.1](releases/2.1.1.md), staging more than twice as fast and the tape lock out of `/tmp`, tagged and never installed, [2.2.0](releases/2.2.0.md), everything written post-quantum, a fresh start with no upgrade from 2.0 or 2.1, [2.3.0](releases/2.3.0.md), the fixes of the review of 2.2.0, [2.4.0](releases/2.4.0.md), the fixes of the review of 2.3.0, [2.5.0](releases/2.5.0.md), the fixes of every review since, `unit remove` and a catalog that checks itself, [2.6.0](releases/2.6.0.md), the package, `tapectl setup --system` and the standard places). Read them from your version to the target before [an upgrade](install.md#10-upgrading-in-place). |

## The tape format and the design

| Document | What it covers |
|---|---|
| [On-tape format v3](design/volume-format-v3.md) | The byte layout of a Layout 3 tape — normative: the tar stream and its checks, the cut, compression, the file table and id map, the front index, the seal and short seal, the heir's script. Includes what "self-describing" does and does not promise. |
| [Write session](design/layout-session.md) | The state machine of a tape write: build → validate → plan → execute → seal → confirm. |
| [Implementation plan for 2.0.0](design/v3-implementation-plan.md) | The staged build of Layout 3, its decisions D1 to D22 and the task behind each change. |
| [On-tape format v2](design/volume-format-v2.md), [v2 open questions](design/v2-open-questions.md), [v2 implementation plan](design/v2-implementation-plan.md) | Layout 2, which tapectl 1.x wrote: history, kept to read a tape of that layout (with tapectl 1.9.2 or its own `RESTORE.sh`). |
| [Threat model and boundaries](design/threat-model.md) | Who the adversary is and is not; integrity versus authenticity (the seal is not a signature); the st/SG boundary and the synchronous seal filemark; the power baseline; how the format grows; one cartridge, one recovery unit. |
| [Architecture decisions](adr/) | ADR-0001 … ADR-0019: the rules and why (escrow, consent tiers, cartridge identity, generations, …). ADR-0014 to ADR-0019 gather ADR-0012's numbered items by subject (Layout 3; copies and coverage; cartridges and contacts; the Heir Kit and escrow; the host and releases; the retire family and its floors). |
| [Vocabulary](../CONTEXT.md) | The project's defined terms. |
| [Original design document](../tapectl-design-v4_0.md) | Design v4.0 — still the reference for whatever the documents above do not cover; read it with the errata. |
| [Design errata](design-errata.md) | Where the original design document is superseded. |

## Testing and hardware validation

| Document | What it covers |
|---|---|
| [Development](development.md) | Building and testing from a checkout: the checks to run before a commit, the suites that need a virtual tape library and what each needs, the plaintext scan, how the package is built, a map of the code. |
| [Lifecycle suite](lifecycle-suite.md) | Simulating years of use in minutes on a virtual library (or, carefully, a real drive). |
| [LTO-6 validation checklist](lto6-validation-checklist.md) | The procedure for validating a real drive. |
| [Profiling an LTO drive](lto-profiling.md) | Measuring a drive and a test cartridge with `scripts/lto-profile.sh`, and the `[[backends.lto]]` block it emits. |
| [LTO-6 passthrough](lto6-drive-passthrough.md) | Lending a physical drive to a VM (libvirt SCSI hostdev). |
| [Performance baselines](perf-baselines.md) | Regression baselines for the performance suite. |

## Records

Dated records are kept as history, not instructions: hardware session journals
(`lto6-session-journal-*.md`), raw drive captures from the virtual library
(`mhvtl-baseline-recordings.txt`), run reports ([runs/](runs/)), review audits
([audits/](audits/)), research notes ([research/](research/)), the questions
unattended runs deferred to the maintainer, all since answered
([decisions-pending.md](decisions-pending.md)), and
the operator's handoff ([handoff.md](handoff.md)).

## Keeping the docs honest

Every `tapectl …` line in a shell code block of the user-facing documents is checked
against the binary by `scripts/check-docs.py` (subcommands and long `--flags` must
exist — short flags, arguments and required options are not checked; full
`config.toml` examples must pass `config check`), and `docs/cli/` is regenerated
from the command definitions (`cargo run --example gen_cli_md`) with a test that fails
while it is stale. If you find an example that does not work, that is a bug — please
open an issue.
