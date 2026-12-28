//! `tapectl setup --system`: the guided setup of a host with a service user
//! (`docs/design/v2.6-install-plan.md` sections 5 and 6.1).
//!
//! # Two processes
//!
//! `setup --system` is run by an operator who has sudo, never as root. The
//! **operator's process** borrows root for a host action and the service
//! user for an archive action, each through [`host::Host`]. It never opens
//! the catalog, the keys or `config.toml` itself: on a fresh host it is not
//! yet in the operators' group, and the state folder is the service user's
//! alone. Everything it knows about the archive it asks the **service user's
//! process** for (`tapectl setup-service state`, one JSON document), and
//! everything it changes there it changes by a command.
//!
//! Each file says in its first lines which side it is:
//!
//! | File | Side | Holds |
//! |---|---|---|
//! | [`places`] | both | every fixed path, from one root prefix |
//! | [`values`] | operator | the checks on every value that reaches a unit, a file or a sudo line |
//! | [`transcript`] | operator | what a run printed and ran, for `setup.log` |
//! | [`host`] | operator | the one way to the machine: sudo, and the fake |
//! | [`answers`] | operator | the flags, the answers file, and what they and the host come to |
//! | [`state`] | service user (the document: both) | what the archive is, as one document |
//! | [`service`] | service user | the hidden command's actions |

pub mod answers;
pub mod host;
pub mod places;
pub mod service;
pub mod state;
pub mod transcript;
pub mod values;
