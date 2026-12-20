#[cfg(not(feature = "jit"))]
fn main() {}

#[cfg(feature = "jit")]
fn main() {
    use std::{env, process::Command};
    println!("cargo:rerun-if-env-changed=LLVM_CONFIG");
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
