//! Dev-only exporter. Use the same Serde metadata parser as the derive macros.
mod emit;
#[cfg(test)]
mod roundtrip;

use serde_derive_internals::{Ctxt, Derive, ast::Container};
use std::{
    error::Error,
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
use syn::{DeriveInput, Item};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const DESKTOP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/desktop");
const OUTPUT: &str = "lib/generated/protocol.dart";

fn run_dart(args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let sdk = Path::new(DESKTOP)
        .join("../../target/flutter-sdk-3.50.4/flutter/bin/cache/dart-sdk/bin/dart.exe");
    let mut cmd = if sdk.is_file() {
        Command::new(sdk)
    } else {
        Command::new("dart")
    };
    let mut child = cmd
        .current_dir(DESKTOP)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let written = child
        .stdin
        .take()
        .ok_or("missing Dart stdin")?
        .write_all(input);
    let result = child.wait_with_output()?;
    if !result.status.success() {
        return Err(format!("Dart {args:?} failed: {}", result.status).into());
    }
    written?;
    Ok(result.stdout)
}

fn bindings() -> Result<String> {
    let mut source = emit::preamble();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![root.join("lib.rs")];
    while let Some(file) = files.pop() {
        for item in syn::parse_file(&fs::read_to_string(file)?)?.items {
            let input = match item {
                Item::Mod(module) if module.content.is_none() => {
                    files.push(root.join(format!("{}.rs", module.ident)));
                    continue;
                }
                Item::Struct(item) => DeriveInput::from(item),
                Item::Enum(item) => DeriveInput::from(item),
                _ => continue,
            };
            let context = Ctxt::new();
            let model = Container::from_ast(&context, &input, Derive::Deserialize);
            context.check()?;
            emit::container(&mut source, &model.ok_or("invalid Serde container")?)?;
        }
    }
    let bytes = run_dart(
        &[
            "format",
            "--language-version=3.14",
            "--output=show",
            "--summary=none",
        ],
        source.as_bytes(),
    )?;
    Ok(String::from_utf8(bytes)?.replace("\r\n", "\n"))
}

fn main() -> Result<()> {
    let path = Path::new(DESKTOP).join(OUTPUT);
    let generated = bindings()?;
    if !fs::read(&path).is_ok_and(|existing| existing == generated.as_bytes()) {
        fs::create_dir_all(path.parent().ok_or("missing output directory")?)?;
        fs::write(path, generated)?;
    }
    Ok(())
}

#[test]
fn reproducible_and_current() -> Result<()> {
    let generated = bindings()?;
    assert!(
        generated == bindings()?,
        "Dart generation is nondeterministic"
    );
    assert!(
        fs::read(Path::new(DESKTOP).join(OUTPUT))? == generated.as_bytes(),
        "Run cargo run --locked -p flint-protocol --example export_dart"
    );
    Ok(())
}
