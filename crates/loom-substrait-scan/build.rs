fn main() {
    println!("cargo:rerun-if-changed=scan.proto");
    let schema = protox::compile(["scan.proto"], ["."]).expect("valid Loom scan extension");
    prost_build::Config::new()
        .compile_fds(schema)
        .expect("generate Loom scan extension");
}
