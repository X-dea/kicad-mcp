//! Compiles the pinned upstream KiCad `.proto` definitions into Rust wire types
//! and a binary `FileDescriptorSet` used for runtime reflection.
//!
//! If `PROTOC` is not set (or empty) in the environment, configures
//! `prost-build` to use the vendored `protoc` binary and well-known protobuf
//! include directory shipped by `protoc-bin-vendored`.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-env-changed=PROTOC");
    println!("cargo:rerun-if-env-changed=PROTOC_INCLUDE");

    let mut config = prost_build::Config::new();
    let mut includes = vec![PathBuf::from("proto")];

    let has_system_protoc = env::var_os("PROTOC").is_some_and(|v| !v.is_empty());
    if !has_system_protoc {
        let protoc = protoc_bin_vendored::protoc_bin_path().map_err(io::Error::other)?;
        config.protoc_executable(protoc);
    }

    let has_protoc_include = env::var_os("PROTOC_INCLUDE").is_some_and(|v| !v.is_empty());
    if !has_protoc_include && let Ok(vendored_include) = protoc_bin_vendored::include_path() {
        includes.push(vendored_include);
    }

    let mut sources = Vec::new();
    collect_proto_sources(Path::new("proto"), &mut sources)?;
    sources.sort();
    for source in &sources {
        println!("cargo:rerun-if-changed={}", source.display());
    }

    let out_dir = PathBuf::from(
        env::var_os("OUT_DIR").ok_or_else(|| io::Error::other("Cargo did not set OUT_DIR"))?,
    );

    config
        .enable_type_names()
        .type_name_domain(["."], "type.googleapis.com")
        .disable_comments(["."])
        .skip_source_info()
        .file_descriptor_set_path(out_dir.join("kicad.bin"))
        .include_file("kicad.rs")
        .compile_protos(&sources, &includes)
}

fn collect_proto_sources(dir: &Path, paths: &mut Vec<PathBuf>) -> io::Result<()> {
    println!("cargo:rerun-if-changed={}", dir.display());
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_proto_sources(&path, paths)?;
        } else if path.extension().is_some_and(|ext| ext == "proto") {
            paths.push(path);
        }
    }
    Ok(())
}
