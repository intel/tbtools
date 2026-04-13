// Build script for the eBPF skeleton file
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

#[cfg(feature = "bpf")]
const SRC: &str = "src/bpf/fixup.bpf.c";
#[cfg(feature = "bpf")]
const VMLINUX: &str = "src/bpf/vmlinux.h";

#[cfg(feature = "bpf")]
fn build_skeleton() {
    use libbpf_cargo::SkeletonBuilder;
    use std::path::PathBuf;

    let out = PathBuf::from(SRC.replace(".bpf.c", ".skel.rs"));

    SkeletonBuilder::new()
        .source(SRC)
        .build_and_generate(&out)
        .unwrap();

    println!("cargo:rerun-if-changed={SRC}");
    println!("cargo:rerun-if-changed={VMLINUX}");
}

// Nothing to do if the "bpf" feature is not enabled.
#[cfg(not(feature = "bpf"))]
fn build_skeleton() {}

fn main() {
    build_skeleton();
}
