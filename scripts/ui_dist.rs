//! Filter the host assets without mutating the shared UI source or the other build profile.
use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub fn without_library(source: &Path) -> std::io::Result<PathBuf> {
    println!("cargo:rerun-if-changed={}", source.display());
    let dest = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("web-ui");
    // This directory is owned by this build script. Do not retain deleted files.
    if dest.exists() {
        fs::remove_dir_all(&dest)?;
    }
    copy_dir(source, &dest, source)?;
    fs::write(
        dest.join("builtin-pages.mjs"),
        "export function builtinPage(){return undefined;}\n",
    )?;
    dest.canonicalize()
}

fn copy_dir(source: &Path, dest: &Path, root: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        if path == root.join("builtins/library") || path == root.join("builtin-pages.mjs") {
            continue;
        }
        let out = dest.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_dir(&path, &out, root)?;
        } else if kind.is_file() {
            fs::copy(path, out)?;
        }
    }
    Ok(())
}
