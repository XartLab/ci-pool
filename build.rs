//! Puts the Linux half of ci-pool inside the Windows binary, so one file installs everything.
//! `CI_POOL_GUEST_BIN` names the built guest binary (deploy/build.ps1 sets it); without it the
//! slot is empty and `ci-pool setup` keeps whatever guest binary the distro already has.
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=CI_POOL_GUEST_BIN");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("guest.bin");
    match env::var("CI_POOL_GUEST_BIN") {
        Ok(p) if !p.is_empty() => {
            println!("cargo:rerun-if-changed={p}");
            fs::copy(&p, &out).unwrap_or_else(|e| panic!("CI_POOL_GUEST_BIN={p}: {e}"));
        }
        _ => fs::write(&out, b"").unwrap(),
    }
}
