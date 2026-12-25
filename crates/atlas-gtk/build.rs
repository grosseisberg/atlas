use std::{env, error::Error, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=../../po");
    let out = env::var_os("OUT_DIR").ok_or("Cargo did not set OUT_DIR")?;
    atlas_i18n::compile(Path::new("../../po"), Path::new(&out))
}
