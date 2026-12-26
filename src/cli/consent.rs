//! Shared destructive-operation consent gate (ADR-0008, issue #38).
//!
//! ADR-0008 splits destructive-operation consent into three tiers:
//!
//! - **Tier 1** (staleness) is display-only and never reaches this module —
//!   evidence age is printed wherever a destructive operation consumes copy
//!   coverage, and it never blocks (ADR-0004, unchanged).
//! - **Tier 2** (degraded but non-zero coverage) funnels through
//!   [`confirm`] — the single mechanic every Tier-2 destructive command
//!   calls, so the TTY / `--yes` / `--force` logic lives in exactly one
//!   place instead of one divergent copy per command.
//! - **Tier 3** (zero coverage) must NEVER call [`confirm`]. Those
//!   conditions are unconditional refusals that no flag or prompt may
//!   waive — see `src/volume/session.rs`'s `AlreadySealed`, whose check
//!   (`check_tape_contact`) takes no `force` parameter at all, so it is
//!   structurally impossible to defeat. Routing a Tier-3 condition through
//!   this module would itself be the bug: it would let `--yes` waive a
//!   guard ADR-0008 says nothing may waive.
//!
//! Tier 3 has no exception: the last-copy floor of the retire family is
//! passed by no command, no flag and no typed word
//! (`tests/last_copy_floor.rs`). [`confirm_typed`] is `cartridge erase`'s,
//! which names the tape in the drive and gives up no volume: it refuses one
//! still in service.

use std::io::{IsTerminal, Write};

use crate::error::{Result, TapectlError};

/// Gate a Tier-2 destructive action on consent.
///
/// `action` names the operation for the prompt/refusal text (e.g.
/// `"retire volume \"L6-0007\""`). `facts` are the ADR-0004 coverage facts
/// to show at the moment consent is asked, one already-formatted line
/// each. `assume_yes` is the caller's own OR of every flag that should
/// waive the prompt for this command (`--force`, `--yes`, or both —
/// see call sites).
///
/// Behavior:
/// - `assume_yes`: proceeds without touching stdin at all.
/// - stdin is a terminal: prints `facts`, then prompts; proceeds only on
///   an explicit "y"/"yes", and on none given after a signal ([`answer`]).
/// - stdin is NOT a terminal and `!assume_yes`: refuses immediately, with
///   `facts` folded into the refusal message. This is the half of the
///   contract that matters most (issue #33's class of bug: a read that
///   blocks forever on a handle that will never produce input) — this
///   branch must never attempt to read stdin.
///
/// Carrying `facts` in the non-TTY refusal is ADR-0004's own requirement
/// ("display coverage at the irreversible moment") honoured in the one
/// session shape that has no prompt to display them at. It used to refuse
/// with the reason it could not ask, and none of the reasons it would have
/// asked ABOUT — which reads as an arbitrary block the moment a gate turns
/// on something less obvious than zero copies (issue #147 added exactly
/// such a gate: "left with 1 copy, below its policy of 2").
/// Whether stdin is an interactive terminal — the one place the answer is
/// read. In a unit-test build it is always `false`: `cargo test` does NOT
/// capture stdin, so a suite run from a terminal (first-run.sh step 4 on
/// home2, 2026-09-28) otherwise reaches a real prompt in every test that
/// calls a gated command with `assume_yes: false` — the prompt reads the
/// terminal, and the "refuses without consent" assertions fail or hang.
/// Tests that need the interactive branch inject it through `confirm_with`.
pub(crate) fn stdin_is_terminal() -> bool {
    !cfg!(test) && std::io::stdin().is_terminal()
}

pub fn confirm(action: &str, facts: &[String], assume_yes: bool) -> Result<()> {
    confirm_with(action, facts, assume_yes, stdin_is_terminal(), || {
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        Ok(input)
    })
}

/// The operator's answer to the question about `action`, unless a signal
/// (Ctrl-C) came first: whoever pressed it wants out, and the `y` or the
/// label typed after it is not consent (review 18 UX-8). A stop as any other
/// (`crate::signal::check`), taken when the read returns.
fn answer(action: &str, read_answer: impl FnOnce() -> Result<String>) -> Result<String> {
    let input = read_answer()?;
    crate::signal::check(|| {
        format!(
            "{action}: not confirmed, since an answer given after the signal is not taken, and \
             not done"
        )
    })?;
    Ok(input)
}

/// [`confirm`] with the TTY check and the stdin read both injected, so
/// tests can exercise every branch — including "non-TTY refuses" — without
/// ever touching a real file descriptor. `read_answer` is only ever
/// invoked from the `is_tty` branch; tests prove the non-TTY branch never
/// reaches it by passing a closure that panics if called.
pub(crate) fn confirm_with(
    action: &str,
    facts: &[String],
    assume_yes: bool,
    is_tty: bool,
    read_answer: impl FnOnce() -> Result<String>,
) -> Result<()> {
    if assume_yes {
        return Ok(());
    }

    if !is_tty {
        let why = if facts.is_empty() {
            String::new()
        } else {
            format!("\n{}", facts.join("\n"))
        };
        return Err(TapectlError::Other(format!(
            "{action} refused: non-interactive session with no confirmation given — \
             refusing rather than assuming consent (re-run with --yes to proceed){why}"
        )));
    }

    for fact in facts {
        eprintln!("{fact}");
    }
    eprint!("{action} — proceed? [y/N] ");
    let _ = std::io::stderr().flush();

    let input = answer(action, read_answer)?;
    match input.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => Err(TapectlError::Other(format!(
            "{action}: aborted, not confirmed"
        ))),
    }
}

/// Gate an act on a WORD the operator types, never on y/n — `cartridge
/// erase` (ADR-0012 2026-10-12 item 51): the label just read from the
/// tape's File 0, or, when File 0 is damaged, the one its seal names (DI-8,
/// #613); for a tape tapectl did not write, its chip serial. Typing
/// the name of the thing about to be destroyed is the consent; `--yes`
/// cannot stand in for it, so this takes no `assume_yes` at all.
///
/// - `supplied` (`--confirm-label`): must equal `expected`, on a terminal or
///   not, and stdin is never read. A different word refuses, naming both.
/// - no `supplied`, stdin a terminal: `facts` are shown, the word is asked
///   for, and only that exact word (surrounding whitespace aside) proceeds.
/// - no `supplied`, not a terminal: refuses at once, `facts` folded in, and
///   never reads stdin (issue #33's hang; ADR-0008).
pub fn confirm_typed(
    action: &str,
    facts: &[String],
    expected: &str,
    supplied: Option<&str>,
    word: ExpectedWord,
) -> Result<()> {
    confirm_typed_with(
        action,
        facts,
        expected,
        supplied,
        word,
        stdin_is_terminal(),
        || {
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            Ok(input)
        },
    )
}

/// What the `expected` word of a typed consent is, so a refusal names it as
/// what it is (finding U7, ADR-0012 item 347).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedWord {
    /// The label read from the tape (File 0's, or its seal's).
    Label,
    /// The cartridge's chip serial: its tape carries no label tapectl wrote.
    ChipSerial,
}

impl ExpectedWord {
    fn describe(self) -> &'static str {
        match self {
            ExpectedWord::Label => "the label read from the tape in the drive",
            ExpectedWord::ChipSerial => {
                "the chip serial of the cartridge in the drive (its tape carries no label to \
                 confirm)"
            }
        }
    }
}

/// [`confirm_typed`] with the TTY check and the stdin read injected, as
/// [`confirm_with`] is for [`confirm`].
pub(crate) fn confirm_typed_with(
    action: &str,
    facts: &[String],
    expected: &str,
    supplied: Option<&str>,
    kind: ExpectedWord,
    is_tty: bool,
    read_answer: impl FnOnce() -> Result<String>,
) -> Result<()> {
    if let Some(word) = supplied {
        if word == expected {
            return Ok(());
        }
        let what = kind.describe();
        let carries = match kind {
            ExpectedWord::Label => "the label it carries",
            ExpectedWord::ChipSerial => "its chip serial",
        };
        return Err(TapectlError::Other(format!(
            "{action} refused: --confirm-label \"{word}\" does not match \"{expected}\", \
             {what}. Nothing was written. Check which cartridge is loaded, then confirm \
             with {carries}."
        )));
    }
    if !is_tty {
        let why = if facts.is_empty() {
            String::new()
        } else {
            format!("\n{}", facts.join("\n"))
        };
        // The word as what it is (finding U7, round 2): a tape tapectl never
        // wrote has no label, and the word is its chip serial.
        let what = match kind {
            ExpectedWord::Label => "the label read from the tape",
            ExpectedWord::ChipSerial => kind.describe(),
        };
        return Err(TapectlError::Other(format!(
            "{action} refused: non-interactive session and no --confirm-label given. \
             This consent is {what}, typed; --yes does not give it. \
             Re-run with --confirm-label {expected} if that is the cartridge you mean \
             to erase.{why}"
        )));
    }
    for fact in facts {
        eprintln!("{fact}");
    }
    eprint!("{action} — type {expected} to erase it: ");
    let _ = std::io::stderr().flush();
    let input = answer(action, read_answer)?;
    if input.trim() == expected {
        Ok(())
    } else {
        Err(TapectlError::Other(format!(
            "{action}: aborted, \"{}\" is not \"{expected}\"",
            input.trim()
        )))
    }
}

#[cfg(test)]
mod tests {
    //! These tests exercise `confirm_with` exclusively, never the real
    //! `confirm()`. Calling the real `confirm()` with `assume_yes: false`
    //! from a test would read `std::io::stdin().is_terminal()` for real —
    //! if the test binary happens to be run attached to an actual terminal
    //! (a developer running `cargo test` interactively without redirecting
    //! stdin), that would attempt a real prompt and read, hanging the
    //! suite. That is precisely the issue #33 class of bug this module
    //! exists to prevent, so these tests inject both the TTY answer and
    //! the reader instead of depending on the ambient environment.
    use super::*;

    #[test]
    fn non_tty_without_yes_refuses_and_never_reads_stdin() {
        // The crux of issue #33's trap: prove the refusal path cannot
        // hang by proving it never even attempts the read that would
        // block on a handle nobody will ever write to.
        let result = confirm_with("test op", &[], false, false, || {
            panic!("must never attempt to read stdin when non-TTY and consent not assumed")
        });
        let err = result.expect_err("non-TTY without consent must refuse");
        assert!(
            err.to_string().contains("refused"),
            "refusal message must say so: {err}"
        );
        assert!(
            err.to_string().contains("--yes"),
            "refusal message must name the override: {err}"
        );
    }

    /// ADR-0004 in the one session shape with no prompt: the refusal has
    /// to carry the facts it would otherwise have shown, or a gate that
    /// turns on anything subtler than zero copies reads as arbitrary.
    #[test]
    fn non_tty_refusal_carries_the_facts_it_could_not_display() {
        let facts = vec![
            "unit \"docs\" v1 would be left with 1 copy/copies, below its policy of 2".to_string(),
        ];
        let err = confirm_with("retire volume \"L6-SRC\"", &facts, false, false, || {
            panic!("must never read stdin")
        })
        .expect_err("non-TTY without consent must refuse");
        assert!(
            err.to_string().contains("below its policy of 2"),
            "the refusal must say WHY, not only that it could not ask: {err}"
        );
    }

    #[test]
    fn non_tty_with_yes_proceeds_without_reading_stdin() {
        let result = confirm_with("test op", &[], true, false, || {
            panic!("assume_yes must short-circuit before any stdin read")
        });
        assert!(
            result.is_ok(),
            "assume_yes must proceed even non-interactively"
        );
    }

    #[test]
    fn tty_with_yes_still_short_circuits_before_reading() {
        // assume_yes must win regardless of TTY-ness -- no prompt at all,
        // even when a prompt would otherwise be possible.
        let result = confirm_with("test op", &[], true, true, || {
            panic!("assume_yes must short-circuit even on a TTY")
        });
        assert!(result.is_ok());
    }

    #[test]
    fn tty_confirmed_with_y_proceeds() {
        let result = confirm_with("test op", &["fact one".to_string()], false, true, || {
            Ok("y\n".to_string())
        });
        assert!(result.is_ok());
    }

    #[test]
    fn tty_confirmed_with_yes_proceeds() {
        let result = confirm_with("test op", &[], false, true, || Ok("yes\n".to_string()));
        assert!(result.is_ok());
    }

    /// Review 18 UX-8: a Ctrl-C at the question, then the `y` or the very
    /// label it asks for, is no consent; without the signal the same
    /// answers are. `--yes` and `--confirm-label`, given before any
    /// question, are as they were.
    #[test]
    fn an_answer_given_after_a_signal_is_not_consent() {
        let y = |signalled: bool| {
            confirm_with("test op", &[], false, true, || {
                crate::signal::interrupt_this_thread(signalled);
                Ok("y\n".to_string())
            })
        };
        let label = |signalled: bool| {
            confirm_typed_with(
                "erase",
                &[],
                "L6-0001",
                None,
                ExpectedWord::Label,
                true,
                || {
                    crate::signal::interrupt_this_thread(signalled);
                    Ok("L6-0001\n".to_string())
                },
            )
        };
        let after = [y(true), label(true)];
        let flags = [
            confirm_with("test op", &[], true, true, || unreachable!()),
            confirm_typed_with(
                "erase",
                &[],
                "L6-0001",
                Some("L6-0001"),
                ExpectedWord::Label,
                true,
                || unreachable!(),
            ),
        ];
        crate::signal::interrupt_this_thread(false);
        for refused in after {
            let err = refused.expect_err("an answer after the signal");
            assert!(matches!(err, TapectlError::Interrupted(_)), "{err:?}");
            assert!(
                err.to_string().starts_with("stopped by a signal: "),
                "{err}"
            );
        }
        assert!(flags.iter().all(Result::is_ok));
        y(false).unwrap();
        label(false).unwrap();
    }

    #[test]
    fn tty_declined_refuses() {
        let result = confirm_with("test op", &[], false, true, || Ok("n\n".to_string()));
        assert!(result.is_err());
    }

    #[test]
    fn tty_empty_answer_refuses() {
        // Default must be "no" -- a bare Enter must not be read as consent.
        let result = confirm_with("test op", &[], false, true, || Ok("\n".to_string()));
        assert!(result.is_err());
    }

    // ── confirm_typed_with: the typed-word gate (`cartridge erase`) ──

    #[test]
    fn typed_a_matching_flag_proceeds_without_reading_stdin() {
        confirm_typed_with(
            "erase",
            &[],
            "L6-0001",
            Some("L6-0001"),
            ExpectedWord::Label,
            false,
            || panic!("--confirm-label must never read stdin"),
        )
        .expect("the label the tape carries, given by flag, is consent");
        confirm_typed_with(
            "erase",
            &[],
            "L6-0001",
            Some("L6-0001"),
            ExpectedWord::Label,
            true,
            || panic!("--confirm-label must never read stdin, even on a terminal"),
        )
        .expect("on a terminal too");
    }

    #[test]
    fn typed_a_mismatched_flag_refuses_naming_both_words() {
        let err = confirm_typed_with(
            "erase",
            &[],
            "L6-0001",
            Some("L6-0002"),
            ExpectedWord::Label,
            true,
            || panic!("must never read stdin"),
        )
        .expect_err("a different label is no consent");
        let msg = err.to_string();
        assert!(msg.contains("L6-0002") && msg.contains("L6-0001"), "{msg}");
    }

    #[test]
    fn typed_non_tty_without_the_flag_refuses_and_never_reads_stdin() {
        let facts = vec!["File 0: volume L6-0001".to_string()];
        let err = confirm_typed_with(
            "erase",
            &facts,
            "L6-0001",
            None,
            ExpectedWord::Label,
            false,
            || panic!("must never read stdin when non-TTY"),
        )
        .expect_err("non-TTY without --confirm-label must refuse");
        let msg = err.to_string();
        assert!(msg.contains("--confirm-label L6-0001"), "{msg}");
        assert!(msg.contains("File 0: volume L6-0001"), "the facts: {msg}");
    }

    /// Finding U7 (round 2; ADR-0012 item 347 Q14): off a terminal, the
    /// refusal names the word as what it is. A tape tapectl never wrote has
    /// no label, and `cartridge erase` asks for its chip serial: the refusal
    /// called that "the label read from the tape", and sent the operator
    /// looking for a label. The label case keeps its words (control).
    #[test]
    fn typed_non_tty_names_a_chip_serial_as_a_chip_serial() {
        let refuse = |kind: ExpectedWord, expected: &str| {
            confirm_typed_with("erase", &[], expected, None, kind, false, || {
                panic!("must never read stdin when non-TTY")
            })
            .expect_err("non-TTY without --confirm-label must refuse")
            .to_string()
        };
        let chip = refuse(ExpectedWord::ChipSerial, "HA1B2C3D4E");
        assert!(!chip.contains("label read from the tape"), "{chip}");
        assert!(
            chip.contains("This consent is the chip serial of the cartridge in the drive")
                && chip.contains("--confirm-label HA1B2C3D4E"),
            "{chip}"
        );
        let label = refuse(ExpectedWord::Label, "L6-0001");
        assert!(
            label.contains("This consent is the label read from the tape, typed;")
                && label.contains("--confirm-label L6-0001"),
            "control: {label}"
        );
    }

    #[test]
    fn typed_tty_takes_only_the_exact_word() {
        assert!(confirm_typed_with(
            "erase",
            &[],
            "L6-0001",
            None,
            ExpectedWord::Label,
            true,
            || Ok(" L6-0001\n".to_string())
        )
        .is_ok());
        for answer in ["y\n", "yes\n", "\n", "l6-0001\n", "L6-000\n"] {
            assert!(
                confirm_typed_with(
                    "erase",
                    &[],
                    "L6-0001",
                    None,
                    ExpectedWord::Label,
                    true,
                    || Ok(answer.to_string())
                )
                .is_err(),
                "{answer:?} is not the label"
            );
        }
    }
}
