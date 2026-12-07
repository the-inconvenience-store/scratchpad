use std::process::Command;

#[test]
fn native_cli_prints_help_and_version() -> anyhow::Result<()> {
    let run = |arg| {
        Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .args(["--scratchpad-cli", arg])
            .output()
    };
    let help = run("--help")?;
    assert!(help.status.success(), "{:?}", help.stderr);
    assert!(std::str::from_utf8(&help.stdout)?.starts_with("Usage: sp"));

    let version = run("--version")?;
    assert!(version.status.success(), "{:?}", version.stderr);
    assert_eq!(
        std::str::from_utf8(&version.stdout)?.trim_end(),
        concat!("sp ", env!("CARGO_PKG_VERSION"))
    );
    Ok(())
}
