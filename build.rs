use std::process::Command;

fn main() {
    let version = Command::new(if cfg!(windows) { "git.exe" } else { "git" })
        .args(["describe", "--tags"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| parse_describe(&out.stdout))
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into());

    println!("cargo:rustc-env=CARGO_CRATEFLOW_VERSION={version}");
}

fn parse_describe(input: &[u8]) -> Option<String> {
    let input = std::str::from_utf8(input).ok()?;
    Some(input.trim().trim_start_matches('v').to_owned())
}
