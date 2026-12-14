fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    link_with_pkg_config_or_fallback("libvirt", "virt");
    link_with_pkg_config_or_fallback("libvirt-qemu", "virt-qemu");

    #[cfg(feature = "spdk")]
    build_spdk();
}

#[cfg(feature = "spdk")]
fn build_spdk() {
    use std::{env, path::PathBuf, process::Command};

    assert!(
        env::var_os("HOST") == env::var_os("TARGET")
            && env::var("CARGO_CFG_TARGET_OS").unwrap() == "linux",
        "SPDK requires a native Linux build"
    );
    println!("cargo:rerun-if-changed=storage/spdk/build.sh");
    for key in [
        "CARGO_TARGET_DIR",
        "CC",
        "CXX",
        "CFLAGS",
        "CXXFLAGS",
        "LDFLAGS",
    ] {
        println!("cargo:rerun-if-env-changed={key}");
    }

    // vhost is a standalone process, shared by qtr's debug and release builds.
    let out = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target"))
        .join("qtr-spdk");
    let status = Command::new("bash")
        .arg("storage/spdk/build.sh")
        .arg(out)
        .arg(if cfg!(feature = "spdk-debug") {
            "debug"
        } else {
            "release"
        })
        .env("JOBS", env::var_os("NUM_JOBS").unwrap())
        .status()
        .expect("failed to start the SPDK build");
    assert!(status.success(), "SPDK build failed: {status}");
}

fn link_with_pkg_config_or_fallback(package: &str, library: &str) {
    if pkg_config::Config::new().probe(package).is_err() {
        println!("cargo:rustc-link-lib={library}");
    }
}
