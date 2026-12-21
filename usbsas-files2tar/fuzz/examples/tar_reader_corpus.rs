//! Write the seeds of the `tar_reader` target in corpus/tar_reader/.

use std::{fs, path::Path};

fn main() -> std::io::Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/tar_reader");
    fs::create_dir_all(&dir)?;
    for (name, seed) in usbsas_files2tar_fuzz::reader::seeds() {
        fs::write(dir.join(name), seed)?;
    }
    Ok(())
}
