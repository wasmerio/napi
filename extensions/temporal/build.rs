use std::{env, path::PathBuf, process::Command};

fn main() {
    // Use the generated headers from the exact crate linked into the archive.
    // Cargo also resolves vendored dependencies and alternate registries here.
    let output = Command::new(env::var_os("CARGO").unwrap())
        .args([
            "metadata",
            "--format-version=1",
            "--locked",
            "--offline",
            "--filter-platform",
        ])
        .arg(env::var("TARGET").unwrap())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let capi = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "temporal_capi")
        .unwrap();
    let manifest = PathBuf::from(capi["manifest_path"].as_str().unwrap());
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=../../include");
    println!("cargo:rerun-if-changed=Cargo.lock");
    cc::Build::new()
        .cpp(true)
        .std("c++20")
        .flag_if_supported("/EHsc")
        .define("NAPI_EXTERN", Some(""))
        .define("NAPI_EXTENSION_WASMER_EXTERN", Some(""))
        .include("../../include")
        .include(manifest.parent().unwrap().join("bindings/cpp"))
        .file("src/bindings.cc")
        .compile("temporal_bindings");
}
