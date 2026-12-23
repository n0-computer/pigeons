use std::{env, io};

fn main() -> io::Result<()> {
    // With the manifest, Windows 11 24H2 and later start the user service at
    // sign-in without a console window.
    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest::embed_manifest_file("pigeons.exe.manifest")?;
    }
    println!("cargo:rerun-if-changed=pigeons.exe.manifest");
    Ok(())
}
