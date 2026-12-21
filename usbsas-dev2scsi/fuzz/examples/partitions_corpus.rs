//! Write the seeds of the `partitions` target in corpus/partitions/.

use std::{fs, path::Path};

fn main() -> std::io::Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/partitions");
    fs::create_dir_all(&dir)?;
    for (name, image) in usbsas_dev2scsi_fuzz::seeds::all() {
        fs::write(dir.join(name), image)?;
    }
    Ok(())
}
