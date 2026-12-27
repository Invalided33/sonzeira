#!/usr/bin/env -S cargo -Zscript
---
[package]
edition = "2024"

[dependencies]
brotli = "9"
---
//! Packs a file for the updates, as `release.sh` needs it: `pack.rs FILE PACKED`

use std::fs::File;

fn main() -> std::io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mut next = || args.next().expect("FILE and PACKED");
    let (mut file, mut packed) = (File::open(next())?, File::create(next())?);
    // As small as it gets, and unpacked with a window of 4 MB.
    brotli::BrotliCompress(&mut file, &mut packed, &Default::default())?;
    Ok(())
}
