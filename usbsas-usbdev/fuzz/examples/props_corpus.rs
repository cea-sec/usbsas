//! Write the seeds of the `props` target in corpus/props/.

use std::{fs, path::Path};

fn main() -> std::io::Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/props");
    fs::create_dir_all(&dir)?;
    for (name, seed) in usbsas_usbdev_fuzz::seeds() {
        fs::write(dir.join(name), seed)?;
    }
    Ok(())
}
