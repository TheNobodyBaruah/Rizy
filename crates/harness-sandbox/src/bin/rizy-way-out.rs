//! Runs inside a sandbox, before the real program. See `harness_sandbox::open_way_out`.

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    eprintln!(
        "rizy: {}",
        harness_sandbox::open_way_out(std::env::args_os().skip(1))
    );
    std::process::ExitCode::from(126)
}
