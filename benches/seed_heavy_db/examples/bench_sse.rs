//! cargo run --release --locked -p seed_heavy_db --example bench_sse -- --iterations 100
//! This package has no locked edge to flint-core. Link the driver against the
//! exact artifacts of one locked Cargo build, never a wildcard in target/.
use serde_json::Value;
use std::{
    collections::BTreeSet,
    env,
    error::Error,
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn compile(package: &Path, dir: &Path, binary: &Path) -> Result<()> {
    let mut cargo = Command::new(env!("CARGO"));
    cargo.current_dir(package).args([
        "build",
        "--locked",
        "--lib",
        "-p",
        "flint-core",
        "--message-format=json-render-diagnostics",
    ]);
    if !cfg!(debug_assertions) {
        cargo.arg("--release");
    }
    let mut rustc = Command::new("rustc");
    let mut dirs = BTreeSet::new();
    let args = dir.join("link.args");
    // A response file keeps the per-crate search paths under the Windows command line limit.
    let mut flags = fs::File::create_new(&args)?;
    let mut child = cargo.stdout(Stdio::piped()).spawn()?;
    let artifacts = (|| -> Result<()> {
        let output = child.stdout.take().ok_or("missing Cargo output")?;
        for line in BufReader::new(output).lines() {
            let msg: Value = serde_json::from_str(&line?)?;
            if msg["reason"] == "build-script-executed" {
                for path in msg["linked_paths"]
                    .as_array()
                    .ok_or("missing native paths")?
                {
                    rustc
                        .arg("-L")
                        .arg(path.as_str().ok_or("invalid link path")?);
                }
            }
            if msg["reason"] != "compiler-artifact" {
                continue;
            }
            let name = msg["target"]["name"]
                .as_str()
                .ok_or("missing Cargo target")?;
            for file in msg["filenames"].as_array().ok_or("missing artifacts")? {
                let file = file.as_str().ok_or("invalid Cargo path")?;
                // Transitive derive macros are dynamic libraries, also in separate directories.
                if file.ends_with(".rlib") || file.ends_with(env::consts::DLL_SUFFIX) {
                    let parent = Path::new(file)
                        .parent()
                        .ok_or("missing artifact directory")?;
                    if dirs.insert(parent.to_owned()) {
                        writeln!(flags, "-Ldependency={}", parent.display())?;
                    }
                    if matches!(name, "flint_core" | "flint_protocol" | "serde_json") {
                        writeln!(flags, "--extern={name}={file}")?;
                    }
                }
            }
        }
        Ok(())
    })();
    let status = child.wait()?;
    artifacts?;
    if !status.success() {
        return Err("locked flint-core build failed".into());
    }
    drop(flags);
    rustc
        .current_dir(package)
        .args([
            "--edition=2024",
            "-Funsafe_code",
            "-Dwarnings",
            "examples/sse/driver.rs",
        ])
        .arg(format!("@{}", args.display()))
        .arg("-o")
        .arg(binary);
    if !cfg!(debug_assertions) {
        rustc.arg("-O");
    }
    if cfg!(test) {
        rustc.arg("--test");
    }
    if !rustc.status()?.success() {
        return Err("SSE driver compilation failed".into());
    }
    Ok(())
}

fn launch(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<()> {
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let tmp = package.join("../../TMP");
    fs::create_dir_all(&tmp)?;
    let dir = tempfile::Builder::new().prefix("sse-").tempdir_in(tmp)?;
    let binary = dir
        .path()
        .join(format!("measure{}", env::consts::EXE_SUFFIX));
    compile(package, dir.path(), &binary)?;
    let status = Command::new(binary).args(args).status()?;
    dir.close()?;
    if !status.success() {
        return Err("SSE benchmark failed".into());
    }
    Ok(())
}

fn main() -> Result<()> {
    launch(env::args_os().skip(1))
}

#[test]
fn run_decoder_unit_tests() -> Result<()> {
    launch([])
}
