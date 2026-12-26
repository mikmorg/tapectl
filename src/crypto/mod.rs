#[cfg(test)]
mod cctv_tests;
pub mod chunks;
pub mod escrow_kit;
pub mod heir_age;
pub mod identity;
pub mod keys;
pub mod recipient;
pub(crate) mod sealing;

/// The most bytes an age header and its 16-byte payload nonce may take in
/// anything tapectl writes (ADR-0012 item 336, step 2b): 64 KiB.
///
/// The ceiling was already there, unnamed: `catalog rebuild`'s escrow attest
/// reads this much of a slice's head and hands it to age's header read,
/// so a longer header made a tape whose attest failed late. Now it is one
/// figure for three readers: the attest's read
/// (`volume::rebuild::ATTEST_HEAD_BYTES`), the cap's allowance for the header
/// (`config::slice_bytes_on_tape`), and the recipient ceiling
/// ([`recipient::MAX_RECIPIENTS`]) that keeps every header under it.
pub const MAX_AGE_HEADER_BYTES: u64 = 64 * 1024;
