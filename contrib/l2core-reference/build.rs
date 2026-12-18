fn main() {
    println!("cargo:rerun-if-changed=physical.proto");
    let schema = protox::compile(["physical.proto"], ["."]).expect("valid Loom physical extension");
    prost_build::Config::new()
        .compile_fds(schema)
        .expect("generate Loom physical extension");
}
