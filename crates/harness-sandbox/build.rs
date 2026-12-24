//! Fails the build, with an explanation, if this crate breaks the layering rules. Then builds the
//! first program of a virtual machine, which becomes part of this crate.

use std::{env, path::Path, process::Command};

fn main() {
    harness_layering::enforce();
    if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|system| system == "linux")
        && let Err(error) = build_guest()
    {
        println!("cargo::error=the first program of a virtual machine: {error}");
    }
}

/// It has to contain everything it needs, because it starts in a machine without any libraries.
fn build_guest() -> Result<(), String> {
    let variable = |name| env::var(name).map_err(|_| format!("cargo did not set {name}"));
    let place = Path::new(&variable("OUT_DIR")?).join("guest");
    let mut rustc = Command::new(variable("RUSTC")?);
    rustc.args([
        "--edition=2024",
        "--crate-type=bin",
        "--crate-name=rizy_guest",
    ]);
    rustc.args(["--target", &variable("TARGET")?]);
    for option in [
        "opt-level=s",
        "panic=abort",
        "strip=symbols",
        "target-feature=+crt-static",
    ] {
        rustc.args(["-C", option]);
    }
    rustc.arg("-o").arg(place).arg("src/guest.rs");
    match rustc.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("the compiler ended with {status}")),
        Err(error) => Err(format!("the compiler cannot be started: {error}")),
    }
}
