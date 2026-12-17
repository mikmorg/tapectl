//! One tape map (ADR-0012 items 343 and 344): File 0, the front index and
//! the seal marker, read over the [`Store`] trait and judged by
//! `volume-format-v3.md` §1.2, in one place, for every reader that learns a
//! volume's map from the tape itself: `restore raw-volume`
//! ([`crate::volume::raw`]), `catalog rebuild` ([`crate::volume::rebuild`]),
//! `cartridge erase` ([`crate::volume::erase`]), each read contact's File 0
//! facts ([`crate::volume::binding`]), the loaded tape's lookup
//! ([`crate::volume::loaded`]), the write path's contact check
//! (`session::contact_report`), `volume verify` and `volume identify`
//! (`write.rs`), and the adoption of a lost write
//! ([`crate::volume::adopt_lost`]). RESTORE.sh keeps its own reader.
//! `tests/tape_map_owns_its_reads.rs` holds it: no module above the store
//! but this one makes a bounded small-file read, finds a seal, parses a
//! front index it read, or asks rule 6's short-seal test.
//!
//! **What stays off the map**, by name:
//! - `Store::confirm`'s chain walk (`volume-format-v3.md` §6) reads the seal
//!   and File 3 itself, in `store.rs`, below the map: it reads at the
//!   catalog's known ending and asks no rule 6 acceptance.
//! - `build.rs`'s check of the front index it generated, on the staging
//!   disk, before a write: no tape read.
//! - Parses of seal bytes already in hand (the write path's record of a seal
//!   found at a resume, `cartridge erase`'s report of a sealed tape): not
//!   reads, and not rule 6.
//! - Parses of File 0's text (binding, rebuild, erase, the write path's
//!   contact): the map moves reads, not File 0's grammar. The write path's
//!   contact and the adoption of a lost write read File 0 through the map
//!   ([`read_file0_small`], [`read_file0`]) and keep their own parse order:
//!   neither asks [`File0::judge`].
//!
//! **The map judges; each command keeps its own words.** What a piece found
//! comes back typed (a read error, a parse error, where rule 6 found the
//! seal and whether it accepts it), and each reader says it as it always
//! has. Only the seal's verdict reasons ([`LocatedSeal`]'s `Unsealed`
//! sentences) are the map's own: they were already one text shared by
//! `catalog rebuild`, `restore raw-volume` and the adoption of a lost write.
//!
//! **The map reads only what it is asked for, when it is asked.** Each piece
//! is its own step, and each reader calls the steps it needs, in the order
//! its tape motions are pinned in (`volume::cost_budget`): `catalog rebuild`
//! reads the seal after the envelopes, `restore raw-volume` reads it only
//! when the front index did not read or the dump reaches the slices, and the
//! File 0 readers never ask for more.
//!
//! - **File 0** ([`read_file0`], [`File0`]): read bounded (#400); a File 0
//!   this tapectl must not read refused by name (§1.2 rule 1), and its
//!   identity and `[layout]` pointers parsed apart, each a damage note when
//!   it does not parse (rule 2).
//! - **The front index** ([`read_front_index`], [`FrontIndexRead`]): read at
//!   the position the reader names, with its plan of the seal
//!   ([`FrontIndex::seal_plan`]), and held to the self-consistency rules
//!   (`FrontIndexRead::Inconsistent`, item 347 R3).
//! - **The seal** ([`find_seal`], [`SealFind`]): found by rule 6 at a planned
//!   position, accepted or not by rule 6 ([`accepts`], the one spelling),
//!   and judged against the front index ([`SealFind::judge`]). A damaged
//!   File 0's seal is found by File 3's plan ([`seal_by_front_index_plan`]),
//!   and a File 0 whose pointer disagrees with File 3's plan has its seal
//!   looked for at both ([`judge_seal_by_both_plans`]). On a medium the
//!   caller has proved blank at BOT, the seal is one bounded read at the
//!   plan ([`find_seal_on_a_blank_medium`], which takes the medium's proof,
//!   [`BlankAtBot`]): the write path's contact.

use crate::error::Result;
use crate::store::{self, SealLocation, SmallRead, Store};
use crate::volume::format;

/// The front index's position by format (`volume-format-v3.md` §1),
/// whatever a damaged File 0 says.
pub(crate) const FRONT_INDEX_POSITION: u32 = 3;

// ---------------------------------------------------------------- File 0 --

/// Read File 0 whole, bounded (#400): its bytes, or the read's error (an
/// oversized file named as no tapectl ID thunk).
pub(crate) fn read_file0(store: &mut dyn Store) -> Result<Vec<u8>> {
    store::read_small_bytes(store, 0, "ID thunk")
}

/// Read File 0 whole, bounded (#400), telling an oversized file from one
/// that did not read.
pub(crate) fn read_file0_small(store: &mut dyn Store) -> Result<SmallRead> {
    store::read_small(store, 0)
}

/// File 0's text, judged by `volume-format-v3.md` §1.2: rule 1 refused
/// before anything else of it is interpreted ([`File0::judge`]'s `Err`),
/// then its identity and its `[layout]` pointers, each parsed apart, so a
/// damaged File 0 reads on (rule 2) with what of it parsed.
#[derive(Debug)]
pub(crate) struct File0 {
    pub text: String,
    pub identity: Result<format::IdThunkIdentity>,
    pub pointers: Result<format::IdThunkLayoutPointers>,
}

impl File0 {
    /// Judge File 0's `text`: `Err` is rule 1's refusal, by name (ADR-0012
    /// item 15), before the identity or the pointers are parsed.
    pub(crate) fn judge(text: String) -> Result<Self> {
        format::check_id_thunk_readable(&text)?;
        Ok(Self {
            identity: format::parse_id_thunk_identity(&text),
            pointers: format::parse_id_thunk_layout_pointers(&text),
            text,
        })
    }

    /// File 0 bytes as text (lossy: a damaged File 0 still has its words).
    pub(crate) fn text_of(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).to_string()
    }
}

// ----------------------------------------------------------- front index --

/// The front index as read: its bytes (block padding included) and what
/// they say.
#[derive(Debug, Clone)]
pub(crate) struct FrontIndex {
    pub position: u32,
    pub bytes: Vec<u8>,
    pub doc: format::ParsedFrontIndex,
}

impl FrontIndex {
    /// File 3's true bytes: the read bytes without their block padding, the
    /// bytes a seal's `front_index_sha256` binds.
    pub(crate) fn true_bytes(&self) -> &[u8] {
        format::without_nul_padding(&self.bytes)
    }

    /// The seal's planned position by this front index (§1.2 rule 6: File
    /// 3's `seal_marker` entry, of which the parser allows one, #644).
    pub(crate) fn seal_plan(&self) -> Option<u32> {
        seal_plan(&self.doc.files)
    }
}

/// The seal's planned position by a front index's entries (§1.2 rule 6):
/// its `seal_marker` entry. A front index with a second is refused by the
/// parser ([`format::parse_front_index_document`], #644), so every reader
/// takes the one entry.
pub(crate) fn seal_plan(entries: &[format::ParsedIndexEntry]) -> Option<u32> {
    entries
        .iter()
        .find(|e| e.type_label == "seal_marker")
        .and_then(|e| u32::try_from(e.position).ok())
}

/// Where File 0's `[layout] front_index` pointer puts the front index, as a
/// tape position; for a negative pointer, the sentence that names it (the
/// one refusal `catalog rebuild` and the adoption of a lost write give).
///
/// The one way a reader that goes by File 0's pointer finds File 3. The
/// readers of a tape whose File 0 may be damaged (`volume verify`, `restore
/// raw-volume`, [`seal_by_front_index_plan`]) read File 3 where the format
/// puts it, [`FRONT_INDEX_POSITION`], and do not ask this.
pub(crate) fn front_index_by_file0(
    pointers: &format::IdThunkLayoutPointers,
) -> std::result::Result<u32, String> {
    u32::try_from(pointers.front_index)
        .map_err(|_| format!("File 0 names front index position {}", pointers.front_index))
}

/// What reading the front index at a position found: the map, or the
/// damage, typed, for the reader to say in its own words.
#[derive(Debug)]
pub(crate) enum FrontIndexRead {
    Read(FrontIndex),
    /// It read and does not parse: the parse error, and the bytes as read
    /// (block padding included).
    Unparsed {
        error: crate::error::TapectlError,
        bytes: Vec<u8>,
    },
    /// It did not read (an oversized file among the failures, named as no
    /// tapectl front index): the read's error.
    Unreadable(crate::error::TapectlError),
    /// It read and parsed, and breaks the self-consistency rules
    /// ([`format::validate_consistency`]: positions 0, 1, 2… with no gap,
    /// one `front_index` entry at 3, one `seal_marker` entry and it last, a
    /// size and a hash on every content file): not a plan a reader goes by.
    /// RESTORE.sh's rung 1 (`AWK_CONSISTENT`) holds the shape rules only, not
    /// the size and hash presence rules (item 357, Q84: the script is not
    /// changed for them; a damaged File 3 no longer matches the seal's
    /// `front_index` hash, so the heir falls back to the seal's copy).
    ///
    /// `index` is the front index as read and parsed, for the readers that
    /// still go by what it says: where its `seal_marker` entry plans the seal
    /// when File 0 is damaged (DI-8, [`seal_by_front_index_plan`]: the seal,
    /// accepted by rule 6, is the evidence, not File 3), and verify's chain
    /// walk, which records each violation itself (`front_index_inconsistent`).
    Inconsistent {
        index: FrontIndex,
        violations: Vec<format::ConsistencyViolation>,
    },
}

/// Why a front index at `position` is not consistent: the one sentence for
/// every reader that says so (item 347 R3), in RESTORE.sh's words for the
/// shape rules it shares (the size and hash rules are the Rust readers' own).
pub(crate) fn not_consistent(position: u32, violations: &[format::ConsistencyViolation]) -> String {
    let said: Vec<String> = violations.iter().map(ToString::to_string).collect();
    format!(
        "the front index (file {position}) is not consistent: {}",
        said.join("; ")
    )
}

impl FrontIndexRead {
    /// The front index, or the first error: the read's, else the parse's,
    /// else the consistency check's.
    pub(crate) fn into_result(self) -> Result<FrontIndex> {
        match self {
            Self::Read(fi) => Ok(fi),
            Self::Unparsed { error, .. } | Self::Unreadable(error) => Err(error),
            Self::Inconsistent { index, violations } => Err(crate::error::TapectlError::Other(
                not_consistent(index.position, &violations),
            )),
        }
    }
}

/// Read and parse the front index at `position`, bounded (#400): one read,
/// then the self-consistency check (item 347 R3).
pub(crate) fn read_front_index(store: &mut dyn Store, position: u32) -> FrontIndexRead {
    let bytes = match store::read_small_bytes(store, position, "front index") {
        Ok(bytes) => bytes,
        Err(e) => return FrontIndexRead::Unreadable(e),
    };
    match format::parse_front_index_document(&String::from_utf8_lossy(&bytes)) {
        Ok(doc) => {
            let violations = format::validate_consistency(&doc.files);
            let index = FrontIndex {
                position,
                bytes,
                doc,
            };
            if violations.is_empty() {
                FrontIndexRead::Read(index)
            } else {
                FrontIndexRead::Inconsistent { index, violations }
            }
        }
        Err(error) => FrontIndexRead::Unparsed { error, bytes },
    }
}

// ------------------------------------------------------------------ seal --

/// `volume-format-v3.md` §1.2 rule 6, "Which seal a reader accepts", for a
/// seal that parsed and was found at `position` for the planned position
/// `planned`: the one spelling for the map's readers.
///
/// - at the planned position, any seal that parses;
/// - before it, a seal that keeps §5's rules (it parsed) and states
///   `file_count = N` for the N files on the medium (`position = N-1`), on
///   every Layout 3 tape (D1);
/// - before it, too, a seal this tapectl must not interpret (§1.2 rule 1):
///   it still names a volume tapectl wrote, and a write fails closed on it
///   (ADR-0003).
///
/// Rule 6 never finds a seal past the plan ([`store::locate_seal`] reads at
/// `planned` or before it), so "at the planned position" and "at or past
/// it" are one test here; the map asserts the fact rather than lean on it
/// silently.
pub(crate) fn accepts(seal: &format::ParsedSeal, position: u32, planned: u32) -> bool {
    debug_assert!(
        position <= planned,
        "rule 6 found a seal at file {position}, past its planned position {planned}"
    );
    position >= planned || seal.refusal().is_some() || seal.is_short_seal_at(position)
}

/// Why rule 6 ([`accepts`]) takes no seal found BEFORE the planned
/// position, at `position`, the last file on the medium: it does not count
/// the medium (it states `file_count`), so it is no short seal. The one
/// sentence for every reader that says so (#644).
pub(crate) fn no_short_seal(position: u32, file_count: i32) -> String {
    format!(
        "the last file on the tape (file {position}) is a seal marker that does not seal a tape \
         ending there (it states file_count = {file_count}), so it is no short seal \
         (volume-format-v3.md §1.2 rule 6)",
    )
}

/// Why a seal at `position` that names volume `volume` is not this tape's,
/// labelled `label`: the one sentence for every reader that holds a seal to
/// its tape's label (`catalog rebuild`, `restore raw-volume`; #644).
pub(crate) fn names_another_volume(position: u32, volume: &str, label: &str) -> String {
    format!(
        "the seal marker at file {position} names volume \"{volume}\", not this tape's \"{label}\""
    )
}

/// What rule 6 found for one planned position: located once
/// ([`store::locate_seal`]), and every judgement of it taken from that one
/// read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SealFind {
    pub planned: u32,
    pub location: SealLocation,
}

/// Find the seal for the planned position `planned` by §1.2 rule 6: at
/// `planned`, or, on a medium that ends before it, the last file.
pub(crate) fn find_seal(store: &mut dyn Store, planned: u32) -> SealFind {
    let location = store::locate_seal(store, planned);
    debug_assert!(
        location.position().is_none_or(|p| p <= planned),
        "locate_seal never reads past the plan: {location:?} for {planned}"
    );
    SealFind { planned, location }
}

/// The medium's own word that it is blank at BOT ([`Store::blank_at_bot`];
/// issue #400: it holds no file anywhere): what
/// [`find_seal_on_a_blank_medium`] asks for, so that only a caller that asked
/// the medium can take a failed read there for an absent seal (#460). Made
/// only by [`BlankAtBot::prove`].
#[derive(Debug)]
pub(crate) struct BlankAtBot(());

impl BlankAtBot {
    /// Ask the medium whether it is blank at BOT: `Some` when it says so;
    /// `None` when it does not, or the question failed (no evidence is not
    /// blank).
    pub(crate) fn prove(store: &mut dyn Store) -> Option<Self> {
        store.blank_at_bot().unwrap_or(false).then_some(Self(()))
    }
}

/// Find the seal for the planned position `planned` on a medium proved blank
/// at BOT (`_blank`, [`BlankAtBot::prove`]): one bounded read at `planned`
/// and nothing else, a failed read [`SealLocation::Absent`]. On any other
/// medium a failed read is not absent (#460): there, [`find_seal`].
pub(crate) fn find_seal_on_a_blank_medium(
    store: &mut dyn Store,
    planned: u32,
    _blank: &BlankAtBot,
) -> SealFind {
    let location = match store::read_small(store, planned) {
        Ok(SmallRead::Bytes(bytes)) => SealLocation::File {
            position: planned,
            bytes,
        },
        Ok(SmallRead::Oversized) => SealLocation::Oversized { position: planned },
        Err(_) => SealLocation::Absent,
    };
    SealFind { planned, location }
}

impl SealFind {
    /// The file rule 6 found, parsed: `None` when no file read there (or it
    /// was oversized); `Some((position, parse))` when one did.
    pub(crate) fn parsed(&self) -> Option<(u32, Result<format::ParsedSeal>)> {
        match &self.location {
            SealLocation::File { position, bytes } => Some((
                *position,
                format::parse_seal_marker(&String::from_utf8_lossy(bytes)),
            )),
            _ => None,
        }
    }

    /// The seal rule 6 accepts here ([`accepts`]), whether or not it binds a
    /// front index: `None` when no seal parsed where it was found, or rule 6
    /// does not take it.
    pub(crate) fn accepted(&self) -> Option<(u32, format::ParsedSeal)> {
        let (position, seal) = self.parsed()?;
        let seal = seal.ok()?;
        accepts(&seal, position, self.planned).then_some((position, seal))
    }

    /// The seal found here judged against the front index beside it
    /// (`front_index` = File 3's true bytes, at `front_index_position`): see
    /// [`locate_and_judge_seal`].
    pub(crate) fn judge(&self, front_index: &[u8], front_index_position: u32) -> LocatedSeal {
        let planned = self.planned;
        let (position, bytes) = match &self.location {
            SealLocation::File { position, bytes } => (*position, bytes),
            SealLocation::Oversized { position } => {
                return LocatedSeal::unsealed(
                    Some(*position),
                    format!(
                        "file {position}, where the seal marker would be, is larger than any \
                         seal marker, so it is not one"
                    ),
                )
            }
            SealLocation::Absent => {
                return LocatedSeal::unsealed(
                    None,
                    format!(
                        "no seal marker reads at file {planned}, where File 0 says it is: the \
                         medium holds no file at all"
                    ),
                )
            }
            SealLocation::Unreadable { position, error } => {
                return LocatedSeal::unreadable(
                    Some(*position),
                    format!("no seal marker reads at file {position}: {error}"),
                )
            }
        };
        // DI-6 (#613): whether the write path's contact check takes this file
        // for a seal (§1.2 rule 6), judged before and apart from whether it
        // binds this tape: a write refuses it either way.
        let refuses_a_write = self.accepted().is_some();
        LocatedSeal {
            refuses_a_write,
            ..judge_located_seal(bytes, front_index, front_index_position, planned, position)
        }
    }
}

/// What `volume-format-v3.md` §1.2 rule 6 found at the end of a tape and
/// accepts as its seal, judged against the front index beside it (#420): the
/// one judgement `catalog rebuild`, the adoption of a lost write
/// ([`crate::volume::adopt_lost`]) and `restore raw-volume` share, so the
/// three can never disagree about where a tape ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocatedSeal {
    /// [`format::SealVerdict::Sealed`] only for a seal rule 6 accepts where
    /// it was found and that binds the front index.
    pub verdict: format::SealVerdict,
    /// Where the seal was read: the planned position, or the last file on a
    /// medium that ends before it. `None` when no file was there at all.
    pub position: Option<u32>,
    /// `Some(K)` for an accepted SHORT seal at K+1 (§5): every planned
    /// position after K is not on the tape (§5.1). `None` for a full seal,
    /// and for no seal.
    pub ended_after: Option<u32>,
    /// The seal's position could not be READ (a read error, or a medium
    /// whose end is not known): the verdict is `Unsealed` so that nothing
    /// counts, but the tape is NOT known to lack a seal, and every caller that
    /// records or advises on it must say so (ADR-0012 #277: an unreadable
    /// seal never silently means "unsealed"; #582). False for every seal that
    /// read and was judged.
    pub read_failed: bool,
    /// A seal marker parsed where it was found and the write path's contact
    /// check accepts it there (`volume-format-v3.md` §1.2 rule 6, "Which
    /// seal a reader accepts": at the planned position any seal that
    /// parses; before it a short seal counting the medium, or one this
    /// tapectl must not interpret), whether or not it binds the front
    /// index: `volume write` refuses that tape (ADR-0003; DI-6, #613).
    pub refuses_a_write: bool,
}

impl LocatedSeal {
    fn unsealed(position: Option<u32>, why: String) -> Self {
        Self {
            verdict: format::SealVerdict::Unsealed(why),
            position,
            ended_after: None,
            read_failed: false,
            refuses_a_write: false,
        }
    }

    /// An unsealed verdict for a seal that could not be read ([`Self::read_failed`]).
    fn unreadable(position: Option<u32>, why: String) -> Self {
        Self {
            read_failed: true,
            ..Self::unsealed(position, why)
        }
    }
}

/// Find the seal by `volume-format-v3.md` §1.2 rule 6 ([`find_seal`]: at
/// `planned`, File 0's `[layout] seal_marker`, or, on a medium that ends
/// before it, the last file), judge it against the front index
/// (`front_index` = File 3's true bytes, at `front_index_position`) by
/// [`format::judge_seal`], and accept it as rule 6 does:
///
/// - **at the planned position**, a seal whose `file_count` is the plan's
///   (`planned + 1`): the full seal (§5 "Classification");
/// - **before it**, on every Layout 3 tape (`volume-format-v3.md` §1.2 rule
///   6, D1: no `requires` entry), a seal that keeps §5's parse rules (it
///   parsed) and states `file_count = N` for the N files on the medium. Its
///   `ended_after` is K.
///
/// Anything else is [`format::SealVerdict::Unsealed`], naming why: a reader
/// of a catalog row only ever records a tape sealed on a seal it accepts. A
/// seal this tapectl must not interpret is [`format::SealVerdict::Refused`]
/// wherever it is (§1.2 rule 1: refused by name, never misread). A read that
/// fails is `Unsealed` here, so that no caller counts the tape (#458), but it
/// is marked [`LocatedSeal::read_failed`]: a seal that could not be read is
/// not a seal that is absent (ADR-0012 #277), and a caller that records or
/// advises on the tape must not treat the two alike (#582).
pub(crate) fn locate_and_judge_seal(
    store: &mut dyn Store,
    front_index: &[u8],
    front_index_position: u32,
    planned: u32,
) -> LocatedSeal {
    find_seal(store, planned).judge(front_index, front_index_position)
}

/// [`SealFind::judge`]'s judgement of the file rule 6 found at `position`
/// for the planned position `planned`.
fn judge_located_seal(
    bytes: &[u8],
    front_index: &[u8],
    front_index_position: u32,
    planned: u32,
    position: u32,
) -> LocatedSeal {
    let seal = match format::judge_seal(Ok(bytes), front_index, front_index_position, position) {
        format::SealVerdict::Sealed(seal) => seal,
        verdict => {
            return LocatedSeal {
                verdict,
                position: Some(position),
                ended_after: None,
                read_failed: false,
                refuses_a_write: false,
            }
        }
    };
    let planned_count = u64::from(planned) + 1;
    if position >= planned {
        // The planned position: only the full seal (rule 6). A 1.6.0 seal
        // states its own position (`file_count - 1`, rule S1), so one found
        // here that states another is the tape's two ends disagreeing.
        return match seal.ending(planned_count) {
            format::SealEnding::Full => LocatedSeal {
                verdict: format::SealVerdict::Sealed(seal),
                position: Some(position),
                ended_after: None,
                read_failed: false,
                refuses_a_write: false,
            },
            _ => LocatedSeal::unsealed(
                Some(position),
                format!(
                    "the seal marker at file {position} states file_count = {}, but the plan \
                     (File 0) has {planned_count} files with the seal last: the tape's two ends \
                     disagree",
                    seal.file_count
                ),
            ),
        };
    }
    // Before the planned position: the short seal, which every Layout 3
    // tape may end with (`volume-format-v3.md` §1.2 rule 6, D1), when it
    // counts the medium.
    if !seal.is_short_seal_at(position) {
        return LocatedSeal::unsealed(Some(position), no_short_seal(position, seal.file_count));
    }
    match seal.ending(planned_count) {
        format::SealEnding::Short { ended_after } => match u32::try_from(ended_after) {
            Ok(k) if k.checked_add(1) == Some(position) => LocatedSeal {
                verdict: format::SealVerdict::Sealed(seal),
                position: Some(position),
                ended_after: Some(k),
                read_failed: false,
                refuses_a_write: false,
            },
            _ => LocatedSeal::unsealed(
                Some(position),
                format!(
                    "the seal marker at file {position} states ended_after = {ended_after}, \
                     which is not the file before it"
                ),
            ),
        },
        _ => LocatedSeal::unsealed(
            Some(position),
            format!(
                "the seal marker at file {position} states file_count = {}, which the plan \
                 (File 0, {planned_count} files) does not end short at",
                seal.file_count
            ),
        ),
    }
}

/// The seal of a tape whose File 0 does not parse (§1.2 rules 2 and 6;
/// DI-8, #613): found by rule 6 at the planned position File 3's
/// `seal_marker` entry gives (File 0's own pointer is part of the damage),
/// and accepted as rule 6 accepts one ([`accepts`]). A seal this tapectl
/// must not interpret still names a tapectl volume. `None` when File 3 does
/// not read, is no front index, plans no seal, or rule 6 takes no seal
/// there. Reads File 3, then the seal; files are found by spacing filemarks,
/// never by READ POSITION.
pub(crate) fn seal_by_front_index_plan(store: &mut dyn Store) -> Option<(u32, format::ParsedSeal)> {
    // An inconsistent File 3 is no plan to read a tape by (item 347 R3), but
    // its `seal_marker` entry still says where to look: what names the tape
    // is the seal found there, accepted by rule 6.
    let planned = match read_front_index(store, FRONT_INDEX_POSITION) {
        FrontIndexRead::Read(fi) | FrontIndexRead::Inconsistent { index: fi, .. } => fi.seal_plan(),
        FrontIndexRead::Unparsed { .. } | FrontIndexRead::Unreadable(_) => None,
    }?;
    find_seal(store, planned).accepted()
}

/// The seal of a tape whose File 0 parsed, looked for where File 0's
/// `[layout] seal_marker` (`file0_pointer`) plans it and, when File 3's
/// `seal_marker` entry (`front_index_plan`) plans it elsewhere, there too
/// (§1.2 rule 6 names both; DI-7, #613), each judged against the front index
/// ([`SealFind::judge`]) and held to this tape's `label`: a seal that binds
/// the front index and names another volume is not this tape's.
///
/// On every sound tape the two plans agree and the seal is read once. Where
/// they disagree, File 0 is damaged (a lowered digit points into the data, a
/// raised one past the end, where the last file reads as a short seal), and
/// the seal is taken from File 3's plan when it seals the tape (`.1` then
/// names both positions: File 0's, File 3's), refuses the read, or cannot be
/// read there (#277: not known to be absent); else File 0's.
pub(crate) fn judge_seal_by_both_plans(
    store: &mut dyn Store,
    file0_pointer: i32,
    front_index: &FrontIndex,
    front_index_plan: Option<u32>,
    label: &str,
) -> (LocatedSeal, Option<(i64, u32)>) {
    let judge = |store: &mut dyn Store, planned: u32| {
        let located =
            find_seal(store, planned).judge(front_index.true_bytes(), front_index.position);
        match located.verdict {
            format::SealVerdict::Sealed(seal) if seal.volume != label => LocatedSeal {
                refuses_a_write: located.refuses_a_write,
                ..LocatedSeal::unsealed(
                    located.position,
                    names_another_volume(located.position.unwrap_or(planned), &seal.volume, label),
                )
            },
            _ => located,
        }
    };
    let file0_plan = u32::try_from(file0_pointer).ok();
    let by_file0 = match file0_plan {
        Some(planned) => judge(store, planned),
        None => LocatedSeal::unsealed(
            None,
            format!("File 0 names seal marker position {file0_pointer}"),
        ),
    };
    let Some(plan) = front_index_plan.filter(|p| Some(*p) != file0_plan) else {
        return (by_file0, None);
    };
    let by_plan = judge(store, plan);
    let refuses_a_write = by_file0.refuses_a_write || by_plan.refuses_a_write;
    let (taken, found_by_plan) = match (&by_plan.verdict, &by_file0.verdict) {
        (format::SealVerdict::Sealed(_), _) => (by_plan, true),
        (format::SealVerdict::Refused(_), _) => (by_plan, false),
        (_, format::SealVerdict::Sealed(_)) => (by_file0, false),
        _ if by_plan.read_failed => (by_plan, false),
        _ => (by_file0, false),
    };
    (
        LocatedSeal {
            refuses_a_write,
            ..taken
        },
        found_by_plan.then(|| (i64::from(file0_pointer), plan)),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    //! The map on `MemStore`, over tapes the real session wrote
    //! (`volume::restore::short_tape`): a whole tape, a damaged File 0 (rule
    //! 2), a front index that does not read (the seal's own copy), a short
    //! seal, a seal this tapectl must not interpret, and no seal at all.

    use super::*;
    use crate::store::MemStore;
    use crate::volume::restore::short_tape::{self, ShortTape, LABEL};

    fn file(store: &mut MemStore, position: u32) -> Vec<u8> {
        store::read_small_bytes(store, position, "file").unwrap()
    }

    fn front_index(t: &mut ShortTape) -> FrontIndex {
        read_front_index(&mut t.store, FRONT_INDEX_POSITION)
            .into_result()
            .unwrap()
    }

    /// The seal's text with `from` replaced by `to`, written back in place.
    fn edit_seal(t: &mut ShortTape, position: u32, from: &str, to: &str) {
        let text =
            String::from_utf8(format::without_nul_padding(&file(&mut t.store, position)).to_vec())
                .unwrap();
        assert!(text.contains(from), "{text}");
        t.store.files[position as usize] = text.replace(from, to).into_bytes();
    }

    #[test]
    fn a_whole_tape_maps_to_its_full_seal() {
        let mut t = short_tape::full_tape();
        let f0 = File0::judge(File0::text_of(&read_file0(&mut t.store).unwrap())).unwrap();
        assert_eq!(f0.identity.as_ref().unwrap().label, LABEL);
        let pointers = f0.pointers.as_ref().unwrap();
        assert_eq!(pointers.seal_marker, t.planned_seal as i32);
        let fi = front_index(&mut t);
        assert_eq!(fi.doc.volume, LABEL);
        assert_eq!(
            fi.seal_plan(),
            Some(t.planned_seal),
            "File 3 plans the seal File 0 does"
        );

        let found = find_seal(&mut t.store, t.planned_seal);
        let (position, seal) = found.accepted().expect("rule 6 takes the full seal");
        assert_eq!(position, t.planned_seal);
        assert_eq!(seal.volume, LABEL);
        let located = found.judge(fi.true_bytes(), fi.position);
        assert!(
            matches!(located.verdict, format::SealVerdict::Sealed(_)),
            "{located:?}"
        );
        assert_eq!(located.position, Some(t.planned_seal));
        assert_eq!(located.ended_after, None);
        assert!(!located.read_failed);
        assert!(located.refuses_a_write);

        let (both, by_plan) = judge_seal_by_both_plans(
            &mut t.store,
            pointers.seal_marker,
            &fi,
            fi.seal_plan(),
            LABEL,
        );
        assert_eq!(both, located, "the two plans agree: one look");
        assert_eq!(by_plan, None);
    }

    #[test]
    fn a_short_tape_maps_to_its_short_seal() {
        let mut t = short_tape::short_tape();
        let k = t.ended_after;
        let fi = front_index(&mut t);
        let found = find_seal(&mut t.store, t.planned_seal);
        assert_eq!(
            found.location.position(),
            Some(k + 1),
            "the last file on the medium"
        );
        assert_eq!(found.accepted().map(|(p, _)| p), Some(k + 1));
        let located = found.judge(fi.true_bytes(), fi.position);
        assert!(
            matches!(located.verdict, format::SealVerdict::Sealed(_)),
            "{located:?}"
        );
        assert_eq!(located.ended_after, Some(k));
        assert_eq!(located.position, Some(k + 1));
        assert!(located.refuses_a_write);
    }

    /// Rule 2: a File 0 that reads and does not parse reads on, each part a
    /// damage note, and its seal is found by File 3's plan.
    #[test]
    fn a_damaged_file_0_finds_its_seal_by_the_front_index() {
        let mut t = short_tape::full_tape();
        t.store.files[0] = b"this is no ID thunk\n".to_vec();
        let f0 = File0::judge(File0::text_of(&read_file0(&mut t.store).unwrap()))
            .expect("rule 2: a damaged File 0 is warned about, not refused");
        assert!(f0.identity.is_err());
        assert!(f0.pointers.is_err());
        let (position, seal) =
            seal_by_front_index_plan(&mut t.store).expect("File 3's plan finds the seal");
        assert_eq!(position, t.planned_seal);
        assert_eq!(seal.volume, LABEL);

        // And on a short tape, by the same plan, the short seal before it.
        let mut t = short_tape::short_tape();
        t.store.files[0] = b"this is no ID thunk\n".to_vec();
        let (position, _) = seal_by_front_index_plan(&mut t.store).unwrap();
        assert_eq!(position, t.ended_after + 1);

        // With no front index behind it, no seal is looked for.
        t.store.files[3] = b"no front index here".to_vec();
        assert!(seal_by_front_index_plan(&mut t.store).is_none());
    }

    /// A File 0 that states a feature this tapectl does not know is refused
    /// by name before anything else of it is read (rule 1).
    #[test]
    fn file_0_that_requires_an_unknown_feature_is_refused() {
        let mut t = short_tape::full_tape();
        let text = File0::text_of(&read_file0(&mut t.store).unwrap());
        let text = text.replace(
            "requires = [\"mlkem768x25519\"]",
            "requires = [\"mlkem768x25519\", \"zz-unknown\"]",
        );
        let e = File0::judge(text).unwrap_err().to_string();
        assert!(e.contains("zz-unknown"), "{e}");
    }

    /// A front index that does not read leaves the seal's own copy of it,
    /// found by File 0's pointer.
    #[test]
    fn an_unreadable_front_index_leaves_the_seals_copy() {
        let mut t = short_tape::full_tape();
        let whole = front_index(&mut t);
        t.store.files[3] = b"no front index here".to_vec();
        assert!(matches!(
            read_front_index(&mut t.store, FRONT_INDEX_POSITION),
            FrontIndexRead::Unparsed { .. }
        ));
        let (position, seal) = find_seal(&mut t.store, t.planned_seal).parsed().unwrap();
        assert_eq!(position, t.planned_seal);
        let seal = seal.unwrap();
        // The seal's copy is the plan, File 3's own size and hash among it.
        let kinds = |files: &[format::ParsedIndexEntry]| {
            files
                .iter()
                .map(|e| (e.position, e.type_label.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            kinds(&seal.files),
            kinds(&whole.doc.files),
            "the seal carries the plan"
        );
        assert!(seal.files[3].size_bytes.is_some());

        // Past the end of the medium, File 3 does not read at all.
        let mut empty = MemStore::new(short_tape::BS as usize);
        assert!(matches!(
            read_front_index(&mut empty, FRONT_INDEX_POSITION),
            FrontIndexRead::Unreadable(_)
        ));
    }

    /// A seal this tapectl must not interpret is refused by name wherever
    /// rule 6 finds it, and rule 6 still takes it for a seal: before the
    /// planned position too, where it is no short seal (§1.2 rule 1).
    #[test]
    fn a_seal_with_an_unknown_feature_is_refused_and_still_a_seal() {
        let mut t = short_tape::short_tape();
        let k = t.ended_after;
        let fi = front_index(&mut t);
        edit_seal(
            &mut t,
            k + 1,
            "requires = [\"mlkem768x25519\"]",
            "requires = [\"mlkem768x25519\", \"zz-unknown\"]",
        );
        let found = find_seal(&mut t.store, t.planned_seal);
        let (_, seal) = found
            .accepted()
            .expect("rule 6 takes a seal it must not read");
        assert!(!seal.is_short_seal_at(k + 1));
        let located = found.judge(fi.true_bytes(), fi.position);
        let format::SealVerdict::Refused(why) = &located.verdict else {
            panic!("refused by name: {located:?}");
        };
        assert!(why.contains("zz-unknown"), "{why}");
        assert!(located.refuses_a_write);
    }

    /// No seal: a medium with no file, a last file that is no seal, a seal
    /// before the plan that does not count the medium, and a seal that does
    /// not read.
    #[test]
    fn no_seal_is_unsealed_and_says_why() {
        let mut t = short_tape::full_tape();
        let fi = front_index(&mut t);

        let mut empty = MemStore::new(short_tape::BS as usize);
        let found = find_seal(&mut empty, t.planned_seal);
        assert_eq!(found.location, SealLocation::Absent);
        assert_eq!(found.accepted(), None);
        let located = found.judge(fi.true_bytes(), fi.position);
        assert!(
            matches!(&located.verdict, format::SealVerdict::Unsealed(w) if w.contains("holds no file"))
        );
        assert!(!located.read_failed && !located.refuses_a_write);

        // The medium ends after the front index: the last file is no seal.
        let mut cut = short_tape::full_tape();
        cut.store.files.truncate(4);
        cut.store.syncs.truncate(4);
        let found = find_seal(&mut cut.store, t.planned_seal);
        assert_eq!(found.location.position(), Some(3));
        assert_eq!(found.accepted(), None);
        let located = found.judge(fi.true_bytes(), fi.position);
        assert!(
            matches!(&located.verdict, format::SealVerdict::Unsealed(w) if w.contains("not a seal marker"))
        );
        assert!(!located.refuses_a_write);

        // A seal before the plan that states another count: no short seal,
        // and rule 6 does not take it.
        let mut s = short_tape::short_tape();
        let k = s.ended_after;
        let seal = file(&mut s.store, k + 1);
        s.store.files.truncate(k as usize + 1);
        s.store.syncs.truncate(k as usize + 1);
        s.store.files.push(seal);
        s.store.files.insert(4, b"stand-in".to_vec());
        s.store.syncs.push(false);
        s.store.syncs.push(false);
        assert!(k + 2 < s.planned_seal, "the seal stays before the plan");
        let found = find_seal(&mut s.store, s.planned_seal);
        assert_eq!(found.location.position(), Some(k + 2));
        assert!(found.parsed().unwrap().1.is_ok(), "it parses");
        assert_eq!(found.accepted(), None, "but rule 6 does not take it");
        let located = found.judge(fi.true_bytes(), fi.position);
        assert!(!located.refuses_a_write);
        assert!(
            matches!(&located.verdict, format::SealVerdict::Unsealed(_)),
            "{located:?}"
        );
    }

    /// #644 (ADR-0012 item 344): a front index has "one `seal_marker` entry,
    /// last" (`volume-format-v3.md` §5). One with a second is refused by the
    /// parser, naming both, so no two readers can take different entries for
    /// the seal's plan (the first, or the last).
    #[test]
    fn a_front_index_with_a_second_seal_marker_entry_is_refused() {
        let mut t = short_tape::full_tape();
        let text = String::from_utf8(
            format::without_nul_padding(&file(&mut t.store, FRONT_INDEX_POSITION)).to_vec(),
        )
        .unwrap();
        let first_slice = front_index(&mut t)
            .doc
            .files
            .iter()
            .find(|e| e.type_label == "data_slice")
            .unwrap()
            .position;
        let edited = text.replacen("type = \"data_slice\"", "type = \"seal_marker\"", 1);
        assert_ne!(edited, text, "premise: the edit changed File 3");
        t.store.files[FRONT_INDEX_POSITION as usize] = edited.into_bytes();
        let e = match read_front_index(&mut t.store, FRONT_INDEX_POSITION) {
            FrontIndexRead::Unparsed { error: e, .. } => e.to_string(),
            other => panic!("a second seal_marker entry was taken: {other:?}"),
        };
        assert!(e.contains("second seal_marker entry"), "{e}");
        assert!(
            e.contains(&format!("position {}", t.planned_seal)),
            "names the second: {e}"
        );
        assert!(
            e.contains(&format!("position {first_slice}")),
            "names the first: {e}"
        );
    }

    /// File 3 with the `[[files]]` entry at `position` taken out: still a
    /// front index that parses, no longer one whose positions run with no
    /// gap.
    pub(crate) fn front_index_without_entry(t: &mut ShortTape, position: i32) -> Vec<u8> {
        without_entry(&file(&mut t.store, FRONT_INDEX_POSITION), position)
    }

    /// The front index `bytes` (padded or not) with the `[[files]]` entry at
    /// `position` taken out ([`front_index_without_entry`]'s cut).
    pub(crate) fn without_entry(bytes: &[u8], position: i32) -> Vec<u8> {
        let text = String::from_utf8(format::without_nul_padding(bytes).to_vec()).unwrap();
        let mut blocks: Vec<&str> = text.split("\n[[files]]").collect();
        let before = blocks.len();
        blocks.retain(|b| {
            !b.trim_start()
                .starts_with(&format!("position = {position}\n"))
        });
        assert_eq!(blocks.len(), before - 1, "premise: one entry at {position}");
        blocks.join("\n[[files]]").into_bytes()
    }

    /// Item 347 R3: the map runs the self-consistency rules over File 3, as
    /// RESTORE.sh's rung 1 and verify's chain walk do. A front index that
    /// parses and has a gap in its positions is typed as inconsistent, and
    /// says which rule it breaks; the whole one reads.
    #[test]
    fn a_front_index_with_a_gap_is_inconsistent() {
        let mut t = short_tape::full_tape();
        let first_slice = front_index(&mut t)
            .doc
            .files
            .iter()
            .find(|e| e.type_label == "data_slice")
            .unwrap()
            .position;
        t.store.files[FRONT_INDEX_POSITION as usize] =
            front_index_without_entry(&mut t, first_slice);
        let read = read_front_index(&mut t.store, FRONT_INDEX_POSITION);
        let FrontIndexRead::Inconsistent {
            index: FrontIndex { position, .. },
            violations,
        } = &read
        else {
            panic!("a front index with a gap was taken: {read:?}");
        };
        assert_eq!(*position, FRONT_INDEX_POSITION);
        assert!(
            violations.iter().any(|v| matches!(
                v,
                format::ConsistencyViolation::PositionOutOfSequence { .. }
            )),
            "{violations:?}"
        );
        let e = read.into_result().unwrap_err().to_string();
        assert!(
            e.contains("the front index (file 3) is not consistent"),
            "{e}"
        );
        assert!(e.contains("with no gaps"), "{e}");
    }

    /// Rule 6 spelled once: at the planned position any seal that parses;
    /// before it only a short seal counting the medium, or a refusal.
    #[test]
    fn rule_6_accepts_as_the_spec_says() {
        let mut t = short_tape::short_tape();
        let k = t.ended_after;
        let seal = format::parse_seal_marker(&String::from_utf8_lossy(&file(&mut t.store, k + 1)))
            .unwrap();
        assert!(
            accepts(&seal, k + 1, t.planned_seal),
            "the short seal before the plan"
        );
        assert!(
            accepts(&seal, t.planned_seal, t.planned_seal),
            "any seal at the plan"
        );
        assert!(
            !accepts(&seal, k, t.planned_seal),
            "no short seal at another position"
        );
    }

    /// A medium proved blank at BOT: one bounded read at the plan and no
    /// question of where the medium ends or how many files it holds; the
    /// bytes when a file read there, oversized as oversized, and a failed
    /// read absent (#400).
    #[test]
    fn a_blank_medium_find_is_one_read_at_the_plan() {
        use crate::store::journal::{Call, StoreJournal};
        let bs = short_tape::BS as usize;
        let mut empty = StoreJournal::new(MemStore::new(bs));
        let found = find_seal_on_a_blank_medium(&mut empty, 9, &BlankAtBot(()));
        assert_eq!(found.location, SealLocation::Absent);
        assert_eq!(found.planned, 9);
        assert_eq!(empty.calls, [Call::ReadFileHead(9)]);

        let mut one = MemStore::new(bs);
        one.files = vec![Vec::new(), b"bytes".to_vec()];
        one.syncs = vec![false, false];
        let mut one = StoreJournal::new(one);
        let found = find_seal_on_a_blank_medium(&mut one, 1, &BlankAtBot(()));
        assert_eq!(
            found.location,
            SealLocation::File {
                position: 1,
                bytes: b"bytes".to_vec()
            }
        );
        assert_eq!(one.calls, [Call::ReadFileHead(1)]);

        let mut big = MemStore::new(bs);
        big.files = vec![vec![b'x'; store::SMALL_FILE_CAP as usize + bs]];
        big.syncs = vec![false];
        let mut big = StoreJournal::new(big);
        let found = find_seal_on_a_blank_medium(&mut big, 0, &BlankAtBot(()));
        assert_eq!(found.location, SealLocation::Oversized { position: 0 });
        assert_eq!(found.accepted(), None);
        assert_eq!(big.calls, [Call::ReadFileHead(0)]);
    }

    /// A filemark-only file at the plan, on a medium that goes on past it,
    /// is a file rule 6 found, and no seal it accepts.
    #[test]
    fn a_filemark_only_file_at_the_plan_is_found_and_not_accepted() {
        let mut t = short_tape::full_tape();
        let m = t.planned_seal;
        t.store.files[m as usize] = Vec::new();
        t.store.files.push(b"after".to_vec());
        t.store.syncs.push(false);
        let found = find_seal(&mut t.store, m);
        assert_eq!(
            found.location,
            SealLocation::File {
                position: m,
                bytes: Vec::new()
            }
        );
        assert!(found.parsed().unwrap().1.is_err(), "no seal parses");
        assert_eq!(found.accepted(), None);
    }

    /// An oversized file at the plan is no seal (#400): found, never parsed,
    /// not accepted.
    #[test]
    fn an_oversized_file_at_the_plan_is_not_accepted() {
        let mut t = short_tape::full_tape();
        let m = t.planned_seal;
        t.store.files[m as usize] =
            vec![b'x'; store::SMALL_FILE_CAP as usize + short_tape::BS as usize];
        let found = find_seal(&mut t.store, m);
        assert_eq!(found.location, SealLocation::Oversized { position: m });
        assert!(found.parsed().is_none());
        assert_eq!(found.accepted(), None);
        let fi = front_index(&mut t);
        let located = found.judge(fi.true_bytes(), fi.position);
        assert!(!located.read_failed && !located.refuses_a_write);
    }

    /// A seal that does not read, on a medium not shown to end before it
    /// (#460): not accepted, and its judgement is unsealed with
    /// `read_failed`, not a seal known absent (ADR-0012 #277).
    #[test]
    fn an_unreadable_seal_is_not_accepted_and_judges_read_failed() {
        use crate::tape::fake::FakeTape;
        let mut t = short_tape::full_tape();
        let m = t.planned_seal;
        let fi = front_index(&mut t);
        let fake = FakeTape::with_files(t.store.files.clone(), short_tape::BS as usize);
        fake.state().unreadable.push(m);
        let mut tape = crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap();
        let found = find_seal(&mut tape, m);
        assert!(
            matches!(&found.location, SealLocation::Unreadable { position, .. } if *position == m),
            "{:?}",
            found.location
        );
        assert_eq!(found.accepted(), None);
        let located = found.judge(fi.true_bytes(), fi.position);
        assert!(located.read_failed, "{located:?}");
        assert!(!located.refuses_a_write, "{located:?}");
        assert!(
            matches!(&located.verdict, format::SealVerdict::Unsealed(_)),
            "{located:?}"
        );
    }
}
