use std::env;

const MIGRATION: &str = "loom-sql standalone execution is retired.\n\
Use `loom compile QUERY.sql [--schema FORMAT.ksy] -o PROGRAM.substrait` to produce substrait-l2core/1,\n\
then `loom run PROGRAM.substrait [--input FILE|-]` to execute through substrait-l2core.";

fn main() {
    if env::args()
        .skip(1)
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        println!("{MIGRATION}");
        return;
    }
    eprintln!("{MIGRATION}");
    std::process::exit(2);
}
