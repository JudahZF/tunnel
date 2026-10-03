//! Tunnel conformance: the test vector generator of vectors/README.md.
//!
//! The generator makes every vector set of section 3 (VEC-12) with Tunnel
//! core, as UTF-8 JSON with LF line ends, two-space indents and the key
//! order of the README (VEC-02). Each vector is made from its inputs: the
//! inputs run through Tunnel core to give `expected` ([`format::Operation`]).
//! Every made-up input (sample values, message bytes, key bytes) comes from
//! a fixed seed, so the output is the same on every run.
//!
//! The binary `tunnel-vectors` writes the files into [`VECTOR_DIR`]; with
//! `--check` it fails when a file there differs from the generator output
//! (VEC-01). The crate tests run the same check on the committed files, and
//! read every file back as an independent reader would (VEC-11).

#![allow(
    clippy::struct_field_names,
    reason = "vector structs use the keys of vectors/README.md: every byte string key ends in \
              `_hex` (VEC-03), and some keys repeat their object's name (`lane`, `arrival_ns`)"
)]
#![allow(
    clippy::large_enum_variant,
    reason = "the vectors of a set are built once and serialized"
)]
#![allow(clippy::too_many_lines, reason = "each set is one table of cases")]

use std::path::Path;
use std::{fmt, fs, io};

pub mod format;
pub mod sets;

use format::Rendered;

/// The directory of the committed vector files: `spec/vectors` of this
/// workspace.
pub const VECTOR_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../spec/vectors");

/// How a vector directory differs from the generator output (VEC-01).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Difference {
    /// The file of a set is missing.
    Missing(&'static str),
    /// The file of a set differs from the generator output.
    Changed(&'static str),
    /// A `.json` file that the generator does not make.
    Unexpected(String),
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(set) => write!(f, "{set}.json is missing"),
            Self::Changed(set) => write!(f, "{set}.json differs from the generator output"),
            Self::Unexpected(file) => write!(f, "{file} is not a vector set of the generator"),
        }
    }
}

/// Writes each rendered file as `<set>.json` into `dir` (VEC-01).
///
/// # Errors
///
/// The first I/O error.
pub fn write(dir: &Path, files: &[Rendered]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    for file in files {
        fs::write(dir.join(format!("{}.json", file.set)), &file.json)?;
    }
    Ok(())
}

/// Compares `dir` with the rendered files: the continuous integration check
/// of VEC-01. An empty list means that the directory holds exactly the
/// generator output.
///
/// # Errors
///
/// An I/O error other than a missing file.
pub fn differences(dir: &Path, files: &[Rendered]) -> io::Result<Vec<Difference>> {
    let mut found = Vec::new();
    for file in files {
        match fs::read_to_string(dir.join(format!("{}.json", file.set))) {
            Ok(text) if text == file.json => {}
            Ok(_) => found.push(Difference::Changed(file.set)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                found.push(Difference::Missing(file.set));
            }
            Err(error) => return Err(error),
        }
    }
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name
            .strip_suffix(".json")
            .is_some_and(|set| files.iter().all(|file| file.set != set))
        {
            found.push(Difference::Unexpected(name));
        }
    }
    Ok(found)
}
