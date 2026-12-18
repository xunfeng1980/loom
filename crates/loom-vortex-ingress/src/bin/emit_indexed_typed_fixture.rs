//! Emit a deterministic typed Indexed input and its standard Substrait sidecar.

use std::env;
use std::fs;
use std::path::PathBuf;

use loom_vortex_ingress::fixture::{
    generate_indexed_typed_fixture, INDEXED_TYPED_FIXTURE_BASENAME,
};

fn main() {
    let out_dir = env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/loom-indexed-typed"));
    fs::create_dir_all(&out_dir).expect("create output directory");

    let fixture = generate_indexed_typed_fixture().expect("generate typed Indexed fixture");
    let input_path = out_dir.join(INDEXED_TYPED_FIXTURE_BASENAME);
    let sidecar_path = out_dir.join(format!("{INDEXED_TYPED_FIXTURE_BASENAME}.substrait"));
    fs::write(&input_path, &fixture.input).expect("write Indexed input");
    fs::write(&sidecar_path, &fixture.sidecar).expect("write Indexed sidecar");

    let columns = fixture
        .plan
        .fields
        .iter()
        .map(|field| field.name.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let manifest = format!(
        "name\tformat\trows\tcolumns\ntyped-columns\tIndexed/typed\t{}\t{columns}\n",
        fixture.rows
    );
    fs::write(out_dir.join("manifest.tsv"), manifest).expect("write manifest");

    println!(
        "wrote {} ({} bytes) + {}",
        input_path.display(),
        fixture.input.len(),
        sidecar_path.display()
    );
}
