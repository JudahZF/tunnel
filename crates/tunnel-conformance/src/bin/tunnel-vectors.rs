//! `tunnel-vectors`: writes every vector file of vectors/README.md into
//! `spec/vectors` of this workspace (VEC-01). The test `committed` fails
//! when a file there differs from the generator output.

use std::path::Path;

use tunnel_conformance::{VECTOR_DIR, sets, write};

fn main() -> std::io::Result<()> {
    if std::env::args().len() > 1 {
        return Err(std::io::Error::other(
            "tunnel-vectors takes no options: it replaces the committed files",
        ));
    }
    let files = sets::all();
    write(Path::new(VECTOR_DIR), &files)?;
    println!("wrote {} vector files to {VECTOR_DIR}", files.len());
    Ok(())
}
