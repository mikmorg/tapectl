//! Issue #480 (ADR-0012 items 101 and 102): a damaged slice is read from
//! another copy, a bad age chunk costs only itself, and lost files are filled
//! from another stage set of the same version.
//!
//! Everything here is real except the drives: units staged by `stage create`
//! (GNU tar, the cut at member starts, age), tapes written by `volume write`
//! ([`super::fixture::Home`]), real `Supply`, real contacts and `restores`
//! rows. The cartridges are in-memory tapes behind a [`TestBay`], which plays
//! the operator too: a script of what is loaded when a cartridge is asked
//! for, and a record of what was asked.

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::io::Read;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::super::fixture::{
        assert_restored, files, listing, noise, Home, Item, What, BS, TENANT,
    };
    use super::super::supply::{Answer, Arrival, Bay, Want};
    use super::super::*;
    use crate::store::TapeStore;
    use crate::tape::fake::{FakeTape, Op};
    /// What the operator does when a cartridge is asked for.
    #[derive(Debug, Clone, Copy)]
    pub(crate) enum Reply {
        /// Load this cartridge and press Enter.
        Load(&'static str),
        /// Press Enter without changing the cartridge.
        Enter,
        /// "skip".
        Skip,
        /// "stop".
        Stop,
        /// Load this cartridge, then a signal arrives (Ctrl-C while it
        /// is read).
        LoadSignalled(&'static str),
    }

    /// A drive and an operator, scripted.
    pub(crate) struct TestBay {
        pub(crate) carts: BTreeMap<String, Box<dyn Store>>,
        /// What the st driver has open (`None` between a release and a load).
        pub(crate) open: Option<String>,
        /// What is physically in the drive.
        pub(crate) physical: Option<String>,
        pub(crate) attended: bool,
        pub(crate) script: VecDeque<Reply>,
        /// `(label asked for, the reason shown)`, in order.
        pub(crate) asked: Vec<(String, String)>,
        pub(crate) releases: usize,
    }

    impl TestBay {
        pub(crate) fn asked_labels(&self) -> Vec<&str> {
            self.asked.iter().map(|(l, _)| l.as_str()).collect()
        }
    }

    impl Bay for TestBay {
        fn store(&mut self) -> &mut dyn Store {
            let label = self.open.clone().expect("the drive is open");
            self.carts
                .get_mut(&label)
                .expect("a known cartridge")
                .as_mut()
        }

        fn release(&mut self) {
            self.open = None;
            self.releases += 1;
        }

        fn load<'c, 'a>(&mut self, _: &'c Connection, _: &'a Config) -> Result<Arrival<'c, 'a>> {
            match &self.physical {
                Some(label) => {
                    self.open = Some(label.clone());
                    Ok(Arrival::unread())
                }
                None => Err(TapectlError::Other("no cartridge is loaded".into())),
            }
        }

        fn attended(&self) -> bool {
            self.attended
        }

        fn ask(&mut self, want: &Want) -> Answer {
            self.asked
                .push((want.label.clone(), want.lines().join(" | ")));
            match self.script.pop_front().unwrap_or(Reply::Stop) {
                Reply::Load(label) => {
                    self.physical = Some(label.to_string());
                    Answer::Loaded
                }
                Reply::Enter => Answer::Loaded,
                Reply::Skip => Answer::Skip,
                Reply::Stop => Answer::Stop,
                Reply::LoadSignalled(label) => {
                    self.physical = Some(label.to_string());
                    crate::signal::interrupt_this_thread(true);
                    Answer::Loaded
                }
            }
        }
    }

    // ── the fixture's own helpers ───────────────────────────────────────
    //
    // Every unit is staged by the real `stage create` and every tape written
    // by the real `volume write` ([`Home`]); what a test adds is damage to
    // the bytes a tape holds, and a script for the operator.

    const A: &str = "RPR-A";
    const B: &str = "RPR-B";
    const C: &str = "RPR-C";
    const UNIT: &str = "alpha";
    /// An age chunk's plaintext.
    const CHUNK: u64 = 65_536;
    /// `[defaults] slice_size = "256K"`, in bytes.
    const SLICE_256K: u64 = 256 * 1024;

    /// Forty files of 30,000 bytes and one more in a folder: at 256K about
    /// eight members to a slice, so six slices of nearly four chunks each.
    fn tree() -> Vec<Item> {
        let mut items = files("alpha", 40, 30_000, 1);
        items.push(Item::file("sub/deep.txt", b"deep in a folder\n".to_vec()));
        items
    }

    /// One unit staged once and written to each of `labels` (`min_copies`
    /// is their number, so the staging stays until the last is written):
    /// the same ciphertext on every cartridge.
    fn copies(slice_size: &str, compression: Option<&str>, labels: &[&str]) -> Home {
        let mut h = Home::new(slice_size, compression, labels.len() as i32);
        h.unit(TENANT, UNIT, &tree());
        h.stage(UNIT);
        for label in labels {
            h.volume(label);
        }
        for label in labels {
            h.write(label);
        }
        assert!(
            h.num_slices(UNIT) >= 4,
            "a many-slice unit: {}",
            h.num_slices(UNIT)
        );
        h
    }

    /// Flip a byte inside chunk `chunk` of slice `slice` of the stage set
    /// `set` as cartridge `label` holds it: 1,000 bytes into the chunk's
    /// ciphertext, counted from the end of the age header and nonce (a
    /// post-quantum header is several KB, item 336), and each later chunk is
    /// 65,552 ciphertext bytes on.
    fn damage_in(h: &mut Home, label: &str, set: i64, slice: i64, chunk: u64) {
        let position = h.position_in(label, set, slice);
        let at = h.payload_start(label, position) + (1_000 + chunk * (CHUNK + 16)) as usize;
        h.flip(label, position, at);
    }

    /// [`damage_in`] on the latest stage set of the unit.
    fn damage(h: &mut Home, label: &str, slice: i64, chunk: u64) {
        let set = h.stage_set(UNIT, 1);
        damage_in(h, label, set, slice, chunk);
    }

    /// The members of `set` that touch the 64 KiB chunk `chunk` of slice
    /// `slice`'s cut: what a hole in that chunk costs, and nothing else.
    fn lost_in_chunk(
        h: &Home,
        set: i64,
        slice_size: u64,
        slice: u64,
        chunk: u64,
    ) -> BTreeSet<String> {
        let rows = stage_files::load(&h.conn, set).unwrap();
        let begins = filetable::slice_start(&rows, slice_size, slice).expect("a slice of members");
        let (lo, hi) = (begins + chunk * CHUNK, begins + (chunk + 1) * CHUNK);
        rows.iter()
            .filter(|r| r.start < hi && r.end > lo)
            .map(|r| r.path.clone())
            .collect()
    }

    /// The members of `set` that begin in slice `slice`.
    fn members_of_slice(h: &Home, set: i64, slice: u64) -> BTreeSet<String> {
        stage_files::load(&h.conn, set)
            .unwrap()
            .into_iter()
            .filter(|r| r.slice == slice)
            .map(|r| r.path)
            .collect()
    }

    /// The paths an INCOMPLETE restore lists as damaged or missing.
    fn lost_paths(err: &str) -> BTreeSet<String> {
        err.lines()
            .skip_while(|l| !l.contains("file(s) damaged or missing:"))
            .skip(1)
            .take_while(|l| l.starts_with("    ") && !l.starts_with("     "))
            .filter_map(|l| l.trim().rsplit_once(" (").map(|(p, _)| p.to_string()))
            .collect()
    }

    /// Every file of the unit but the `lost` ones is in `dest` byte for
    /// byte, and no lost one is there at all: a member that could not be
    /// given is left out, never written short or as zeros.
    fn assert_all_but(h: &Home, dest: &Path, lost: &BTreeSet<String>) {
        let want = listing(&h.source(UNIT));
        let got = listing(dest);
        for (path, what) in &want {
            if lost.contains(path) {
                assert!(
                    !dest.join(path).exists(),
                    "{path} was listed lost, so it is not written"
                );
            } else {
                assert_eq!(got.get(path), Some(what), "{path} must be restored whole");
            }
        }
        assert!(
            got.len() > lost.len(),
            "positive control: the other files are there ({} of {})",
            got.len(),
            want.len()
        );
    }

    /// `(volume label, outcome, detail)` of every cartridge contact a restore
    /// made (not the fixture's own `volume init` and `volume write`), in order.
    fn contacts(h: &Home) -> Vec<(String, String, Option<String>)> {
        let mut stmt = h
            .conn
            .prepare(
                "SELECT COALESCE(v.label, '-'), COALESCE(c.outcome, '-'), c.detail
                   FROM cartridge_contacts c LEFT JOIN volumes v ON v.id = c.volume_id
                  WHERE c.operation LIKE 'restore%'
                  ORDER BY c.id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    fn detail(contact: &(String, String, Option<String>)) -> &str {
        contact.2.as_deref().unwrap_or("")
    }

    /// `restore unit` of the unit, version 1, into a fresh directory.
    fn restore_unit(
        h: &Home,
        from: &str,
        options: &RestoreOptions,
        bay: &mut TestBay,
    ) -> (Result<RestoreReport>, TempDir) {
        h.restore(UNIT, What::Unit, from, options, bay)
    }

    /// The bay with every cartridge on its own [`FakeTape`], handed back by
    /// label for its record of operations.
    fn fake_bay(h: &Home, start: &str, script: &[Reply]) -> (TestBay, BTreeMap<String, FakeTape>) {
        let mut fakes = BTreeMap::new();
        let carts = h
            .tapes
            .iter()
            .map(|(label, medium)| {
                let fake = FakeTape::with_files(medium.files.clone(), BS);
                let store = TapeStore::from_ops(fake.boxed(), 0).unwrap();
                fakes.insert(label.clone(), fake);
                (label.clone(), Box::new(store) as Box<dyn Store>)
            })
            .collect();
        (
            TestBay {
                carts,
                open: Some(start.to_string()),
                physical: Some(start.to_string()),
                attended: true,
                script: script.iter().copied().collect(),
                asked: Vec::new(),
                releases: 0,
            },
            fakes,
        )
    }

    // ── another age file where a slice is ──────────────────────────────

    /// Bytes unlike anything else in the fixtures (`noise` is one stream read
    /// from different offsets, so its seeds overlap): a hash chain.
    fn unlike(len: usize, tag: u64) -> Vec<u8> {
        use sha2::Digest;
        let mut out = Vec::with_capacity(len + 32);
        let mut n = 0u64;
        while out.len() < len {
            let mut hash = sha2::Sha256::new();
            hash.update(tag.to_le_bytes());
            hash.update(n.to_le_bytes());
            out.extend_from_slice(&hash.finalize());
            n += 1;
        }
        out.truncate(len);
        out
    }

    /// What the catalog records for slice `n` of `set`: the cut's length and
    /// the age file's.
    fn slice_sizes(h: &Home, set: i64, n: i64) -> (usize, usize) {
        h.conn
            .query_row(
                "SELECT size_bytes, encrypted_bytes FROM stage_slices
                  WHERE stage_set_id = ?1 AND slice_number = ?2",
                params![set, n],
                |r| Ok((r.get::<_, i64>(0)? as usize, r.get::<_, i64>(1)? as usize)),
            )
            .unwrap()
    }

    /// The plaintext of the slice the tape holds at tape file `position`,
    /// opened with the tenant's key.
    fn plain_at(h: &Home, label: &str, set: i64, n: i64) -> Vec<u8> {
        let position = h.position_in(label, set, n);
        let (_, encrypted) = slice_sizes(h, set, n);
        let identities = keys::load_tenant_identities(&h.conn, &h.paths.keys_dir, TENANT)
            .unwrap()
            .identities;
        let cipher = &h.tapes[label].files[position][..encrypted];
        let decryptor = age::Decryptor::new(cipher).unwrap();
        let mut reader = decryptor
            .decrypt(identities.iter().map(|i| i as &dyn age::Identity))
            .unwrap();
        let mut plain = Vec::new();
        reader.read_to_end(&mut plain).unwrap();
        plain
    }

    /// The age header length of slice `n` of `set` as staged: the recorded
    /// length less the 16-byte nonce and each chunk with its 16-byte tag.
    fn header_len_of(h: &Home, set: i64, n: i64) -> usize {
        let (size, encrypted) = slice_sizes(h, set, n);
        let chunks = size.div_ceil(CHUNK as usize).max(1);
        encrypted - 16 - size - 16 * chunks
    }

    /// Whether `encrypt_data_with_header_len` reaches every header length of
    /// `lens` for the recipients of `h`'s staging with near certainty. age
    /// (0.11 and 0.13 alike) adds a grease stanza of random size to every header (13 to 190
    /// bytes, each size from 41 to 148 drawn about 0.7% of the time and the
    /// extremes as rarely as 6e-8, #489), so 10,000 tries miss a common
    /// length with probability below e^-40 and a rare one almost surely. The
    /// header's fixed part depends on the recipients, so the lengths are
    /// measured: a length counts only if 2,000 fresh headers drew it at least
    /// 8 times.
    fn header_lens_are_reachable(h: &Home, lens: &[usize]) -> bool {
        let set = h.stage_set(UNIT, 1);
        let recipients: Vec<String> = serde_json::from_str(
            &h.conn
                .query_row(
                    "SELECT key_fingerprints FROM stage_sets WHERE id = ?1",
                    params![set],
                    |r| r.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap();
        let mut seen: BTreeMap<usize, usize> = BTreeMap::new();
        for _ in 0..2_000 {
            let out = crate::staging::build_encryptor(&recipients)
                .unwrap()
                .wrap_output(Vec::new())
                .unwrap()
                .finish()
                .unwrap();
            // The header, the 16-byte nonce, and the empty last chunk's tag.
            *seen.entry(out.len() - 32).or_default() += 1;
        }
        lens.iter().all(|l| seen.get(l).copied().unwrap_or(0) >= 8)
    }

    /// Build a fixture with `build` until the age headers of slices 2 and 3 are
    /// ones a re-encryption to the recorded length can reach, drawing again
    /// when the staging drew a rare one: the staging encrypts at random and a
    /// test that replaces a slice must match what it drew.
    fn redraw_until_replaceable(
        mut build: impl FnMut() -> Home,
        reachable: impl Fn(&Home, &[usize]) -> bool,
    ) -> Home {
        for _ in 0..200 {
            let h = build();
            let set = h.stage_set(UNIT, 1);
            let lens = [header_len_of(&h, set, 2), header_len_of(&h, set, 3)];
            if reachable(&h, &lens) {
                return h;
            }
        }
        panic!("no fixture drew common age headers in 200 builds");
    }

    /// [`copies`], for a test that replaces slice 2 or 3 with an age file of
    /// the recorded length.
    fn replaceable_copies(labels: &[&str]) -> Home {
        redraw_until_replaceable(|| copies("256K", None, labels), header_lens_are_reachable)
    }

    /// A rare original header no longer fails a replacing test: the fixture is
    /// drawn again until it is a common one, and the replacement then matches
    /// the recorded length.
    #[test]
    fn a_rare_original_header_is_drawn_again_and_the_replacement_matches() {
        {
            let h = copies("256K", None, &[A]);
            let set = h.stage_set(UNIT, 1);
            let common = header_len_of(&h, set, 3);
            // A length no header has is never reachable.
            assert!(!header_lens_are_reachable(&h, &[common + 1000]));
            assert!(!header_lens_are_reachable(&h, &[0]));
        }
        // Treat the first fixture as having drawn a rare header.
        let builds = std::cell::Cell::new(0);
        let mut h = redraw_until_replaceable(
            || {
                builds.set(builds.get() + 1);
                copies("256K", None, &[A])
            },
            |_, _| builds.get() > 1,
        );
        assert_eq!(
            builds.get(),
            2,
            "the first draw was refused and drawn again"
        );
        let set = h.stage_set(UNIT, 1);
        let (size, _) = slice_sizes(&h, set, 3);
        // replace_slice asserts the recorded length itself.
        replace_slice(&mut h, A, set, 3, &unlike(size, 7));
    }

    /// Replace slice `n` of `set` as cartridge `label` holds it with `plain`
    /// encrypted afresh to the recipients the staging used: a DIFFERENT age
    /// file (its own file key, nonce and header) of exactly the length the
    /// catalog recorded, with the block padding the original had. Every chunk
    /// of it authenticates under the tenant's identity; its ciphertext hash
    /// is not the recorded one.
    fn replace_slice(h: &mut Home, label: &str, set: i64, n: i64, plain: &[u8]) {
        let (size, encrypted) = slice_sizes(h, set, n);
        assert_eq!(plain.len(), size, "the same plaintext length");
        let recipients: Vec<String> = serde_json::from_str(
            &h.conn
                .query_row(
                    "SELECT key_fingerprints FROM stage_sets WHERE id = ?1",
                    params![set],
                    |r| r.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap();
        let header_len = header_len_of(h, set, n);
        let mut cipher =
            crate::staging::encrypt_data_with_header_len(plain, &recipients, header_len);
        assert_eq!(cipher.len(), encrypted, "the recorded length");
        let position = h.position_in(label, set, n);
        let stored = h.tapes[label].files[position].len();
        cipher.resize(stored, 0);
        h.tapes.get_mut(label).unwrap().files[position] = cipher;
    }

    /// `plain` with the byte at `at` changed.
    fn one_byte_off(plain: &[u8], at: usize) -> Vec<u8> {
        let mut out = plain.to_vec();
        out[at] ^= 0x55;
        out
    }

    /// Forget the plaintext checksum recorded for slice `n` of `set`, as a
    /// catalog that never had one.
    fn forget_plain_sha(h: &Home, set: i64, n: i64) {
        h.conn
            .execute(
                "UPDATE stage_slices SET sha256_plain = '' WHERE stage_set_id = ?1 AND slice_number = ?2",
                params![set, n],
            )
            .unwrap();
    }

    // ── two stagings of one version ────────────────────────────────────

    /// A second stage set of the version, as `stage clean --unit alpha
    /// --version 1 --force` then `stage create alpha --version 1` make one:
    /// different slice sizes, so different slices and hashes. Slice
    /// substitution matches none of them; only the file table can.
    fn restage(h: &mut Home, slice_size: &str) -> i64 {
        let unit_id: i64 = h
            .conn
            .query_row("SELECT id FROM units WHERE name = ?1", params![UNIT], |r| {
                r.get(0)
            })
            .unwrap();
        crate::staging::clean::clean_staging(
            &h.conn,
            &h.config,
            true,
            crate::staging::clean::CleanScope::UnitVersion {
                unit_id,
                version: 1,
            },
        )
        .unwrap();
        h.config.defaults.slice_size = slice_size.to_string();
        let snapshot_id: i64 = h
            .conn
            .query_row(
                "SELECT id FROM snapshots WHERE unit_id = ?1 AND version = 1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        crate::staging::stage_create_admitting(
            &h.conn,
            &h.paths,
            &h.config,
            snapshot_id,
            true,
            crate::staging::Admission::Restage,
            None,
            &mut std::io::sink(),
        )
        .unwrap_or_else(|e| panic!("stage create alpha --version 1: {e}"))
    }

    /// Version 1 staged at 256K and written to A, then staged again at 192K
    /// and written to B. Returns the home and the two stage sets.
    fn two_stagings() -> (Home, i64, i64) {
        two_stagings_of(&tree())
    }

    pub(crate) fn two_stagings_of(items: &[Item]) -> (Home, i64, i64) {
        two_stagings_on(items, A, B)
    }

    /// [`two_stagings_of`], the first staging written to volume `a` and the
    /// second to `b`.
    pub(crate) fn two_stagings_on(items: &[Item], a: &str, b: &str) -> (Home, i64, i64) {
        let mut h = Home::new("256K", None, 2);
        h.unit(TENANT, UNIT, items);
        h.stage(UNIT);
        h.volume(a);
        h.volume(b);
        h.write(a);
        let one = h.stage_set(UNIT, 1);
        let two = restage(&mut h, "192K");
        assert_ne!(one, two, "a second stage set");
        h.write(b);
        assert_ne!(
            h.num_slices(UNIT),
            slices_of(&h, one),
            "different slicing: {} and {}",
            h.num_slices(UNIT),
            slices_of(&h, one)
        );
        (h, one, two)
    }

    fn slices_of(h: &Home, set: i64) -> i64 {
        h.conn
            .query_row(
                "SELECT COUNT(*) FROM stage_slices WHERE stage_set_id = ?1",
                params![set],
                |r| r.get(0),
            )
            .unwrap()
    }

    // ── a damaged slice is read from another copy ──────────────────────

    /// THE acceptance test of the slice half: two copies, a different slice
    /// bad on each, `restore unit` comes back whole with ONE cartridge swap:
    /// the operator is asked once, for the copy that holds the slice the
    /// first could not give, and that cartridge then serves the rest. Plain
    /// and compressed (each slice compressed alone) alike.
    #[test]
    fn two_copies_with_different_bad_slices_restore_whole_with_one_swap() {
        for compression in [None, Some("zstd")] {
            let mut h = copies("256K", compression, &[A, B]);
            let slices = h.num_slices(UNIT);
            // A is bad at slice 3; B at slice 2, which A gives whole, so B's
            // damage is never reached.
            damage(&mut h, A, 3, 0);
            damage(&mut h, B, 2, 0);
            let mut bay = h.bay(A, &[Reply::Load(B)]);
            let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
            let report = r.unwrap_or_else(|e| panic!("compression={compression:?}: {e}"));
            assert_restored(&h, UNIT, dest.path(), &[]);

            assert_eq!(
                bay.asked_labels(),
                [B],
                "compression={compression:?}: one swap prompt"
            );
            assert!(
                bay.asked[0].1.contains("Slice 3") && bay.asked[0].1.contains("checksum mismatch"),
                "the prompt names the slice and why: {:?}",
                bay.asked
            );
            assert_eq!(report.substitutions.len(), 1);
            let sub = &report.substitutions[0];
            assert_eq!(
                (
                    sub.slice_number,
                    sub.supplied_by.as_str(),
                    sub.damaged_on.as_str()
                ),
                (3, B, A)
            );
            assert!(report.filled.is_empty());

            // Two cartridges were in the drive, so two contacts, each closed.
            let contacts = contacts(&h);
            assert_eq!(contacts.len(), 2, "{contacts:?}");
            assert_eq!((contacts[0].0.as_str(), contacts[0].1.as_str()), (A, "ok"));
            assert_eq!((contacts[1].0.as_str(), contacts[1].1.as_str()), (B, "ok"));
            assert!(
                detail(&contacts[0]).contains("slice 3 damaged here"),
                "{contacts:?}"
            );
            assert!(
                detail(&contacts[1]).contains("supplied slice 3"),
                "{contacts:?}"
            );
            // And the restore is one record, under the first contact.
            let rows = crate::volume::restore_record::rows(&h.conn).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].outcome, "ok");
            assert_eq!(rows[0].volume_label.as_deref(), Some(A));
            assert_eq!(rows[0].slices_read, Some(slices));
        }
    }

    /// Issue #650 D5 (ADR-0012 item 345): every contact takes its
    /// "contact-open" and "health-sweep" phases, a cartridge swapped in
    /// mid-restore too, which took the sweep's and not the open's.
    #[test]
    fn a_swapped_in_cartridge_takes_its_open_and_sweep_phases() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 0);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let ((r, _dest), started) = crate::progress::phases_started_in(|| {
            restore_unit(&h, A, &RestoreOptions::default(), &mut bay)
        });
        r.expect("positive control: the restore comes back whole");
        assert_eq!(contacts(&h).len(), 2, "positive control: two contacts");
        let n = |p: &str| started.iter().filter(|s| *s == p).count();
        assert_eq!(
            (n("contact-open"), n("health-sweep")),
            (2, 2),
            "one of each per cartridge: {started:?}"
        );
    }

    /// And the rule that keeps swaps few: A is bad at slice 2 and B at slice 4,
    /// so the cartridge asked for at slice 2 (B) is bad at 4 and A is asked for
    /// again: two swaps for two bad slices, never one per slice read.
    #[test]
    fn each_bad_slice_run_costs_one_swap_and_a_cartridge_is_kept_while_it_serves() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 2, 1);
        damage(&mut h, B, 4, 0);
        let mut bay = h.bay(A, &[Reply::Load(B), Reply::Load(A)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap();
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [B, A]);
        assert_eq!(
            report
                .substitutions
                .iter()
                .map(|s| (s.slice_number, s.supplied_by.as_str()))
                .collect::<Vec<_>>(),
            vec![(2, B), (4, A)]
        );
        // Slices 2 and 3 came from B though only 2 was bad on A: B stayed in
        // the drive while it served, and A's slice 3 was never asked for.
        assert_eq!(contacts(&h).len(), 3);

        // Consecutive bad slices on the first cartridge are ONE swap.
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 2, 0);
        damage(&mut h, A, 3, 0);
        damage(&mut h, A, 4, 0);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.unwrap();
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(
            bay.asked_labels(),
            [B],
            "three bad slices in a row, one swap"
        );
    }

    /// A slice damaged in a DIFFERENT chunk on each copy is whole from the two
    /// together: A gives chunks up to its bad one, B carries on and gives
    /// everything A could not, then A is asked for again for what lies past B's
    /// bad chunk, because the bytes already delivered are the same bytes on
    /// every copy.
    #[test]
    fn a_slice_bad_in_different_chunks_on_each_copy_is_whole_from_both() {
        let mut h = copies("256K", None, &[A, B]);
        // A slice of at least three chunks, the first and the third bad on
        // the two copies.
        let (size, _) = slice_sizes(&h, h.stage_set(UNIT, 1), 2);
        assert!(size as u64 > 2 * CHUNK, "slice 2 holds {size} bytes");
        damage(&mut h, A, 2, 0);
        damage(&mut h, B, 2, 2);
        let mut bay = h.bay(A, &[Reply::Load(B), Reply::Load(A)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [B, A]);
    }

    /// No terminal, no swap: the read refuses by name, listing the volumes that
    /// hold the slice, and asks nothing. What was restored before stays.
    #[test]
    fn without_a_terminal_the_restore_refuses_by_name_and_lists_the_holders() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 0);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        bay.attended = false;
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.unwrap_err().to_string();
        assert!(err.contains("slice 3"), "{err}");
        assert!(err.contains(&format!("\"{UNIT}\"")), "{err}");
        assert!(err.contains(B), "the holder is named: {err}");
        assert!(err.contains("swaps no cartridge"), "{err}");
        assert!(err.contains(&format!("--from {B}")), "{err}");
        assert!(
            err.contains("checksum mismatch"),
            "the cause is named: {err}"
        );
        assert!(bay.asked.is_empty(), "nobody was asked");
        assert_eq!(bay.releases, 0, "the drive was left alone");
        assert!(
            !dest.path().join(SCRATCH_NAME).exists(),
            "no decrypted slice is left behind"
        );
        let rows = crate::volume::restore_record::rows(&h.conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].outcome, "failed");
        assert!(rows[0]
            .error
            .as_deref()
            .unwrap()
            .contains("swaps no cartridge"));
    }

    /// #585: a restore that fails inside the reader still ran tar over the
    /// slices before it, so its `restores` row carries tar's last run (argv
    /// and exit), as `RestoreTrace`'s contract says, and not NULLs that read
    /// as "tar never ran".
    #[test]
    fn a_restore_that_fails_inside_the_reader_still_records_tars_last_run() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 0);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        bay.attended = false;
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.unwrap_err().to_string();
        assert!(err.contains("swaps no cartridge"), "{err}");
        let rows = crate::volume::restore_record::rows(&h.conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].outcome, "failed");
        assert!(
            rows[0]
                .tar_argv
                .as_deref()
                .is_some_and(|a| a.contains("--extract")),
            "tar ran over slices 1 and 2: {:?}",
            rows[0].tar_argv
        );
        assert_eq!(rows[0].tar_exit_code, Some(0), "tar's own exit is recorded");
        assert!(
            rows[0].tar_version.is_some(),
            "tar's version is read once it has run"
        );
    }

    /// The operator declines the swap: the slice is read from the cartridge in
    /// the drive with a hole where its chunk fails to authenticate. The
    /// restore names exactly the files the hole touches and fails; every
    /// other file is whole, and the files it names are not written at all.
    #[test]
    fn a_declined_swap_leaves_a_hole_and_the_restore_names_the_damaged_files() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 0);
        let mut bay = h.bay(A, &[Reply::Skip]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.expect_err("a hole nobody fills").to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(err.contains(&format!("slice 3 on {A}")), "{err}");
        assert!(
            err.contains("unproven"),
            "a slice with holes is said to be unproven as well: {err}"
        );
        let lost = lost_paths(&err);
        let set = h.stage_set(UNIT, 1);
        assert_eq!(
            lost,
            lost_in_chunk(&h, set, SLICE_256K, 3, 0),
            "exactly the members the hole touches: {err}"
        );
        assert!(
            lost.len() < h.rows(UNIT).len() / 2,
            "a chunk costs some files, not all: {lost:?}"
        );
        assert_all_but(&h, dest.path(), &lost);
        // The one swap was offered, and the cartridge never left.
        assert_eq!(bay.asked_labels(), [B]);
        let contacts = contacts(&h);
        assert_eq!(
            contacts.last().unwrap().0,
            A,
            "the first cartridge came back: {contacts:?}"
        );
    }

    /// #594 C-3, item 298: the memory warning covers the slices the repair
    /// reads from another staging as well as the restoring staging's own: it
    /// is said before the fill reads that copy, in the same words.
    #[test]
    fn the_repair_warns_about_memory_before_it_reads_another_staging() {
        let (mut h, one, _two) = two_stagings();
        damage_in(&mut h, A, one, 3, 1);
        crate::staging::jobs::MEMORY_OVERRIDE.with(|m| m.set(Some(100 * 1024)));
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let ((r, _dest), heard) = crate::progress::heard::during(|| {
            restore_unit(&h, A, &RestoreOptions::default(), &mut bay)
        });
        crate::staging::jobs::MEMORY_OVERRIDE.with(|m| m.set(None));
        r.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            heard.count("holds up to").0,
            2,
            "one warning for the restoring staging, one for the copy the fill reads: {:?}",
            heard.stderr
        );
    }

    /// #594 4-5, item 278: a restore that ends INCOMPLETE restored files with
    /// numeric owners all the same, so its error carries the id map that names
    /// them, as a restore that succeeds shows it.
    #[test]
    fn an_incomplete_restore_still_shows_the_id_map() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 0);
        let mut bay = h.bay(A, &[Reply::Skip]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.expect_err("a hole nobody fills").to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(
            err.contains("owners are restored by number"),
            "the map is shown: {err}"
        );
        assert!(
            err.lines().any(|l| l.starts_with("  user ")),
            "a user row: {err}"
        );
    }

    /// #594 4-10: the INCOMPLETE text's remedy names only what tapectl has.
    /// tapectl's restore writes no list file and no command takes a list of
    /// paths, so "give the list to another copy" was advice with nothing
    /// behind it; the one way through is `restore file` for each path.
    #[test]
    fn the_incomplete_remedy_names_a_command_tapectl_has() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 0);
        let mut bay = h.bay(A, &[Reply::Skip]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.expect_err("a hole nobody fills").to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(!err.contains("Give the list"), "{err}");
        assert!(
            err.contains("tapectl restore file alpha <path> --from <volume> --version 1"),
            "{err}"
        );
        assert!(err.contains("tapectl catalog locate alpha"), "{err}");
    }

    /// A slice bad in the SAME chunk on every copy cannot be had whole: after
    /// every copy has been tried, the chunk is a hole, the files it fell in are
    /// named, and the restore fails.
    #[test]
    fn a_chunk_bad_on_every_copy_is_a_hole_after_every_copy_was_tried() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 1);
        damage(&mut h, B, 3, 1);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.unwrap_err().to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(err.contains("slice 3"), "{err}");
        assert_eq!(
            bay.asked_labels(),
            [B],
            "the only other copy was tried once"
        );
        let lost = lost_paths(&err);
        assert_eq!(
            lost,
            lost_in_chunk(&h, h.stage_set(UNIT, 1), SLICE_256K, 3, 1),
            "{err}"
        );
        assert_all_but(&h, dest.path(), &lost);
    }

    /// The acceptance test of the chunk half, with real tar and real age and
    /// no other copy: one corrupted byte inside a slice costs only the files
    /// that touch its 64 KiB chunk. The restore names them, fails, and
    /// nothing unauthenticated is written: the files that are not named are
    /// byte for byte whole, and the damaged ones are not in the destination.
    #[test]
    fn a_single_corrupted_byte_costs_only_the_files_in_its_chunk() {
        for compression in [None, Some("zstd")] {
            let mut h = copies("256K", compression, &[A]);
            damage(&mut h, A, 2, 1);
            let mut bay = h.bay(A, &[]);
            let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
            let err = r.unwrap_err().to_string();
            assert!(err.contains("INCOMPLETE"), "{err}");
            let lost = lost_paths(&err);
            assert!(!lost.is_empty(), "{err}");
            let slice_two = members_of_slice(&h, h.stage_set(UNIT, 1), 2);
            assert!(lost.is_subset(&slice_two), "only slice 2's: {lost:?}");
            if compression.is_none() {
                assert!(
                    lost.len() <= 3,
                    "one 64 KiB chunk of 30 KB files costs a few files: {lost:?}"
                );
                assert_eq!(
                    lost,
                    lost_in_chunk(&h, h.stage_set(UNIT, 1), SLICE_256K, 2, 1),
                    "{err}"
                );
            } else {
                // Nothing after a bad chunk of a compressed slice decodes: the
                // files from the chunk to the slice's end are left out.
                let from = lost_in_chunk(&h, h.stage_set(UNIT, 1), SLICE_256K, 2, 1);
                assert!(from.is_subset(&lost), "{lost:?} holds {from:?}");
                // A suffix of the slice's members in stream order: the frame
                // decodes in blocks, so what lies before the bad block is
                // whole and nothing after it decodes.
                let order: Vec<String> = h
                    .rows(UNIT)
                    .into_iter()
                    .filter(|r| r.slice == 2)
                    .map(|r| r.path)
                    .collect();
                let first = order.iter().position(|p| lost.contains(p)).unwrap();
                assert!(
                    order[first..].iter().all(|p| lost.contains(p)),
                    "{lost:?} is not a suffix of {order:?}"
                );
            }
            assert_all_but(&h, dest.path(), &lost);
            let rows = crate::volume::restore_record::rows(&h.conn).unwrap();
            assert_eq!(rows[0].outcome, "failed");
            assert!(rows[0].error.as_deref().unwrap().contains("INCOMPLETE"));
            assert!(
                !dest.path().join(SCRATCH_NAME).exists(),
                "no scratch directory is left"
            );
        }
    }

    // ── what proves a slice whole (the second review's finding) ────────
    //
    // An age chunk's tag proves it was encrypted under some key the tenant's
    // identity unwraps; any other age file to that tenant authenticates in
    // full. These tests put such a file where the catalog expects a slice.

    /// THE finding: a different age file at the right position, of the right
    /// length, authenticates in full and does not hash. It is not the slice:
    /// it is dropped, the slice is read from the other copy, and the restore
    /// is whole with the substitution said.
    #[test]
    fn a_wrong_age_file_at_the_right_position_is_replaced_from_another_copy() {
        let mut h = replaceable_copies(&[A, B]);
        let set = h.stage_set(UNIT, 1);
        let (size, _) = slice_sizes(&h, set, 3);
        replace_slice(&mut h, A, set, 3, &unlike(size, 4242));
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [B]);
        assert!(
            bay.asked[0].1.contains("Slice 3") && bay.asked[0].1.contains("checksum mismatch"),
            "{:?}",
            bay.asked
        );
        assert_eq!(report.substitutions.len(), 1, "{report:?}");
        let sub = &report.substitutions[0];
        assert_eq!(
            (
                sub.slice_number,
                sub.supplied_by.as_str(),
                sub.damaged_on.as_str()
            ),
            (3, B, A)
        );
        assert!(report.filled.is_empty());
    }

    /// The same finding with a file that is nearly the slice: its plaintext
    /// is the slice's with one byte of a file's data changed. The wrong byte
    /// is never fed to tar (the slice is dropped for the copy that proves
    /// out), so the restored file is the archived one.
    #[test]
    fn a_plaintext_one_byte_off_is_replaced_from_another_copy_and_never_reaches_tar() {
        let mut h = replaceable_copies(&[A, B]);
        let set = h.stage_set(UNIT, 1);
        let plain = plain_at(&h, A, set, 3);
        let (path, at) = byte_in_a_member(&h, set, 3);
        replace_slice(&mut h, A, set, 3, &one_byte_off(&plain, at));
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(
            fs::read(dest.path().join(&path)).unwrap(),
            fs::read(h.source(UNIT).join(&path)).unwrap(),
            "{path} is the archived file, not the one a byte off"
        );
        assert_eq!(bay.asked_labels(), [B]);
        assert_eq!(report.substitutions.len(), 1, "{report:?}");
        assert_eq!(report.substitutions[0].slice_number, 3);
    }

    /// A byte inside the data of a 30,000-byte member that begins in slice
    /// `n` of `set`: its path and its offset in the slice's cut. The last
    /// block of the member's data is 304 bytes of it and then padding, so ten
    /// bytes into it is the file's own.
    fn byte_in_a_member(h: &Home, set: i64, n: u64) -> (String, usize) {
        let rows = stage_files::load(&h.conn, set).unwrap();
        let begins = filetable::slice_start(&rows, SLICE_256K, n).unwrap();
        let row = rows
            .iter()
            .filter(|r| r.slice == n && r.size == 30_000)
            .nth(1)
            .expect("a member of 30,000 bytes in the slice");
        (row.path.clone(), (row.end - 512 + 10 - begins) as usize)
    }

    /// Where the recorded plaintext checksum cannot say, a copy that hashes
    /// as the catalog recorded is the slice: the first copy's age file
    /// authenticates in full and is a byte off, nothing proves it wrong, and
    /// the other copy's ciphertext does prove itself.
    #[test]
    fn an_unproven_slice_gives_way_to_a_copy_that_hashes_as_recorded() {
        let mut h = replaceable_copies(&[A, B]);
        let set = h.stage_set(UNIT, 1);
        forget_plain_sha(&h, set, 3);
        let plain = plain_at(&h, A, set, 3);
        let (_, at) = byte_in_a_member(&h, set, 3);
        replace_slice(&mut h, A, set, 3, &one_byte_off(&plain, at));
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [B]);
        assert_eq!(
            report
                .substitutions
                .iter()
                .map(|s| (s.slice_number, s.supplied_by.as_str()))
                .collect::<Vec<_>>(),
            vec![(3, B)]
        );
    }

    /// The mirror of the acceptance test for slices bad in different chunks
    /// (A bad late, B bad early): the two together are whole and proven by
    /// the slice's plaintext checksum, and the operator is asked for B once.
    /// A slice is always held in memory, so nothing is ever left "unproven"
    /// for want of a copy to hash it, and nobody is sent back to A.
    #[test]
    fn a_slice_bad_late_on_the_first_copy_and_early_on_the_second_is_proven_by_its_plaintext() {
        let mut h = copies("256K", None, &[A, B]);
        let (size, _) = slice_sizes(&h, h.stage_set(UNIT, 1), 2);
        assert!(size as u64 > 2 * CHUNK, "slice 2 holds {size} bytes");
        damage(&mut h, A, 2, 2);
        damage(&mut h, B, 2, 0);
        let mut bay = h.bay(A, &[Reply::Load(B), Reply::Load(A)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [B]);
        assert!(
            !contacts(&h)
                .iter()
                .any(|c| detail(c).contains("slice 2 unproven")),
            "{:?}",
            contacts(&h)
        );
    }

    /// With no other copy: the wrong file is no use, so the slice is a hole
    /// from end to end, the restore says why in the words of the finding,
    /// and the files that were not in that slice are whole. Not a byte of the
    /// wrong file is anywhere in what came back, and the restore is never a
    /// success.
    #[test]
    fn a_wrong_age_file_on_the_only_copy_is_a_whole_slice_of_hole() {
        let mut h = replaceable_copies(&[A]);
        let set = h.stage_set(UNIT, 1);
        let (size, _) = slice_sizes(&h, set, 3);
        let wrong = unlike(size, 4242);
        replace_slice(&mut h, A, set, 3, &wrong);
        let mut bay = h.bay(A, &[]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.expect_err("a wrong file is no slice").to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(err.contains(&format!("slice 3 on {A}")), "{err}");
        assert!(
            err.contains("does not match the checksum recorded for the slice"),
            "{err}"
        );
        assert!(err.contains("unproven"), "{err}");
        let lost = lost_paths(&err);
        assert_eq!(
            lost,
            members_of_slice(&h, set, 3),
            "every member of slice 3: {err}"
        );
        assert_all_but(&h, dest.path(), &lost);
        // Not a byte of the wrong file is anywhere in what came back: sample
        // 64-byte runs of it and look for each.
        let samples: Vec<&[u8]> = (0..8)
            .map(|k| &wrong[k * (wrong.len() / 9)..][..64])
            .collect();
        let mut looked = 0;
        for (path, _) in listing(dest.path()) {
            let Ok(got) = fs::read(dest.path().join(&path)) else {
                continue;
            };
            looked += got.len();
            for sample in &samples {
                assert!(
                    !got.windows(64).any(|w| w == *sample),
                    "{path} carries bytes of the wrong file"
                );
            }
        }
        assert!(looked > 0, "positive control: files were searched");
    }

    /// The only copy of a slice that is a byte off: with the plaintext
    /// checksum recorded it is not the slice, and the slice is a hole from
    /// end to end (every member left out, though only one is wrong). With no
    /// checksum recorded it is unproven, delivered in full, and the files in
    /// it decide, each by its own recorded sha256: only the one a byte off is
    /// left out.
    #[test]
    fn a_slice_one_byte_off_on_the_only_copy_is_judged_by_its_checksum_or_by_its_files() {
        for recorded in [true, false] {
            let mut h = replaceable_copies(&[A]);
            let set = h.stage_set(UNIT, 1);
            let plain = plain_at(&h, A, set, 3);
            let (path, at) = byte_in_a_member(&h, set, 3);
            replace_slice(&mut h, A, set, 3, &one_byte_off(&plain, at));
            if !recorded {
                forget_plain_sha(&h, set, 3);
            }
            let mut bay = h.bay(A, &[]);
            let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
            let err = r
                .expect_err(&format!("recorded={recorded}: not the slice"))
                .to_string();
            assert!(
                err.contains(&format!("slice 3 on {A}")),
                "recorded={recorded}: {err}"
            );
            assert!(err.contains("unproven"), "recorded={recorded}: {err}");
            let lost = lost_paths(&err);
            if recorded {
                assert!(
                    err.contains("does not match the checksum recorded for the slice"),
                    "{err}"
                );
                assert_eq!(lost, members_of_slice(&h, set, 3), "{err}");
            } else {
                assert_eq!(
                    lost,
                    BTreeSet::from([path.clone()]),
                    "only the member a byte off: {err}"
                );
            }
            assert_all_but(&h, dest.path(), &lost);
        }
    }

    /// The other side of the same check: a different age file whose
    /// PLAINTEXT is the slice (re-encrypted: other key, header, nonce, so the
    /// ciphertext hash is not the recorded one) IS the slice, because the
    /// recorded plaintext checksum says so. Nothing is unproven, nobody is
    /// asked for another cartridge, and the restore is whole. The same slice
    /// with no plaintext checksum recorded (a catalog that never had one) is
    /// unproven (still restored, since every file in it checks out) and the
    /// cartridge's record says so.
    #[test]
    fn a_reencrypted_slice_is_whole_by_its_plaintext_checksum_and_unproven_without_one() {
        for recorded in [true, false] {
            let mut h = replaceable_copies(&[A]);
            let set = h.stage_set(UNIT, 1);
            let plain = plain_at(&h, A, set, 3);
            replace_slice(&mut h, A, set, 3, &plain);
            if !recorded {
                forget_plain_sha(&h, set, 3);
            }
            let mut bay = h.bay(A, &[]);
            let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
            let report = r.unwrap_or_else(|e| panic!("recorded={recorded}: {e}"));
            assert_restored(&h, UNIT, dest.path(), &[]);
            assert!(report.substitutions.is_empty(), "{report:?}");
            let said = detail(&contacts(&h)[0]).to_string();
            assert_eq!(
                said.contains("slice 3 unproven"),
                !recorded,
                "recorded={recorded}: {said}"
            );
        }
    }

    /// One slice is one age file. Copy A is good for slice 2's first two
    /// chunks and bad after; copy B is a clean, complete age file of the same
    /// plaintext, but another file, with its own header and nonce. Its
    /// chunks authenticate under its own key and prove nothing about the part
    /// A gave, so they are never mixed into the same slice: the restore
    /// refuses, by name.
    #[test]
    fn chunks_of_two_age_files_are_never_mixed_into_one_slice() {
        let mut h = replaceable_copies(&[A, B]);
        let set = h.stage_set(UNIT, 1);
        let (size, _) = slice_sizes(&h, set, 2);
        assert!(size as u64 > 2 * CHUNK, "slice 2 holds {size} bytes");
        damage(&mut h, A, 2, 2);
        let plain = plain_at(&h, B, set, 2);
        replace_slice(&mut h, B, set, 2, &plain);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.expect_err("mixed chunks must be refused").to_string();
        assert!(err.contains("slice 2"), "{err}");
        assert!(
            err.contains("different age file") && err.contains("never mixed"),
            "{err}"
        );
        assert_eq!(bay.asked_labels(), [B]);
        assert!(
            !dest.path().join(SCRATCH_NAME).exists(),
            "no decrypted slice is left behind"
        );
    }

    /// A wrong cartridge in the drive when the right one is asked for is
    /// refused by the identity check (File 0 names another volume) and the
    /// operator is asked again, naming the cartridge; and a substitute whose
    /// File 0 requires a feature this tapectl does not know is refused by the
    /// same text `restore raw` gives (#476).
    #[test]
    fn a_substitute_must_pass_the_identity_check_too() {
        let mut h = copies("256K", None, &[A, B]);
        // B requires a feature nobody has.
        let old = h.tapes[B].files[0].clone();
        h.tapes.get_mut(B).unwrap().files[0] = crate::volume::format::rewrite_file0(
            &old,
            "\nrequires = [\"mlkem768x25519\"]\n",
            "\nrequires = [\"unknown-feature\"]\n",
        );
        damage(&mut h, A, 3, 0);
        // Enter without changing anything leaves A in the drive: wrong tape;
        // then B is loaded: refused for its requires; then give up.
        let mut bay = h.bay(A, &[Reply::Enter, Reply::Load(B), Reply::Stop]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.unwrap_err().to_string();
        assert!(err.contains("stopped at the operator's request"), "{err}");
        assert_eq!(
            bay.asked_labels(),
            [B, B, B],
            "asked again after each refusal"
        );
        // Every refused arrival is a contact, closed failed.
        let contacts = contacts(&h);
        let failed: Vec<_> = contacts.iter().filter(|c| c.1 == "failed").collect();
        assert_eq!(failed.len(), 2, "{contacts:?}");
        assert!(detail(failed[0]).contains("wrong tape"), "{contacts:?}");
        assert!(
            detail(failed[1]).contains("unknown-feature"),
            "{contacts:?}"
        );
    }

    // ── item 102: a lost file is filled from another copy of the same version ──

    /// THE acceptance test of item 102: the only copy of a stage set is
    /// damaged where no slice of it can be had, and the lost files come whole
    /// from the other staging of the same version, asked for by label and
    /// serial, verified against the recorded checksums; and the restore is
    /// whole.
    #[test]
    fn files_lost_to_a_damaged_slice_are_filled_from_another_staging_of_the_version() {
        let (mut h, one, _two) = two_stagings();
        damage_in(&mut h, A, one, 3, 1);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [B]);
        assert!(
            bay.asked[0].1.contains("damaged or missing")
                && bay.asked[0].1.contains("the same files"),
            "{:?}",
            bay.asked
        );
        let hole = lost_in_chunk(&h, one, SLICE_256K, 3, 1);
        assert_eq!(
            report
                .filled
                .iter()
                .map(|(p, _)| p.clone())
                .collect::<BTreeSet<_>>(),
            hole,
            "exactly what the hole cost is filled"
        );
        for (path, from) in &report.filled {
            assert!(
                from.starts_with(B) && from.contains("sha256 matches"),
                "{path}: {from}"
            );
        }
        // A's slices had no other copy, so none was substituted.
        assert!(report.substitutions.is_empty());
        let contacts = contacts(&h);
        assert_eq!(contacts.len(), 2, "{contacts:?}");
        assert!(
            detail(&contacts[1]).contains("supplied"),
            "the copy's contact says what it supplied: {contacts:?}"
        );
        // And nothing of the fill is left behind.
        assert!(!dest.path().join(SCRATCH_NAME).exists());
    }

    /// Q55 (ADR-0012 item 352, read with item 301 and item 347 Q16): under
    /// `--no-file-check` a tar run tapectl closed itself at a damaged slice
    /// is not tar failing: its lost member is in the lost list, which the
    /// repair fills and checks. The restore of the test above is whole.
    #[test]
    fn a_run_cut_at_a_damaged_slice_does_not_fail_a_no_file_check_restore() {
        // One member of three slices: a hole in its middle cuts tar's run.
        let mut items = files("alpha", 3, 30_000, 1);
        items.push(Item::file("big.bin", unlike(700_000, 55)));
        let (mut h, one, _two) = two_stagings_of(&items);
        let big = stage_files::load(&h.conn, one)
            .unwrap()
            .into_iter()
            .find(|r| r.path == "big.bin")
            .expect("the long member");
        assert!(
            big.last_slice(SLICE_256K) >= big.slice + 2,
            "premise: it spans a slice before and after its middle one"
        );
        damage_in(&mut h, A, one, big.slice as i64 + 1, 1);
        let skip = RestoreOptions {
            no_file_check: true,
            ..RestoreOptions::default()
        };
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &skip, &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert!(
            report.filled.iter().any(|(p, _)| p == "big.bin"),
            "the repair filled the member the cut run lost: {:?}",
            report.filled
        );

        // Positive control: on an undamaged tape, a tar that fails on its own
        // (no run of it cut by tapectl) still ends the restore INCOMPLETE.
        let (mut h, _one, _two) = two_stagings_of(&items);
        let dir = TempDir::new().unwrap();
        let tar = crate::tar::stand_in(
            dir.path(),
            "complaining-tar",
            &format!(
                "{} \"$@\"\necho 'tar: something went wrong' >&2\nexit 2",
                h.config.tar.binary
            ),
        );
        h.config.tar.binary = tar.to_string_lossy().into_owned();
        let mut bay = h.bay(A, &[]);
        let (r, _dest) = restore_unit(&h, A, &skip, &mut bay);
        let err = r.expect_err("a tar that fails is INCOMPLETE").to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(err.contains("tar exited 2"), "{err}");
    }

    /// Q55's limit: a run tapectl cut forgives only the status the cut makes.
    /// A run in which tar had already failed for another reason (it says so
    /// on stderr) before the cut is still tar failing, and a
    /// `--no-file-check` restore still ends INCOMPLETE.
    #[test]
    fn a_cut_run_that_failed_for_another_reason_still_fails_a_no_file_check_restore() {
        let mut items = files("alpha", 3, 30_000, 1);
        items.push(Item::file("big.bin", unlike(700_000, 55)));
        let (mut h, one, _two) = two_stagings_of(&items);
        let big = stage_files::load(&h.conn, one)
            .unwrap()
            .into_iter()
            .find(|r| r.path == "big.bin")
            .expect("the long member");
        damage_in(&mut h, A, one, big.slice as i64 + 1, 1);
        // The real tar, which also says something of its own first: the same
        // run that is cut later.
        let dir = TempDir::new().unwrap();
        let tar = crate::tar::stand_in(
            dir.path(),
            "failing-then-cut-tar",
            &format!(
                "echo 'tar: alpha-01.bin: Cannot open: Permission denied' >&2\n{} \"$@\"",
                h.config.tar.binary
            ),
        );
        h.config.tar.binary = tar.to_string_lossy().into_owned();
        let skip = RestoreOptions {
            no_file_check: true,
            ..RestoreOptions::default()
        };
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, _dest) = restore_unit(&h, A, &skip, &mut bay);
        let err = r
            .expect_err("tar failed for its own reason before the cut")
            .to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(err.contains("Permission denied"), "{err}");
    }

    /// Only the slices that hold the lost files are read from the other
    /// staging: its own file table says which, and there is no catalogue
    /// slice to read. (The old "asks nobody" half, a fill from the cartridge
    /// already in the drive, cannot be made through the real commands: a
    /// sealed volume takes no second write, and `stage create --version`
    /// refuses a re-stage while the first stage set has live slices, so two
    /// stagings of one version never share a cartridge.)
    #[test]
    fn a_fill_reads_only_the_slices_of_the_other_staging_that_hold_the_files() {
        let (mut h, one, two) = two_stagings();
        damage_in(&mut h, A, one, 3, 1);
        let (mut bay, fakes) = fake_bay(&h, A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [B]);
        assert!(!report.filled.is_empty(), "{report:?}");
        let total = slices_of(&h, two);
        let first_slice = h.position_in(B, two, 1);
        let reads: BTreeSet<u64> = fakes[B]
            .ops()
            .iter()
            .filter_map(|op| match op {
                Op::Read(n) if (*n as usize) >= first_slice => {
                    Some((*n as usize - first_slice) as u64 + 1)
                }
                _ => None,
            })
            .filter(|n| *n as i64 <= total)
            .collect();
        // The slices of the second stage set that hold the lost files, by
        // ITS table and ITS slice size, and no others.
        let rows = stage_files::load(&h.conn, two).unwrap();
        let lost: Vec<&str> = report.filled.iter().map(|(p, _)| p.as_str()).collect();
        let wanted: BTreeSet<u64> =
            filetable::slices_of(filetable::select(&rows, &lost), 192 * 1024);
        assert_eq!(reads, wanted, "the other staging's slices read");
        assert!(
            (reads.len() as i64) < total,
            "positive control: only some of the other staging's {total} slices are read: {reads:?}"
        );
    }

    /// A file whose only other copy has different bytes than the version
    /// recorded is reported, not written: the checksum is the arbiter. The
    /// two stagings of one version cannot disagree through `stage create`
    /// (it refuses a re-stage whose hashes differ from the snapshot's), so
    /// the disagreement is made in the catalog: the restoring stage set's
    /// table records another sha256 for two files than the other staging's
    /// bytes have.
    #[test]
    fn a_copy_that_does_not_match_the_recorded_checksum_is_refused_and_said() {
        let (h, one, _two) = two_stagings();
        let unit_id: i64 = h
            .conn
            .query_row("SELECT id FROM units WHERE name = ?1", params![UNIT], |r| {
                r.get(0)
            })
            .unwrap();
        let tampered = ["alpha-03.bin", "alpha-07.bin"];
        for path in tampered {
            let changed = h
                .conn
                .execute(
                    "UPDATE stage_files SET sha256 = zeroblob(32)
                      WHERE stage_set_id = ?1
                        AND path_id = (SELECT id FROM paths WHERE unit_id = ?2 AND path = ?3)",
                    params![one, unit_id, path],
                )
                .unwrap();
            assert_eq!(changed, 1, "{path} is in the table");
        }
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.unwrap_err().to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(
            err.contains("does not match the version's recorded checksum"),
            "{err}"
        );
        assert!(err.contains("not kept"), "{err}");
        let lost = lost_paths(&err);
        assert_eq!(
            lost,
            tampered
                .iter()
                .map(|p| p.to_string())
                .collect::<BTreeSet<_>>(),
            "{err}"
        );
        // The other copy was asked for and read: its files are not written.
        assert_eq!(bay.asked_labels(), [B]);
        assert_all_but(&h, dest.path(), &lost);
        assert!(
            h.source(UNIT).join("alpha-03.bin").exists()
                && !dest.path().join("alpha-03.bin").exists(),
            "the refused copy was not written"
        );
    }

    /// R6 (ADR-0012 item 347 Q22): the repair tries every holder of a copy,
    /// in order, before it gives that copy up. Version 1 staged at 256K and
    /// written to A, staged again at 192K and written to B and C: the
    /// operator goes on without the first holder asked for, and the second
    /// is asked for and fills the files.
    #[test]
    fn a_declined_holder_leads_to_the_copys_next_holder() {
        let mut h = Home::new("256K", None, 3);
        h.unit(TENANT, UNIT, &tree());
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.volume(C);
        h.write(A);
        let one = h.stage_set(UNIT, 1);
        let two = restage(&mut h, "192K");
        assert_ne!(one, two, "a second stage set");
        h.write(B);
        h.write(C);
        let holders: Vec<String> = h
            .conn
            .prepare(
                "SELECT DISTINCT v.label FROM writes w JOIN volumes v ON v.id = w.volume_id
                 WHERE w.stage_set_id = ?1 ORDER BY v.label",
            )
            .unwrap()
            .query_map(params![two], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            holders,
            [B, C],
            "premise: the second staging has two holders"
        );
        damage_in(&mut h, A, one, 3, 1);
        let mut bay = h.bay(A, &[Reply::Skip, Reply::Load(C)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(bay.asked_labels(), [B, C]);
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert!(!report.filled.is_empty());
        for (path, from) in &report.filled {
            assert!(from.starts_with(C), "{path}: {from}");
        }
    }

    /// R13: "stop" at the fill's prompt stops the fill: version 1 has two
    /// other copies (staged again at 192K on B, at 128K on C), and the
    /// operator who stops at the first one asked for is not then asked for
    /// the other. The restore ends INCOMPLETE, naming the lost files and
    /// that it stopped at the operator's request.
    #[test]
    fn stopping_at_the_fill_prompt_asks_for_no_other_copy() {
        let mut h = Home::new("256K", None, 3);
        h.unit(TENANT, UNIT, &tree());
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.volume(C);
        h.write(A);
        let one = h.stage_set(UNIT, 1);
        let two = restage(&mut h, "192K");
        h.write(B);
        let three = restage(&mut h, "128K");
        h.write(C);
        assert!(
            one != two && two != three && one != three,
            "premise: three stagings of version 1"
        );
        damage_in(&mut h, A, one, 3, 1);
        let mut bay = h.bay(A, &[Reply::Stop, Reply::Load(B), Reply::Load(C)]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        assert_eq!(
            bay.asked.len(),
            1,
            "stop asked for no other copy: {:?}",
            bay.asked_labels()
        );
        let err = r.unwrap_err().to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(err.contains("stopped at the operator's request"), "{err}");
    }

    /// Without a person at the terminal the fill refuses by name too, listing
    /// the holders of the other staging.
    #[test]
    fn an_unattended_fill_refuses_by_name_listing_the_holders() {
        let (mut h, one, _two) = two_stagings();
        damage_in(&mut h, A, one, 3, 1);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        bay.attended = false;
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.unwrap_err().to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(err.contains(B), "the holder is named: {err}");
        assert!(err.contains("swaps no cartridge without a person"), "{err}");
        assert!(bay.asked.is_empty());
    }

    /// #584, a lost folder: the folder `sub` and its one file are in one bad
    /// chunk, so `sub` is not under the destination at all. The repair
    /// makes the folder and installs the file in it; it does not move the
    /// whole subtree in and then call the file damaged because its source
    /// is gone.
    #[test]
    fn a_lost_folder_is_made_and_its_files_installed_one_by_one() {
        let (mut h, one, _two) = two_stagings();
        let rows = stage_files::load(&h.conn, one).unwrap();
        let sub = rows.iter().find(|r| r.path == "sub").expect("the folder");
        let begins = filetable::slice_start(&rows, SLICE_256K, sub.slice).unwrap();
        let chunk = (sub.start - begins) / CHUNK;
        let slice = sub.slice;
        damage_in(&mut h, A, one, slice as i64, chunk);
        let lost = lost_in_chunk(&h, one, SLICE_256K, slice, chunk);
        assert!(
            lost.contains("sub") && lost.contains("sub/deep.txt"),
            "the folder and its file are lost: {lost:?}"
        );
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        let filled: BTreeSet<String> = report.filled.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(filled, lost, "every lost path was filled");
    }

    /// #594 4-6, item 256: "hard links are kept as links". A hard link whose
    /// member is in a bad chunk is filled from the other staging as a link to
    /// its target in the destination, not as a second file that happens to
    /// hold the same bytes.
    #[test]
    fn a_hard_link_the_repair_fills_is_a_link_to_its_restored_target() {
        use std::os::unix::fs::MetadataExt;
        let mut items = tree();
        items.push(Item::Hard(
            "alpha-zz-link.bin".into(),
            "alpha-01.bin".into(),
        ));
        let (mut h, one, _two) = two_stagings_of(&items);
        let rows = stage_files::load(&h.conn, one).unwrap();
        let link = rows
            .iter()
            .find(|r| r.path == "alpha-zz-link.bin")
            .expect("the link's row");
        assert_eq!(link.kind, Kind::HardLink);
        let begins = filetable::slice_start(&rows, SLICE_256K, link.slice).unwrap();
        let chunk = (link.start - begins) / CHUNK;
        let slice = link.slice;
        damage_in(&mut h, A, one, slice as i64, chunk);
        let lost = lost_in_chunk(&h, one, SLICE_256K, slice, chunk);
        assert!(lost.contains("alpha-zz-link.bin"), "{lost:?}");
        assert!(
            !lost.contains("alpha-01.bin"),
            "positive control: the target is restored whole by the first read: {lost:?}"
        );
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert!(
            report.filled.iter().any(|(p, _)| p == "alpha-zz-link.bin"),
            "the link was filled: {:?}",
            report.filled
        );
        let target = fs::metadata(dest.path().join("alpha-01.bin")).unwrap();
        let name = fs::metadata(dest.path().join("alpha-zz-link.bin")).unwrap();
        assert_eq!(
            (name.dev(), name.ino()),
            (target.dev(), target.ino()),
            "the second name is the target's inode"
        );
        assert_eq!(target.nlink(), 2);
    }

    /// #583 and item 264: a slice of the restoring staging whose age header
    /// will not open, on its only copy, leaves its members out and the
    /// restore goes on; the repair then fills them from the other staging.
    #[test]
    fn a_slice_whose_header_will_not_open_is_repaired_from_the_other_staging() {
        let (mut h, one, _two) = two_stagings();
        let position = h.position_in(A, one, 3);
        let file = &h.tapes[A].files[position];
        let at = file
            .windows(5)
            .position(|w| w == b"\n--- ")
            .expect("an age header's MAC line")
            + 10;
        h.flip(A, position, at);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert!(!report.filled.is_empty(), "{report:?}");
        assert_eq!(bay.asked_labels(), [B]);
    }

    /// restore-6: a folder the repair fills gets the mode and time the copy
    /// recorded for it, applied after the files under it are in (a 0555
    /// folder still receives them), not the temporary owner-writable mode
    /// the repair made it with, nor the time of the repair.
    #[test]
    fn a_folder_the_repair_fills_gets_its_recorded_mode_and_time() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mut h = Home::new("256K", None, 2);
        h.unit(TENANT, UNIT, &tree());
        let sub = h.source(UNIT).join("sub");
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::open(&sub).unwrap().set_modified(old).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).unwrap();
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.write(A);
        let one = h.stage_set(UNIT, 1);
        restage(&mut h, "192K");
        h.write(B);
        let rows = stage_files::load(&h.conn, one).unwrap();
        let folder = rows.iter().find(|r| r.path == "sub").expect("the folder");
        let begins = filetable::slice_start(&rows, SLICE_256K, folder.slice).unwrap();
        let chunk = (folder.start - begins) / CHUNK;
        let slice = folder.slice;
        damage_in(&mut h, A, one, slice as i64, chunk);
        let lost = lost_in_chunk(&h, one, SLICE_256K, slice, chunk);
        assert!(
            lost.contains("sub") && lost.contains("sub/deep.txt"),
            "{lost:?}"
        );
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let made = dest.path().join("sub");
        // Leave the 0555 folders removable whatever the test says.
        let _undo = scopeguard_chmod(vec![sub.clone(), made.clone()]);
        r.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            fs::read(made.join("deep.txt")).unwrap(),
            b"deep in a folder\n"
        );
        let meta = fs::metadata(&made).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o555, "the recorded mode");
        assert_eq!(meta.modified().unwrap(), old, "the recorded time");
    }

    /// Review 15 B4a-2 (ADR-0012 item 365, Q11): a folder recorded 0555 is
    /// sealed by tar at the end of each run, a cut run's end included. As a
    /// user who is not root, the cut member's partial file is still removed,
    /// the run after the cut still makes the files after it in that folder,
    /// and the repair from another copy still installs into it; the folder
    /// ends at its recorded mode. (Root writes into any folder: nothing to
    /// see there.)
    #[test]
    fn a_folder_recorded_read_only_takes_the_run_after_a_cut_and_the_repair() {
        use std::os::unix::fs::PermissionsExt;
        let root_user = std::process::Command::new("id")
            .arg("-u")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
            .unwrap_or(false);
        if root_user {
            eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
            return;
        }
        let mut h = Home::new("256K", None, 2);
        h.unit(
            TENANT,
            UNIT,
            &[
                Item::file("sub/big.bin", noise(400_000, 7)),
                Item::file("sub/z-after.txt", b"after the cut\n".to_vec()),
                Item::file("top.txt", b"top\n".to_vec()),
            ],
        );
        let sub = h.source(UNIT).join("sub");
        // Review 16 RR-2: and an old time, which the run that is cut sets
        // and the run after it, making `z-after.txt` in the folder, moves.
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::open(&sub).unwrap().set_modified(old).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).unwrap();
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.write(A);
        let one = h.stage_set(UNIT, 1);
        restage(&mut h, "192K");
        h.write(B);
        let rows = stage_files::load(&h.conn, one).unwrap();
        let big = rows.iter().find(|r| r.path == "sub/big.bin").unwrap();
        assert!(
            big.last_slice(SLICE_256K) > big.slice,
            "positive control: the member is a run over slices"
        );
        // Its second slice's first chunk: the cut of a run in progress.
        damage_in(&mut h, A, one, big.slice as i64 + 1, 0);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let made = dest.path().join("sub");
        let _undo = scopeguard_chmod(vec![sub.clone(), made.clone()]);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            fs::read(made.join("big.bin")).unwrap(),
            noise(400_000, 7),
            "the repair installed it"
        );
        assert_eq!(
            fs::read(made.join("z-after.txt")).unwrap(),
            b"after the cut\n",
            "the run after the cut made it"
        );
        assert_eq!(
            report
                .filled
                .iter()
                .map(|(p, _)| p.as_str())
                .collect::<Vec<_>>(),
            ["sub/big.bin"],
            "only the cut file is filled: {report:?}"
        );
        assert_eq!(
            fs::metadata(&made).unwrap().permissions().mode() & 0o7777,
            0o555,
            "the recorded mode"
        );
        assert_eq!(
            fs::metadata(&made).unwrap().modified().unwrap(),
            old,
            "the recorded time: neither the run after the cut nor the repair moved it"
        );
    }

    /// Puts 0755 back on the folders when dropped.
    struct Chmod(Vec<PathBuf>);
    impl Drop for Chmod {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for p in &self.0 {
                let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
            }
        }
    }
    fn scopeguard_chmod(paths: Vec<PathBuf>) -> Chmod {
        Chmod(paths)
    }

    /// Review 16's second delta, item 8: under `--overwrite` the root's own
    /// member is not applied last of all, so the run after a cut, which
    /// makes members at the top, moves the root's time and nothing sets it
    /// again. It is kept across the cut as any folder's is. Held against the
    /// same restore without `--overwrite`, which applies the root's member
    /// last.
    #[test]
    fn the_roots_time_survives_a_cut_under_overwrite() {
        let mut h = Home::new("256K", None, 2);
        h.unit(
            TENANT,
            UNIT,
            &[
                Item::file("big.bin", noise(400_000, 7)),
                Item::file("z-after.txt", b"after the cut\n".to_vec()),
            ],
        );
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::open(h.source(UNIT))
            .unwrap()
            .set_modified(old)
            .unwrap();
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.write(A);
        let one = h.stage_set(UNIT, 1);
        restage(&mut h, "192K");
        h.write(B);
        let rows = stage_files::load(&h.conn, one).unwrap();
        let big = rows.iter().find(|r| r.path == "big.bin").unwrap();
        assert!(
            big.last_slice(SLICE_256K) > big.slice,
            "positive control: the member is a run over slices"
        );
        damage_in(&mut h, A, one, big.slice as i64 + 1, 0);

        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, plain) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.unwrap_or_else(|e| panic!("{e}"));
        let recorded = fs::metadata(plain.path()).unwrap().modified().unwrap();

        let dest = TempDir::new().unwrap();
        let options = RestoreOptions {
            overwrite: true,
            ..RestoreOptions::default()
        };
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        h.restore_into(
            UNIT,
            What::Unit,
            A,
            &options,
            &mut bay,
            &dest.path().to_string_lossy(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            fs::read(dest.path().join("z-after.txt")).unwrap(),
            b"after the cut\n",
            "positive control: the run after the cut made it"
        );
        assert_eq!(
            fs::metadata(dest.path()).unwrap().modified().unwrap(),
            recorded,
            "the root's time, as the restore without --overwrite leaves it"
        );
    }

    /// restore-7: one lost path that cannot be put in place (the destination
    /// has a folder where the copy has a file) stays lost with its reason, and
    /// the fill goes on: the other files of the copy are installed. Nothing in
    /// the destination is deleted but a file or a link.
    #[test]
    fn one_path_that_cannot_be_installed_does_not_end_the_fill() {
        let (mut h, one, _two) = two_stagings();
        damage_in(&mut h, A, one, 1, 0);
        let lost = lost_in_chunk(&h, one, SLICE_256K, 1, 0);
        assert!(lost.contains("alpha-01.bin") && lost.len() > 1, "{lost:?}");
        let dest = TempDir::new().unwrap();
        // A folder, with a file in it, where the lost file belongs.
        let blocked = dest.path().join("alpha-01.bin");
        fs::create_dir_all(&blocked).unwrap();
        fs::write(blocked.join("mine"), b"not for removal").unwrap();
        let options = RestoreOptions {
            overwrite: true,
            ..RestoreOptions::default()
        };
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let r = h.restore_into(
            UNIT,
            What::Unit,
            A,
            &options,
            &mut bay,
            &dest.path().to_string_lossy(),
        );
        let err = r.unwrap_err().to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert_eq!(
            lost_paths(&err),
            BTreeSet::from(["alpha-01.bin".to_string()]),
            "only the path that could not be put in place stays lost: {err}"
        );
        assert!(err.contains("could not be put in place"), "{err}");
        assert!(
            !err.contains("could not be used"),
            "the copy is not given up: {err}"
        );
        assert_eq!(fs::read(blocked.join("mine")).unwrap(), b"not for removal");
        // The unit's root and any folder are members too (item 306): only
        // the files are read back.
        for path in lost
            .iter()
            .filter(|p| *p != "alpha-01.bin" && h.source(UNIT).join(p).is_file())
        {
            assert_eq!(
                fs::read(dest.path().join(path)).unwrap(),
                fs::read(h.source(UNIT).join(path)).unwrap(),
                "{path} was installed from the copy"
            );
        }
    }

    /// Another VERSION is never a source, even where the file is unchanged.
    #[test]
    fn another_version_is_never_a_source() {
        let mut h = Home::new("256K", None, 1);
        h.unit(TENANT, UNIT, &tree());
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.write(A);
        // Version 2: one file changed, every other the same, written to B.
        fs::write(
            h.source(UNIT).join("sub/deep.txt"),
            b"deeper still, in version two\n",
        )
        .unwrap();
        h.stage(UNIT);
        h.write(B);
        let versions: i64 = h
            .conn
            .query_row("SELECT COUNT(*) FROM snapshots", [], |r| r.get(0))
            .unwrap();
        assert_eq!(versions, 2);
        let one = h.stage_set(UNIT, 1);
        damage_in(&mut h, A, one, 3, 1);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.unwrap_err().to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(
            bay.asked.is_empty(),
            "nothing of another version is asked for"
        );
    }

    /// `restore file` fills its one file from the other staging too, and
    /// places it only once it is whole.
    #[test]
    fn restore_file_is_filled_from_another_staging_and_placed_whole() {
        let (mut h, one, _two) = two_stagings();
        damage_in(&mut h, A, one, 3, 1);
        // A file the damaged chunk falls in.
        let file = lost_in_chunk(&h, one, SLICE_256K, 3, 1)
            .into_iter()
            .find(|p| p.starts_with("alpha-"))
            .expect("a file lost to the chunk");

        // Positive control: with nobody to ask, the one file is lost.
        let mut bay = h.bay(A, &[Reply::Skip]);
        let (r, dest) = h.restore(
            UNIT,
            What::File(&file),
            A,
            &RestoreOptions::default(),
            &mut bay,
        );
        r.expect_err("the one file is lost without the other copy");
        assert!(!dest.path().join(&file).exists(), "not placed short");

        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = h.restore(
            UNIT,
            What::File(&file),
            A,
            &RestoreOptions::default(),
            &mut bay,
        );
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            fs::read(dest.path().join(&file)).unwrap(),
            fs::read(h.source(UNIT).join(&file)).unwrap()
        );
        assert_eq!(report.filled.len(), 1);
        assert_eq!(bay.asked_labels(), [B]);
        assert!(!dest.path().join(SCRATCH_NAME).exists());
    }

    /// Review 15 delta w1-tape-1: a signal during the repair's read of
    /// another copy names where things are. The repair's own directory is
    /// removed, so the text never names it nor says to empty it: `restore
    /// file` says nothing was placed in `--to`, `restore unit` names the
    /// destination the first pass restored into.
    #[test]
    fn a_signal_during_the_repair_read_names_the_real_destination() {
        let (mut h, one, _two) = two_stagings();
        damage_in(&mut h, A, one, 3, 1);
        let file = lost_in_chunk(&h, one, SLICE_256K, 3, 1)
            .into_iter()
            .find(|p| p.starts_with("alpha-"))
            .expect("a file lost to the chunk");

        let mut bay = h.bay(A, &[Reply::LoadSignalled(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        crate::signal::interrupt_this_thread(false);
        let e = r.expect_err("the signal ends the restore");
        assert!(matches!(e, TapectlError::Interrupted(_)), "{e:?}");
        let text = e.to_string();
        assert_eq!(bay.asked_labels(), [B], "{text}");
        assert!(!text.contains(".tapectl-repair"), "{text}");
        assert!(
            text.contains(&dest.path().display().to_string()) && text.contains("repair"),
            "{text}"
        );
        assert!(!dest
            .path()
            .join(super::super::fill::repair_dir_name(0))
            .exists());

        let mut bay = h.bay(A, &[Reply::LoadSignalled(B)]);
        let (r, dest) = h.restore(
            UNIT,
            What::File(&file),
            A,
            &RestoreOptions::default(),
            &mut bay,
        );
        crate::signal::interrupt_this_thread(false);
        let text = r.expect_err("the signal ends the restore").to_string();
        assert_eq!(bay.asked_labels(), [B], "{text}");
        assert!(!text.contains(".tapectl-repair"), "{text}");
        assert!(
            text.contains(&format!("Nothing was placed in {}", dest.path().display())),
            "{text}"
        );
        assert!(!dest.path().join(&file).exists());
    }

    // ── cost: what a swap costs the tapes (issue #416's discipline, #480) ──

    /// The pin for a one-swap restore: the first cartridge is read forward
    /// to the slice that fails and that slice to its end (one rewind, none
    /// after) then released; the second is opened at BOT, its File 0 looked at
    /// once for the identity check, and read forward from the failed slice
    /// to the end. No cartridge is rewound twice, no file is read twice, and
    /// the first is not asked for again.
    #[test]
    fn a_one_swap_restore_moves_each_tape_once_and_forward_only() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 0);
        let slices = h.num_slices(UNIT);
        let (mut bay, fakes) = fake_bay(&h, A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.unwrap();
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [B]);
        assert_eq!(bay.releases, 1, "the first cartridge was released once");

        let slice = |label: &str, n: i64| h.position(label, UNIT, n) as u32;
        let read_files = |label: &str| -> Vec<u32> {
            fakes[label]
                .ops()
                .iter()
                .filter_map(|op| match op {
                    Op::Read(n) => Some(*n),
                    _ => None,
                })
                .collect()
        };
        // A: File 0 (the contact check), then slices 1..=3, the third bad,
        // read through to the filemark for its hash.
        let ops_a = fakes[A].ops();
        assert_eq!(ops_a[..2], [Op::Rewind, Op::ReadHead(0)], "{ops_a:?}");
        assert_eq!(
            read_files(A),
            (1..=3).map(|n| slice(A, n)).collect::<Vec<_>>(),
            "the first cartridge, forward to the bad slice: {ops_a:?}"
        );
        // B: opened at BOT, File 0 once, then slice 3 on to the last.
        let ops_b = fakes[B].ops();
        assert_eq!(ops_b[..2], [Op::Rewind, Op::ReadHead(0)], "{ops_b:?}");
        assert_eq!(
            read_files(B),
            (3..=slices).map(|n| slice(B, n)).collect::<Vec<_>>(),
            "B is read from the failed slice to the last, each once: {ops_b:?}"
        );
        assert_eq!(fakes[B].rewinds(), 1, "{ops_b:?}");
        assert_eq!(fakes[A].rewinds(), 1, "{ops_a:?}");
    }

    /// `restore volume` reads through the same supply: a bad slice of one of
    /// its units is read from the other copy, and the cartridge that served
    /// stays in the drive for the units after it.
    #[test]
    fn restore_volume_substitutes_a_slice_too() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 0);
        let dest = TempDir::new().unwrap();
        let root = dest.path().to_string_lossy().into_owned();
        let requests = unit_requests(&[UNIT.to_string()], &root).unwrap();
        let options = RestoreOptions::default();
        let planned = plan_units(&h.conn, &h.config, A, &requests, &options).unwrap();
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let report = restore_units_from_bay(
            &h.conn,
            &h.paths,
            &h.config,
            A,
            &planned,
            &options,
            false,
            &mut bay,
            h.site(),
        )
        .unwrap();
        assert_eq!(report.failed(), 0, "{report:?}");
        assert_restored(&h, UNIT, &dest.path().join(UNIT), &[]);
        assert_eq!(bay.asked_labels(), [B]);
        assert_eq!(contacts(&h).len(), 2);
        let rows = crate::volume::restore_record::rows(&h.conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].outcome, "ok");
    }

    /// A restore the operator stops at the prompt leaves what it restored and
    /// says so, and the contact of the cartridge that was in the drive is
    /// closed.
    #[test]
    fn stopping_at_the_prompt_ends_the_restore_by_name() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 0);
        let mut bay = h.bay(A, &[Reply::Stop]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.unwrap_err().to_string();
        assert!(err.contains("stopped at the operator's request"), "{err}");
        assert!(err.contains(B), "{err}");
        let contacts = contacts(&h);
        assert_eq!(contacts.len(), 1, "{contacts:?}");
        assert_eq!(
            contacts[0].1, "ok",
            "A left the drive normally: {contacts:?}"
        );
        let rows = crate::volume::restore_record::rows(&h.conn).unwrap();
        assert_eq!(rows[0].outcome, "failed");
        assert!(!dest.path().join(SCRATCH_NAME).exists());
    }

    /// A quarantined volume (a verify proved its medium bad) is the last
    /// resort: an in-service copy is asked for first, and when the
    /// quarantined one is all there is it is asked for, said so.
    #[test]
    fn a_quarantined_copy_is_asked_for_last_and_said_to_be_the_last_resort() {
        let mut h = copies("256K", None, &[A, B, C]);
        damage(&mut h, A, 3, 0);
        h.conn
            .execute(
                "UPDATE volumes SET observed_condition = 'quarantined' WHERE label = ?1",
                params![B],
            )
            .unwrap();
        // C (in service) is asked for, though B has the lower id.
        let mut bay = h.bay(A, &[Reply::Load(C)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.unwrap();
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [C]);
        assert!(!bay.asked[0].1.contains("last resort"), "{:?}", bay.asked);

        // C damaged too: the quarantined B is all that is left, and the
        // prompt says so.
        damage(&mut h, C, 3, 0);
        let mut bay = h.bay(A, &[Reply::Load(C), Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.unwrap();
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [C, B]);
        assert!(
            bay.asked[1].1.contains("quarantined") && bay.asked[1].1.contains("last resort"),
            "{:?}",
            bay.asked
        );
    }

    /// What the operator reads: the prompt, the lines `restore unit` prints
    /// after a repair, and the error of a restore that could not be made
    /// whole. Printed so the texts can be reviewed as the operator sees them
    /// (`--nocapture`), and pinned in the parts an operator acts on.
    #[test]
    fn what_the_operator_reads() {
        // A substitution.
        let mut h = copies("256K", None, &[A, B]);
        h.conn
            .execute(
                "UPDATE cartridges SET serial_number = 'HUM1234567' WHERE barcode = ?1",
                params![format!("{B}-STK")],
            )
            .unwrap();
        damage(&mut h, A, 3, 0);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap();
        assert!(
            bay.asked[0]
                .1
                .contains(&format!("cartridge {B}-STK, chip serial HUM1234567")),
            "the prompt names the sticker and the chip: {:?}",
            bay.asked
        );
        let out = what_it_printed(&bay, &report);
        eprintln!("=== SUBSTITUTION ===\n{out}");
        assert!(
            out.contains(&format!("was read from {B}, another copy of it")),
            "{out}"
        );

        // A salvage: one corrupted byte, the only copy.
        let mut h = copies("256K", None, &[A]);
        damage(&mut h, A, 2, 1);
        let mut bay = h.bay(A, &[]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.unwrap_err().to_string();
        eprintln!("=== SALVAGE ===\n{err}\n");
        assert!(err.contains("INCOMPLETE") && err.contains("file(s) damaged or missing:"));

        // A fill.
        let (mut h, one, _two) = two_stagings();
        damage_in(&mut h, A, one, 3, 1);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap();
        let out = what_it_printed(&bay, &report);
        eprintln!("=== FILL ===\n{out}");
        assert!(
            out.contains("were filled from another copy of this version"),
            "{out}"
        );
    }

    /// The prompt, the summary line and the repair lines, as `restore unit`
    /// prints them.
    fn what_it_printed(bay: &TestBay, report: &RestoreReport) -> String {
        let mut out = String::new();
        for line in bay.asked[0].1.split(" | ") {
            out.push_str(&format!("{line}\n"));
        }
        out.push_str(&format!(
            "restored \"{}\" v{} from {} ({} slices) to {}\n",
            report.unit_name,
            report.version,
            report.volume_label,
            report.slices,
            report.destination
        ));
        for line in crate::cli::restore::repair_lines(&report.substitutions, &report.filled) {
            out.push_str(&format!("{line}\n"));
        }
        out
    }

    // ── ADR-0012 2026-10-19 item 107: the repairs with `--key` ─────────────
    //
    // An heir holds the escrow secret and nothing in the home opens the tape.
    // Every repair runs on the same identities the first read does, so each
    // of them must work with the identity given on the command line alone.

    /// The heir's position: the key the slices are encrypted to is no longer
    /// in the home (a decoy takes the file name of every key the home has,
    /// the tenant's and the operator's, so the home still has keys and they
    /// open nothing on this tape) and the secret is in a file of its own, as
    /// `--key` takes it. The directory keeps the file.
    fn heir_keys(h: &Home) -> (TempDir, Vec<keys::KeyFile>) {
        let mut key_files: Vec<PathBuf> = fs::read_dir(&h.paths.keys_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().ends_with(".age.key"))
            .collect();
        key_files.sort();
        let tenants_own = key_files
            .iter()
            .find(|p| p.file_name().unwrap().to_string_lossy().starts_with(TENANT))
            .expect("the tenant's key file")
            .clone();
        let secret = fs::read_to_string(&tenants_own).unwrap();
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("escrow.key");
        fs::write(&file, format!("# the escrow secret\n{secret}")).unwrap();
        for key_file in &key_files {
            keys::save_secret_key(key_file, &keys::generate_keypair().secret_key).unwrap();
        }
        let given = vec![keys::KeyFile::read(&file).unwrap()];
        (dir, given)
    }

    fn with_keys(given: &[keys::KeyFile]) -> RestoreOptions {
        RestoreOptions {
            keys: given.to_vec(),
            ..RestoreOptions::default()
        }
    }

    /// The wrong-key refusal as it stands today, with no `--key`: the control
    /// every test below compares to: age's own words, and no key file named.
    fn assert_wrong_key_refusal_without_keys(h: &Home, from: &str, bay: &mut TestBay) -> String {
        let (r, _dest) = restore_unit(h, from, &RestoreOptions::default(), bay);
        let err = r.unwrap_err().to_string();
        assert!(
            err.contains(&age::DecryptError::NoMatchingKeys.to_string()),
            "{err}"
        );
        assert!(!err.contains("--key"), "no --key was given: {err}");
        assert!(
            !err.contains("INCOMPLETE") && !err.contains("damaged or missing"),
            "a wrong key is not a list of damaged files: {err}"
        );
        err
    }

    /// A wrong key is a refusal at the first slice, as it was before slices
    /// could be left out: the cartridge is healthy, so no file is "damaged
    /// or missing", and nothing is listed for a repair from another copy.
    fn assert_refused_at_first_slice(err: &str) {
        assert!(
            !err.contains("INCOMPLETE") && !err.contains("damaged or missing"),
            "a wrong key is not a list of damaged files: {err}"
        );
        assert!(
            err.contains("slice 1 ") && err.contains("cannot be read around"),
            "refused at the first slice, by name: {err}"
        );
    }

    /// SLICE SUBSTITUTION with only the given identity: the acceptance test
    /// of the slice half, whole, through a swap to the second copy.
    #[test]
    fn a_slice_is_substituted_from_another_copy_with_only_the_key_given() {
        let mut h = copies("256K", None, &[A, B]);
        damage(&mut h, A, 3, 0);
        damage(&mut h, B, 2, 0);
        let (_dir, given) = heir_keys(&h);

        // Control: the same damage, the home's keys open nothing.
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        assert_wrong_key_refusal_without_keys(&h, A, &mut bay);

        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &with_keys(&given), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [B]);
        assert_eq!(report.substitutions.len(), 1);
        let sub = &report.substitutions[0];
        assert_eq!(
            (
                sub.slice_number,
                sub.supplied_by.as_str(),
                sub.damaged_on.as_str()
            ),
            (3, B, A)
        );
    }

    /// CHUNK SALVAGE with only the given identity: one corrupted byte costs
    /// the files in its chunk, the rest are byte for byte whole, the restore
    /// says INCOMPLETE and names the damaged files, as without `--key`.
    #[test]
    fn a_bad_chunk_is_salvaged_around_with_only_the_key_given() {
        let mut h = copies("256K", None, &[A]);
        damage(&mut h, A, 2, 1);
        let (_dir, given) = heir_keys(&h);

        // Control: the home's keys open nothing, and the refusal says so.
        let mut bay = h.bay(A, &[]);
        let refused = assert_wrong_key_refusal_without_keys(&h, A, &mut bay);
        assert_refused_at_first_slice(&refused);

        let mut bay = h.bay(A, &[]);
        let (r, dest) = restore_unit(&h, A, &with_keys(&given), &mut bay);
        let err = r.unwrap_err().to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        let lost = lost_paths(&err);
        assert_eq!(
            lost,
            lost_in_chunk(&h, h.stage_set(UNIT, 1), SLICE_256K, 2, 1),
            "{err}"
        );
        assert_all_but(&h, dest.path(), &lost);
    }

    /// FILE FILL with only the given identity: the only copy of a stage set
    /// is damaged past reading and the lost files come whole from the other
    /// staging of the version, decrypted with the identity given.
    #[test]
    fn lost_files_are_filled_from_another_staging_with_only_the_key_given() {
        let (mut h, one, _two) = two_stagings();
        damage_in(&mut h, A, one, 3, 1);
        let (_dir, given) = heir_keys(&h);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &with_keys(&given), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(bay.asked_labels(), [B]);
        assert!(!report.filled.is_empty(), "{report:?}");
    }

    /// A key given that opens nothing gets the refusal as it stands, with
    /// the files named after it; one wrong file beside the right one is no
    /// obstacle, in either order.
    #[test]
    fn a_wrong_key_is_refused_naming_the_files_and_a_right_one_beside_it_opens() {
        let h = copies("256K", None, &[A]);
        let (dir, right) = heir_keys(&h);
        let wrong_a = dir.path().join("wrong-a.key");
        let wrong_b = dir.path().join("wrong-b.key");
        for f in [&wrong_a, &wrong_b] {
            fs::write(f, format!("{}\n", keys::generate_keypair().secret_key)).unwrap();
        }
        let wrong = keys::KeyFile::read_all(&[wrong_a.clone(), wrong_b.clone()]).unwrap();

        let mut bay = h.bay(A, &[]);
        let (r, _dest) = restore_unit(&h, A, &with_keys(&wrong), &mut bay);
        let err = r.unwrap_err().to_string();
        assert!(
            err.contains(&age::DecryptError::NoMatchingKeys.to_string()),
            "the refusal as it stands: {err}"
        );
        assert_refused_at_first_slice(&err);
        for f in [&wrong_a, &wrong_b] {
            assert!(err.contains(&f.display().to_string()), "{f:?} named: {err}");
        }

        for order in [[0, 1, 2], [2, 1, 0]] {
            let all: Vec<keys::KeyFile> =
                vec![wrong[0].clone(), wrong[1].clone(), right[0].clone()];
            let given: Vec<keys::KeyFile> = order.iter().map(|&i| all[i].clone()).collect();
            let mut bay = h.bay(A, &[]);
            let (r, dest) = restore_unit(&h, A, &with_keys(&given), &mut bay);
            r.unwrap_or_else(|e| panic!("order {order:?}: {e}"));
            assert_restored(&h, UNIT, dest.path(), &[]);
        }
    }
    // ── ADR-0012 item 304 (#594 4-6): the repair stages on the destination ──

    /// A directory on another filesystem than the temp directory the
    /// destination is in, or `None` (said) where the host has none.
    fn other_filesystem() -> Option<TempDir> {
        use std::os::unix::fs::MetadataExt;
        let shm = Path::new("/dev/shm");
        let here = TempDir::new().unwrap();
        let dev = fs::metadata(here.path()).unwrap().dev();
        let there = TempDir::new_in(shm).ok();
        match there {
            Some(t) if fs::metadata(t.path()).unwrap().dev() != dev => Some(t),
            _ => {
                eprintln!(
                    "SKIPPING item 304's cross-filesystem test: /dev/shm is not another \
                     filesystem than the temp directory on this host"
                );
                None
            }
        }
    }

    /// Two stagings of the unit (A holds the first, B the second), every source file given a mode, an old
    /// mtime and (where the host allows) an extended attribute before it is
    /// staged; slice 3's chunk 1 of the first staging is damaged on A. Returns the home, the files
    /// that chunk costs, and whether the xattr could be set.
    fn marked_copies() -> (Home, BTreeSet<String>, bool) {
        use std::os::unix::fs::PermissionsExt;
        let mut h = Home::new("256K", None, 2);
        h.unit(TENANT, UNIT, &tree());
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let mut xattr = true;
        for item in tree() {
            if let Item::File(path, _) = item {
                let at = h.source(UNIT).join(&path);
                fs::set_permissions(&at, fs::Permissions::from_mode(0o640)).unwrap();
                xattr &= std::process::Command::new("setfattr")
                    .args(["-n", "user.repair-mark", "-v", "kept"])
                    .arg(&at)
                    .status()
                    .is_ok_and(|s| s.success());
                fs::File::open(&at).unwrap().set_modified(old).unwrap();
            }
        }
        if !xattr {
            eprintln!("SKIPPING the xattr half of item 304's test: setfattr failed on this host");
        }
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.write(A);
        let one = h.stage_set(UNIT, 1);
        restage(&mut h, "192K");
        h.write(B);
        damage_in(&mut h, A, one, 3, 1);
        let lost = lost_in_chunk(&h, one, SLICE_256K, 3, 1);
        assert!(!lost.is_empty());
        (h, lost, xattr)
    }

    /// The repair's hidden directories in `dir`.
    fn hidden_in(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".tapectl-repair"))
            .collect()
    }

    /// Review 16 RR-4, through `restore file` itself: with `--scratch` on
    /// another filesystem than `--to` the file cannot be renamed into place
    /// and is copied. The copy keeps the recorded mode and modification
    /// time, and one warning says what a copy does not carry and how to keep
    /// it, in whole words (no gap where a line was folded). With the scratch
    /// directory inside `--to` (the control) the file is renamed, and
    /// nothing is said.
    #[test]
    fn restore_file_with_scratch_elsewhere_copies_keeps_mode_and_mtime_and_says_so() {
        use std::os::unix::fs::MetadataExt;
        let Some(other) = other_filesystem() else {
            return;
        };
        let (h, _lost, _xattr) = marked_copies();
        let file = tree()
            .into_iter()
            .find_map(|item| match item {
                Item::File(path, _) if !path.contains('/') => Some(path),
                _ => None,
            })
            .expect("a file at the top of the unit");
        const COPIED: &str = "copied into place";

        let mut bay = h.bay(B, &[]);
        let ((r, _dest), heard) = crate::progress::heard::during(|| {
            h.restore(
                UNIT,
                What::File(&file),
                B,
                &RestoreOptions::default(),
                &mut bay,
            )
        });
        r.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(heard.count(COPIED), (0, 0), "a rename: {:?}", heard.stderr);

        let options = RestoreOptions {
            scratch: Some(other.path().to_path_buf()),
            ..RestoreOptions::default()
        };
        let mut bay = h.bay(B, &[]);
        let ((r, dest), heard) = crate::progress::heard::during(|| {
            h.restore(UNIT, What::File(&file), B, &options, &mut bay)
        });
        r.unwrap_or_else(|e| panic!("{e}"));
        let at = dest.path().join(&file);
        assert_eq!(
            fs::read(&at).unwrap(),
            fs::read(h.source(UNIT).join(&file)).unwrap()
        );
        let m = fs::metadata(&at).unwrap();
        assert_eq!(m.mtime(), 1_000_000_000, "the recorded mtime");
        assert_eq!(m.mode() & 0o7777, 0o640, "the recorded mode");
        assert_eq!(
            heard.count(COPIED),
            (1, 1),
            "once on stderr, once in the session log: {:?}",
            heard.stderr
        );
        let said = heard.stderr.iter().find(|l| l.contains(COPIED)).unwrap();
        assert!(
            said.starts_with(&format!("warning: {file}: ")),
            "the file is named: {said}"
        );
        assert!(said.contains("another filesystem"), "{said}");
        assert!(
            said.contains("extended attributes") && said.contains("ACL"),
            "{said}"
        );
        assert!(said.contains("without --scratch"), "{said}");
        assert!(!said.contains("  "), "a lost line continuation: {said:?}");
        assert_eq!(
            heard.count("could not be set").0,
            0,
            "the copy took its mode and time: {:?}",
            heard.stderr
        );
    }

    /// A repair given `--scratch` on another filesystem still installs by
    /// rename: the file keeps its recorded mode, mtime and extended attribute
    /// (a copy across filesystems drops times and attributes), and nothing
    /// is left in the destination or in `--scratch`.
    #[test]
    fn a_repair_given_scratch_elsewhere_installs_by_rename_and_keeps_mode_and_mtime() {
        use std::os::unix::fs::MetadataExt;
        let Some(other) = other_filesystem() else {
            return;
        };
        let (h, lost, xattr) = marked_copies();
        let options = RestoreOptions {
            scratch: Some(other.path().to_path_buf()),
            ..RestoreOptions::default()
        };
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &options, &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        let filled: BTreeSet<String> = report.filled.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(filled, lost, "positive control: the repair filled these");
        for path in &lost {
            let at = dest.path().join(path);
            let m = fs::metadata(&at).unwrap();
            assert_eq!(m.mtime(), 1_000_000_000, "{path}: the recorded mtime");
            assert_eq!(m.mode() & 0o7777, 0o640, "{path}: the recorded mode");
            if xattr {
                let got = std::process::Command::new("getfattr")
                    .args(["-n", "user.repair-mark", "--only-values"])
                    .arg(&at)
                    .output()
                    .unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&got.stdout),
                    "kept",
                    "{path}: the recorded extended attribute"
                );
            }
        }
        assert!(
            hidden_in(dest.path()).is_empty(),
            "{:?}",
            hidden_in(dest.path())
        );
        assert_eq!(
            fs::read_dir(other.path()).unwrap().count(),
            0,
            "nothing is built under --scratch"
        );
    }

    /// The hidden directory the repair builds in is gone after a success
    /// (here, with no `--scratch`) and after a repair that fails.
    #[test]
    fn the_repairs_hidden_directory_is_gone_after_success_and_after_failure() {
        let (h, _lost, _) = marked_copies();
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.unwrap_or_else(|e| panic!("{e}"));
        assert!(
            hidden_in(dest.path()).is_empty(),
            "{:?}",
            hidden_in(dest.path())
        );

        // A repair that fails: a folder stands where a lost file belongs, the
        // repair will not put a file over it, and the restore is INCOMPLETE.
        let (h, lost, _) = marked_copies();
        let dest = TempDir::new().unwrap();
        let first = lost.iter().next().unwrap();
        fs::create_dir(dest.path().join(first)).unwrap();
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let r = h.restore_into(
            UNIT,
            What::Unit,
            A,
            &RestoreOptions::default(),
            &mut bay,
            &dest.path().to_string_lossy(),
        );
        let err = r.unwrap_err().to_string();
        assert!(err.contains("INCOMPLETE"), "{err}");
        assert!(err.contains(first.as_str()), "{err}");
        assert!(dest.path().join(first).is_dir(), "the folder is untouched");
        assert!(
            hidden_in(dest.path()).is_empty(),
            "{:?}",
            hidden_in(dest.path())
        );
    }

    /// A restored member named like the hidden directory is not harmed: the
    /// directory's name is chosen to be neither a path of the version's table
    /// nor anything in the destination, so what the repair makes and removes
    /// is never a member's. Checked at the name: a table whose first member
    /// is the name the repair would take first gets another.
    #[test]
    fn the_hidden_directorys_name_is_never_a_members() {
        use super::super::fill::{make_repair_dir, repair_dir_name};
        use std::collections::HashSet;
        let taken: HashSet<String> = [
            repair_dir_name(0),
            repair_dir_name(1),
            "other.bin".to_string(),
        ]
        .into_iter()
        .collect();
        let dest = TempDir::new().unwrap();
        fs::create_dir(dest.path().join(repair_dir_name(2))).unwrap();
        let (made, name) = make_repair_dir(dest.path(), &taken).unwrap();
        assert!(!taken.contains(&name));
        assert_ne!(
            name,
            repair_dir_name(2),
            "an entry already there is not taken"
        );
        assert!(made.is_dir());
        assert_eq!(
            fs::read_dir(dest.path()).unwrap().count(),
            2,
            "the entry that was there stays beside the new one"
        );
    }

    /// Item 306, #594 C-1: the unit's root is a member, so it can be lost
    /// with the slice it is in. The repair fills it from the other copy like
    /// any folder (a folder that is there is left as it is), and gives the
    /// destination's root the copy's recorded mode and mtime, as the restore's
    /// own pass would have, had its root member come through.
    #[test]
    fn a_lost_root_member_is_filled_from_the_other_copy_with_its_recorded_metadata() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mut h = Home::new("256K", None, 2);
        h.unit(TENANT, UNIT, &tree());
        let src = h.source(UNIT);
        fs::set_permissions(&src, fs::Permissions::from_mode(0o750)).unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(981_173_106);
        fs::File::open(&src).unwrap().set_modified(when).unwrap();
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.write(A);
        let one = h.stage_set(UNIT, 1);
        restage(&mut h, "192K");
        h.write(B);
        damage_in(&mut h, A, one, 1, 0);
        let lost = lost_in_chunk(&h, one, SLICE_256K, 1, 0);
        assert!(
            lost.contains("."),
            "positive control: the root is lost: {lost:?}"
        );
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.expect("the other copy fills what the damaged chunk lost");
        assert!(!bay.asked.is_empty(), "the other cartridge was asked for");
        assert_restored(&h, UNIT, dest.path(), &[]);
        let meta = fs::metadata(dest.path()).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o7777,
            0o750,
            "the recorded mode"
        );
        assert_eq!(meta.mtime(), 981_173_106, "the recorded mtime");
    }

    /// The repair's hidden directory is made in the destination's root and
    /// removed from it, and the files it installs there, so a root that was
    /// given its recorded times first would end with the repair's own: the
    /// root is given them last (item 303), a repair that did not lose the
    /// root member included.
    #[test]
    fn a_repair_leaves_the_destinations_root_with_its_recorded_mode_and_mtime() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mut h = Home::new("256K", None, 2);
        h.unit(TENANT, UNIT, &tree());
        let src = h.source(UNIT);
        fs::set_permissions(&src, fs::Permissions::from_mode(0o750)).unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(981_173_106);
        fs::File::open(&src).unwrap().set_modified(when).unwrap();
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.write(A);
        let one = h.stage_set(UNIT, 1);
        restage(&mut h, "192K");
        h.write(B);
        damage_in(&mut h, A, one, 3, 1);
        let lost = lost_in_chunk(&h, one, SLICE_256K, 3, 1);
        assert!(
            !lost.contains("."),
            "positive control: the root stands: {lost:?}"
        );
        assert!(!lost.is_empty(), "positive control: something is repaired");
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.expect("the other copy fills what the damaged chunk lost");
        assert!(!bay.asked.is_empty(), "the repair ran");
        assert_restored(&h, UNIT, dest.path(), &[]);
        let meta = fs::metadata(dest.path()).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o7777,
            0o750,
            "the recorded mode"
        );
        assert_eq!(
            meta.mtime(),
            981_173_106,
            "the recorded mtime, after the repair"
        );
        assert_eq!(
            fs::read_dir(dest.path())
                .unwrap()
                .filter(|e| e
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".tapectl-repair-tmp"))
                .count(),
            0,
            "the repair's hidden directory is gone"
        );
    }

    /// Review 16 RR-2: a file the repair fills inside a folder that was NOT
    /// lost moves that folder's modification time (a rename into it), and
    /// nothing gave the time back: only a folder that was itself lost got
    /// its recorded metadata. The repair now keeps the time of every folder
    /// it writes into and puts it back when it is done.
    ///
    /// The real command reaches this state: `restore unit` of a version with
    /// a second staging, a damaged chunk under a file in a sub-folder.
    #[test]
    fn a_file_filled_inside_a_standing_folder_leaves_the_folders_recorded_time() {
        use std::os::unix::fs::MetadataExt;
        let mut items = files("alpha", 6, 30_000, 1);
        for i in 0..30 {
            items.push(Item::file(
                &format!("sub/inner-{i:02}.bin"),
                unlike(30_000, 100 + i),
            ));
        }
        let mut h = Home::new("256K", None, 2);
        h.unit(TENANT, UNIT, &items);
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(981_173_106);
        fs::File::open(h.source(UNIT).join("sub"))
            .unwrap()
            .set_modified(when)
            .unwrap();
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.write(A);
        let one = h.stage_set(UNIT, 1);
        restage(&mut h, "192K");
        h.write(B);
        // A chunk whose loss is files inside `sub` only: the folder stands.
        let (slice, chunk, lost) = (1..slices_of(&h, one) as u64)
            .flat_map(|s| (0..3).map(move |c| (s, c)))
            .map(|(s, c)| (s, c, lost_in_chunk(&h, one, SLICE_256K, s, c)))
            .find(|(_, _, lost)| {
                !lost.is_empty() && lost.iter().all(|p| p.starts_with("sub/inner-"))
            })
            .expect("premise: a chunk that holds only files of the sub-folder");
        damage_in(&mut h, A, one, slice as i64, chunk);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.expect("the other copy fills what the damaged chunk lost");
        assert_eq!(
            report
                .filled
                .iter()
                .map(|(p, _)| p.clone())
                .collect::<BTreeSet<_>>(),
            lost,
            "positive control: the repair filled files inside the folder"
        );
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(
            fs::metadata(dest.path().join("sub")).unwrap().mtime(),
            981_173_106,
            "the folder's recorded time, after the repair wrote into it"
        );
    }

    /// Review 16 RR-3 (the CTO's ruling of 2026-12-22): the root's recorded
    /// metadata is applied whenever the restore ends whole. A tar run that
    /// tapectl cut itself at a damaged slice exits 2, and that is not tar
    /// failing (item 352 Q55): once the repair has filled the cut member the
    /// destination's root gets its recorded mode and time, and no notice
    /// says otherwise.
    ///
    /// The real command reaches this state: `restore unit` into an empty
    /// destination, a damaged slice inside a member longer than a slice, and
    /// a second staging of the version.
    #[test]
    fn a_cut_run_the_repair_fills_still_gives_the_root_its_recorded_metadata() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mut items = files("alpha", 3, 30_000, 1);
        items.push(Item::file("big.bin", unlike(700_000, 55)));
        let mut h = Home::new("256K", None, 2);
        h.unit(TENANT, UNIT, &items);
        let src = h.source(UNIT);
        fs::set_permissions(&src, fs::Permissions::from_mode(0o750)).unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(981_173_106);
        fs::File::open(&src).unwrap().set_modified(when).unwrap();
        h.stage(UNIT);
        h.volume(A);
        h.volume(B);
        h.write(A);
        let one = h.stage_set(UNIT, 1);
        restage(&mut h, "192K");
        h.write(B);
        let big = stage_files::load(&h.conn, one)
            .unwrap()
            .into_iter()
            .find(|r| r.path == "big.bin")
            .expect("the long member");
        damage_in(&mut h, A, one, big.slice as i64 + 1, 1);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert!(
            report.filled.iter().any(|(p, _)| p == "big.bin"),
            "positive control: the cut member was filled: {:?}",
            report.filled
        );
        assert!(
            report.tar_said.iter().any(|l| l == "tar exited 2"),
            "positive control: the cut run exited 2: {:?}",
            report.tar_said
        );
        let meta = fs::metadata(dest.path()).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o7777,
            0o750,
            "the recorded mode"
        );
        assert_eq!(meta.mtime(), 981_173_106, "the recorded mtime");
    }

    const ROOT_NOT_SET: &str = "the destination's own mode, owner and times were not set";

    /// Review 16 RR-3, the notice: a tar that fails for a reason of its own
    /// (not a run tapectl cut) still withholds the root's recorded metadata
    /// (item 303), and the restore can end whole, every file passing its
    /// check. One line says the destination's own mode, owner and times
    /// were not set. A clean restore says no such thing (the control).
    ///
    /// It is tapectl's own sentence: said once on stderr and once in the
    /// session log, as a warning, and never among tar's lines, which the
    /// command repeats under `tar:`.
    ///
    /// The real command reaches this state: `restore unit` into an empty
    /// destination where tar exits 2 for something the check on disk does
    /// not see (an owner or a time it could not set).
    #[test]
    fn a_root_withheld_after_a_failed_tar_run_is_said() {
        let mut h = copies("256K", None, &[A]);
        // The control: nothing failed, nothing withheld, nothing said.
        let mut bay = h.bay(A, &[]);
        let ((r, _dest), heard) = crate::progress::heard::during(|| {
            restore_unit(&h, A, &RestoreOptions::default(), &mut bay)
        });
        r.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(heard.count(ROOT_NOT_SET), (0, 0), "{:?}", heard.stderr);

        let dir = TempDir::new().unwrap();
        let tar = crate::tar::stand_in(
            dir.path(),
            "complaining-tar",
            &format!(
                "{} \"$@\"\necho 'tar: something went wrong' >&2\nexit 2",
                h.config.tar.binary
            ),
        );
        h.config.tar.binary = tar.to_string_lossy().into_owned();
        let mut bay = h.bay(A, &[]);
        let ((r, dest), heard) = crate::progress::heard::during(|| {
            restore_unit(&h, A, &RestoreOptions::default(), &mut bay)
        });
        let report = r.unwrap_or_else(|e| panic!("{e}"));
        assert_restored(&h, UNIT, dest.path(), &[]);
        assert_eq!(
            heard.count(ROOT_NOT_SET),
            (1, 1),
            "once on stderr, once in the session log: {:?} / {:?}",
            heard.stderr,
            heard.log
        );
        let said = heard
            .stderr
            .iter()
            .find(|l| l.contains(ROOT_NOT_SET))
            .unwrap();
        assert!(said.starts_with("warning: the destination's own"), "{said}");
        assert!(said.contains("tar ended with status 2"), "{said}");
        assert!(
            !report.tar_said.iter().any(|l| l.contains(ROOT_NOT_SET)),
            "not one of tar's lines: {:?}",
            report.tar_said
        );
        assert!(
            report
                .tar_said
                .iter()
                .any(|l| l.contains("something went wrong")),
            "positive control: tar's own line is among them: {:?}",
            report.tar_said
        );
    }

    /// A tar that extracts what the stream holds, then takes `gone` back out
    /// of the destination and says what tar says when a disk fills (`said`,
    /// none for a short file with no word from tar), exiting 2: a full
    /// destination, as tapectl's reader sees one. A repair's own extract
    /// (in its hidden directory) is left whole. `real` is GNU tar: never the
    /// configured binary once a stand-in replaced it, which would call itself.
    fn filling_tar(h: &mut Home, real: &str, dir: &Path, gone: &str, said: Option<&str>) {
        let say = said
            .map(|l| format!("echo '{l}' >&2\nexit 2"))
            .unwrap_or_else(|| "exit 0".to_string());
        let tar = crate::tar::stand_in(
            dir,
            "filling-tar",
            &format!(
                "{real} \"$@\" || exit $?\nfor a in \"$@\"; do case $a in --directory=*) d=${{a#--directory=}};; esac; done\ncase $d in *.tapectl-repair-tmp*) exit 0;; esac\nrm -f \"$d/{gone}\"\n{say}"
            ),
        );
        h.config.tar.binary = tar.to_string_lossy().into_owned();
    }

    /// Review 14 C1 (Q113): a destination that fills is not damage. tar's
    /// own words for a full disk (the ones RESTORE.sh's `dest_full_check`
    /// matches; tar runs under LC_ALL=C) end the restore INCOMPLETE naming
    /// the full destination, and no other copy's cartridge is asked for: it
    /// would find no more room. The positive control: the same short file
    /// with no such word from tar is a loss, and the copy on B is asked for.
    #[test]
    fn a_destination_that_fills_is_named_and_no_other_copy_is_asked_for() {
        let (mut h, _one, _two) = two_stagings();
        let real = h.config.tar.binary.clone();
        let dir = TempDir::new().unwrap();
        // The control first: a short file and no word of a full disk.
        filling_tar(&mut h, &real, dir.path(), "alpha-01.bin", None);
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.unwrap_or_else(|e| panic!("the copy on B fills it: {e}"));
        assert_eq!(bay.asked_labels(), [B], "a loss asks for the other copy");

        for said in [
            "tar: alpha-01.bin: Cannot write: No space left on device",
            "tar: alpha-01.bin: Wrote only 4096 of 10240 bytes",
            "tar: alpha-01.bin: Cannot open: Disk quota exceeded",
        ] {
            filling_tar(&mut h, &real, dir.path(), "alpha-01.bin", Some(said));
            let mut bay = h.bay(A, &[Reply::Load(B)]);
            let (r, dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
            let err = r.expect_err("the destination filled").to_string();
            assert!(bay.asked_labels().is_empty(), "no cartridge asked: {err}");
            assert!(err.contains("INCOMPLETE"), "{err}");
            assert!(
                err.contains(&format!(
                    "the destination {} is full: {said}.",
                    dest.path().display()
                )),
                "{err}"
            );
            assert!(err.contains("Nothing on the tape is wrong"), "{err}");
            assert!(err.contains("alpha-01.bin"), "the file not restored: {err}");
            assert!(err.contains("4 KiB more for each file"), "{err}");
            assert!(err.contains("again with --overwrite"), "{err}");
            assert!(!err.contains("damaged or missing"), "{err}");
        }

        // `restore file`: the same, and its remedy is the same command again.
        filling_tar(
            &mut h,
            &real,
            dir.path(),
            "alpha-01.bin",
            Some("tar: alpha-01.bin: Cannot write: No space left on device"),
        );
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, _dest) = h.restore(
            UNIT,
            What::File("alpha-01.bin"),
            A,
            &RestoreOptions::default(),
            &mut bay,
        );
        let err = r.expect_err("the scratch's disk filled").to_string();
        assert!(bay.asked_labels().is_empty(), "no cartridge asked: {err}");
        assert!(err.contains("is full"), "{err}");
        assert!(err.contains("run the same command again"), "{err}");

        // Under --no-file-check, the full disk is named, not "run again
        // without --no-file-check".
        let skip = RestoreOptions {
            no_file_check: true,
            ..RestoreOptions::default()
        };
        let mut bay = h.bay(A, &[]);
        let (r, _dest) = restore_unit(&h, A, &skip, &mut bay);
        let err = r.expect_err("the destination filled").to_string();
        assert!(err.contains("is full"), "{err}");
        assert!(!err.contains("Run again without --no-file-check"), "{err}");

        // tar's words are never the verdict alone (invariant 6): a full-disk
        // line with every file whole on disk is a whole restore.
        filling_tar(
            &mut h,
            &real,
            dir.path(),
            "no-such-file",
            Some("tar: x: Cannot write: No space left on device"),
        );
        let mut bay = h.bay(A, &[]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        r.unwrap_or_else(|e| panic!("every file is whole: {e}"));
    }

    /// Review 14 C1, the Q2 lesson: when the unit had tape damage too, the
    /// verdict names both, and never says nothing on the tape is wrong. No
    /// cartridge is asked for: the destination has no room for its files.
    #[test]
    fn a_full_destination_with_tape_damage_names_both() {
        let (mut h, one, _two) = two_stagings();
        damage_in(&mut h, A, one, 3, 1);
        let real = h.config.tar.binary.clone();
        let dir = TempDir::new().unwrap();
        filling_tar(
            &mut h,
            &real,
            dir.path(),
            "alpha-01.bin",
            Some("tar: alpha-01.bin: Cannot write: No space left on device"),
        );
        let mut bay = h.bay(A, &[Reply::Load(B)]);
        let (r, _dest) = restore_unit(&h, A, &RestoreOptions::default(), &mut bay);
        let err = r.expect_err("full, and damaged").to_string();
        assert!(bay.asked_labels().is_empty(), "no cartridge asked: {err}");
        assert!(err.contains("is full"), "{err}");
        assert!(!err.contains("Nothing on the tape is wrong"), "{err}");
        assert!(
            err.contains(&format!("slice 3 on {A}")),
            "the damage: {err}"
        );
    }
}
