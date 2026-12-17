use anyhow::{bail, Context, Result};
use loom_jit_fuzz::{
    case::{Case, StreamCase},
    decode, dump,
    oracle::{run_buffer, run_stream},
    seeds,
};
use std::{env, fs, path::Path};

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [command, directory] if command == "write-seeds" => write_seeds(Path::new(directory)),
        [command] if command == "write-seeds" => write_seeds(Path::new("corpus")),
        [target, artifact] if target == "buffer" || target == "jit_buffer" => {
            replay_buffer(Path::new(artifact))
        }
        [target, artifact] if target == "stream" || target == "jit_stream" => {
            replay_stream(Path::new(artifact))
        }
        _ => bail!(
            "usage: replay <jit_buffer|jit_stream> <artifact-or-json>\n       replay write-seeds [corpus-directory]"
        ),
    }
}

fn replay_buffer(path: &Path) -> Result<()> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let case =
        decode::<Case>(&bytes).context("artifact is neither Case JSON nor an arbitrary Case")?;
    println!("{}", dump(&case));
    let comparison = run_buffer(&case)?;
    println!("{comparison:?}");
    Ok(())
}

fn replay_stream(path: &Path) -> Result<()> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let case = decode::<StreamCase>(&bytes)
        .context("artifact is neither StreamCase JSON nor an arbitrary StreamCase")?;
    println!("{}", dump(&case));
    let comparison = run_stream(&case)?;
    println!("{comparison:?}");
    Ok(())
}

fn write_seeds(root: &Path) -> Result<()> {
    let buffer = root.join("jit_buffer");
    let stream = root.join("jit_stream");
    fs::create_dir_all(&buffer)?;
    fs::create_dir_all(&stream)?;
    for seed in seeds::buffer() {
        let path = buffer.join(format!("{}.json", seed.name));
        fs::write(&path, format!("{}\n", dump(&seed.case)))?;
        println!("wrote {}", path.display());
    }
    for seed in seeds::stream() {
        let path = stream.join(format!("{}.json", seed.name));
        fs::write(&path, format!("{}\n", dump(&seed.case)))?;
        println!("wrote {}", path.display());
    }
    Ok(())
}
