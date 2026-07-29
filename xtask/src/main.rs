use std::{
    env,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut arguments = env::args().skip(1);
    let task = arguments
        .next()
        .ok_or_else(|| "Usage: cargo xtask <package|install>".to_owned())?;
    if arguments.next().is_some() {
        return Err("The packaging tasks do not accept additional arguments.".to_owned());
    }

    let project_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| "Could not resolve the Scratchpad project root.".to_owned())?;
    let script = match task.as_str() {
        "package" => project_root.join("scripts/package-macos.sh"),
        "install" => project_root.join("scripts/install-macos.sh"),
        _ => return Err(format!("Unknown task {task:?}. Use package or install.")),
    };

    run_script(project_root, script)
}

fn run_script(project_root: &Path, script: PathBuf) -> Result<(), String> {
    let status = Command::new(&script)
        .current_dir(project_root)
        .status()
        .map_err(|error| format!("Could not start {}: {error}", script.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{} failed with {status}.", script.display()))
    }
}
