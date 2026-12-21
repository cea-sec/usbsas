//! Write the seeds of the `descriptors` target in corpus/descriptors/.

use std::{fs, path::Path};

fn main() -> std::io::Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/descriptors");
    fs::create_dir_all(&dir)?;
    for (name, seed) in usbsas_mass_storage_fuzz::descriptors::seeds() {
        fs::write(dir.join(name), seed)?;
    }
    Ok(())
}
