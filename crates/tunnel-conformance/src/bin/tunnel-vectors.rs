//! `tunnel-vectors`: writes every vector file of vectors/README.md into a
//! directory, or with `--check` fails when a file there differs from the
//! generator output (VEC-01).
//!
//! ```text
//! tunnel-vectors [--out <dir>] [--check]
//! ```
//!
//! The default directory is `spec/vectors` of this workspace.

use std::path::PathBuf;
use std::process::ExitCode;

use tunnel_conformance::{VECTOR_DIR, differences, sets, write};

const USAGE: &str = "usage: tunnel-vectors [--out <dir>] [--check]";

fn main() -> ExitCode {
    run().unwrap_or_else(|message| {
        eprintln!("{message}");
        ExitCode::FAILURE
    })
}

fn run() -> Result<ExitCode, String> {
    let mut dir = PathBuf::from(VECTOR_DIR);
    let mut check = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--out" => dir = args.next().ok_or(USAGE)?.into(),
            _ => return Err(USAGE.into()),
        }
    }

    let files = sets::all();
    let shown = dir.display();
    if !check {
        write(&dir, &files).map_err(|error| format!("{shown}: {error}"))?;
        println!("wrote {} vector files to {shown}", files.len());
        return Ok(ExitCode::SUCCESS);
    }
    let found = differences(&dir, &files).map_err(|error| format!("{shown}: {error}"))?;
    if found.is_empty() {
        println!(
            "{} vector files in {shown} match the generator",
            files.len()
        );
        return Ok(ExitCode::SUCCESS);
    }
    for difference in found {
        eprintln!("{shown}: {difference}");
    }
    eprintln!("run tunnel-vectors to write the files again");
    Ok(ExitCode::FAILURE)
}
