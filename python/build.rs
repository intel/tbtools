// Build script for the Python bindings
//
// Copyright (C) 2026, Intel Corporation
// Author: Mika Westerberg <westeri@kernel.org>

fn main() {
    // The Python symbols are resolved when the module is loaded. The macOS linker
    // needs to be told about that.
    pyo3_build_config::add_extension_module_link_args();
}
