//! Write the seeds of the `report` target in corpus/report/.

use std::{fs, path::Path};

fn main() -> std::io::Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/report");
    fs::create_dir_all(&dir)?;
    for (name, seed) in usbsas_hid_fuzz::seeds() {
        fs::write(dir.join(name), seed)?;
    }
    Ok(())
}
