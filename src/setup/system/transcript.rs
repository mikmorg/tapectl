//! What a run of `setup --system` printed and what it ran, kept so that it
//! can be handed to the service user's `setup.log` at the end
//! (`docs/design/v2.6-install-plan.md` 5.1: "the operator's process hands it
//! what it printed and ran, never the escrow secret, which it never holds").
//!
//! **Side: the operator's process.** A [`Transcript`] is a handle: its
//! clones share one list of lines, so the driver, a step and the
//! [`super::host::Host`] all add to the same record, in the order things
//! happened.
//!
//! Nothing a command printed is ever added here by itself. A captured
//! command's output reaches the record only when a step says it
//! ([`Transcript::say`]); a command run on the terminal
//! ([`super::host::Host::service_terminal`]) is not captured at all, so its
//! output cannot be added.

use std::cell::RefCell;
use std::rc::Rc;

/// The record of one run: every line said, in order.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    lines: Rc<RefCell<Vec<String>>>,
}

impl Transcript {
    /// An empty record.
    pub fn new() -> Transcript {
        Transcript::default()
    }

    /// Print `line` on stdout and add it to the record. An age secret key in
    /// it is cut to its prefix in both: the values are refused before this
    /// (the guarantees ledger's G5), and this is the last thing between one
    /// that was not and the screen and the log.
    pub fn say(&self, line: &str) {
        println!("{}", crate::crypto::keys::without_secret_keys(line));
        self.note(line);
    }

    /// Add `line` to the record without printing it: for what is already on
    /// the terminal (a question and its answer) or belongs only in the log
    /// (the reason a command was run). A secret key is cut as in
    /// [`Transcript::say`].
    pub fn note(&self, line: &str) {
        self.lines
            .borrow_mut()
            .push(crate::crypto::keys::without_secret_keys(line).into_owned());
    }

    /// Every line so far, in order.
    pub fn lines(&self) -> Vec<String> {
        self.lines.borrow().clone()
    }

    /// The record as text, one line each, ending in a newline; empty when
    /// nothing was said.
    pub fn text(&self) -> String {
        let lines = self.lines.borrow();
        if lines.is_empty() {
            return String::new();
        }
        let mut text = lines.join("\n");
        text.push('\n');
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_key_never_enters_the_record() {
        let t = Transcript::new();
        t.note(
            "+ sudo x --key AGE-SECRET-KEY-PQ-1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ end",
        );
        assert_eq!(t.lines(), ["+ sudo x --key AGE-SECRET-KEY-(not shown) end"]);
    }

    #[test]
    fn clones_share_one_record_in_order() {
        let a = Transcript::new();
        let b = a.clone();
        assert_eq!(a.text(), "");
        a.say("step 1 of 13: the host");
        b.note("+ sudo usermod -aG tapectl-ops mikmorg");
        a.note("  added");
        assert_eq!(
            b.lines(),
            [
                "step 1 of 13: the host",
                "+ sudo usermod -aG tapectl-ops mikmorg",
                "  added"
            ]
        );
        assert_eq!(
            a.text(),
            "step 1 of 13: the host\n+ sudo usermod -aG tapectl-ops mikmorg\n  added\n"
        );
    }
}
