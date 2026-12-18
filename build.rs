use std::env;

fn main() {
    println!("cargo:rerun-if-changed=native/filter.c");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux")
        || env::var_os("CARGO_FEATURE_OMARCHY").is_none()
    {
        return;
    }

    let pipewire = pkg_config::Config::new()
        .statik(false)
        .cargo_metadata(false)
        .probe("libpipewire-0.3")
        .expect("OurEQ needs PipeWire development files for its Linux target");
    let mut build = cc::Build::new();
    build
        .file("native/filter.c")
        .includes(&pipewire.include_paths)
        .flag("-std=gnu11")
        .flag("-fno-strict-aliasing")
        .flag("-fno-strict-overflow");
    for (key, value) in &pipewire.defines {
        build.define(key, value.as_deref());
    }
    build.compile("oureq-pw-filter");

    // Emit PipeWire after the static shim that references it.
    for path in pipewire.link_paths {
        println!("cargo:rustc-link-search=native={}", path.display());
    }
    for lib in pipewire.libs {
        println!("cargo:rustc-link-lib=dylib={lib}");
    }
}
