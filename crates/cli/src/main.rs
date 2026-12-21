use std::process::ExitCode;

fn main() -> ExitCode {
    let code = rushdrop_cli::run_cli_from_env();
    ExitCode::from(code.clamp(0, 255) as u8)
}
