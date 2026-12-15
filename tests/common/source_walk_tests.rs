// The tests of `source_walk.rs`'s production cut (issue #654), the
// library's `#[cfg(test)] source_walk_tests` module, declared by `#[path]`
// in lib.rs, so they run once and `cargo fmt` reaches them. The planted
// needles (`planted_read(`, …) are names no real source scan looks for.

use crate::source_walk::*;
use std::collections::BTreeSet;

/// Issue #654's positive control: a production read AFTER a mid-file test
/// module is kept. The cut every scan used before (the text before the first
/// `#[cfg(test)]` module) loses it, which is how a scan went blind.
#[test]
fn a_production_read_after_a_mid_file_test_module_is_kept() {
    let src = "fn first() { planted_read(a); }\n\
               #[cfg(test)]\n\
               mod early_tests {\n    fn t() { planted_test_only(b); }\n}\n\
               fn after() { planted_read(c); }\n\
               #[cfg(test)]\n\
               mod tests {\n    fn u() { planted_test_only(d); }\n}\n";
    let prod = production_text(src);
    assert_eq!(prod.matches("planted_read(").count(), 2, "{prod}");
    assert!(prod.contains("planted_read(c)"), "{prod}");
    assert!(!prod.contains("planted_test_only("), "{prod}");
    // The old cuts, for the record: each loses the read after the module.
    for old in [
        src.split("\n#[cfg(test)]\nmod ").next().unwrap(),
        src.split("#[cfg(test)]").next().unwrap(),
    ] {
        assert!(!old.contains("planted_read(c)"), "{old}");
    }
}

/// Any visibility and any name: `pub(crate) mod tests` (contact.rs,
/// log_pages.rs), `pub mod`, `pub(super) mod`, a non-`tests` name.
#[test]
fn a_test_module_of_any_visibility_or_name_is_stripped() {
    for decl in [
        "mod tests",
        "pub(crate) mod tests",
        "pub mod tests",
        "pub(super) mod hook",
        "pub(in crate::volume) mod fixtures",
        "mod density_tests",
    ] {
        let src = format!(
            "fn prod() {{ planted_read(a); }}\n#[cfg(test)]\n{decl} {{\n    \
             fn t() {{ planted_test_only(b); }}\n}}\nfn tail() {{ planted_read(z); }}\n"
        );
        let prod = production_text(&src);
        assert!(!prod.contains("planted_test_only("), "{decl}: {prod}");
        assert!(!prod.contains(decl), "{decl}: {prod}");
        assert!(prod.contains("planted_read(a)"), "{decl}: {prod}");
        assert!(prod.contains("planted_read(z)"), "{decl}: {prod}");
    }
}

/// A module that is compiled only under `test` and something else
/// (`#[cfg(all(test, ..))]`, `test` anywhere among `all`'s arguments) is
/// test code, cut like `#[cfg(test)]`'s, and so is a file it declares; a
/// `cfg` that holds without `test` (`not(test)`, `any(test, ..)`) is not.
/// Backlog #654: `cfg(all(test, ..))` was read as production.
#[test]
fn a_module_compiled_only_under_test_and_more_is_cut() {
    for attr in [
        "#[cfg(all(test, target_os = \"linux\"))]",
        "#[cfg(all(unix, test))]",
        "#[cfg( all( feature = \"x\", test ) )]",
    ] {
        let src = format!(
            "fn prod() {{ planted_read(a); }}\n{attr}\nmod tests {{\n    \
             fn t() {{ planted_test_only(b); }}\n}}\n{attr}\nmod on_disk;\n\
             fn tail() {{ planted_read(z); }}\n"
        );
        let cut = production(&src);
        assert!(
            !cut.text.contains("planted_test_only("),
            "{attr}: {}",
            cut.text
        );
        assert!(cut.text.contains("planted_read(z)"), "{attr}: {}", cut.text);
        assert_eq!(
            cut.mods,
            vec![("on_disk".to_string(), None, true)],
            "{attr}: the file it declares is test-only"
        );
    }
    // Positive control: these hold without `test`, so they are production.
    for attr in [
        "#[cfg(not(test))]",
        "#[cfg(any(test, feature = \"x\"))]",
        "#[cfg(all(unix, not(test)))]",
        "#[cfg(feature = \"test\")]",
    ] {
        let src = format!(
            "{attr}\nmod kept {{\n    fn t() {{ planted_read(b); }}\n}}\n{attr}\nmod on_disk;\n"
        );
        let cut = production(&src);
        assert!(cut.text.contains("planted_read(b)"), "{attr}: {}", cut.text);
        assert_eq!(
            cut.mods,
            vec![("on_disk".to_string(), None, false)],
            "{attr}: the file it declares is production"
        );
    }
}

/// Braces inside the test module's strings, raw strings, chars and
/// comments do not end it early (nor late): the code after it survives and
/// nothing of it leaks.
#[test]
fn braces_in_literals_and_comments_do_not_move_the_cut() {
    let src = r####"fn prod() { planted_read(a); }
#[cfg(test)]
mod tests {
    // a } in a line comment
    /* a } and a { in a block comment, /* nested } */ still in it */
    const S: &str = "a } in a string, and an escaped quote \" }";
    const R: &str = r#"a } in a raw "string" }"#;
    const B: &[u8] = b"}";
    const C: char = '}';
    const O: char = '{';
    const E: char = '\'';
    fn t<'a>(x: &'a str) -> &'a str { planted_test_only(x) }
    mod nested {
        fn deeper() { if true { planted_test_only(1); } }
    }
}
fn after() { planted_read(c); }
"####;
    let prod = production_text(src);
    assert!(!prod.contains("planted_test_only("), "{prod}");
    assert!(!prod.contains("nested"), "{prod}");
    assert!(prod.contains("planted_read(a)"), "{prod}");
    assert!(prod.contains("fn after() { planted_read(c); }"), "{prod}");
}

/// A brace in production's own literals and comments before the module
/// does not throw the module's match off either.
#[test]
fn braces_in_production_literals_before_a_test_module_are_code_neutral() {
    let src = "fn prod() { let s = \"{{{\"; let c = '{'; /* { */ planted_read(a); }\n\
               // {\n\
               #[cfg(test)]\nmod tests {\n    fn t() { planted_test_only(b); }\n}\n\
               fn after() { planted_read(c); }\n";
    let prod = production_text(src);
    assert!(!prod.contains("planted_test_only("), "{prod}");
    assert!(prod.contains("planted_read(c)"), "{prod}");
}

/// `#[cfg(test)]` followed by more attributes, then the module.
#[test]
fn other_attributes_between_cfg_test_and_the_module_are_stripped_with_it() {
    let src = "#[cfg(test)]\n#[allow(clippy::too_many_lines)]\n#[path = \"x.rs\"]\n\
               pub(crate) mod tests {\n    fn t() { planted_test_only(b); }\n}\n\
               fn after() { planted_read(c); }\n";
    let prod = production_text(src);
    assert!(!prod.contains("planted_test_only("), "{prod}");
    assert!(!prod.contains("too_many_lines"), "{prod}");
    assert!(prod.contains("planted_read(c)"), "{prod}");
}

/// An inline `#[cfg(test)]` on a function or a statement is not a module:
/// it stays in the production text (a scan that reads it errs strict). A
/// `#[cfg(test)] mod x;` declaration stays too, its file being what is
/// test-only ([`tree`]).
#[test]
fn an_inline_cfg_test_fn_or_declaration_is_kept() {
    let src = "#[cfg(test)]\nfn helper() { planted_read(a); }\n\
               fn prod() {\n    #[cfg(test)]\n    planted_read(b);\n}\n\
               #[cfg(test)]\nmod other;\n";
    let prod = production_text(src);
    assert_eq!(prod, src);
    let decls = production(src).mods;
    assert_eq!(decls, vec![("other".to_string(), None, true)]);
}

/// Dropped modules are blanked to their newlines: line numbers hold.
#[test]
fn line_numbers_hold_across_a_dropped_module() {
    let src = "a\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\nb\n";
    let prod = production_text(src);
    assert_eq!(prod.lines().count(), src.lines().count());
    assert_eq!(prod.lines().nth(5), Some("b"));
}

/// On the real tree: write.rs's production reaches past its mid-file
/// `shared_place_log` and its trailing modules are cut; the cut on
/// contact.rs's `pub(crate) mod tests` takes most of the file; and
/// [`production_sources`] skips the files only `#[cfg(test)]` reaches.
#[test]
fn the_real_tree_is_cut_at_every_test_module() {
    let write = include_str!("../../src/volume/write.rs");
    let prod = production_text(write);
    assert!(!prod.contains("pub(crate) mod shared_place_log"));
    assert!(!prod.contains("mod layout_3_tables_tests"));
    assert!(prod.contains("fn plan_span_set("));
    // verify.rs (A5) took write.rs's trailing `seal_names_tests` with it.
    let verify = include_str!("../../src/volume/verify.rs");
    let verify_prod = production_text(verify);
    assert!(verify.contains("#[cfg(test)]\nmod seal_names_tests"));
    assert!(!verify_prod.contains("mod seal_names_tests"));
    assert!(!verify_prod.contains("mod tests"));
    assert!(verify_prod.contains("fn seal_names("));
    let contact = include_str!("../../src/tape/contact.rs");
    assert!(contact.contains("#[cfg(test)]\npub(crate) mod tests"));
    let contact_prod = production_text(contact);
    assert!(!contact_prod.contains("pub(crate) fn contains_identifier("));
    assert!(!contact_prod.contains("fn contains_identifier_does_not_accept_a_longer_identifier"));
    assert!(contact_prod.contains("pub const IDENTITY_REASONS"));

    let sources = production_sources();
    assert!(sources.len() > 100, "{} files", sources.len());
    let names: BTreeSet<&str> = sources.iter().map(|(p, _)| p.as_str()).collect();
    for p in ["lib.rs", "volume/write.rs", "tape/contact.rs"] {
        assert!(names.contains(p), "{p} was read");
    }
    for p in ["volume/cost_budget.rs", "volume/span_proofs.rs"] {
        assert!(!names.contains(p), "{p} is test-only, skipped");
    }
    // The walk's own include is cut from lib.rs's production text, and this
    // module, a test module declared by `#[path]` outside `src/`, is no file
    // of the tree: the walk skips it rather than looking for it under src/.
    let lib = &sources.iter().find(|(p, _)| p == "lib.rs").unwrap().1;
    assert!(!lib.contains("include!(\"../tests/common/source_walk.rs\")"));
    let lib_full = include_str!("../../src/lib.rs");
    assert!(
        production(lib_full).mods.contains(&(
            "source_walk_tests".to_string(),
            Some("../tests/common/source_walk_tests.rs".to_string()),
            true
        )),
        "positive control: lib.rs declares this module by #[path], under #[cfg(test)]"
    );
    let src = crate_root().join("src");
    assert!(tree().test_only.iter().all(|f| f.starts_with(&src)));
}
