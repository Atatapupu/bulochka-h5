fn main() {
    println!("cargo:rerun-if-changed=csrc/equity_c11.c");
    println!("cargo:rerun-if-changed=csrc/equity_c11.h");

    let mut build = cc::Build::new();
    build
        .file("csrc/equity_c11.c")
        .include("csrc")
        .define("POKER_C11_STATIC", None)
        .std("c11")
        .opt_level(3)
        .flag_if_supported("-mpopcnt")
        .flag_if_supported("-ffp-contract=off")
        .flag_if_supported("-Wall")
        .flag_if_supported("-Wextra")
        .flag_if_supported("-Werror");

    if std::env::var_os("PD_NATIVE_CPU").is_some() {
        build.flag_if_supported("-march=native");
    }

    if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
        let norm = manifest_dir.replace('\\', "/");
        build.flag_if_supported(&format!("-ffile-prefix-map={manifest_dir}=/src/crates/pd-equity"));
        build.flag_if_supported(&format!("-ffile-prefix-map={norm}=/src/crates/pd-equity"));
    }

    build.compile("equity_c11");
}
