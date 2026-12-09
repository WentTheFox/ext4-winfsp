//! Raw FFI bindings for the vendored e2fsprogs `libext2fs`.
//!
//! The bindings in `bindings.rs` are generated from the headers in
//! `vendor/e2fsprogs` with `scripts/gen-bindings.sh` and committed, so that
//! building this crate needs only a C compiler, not libclang.

#![allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    clippy::all,
    unnecessary_transmutes,
    improper_ctypes,
    improper_ctypes_definitions,
    suspicious_runtime_symbol_definitions
)]

include!("bindings.rs");
