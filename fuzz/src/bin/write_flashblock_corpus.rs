use std::{env, fs, io, path::PathBuf};

fn main() -> io::Result<()> {
    let output = env::args_os().nth(1).map(PathBuf::from).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "expected a corpus directory")
    })?;
    fs::create_dir_all(&output)?;
    for (name, data) in world_chain_fuzz::flashblock_seeds() {
        fs::write(output.join(name), data)?;
    }
    Ok(())
}
