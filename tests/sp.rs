use std::{os::unix::fs::symlink, process::Command};

#[test]
fn installed_command_prints_help_and_version() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let sp = directory.path().join("sp");
    symlink(env!("CARGO_BIN_EXE_scratchpad"), &sp)?;

    let help = Command::new(&sp).arg("--help").output()?;
    assert!(help.status.success(), "{:?}", help.stderr);
    assert!(std::str::from_utf8(&help.stdout)?.starts_with("Usage: sp"));

    let version = Command::new(&sp).arg("--version").output()?;
    assert!(version.status.success(), "{:?}", version.stderr);
    assert_eq!(
        std::str::from_utf8(&version.stdout)?.trim_end(),
        concat!("sp ", env!("CARGO_PKG_VERSION"))
    );
    Ok(())
}
