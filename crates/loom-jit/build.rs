#[cfg(not(feature = "jit"))]
fn main() {}

#[cfg(feature = "jit")]
fn main() {
    use std::{env, process::Command};
    println!("cargo:rerun-if-env-changed=LLVM_CONFIG");
    println!("cargo:rerun-if-env-changed=LOOM_STATIC_ZSTD_DIR");
    println!("cargo:rerun-if-changed=native/orc.cpp");
    println!("cargo:rerun-if-changed=native/loom_orc.hpp");
    let tool = env::var("LLVM_CONFIG").unwrap_or_else(|_| {
        [
            "llvm-config",
            "llvm-config-22",
            "llvm-config-21",
            "llvm-config-20",
            "/opt/homebrew/opt/llvm/bin/llvm-config",
            "/usr/local/opt/llvm/bin/llvm-config",
        ]
        .into_iter()
        .find(|tool| {
            Command::new(tool)
                .arg("--version")
                .output()
                .is_ok_and(|r| r.status.success())
        })
        .expect("set LLVM_CONFIG to llvm-config (shared LLVM)")
        .to_owned()
    });
    let config = |args: &[&str]| {
        let out = Command::new(&tool)
            .args(args)
            .output()
            .expect("could not run LLVM_CONFIG");
        assert!(
            out.status.success(),
            "{} {args:?}: {}",
            tool,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let lib = config(&["--libdir"]);
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .warnings(false)
        .include(config(&["--includedir"]))
        .file("native/orc.cpp")
        .compile("loom_jit_orc");
    println!("cargo:rustc-link-search=native={lib}");
    // Standalone readers can carry LLVM's native ORC components. Keep the
    // component archives out of the intermediate Rust rlib.
    if let Ok(zstd) = env::var("LOOM_STATIC_ZSTD_DIR") {
        let os = env::var("CARGO_CFG_TARGET_OS").unwrap();
        assert!(matches!(os.as_str(), "macos" | "linux"));
        for flag in
            config(&["--link-static", "--libs", "orcjit", "native", "asmparser"]).split_whitespace()
        {
            let name = flag.strip_prefix("-l").expect("expected LLVM component");
            println!("cargo:rustc-link-lib=static:-bundle={name}");
        }
        println!("cargo:rustc-link-search=native={zstd}");
        // libzstd ships both .a and .dylib. Bundle its small static archive
        // so ld cannot select the Homebrew dylib at the final link.
        println!("cargo:rustc-link-lib=static=zstd");
        if os == "linux" {
            println!("cargo:rustc-link-lib=static=z");
        } else {
            println!("cargo:rustc-link-lib=z");
        }
        return;
    }
    for flag in
        config(&["--link-shared", "--libs", "orcjit", "native", "asmparser"]).split_whitespace()
    {
        println!(
            "cargo:rustc-link-lib=dylib={}",
            flag.strip_prefix("-l")
                .expect("expected shared LLVM library")
        );
    }
    if env::var("CARGO_CFG_TARGET_FAMILY").as_deref() == Ok("unix") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{lib}");
    }
}
