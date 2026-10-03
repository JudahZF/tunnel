//! VEC-01: the committed vector files are exactly the generator output,
//! and the check that continuous integration runs finds every difference.

use std::fs;
use std::path::{Path, PathBuf};

use tunnel_conformance::{Difference, VECTOR_DIR, differences, sets, write};

/// The vectors cannot drift from the code: regenerating them in memory
/// gives the committed files byte for byte. Run `tunnel-vectors` after a
/// change to Tunnel core or to the generator.
#[test]
fn committed_files_equal_the_generator_output() {
    let found = differences(Path::new(VECTOR_DIR), &sets::all()).expect("spec/vectors is readable");
    assert!(
        found.is_empty(),
        "spec/vectors differs from the generator: {found:?}. Run tunnel-vectors."
    );
}

/// `tunnel-vectors --check` reports a changed file, a missing file and a
/// file that the generator does not make.
#[test]
fn check_finds_each_kind_of_difference() {
    let dir = scratch_dir("check");
    let files = sets::all();
    write(&dir, &files).expect("the scratch directory is writable");
    assert_eq!(differences(&dir, &files).expect("readable"), []);

    let (changed, missing) = (files[0].set, files[1].set);
    fs::write(dir.join(format!("{changed}.json")), "{}\n").expect("writable");
    fs::remove_file(dir.join(format!("{missing}.json"))).expect("removable");
    fs::write(dir.join("old-set.json"), "{}\n").expect("writable");
    assert_eq!(
        differences(&dir, &files).expect("readable"),
        [
            Difference::Changed(changed),
            Difference::Missing(missing),
            Difference::Unexpected("old-set.json".into()),
        ]
    );
    fs::remove_dir_all(&dir).expect("removable");
}

/// An empty directory of this test process under the system temp dir.
fn scratch_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("tunnel-conformance-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("the temp dir is writable");
    dir
}
