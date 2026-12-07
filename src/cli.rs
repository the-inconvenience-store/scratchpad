use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, ErrorKind, Write as _},
    os::unix::{ffi::OsStringExt as _, fs::symlink},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context as _, Result, bail};
use directories::UserDirs;
use gpui::{Context, Window};

use crate::{
    app::Scratchpad,
    language::{detect_syntax, syntax_for_path},
};

const BUNDLE_ID: &str = "dev.scratchpad.Scratchpad";
const LEGACY_CLI_SCRIPT: &[u8] =
    b"#!/bin/sh\nexec /usr/bin/open -b dev.scratchpad.Scratchpad -- \"$@\"\n";
const HELP: &str = "\
Usage: sp
       sp <file>...
       sp open [--] <file>...

With no arguments, open Scratchpad. With files, import them into the active document.

Options:
  -h, --help     Print help without opening Scratchpad
  -V, --version  Print the Scratchpad version";

pub(crate) fn invoked_as_cli(program: &OsStr) -> bool {
    Path::new(program).file_name() == Some(OsStr::new("sp"))
}

pub(crate) fn run(args: Vec<OsString>) -> Result<()> {
    let paths = match args.as_slice() {
        [arg] if arg == "--help" || arg == "-h" => {
            writeln!(io::stdout().lock(), "{HELP}")?;
            return Ok(());
        }
        [arg] if arg == "--version" || arg == "-V" => {
            writeln!(io::stdout().lock(), "sp {}", env!("CARGO_PKG_VERSION"))?;
            return Ok(());
        }
        [arg, rest @ ..] if arg == "open" => {
            let paths = if rest.first().is_some_and(|arg| arg == "--") {
                &rest[1..]
            } else {
                rest
            };
            if paths.is_empty() {
                bail!("sp open requires a file; see sp --help");
            }
            paths
        }
        paths => paths,
    };

    let mut open = Command::new("/usr/bin/open");
    let executable = executable_path()?;
    if let Some(bundle) = app_bundle(&executable) {
        open.arg("-a").arg(bundle);
    } else {
        open.args(["-b", BUNDLE_ID]);
    }
    open.arg("--");
    for path in paths {
        let path = std::path::absolute(path)?;
        if !path
            .metadata()
            .with_context(|| format!("could not open {}; see sp --help", path.display()))?
            .is_file()
        {
            bail!("{} is not a file", path.display());
        }
        open.arg(path);
    }
    let status = open.status().context("could not start macOS open")?;
    if !status.success() {
        bail!("macOS open failed ({status})");
    }
    Ok(())
}

fn executable_path() -> io::Result<PathBuf> {
    env::current_exe()?.canonicalize()
}

fn app_bundle(executable: &Path) -> Option<&Path> {
    let macos = executable.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension()? == "app")
        .then_some(bundle)
}

pub struct ImportedFile {
    pub body: String,
    pub syntax: String,
}

impl Scratchpad {
    pub(crate) fn start_cli_open_task(
        &mut self,
        receiver: async_channel::Receiver<Vec<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cli_open_task = Some(cx.spawn_in(window, async move |this, cx| {
            while let Ok(urls) = receiver.recv().await {
                for url in urls {
                    let result = cx
                        .background_executor()
                        .spawn(async move { read_import(&url) })
                        .await;
                    match result {
                        Ok(import) => {
                            let _ = this.update_in(cx, |this, window, cx| {
                                this.append_text_block(
                                    import.body,
                                    Some(import.syntax),
                                    window,
                                    cx,
                                );
                                window.activate_window();
                                cx.activate(true);
                            });
                        }
                        Err(error) => eprintln!("Scratchpad could not import a file: {error:#}"),
                    }
                }
            }
        }));
    }
}

pub fn installed_path() -> Option<PathBuf> {
    let executable = executable_path().ok()?;
    candidate_paths().into_iter().find(|path| {
        matches!(
            installation_at(path, &executable),
            Ok(Installation::Current)
        )
    })
}

pub fn install() -> Result<PathBuf> {
    let executable = executable_path().context("could not locate the Scratchpad executable")?;

    let mut candidate_error = None;
    for path in candidate_paths() {
        match install_at(&path, &executable) {
            Ok(()) => return Ok(path),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::AlreadyExists
                ) =>
            {
                candidate_error = Some((path, error));
            }
            Err(error) => {
                return Err(error).with_context(|| format!("could not install {}", path.display()));
            }
        }
    }

    if let Some((path, error)) = candidate_error {
        return Err(error).with_context(|| format!("could not install {}", path.display()));
    }
    bail!("no command installation directory is available")
}

pub fn uninstall() -> Result<()> {
    let executable = executable_path().context("could not locate the Scratchpad executable")?;
    for path in candidate_paths() {
        let installation = installation_at(&path, &executable)
            .with_context(|| format!("could not inspect {}", path.display()))?;
        if matches!(installation, Installation::Current | Installation::Legacy) {
            fs::remove_file(&path)
                .with_context(|| format!("could not remove {}", path.display()))?;
        }
    }
    Ok(())
}

pub fn read_import(url: &str) -> Result<ImportedFile> {
    let path = path_from_file_url(url)?;
    let body =
        fs::read_to_string(&path).with_context(|| format!("could not read {}", path.display()))?;
    let syntax = syntax_for_path(&path)
        .unwrap_or_else(|| detect_syntax(&body))
        .id
        .to_owned();
    Ok(ImportedFile { body, syntax })
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut paths = ["/opt/homebrew/bin/sp", "/usr/local/bin/sp"]
        .into_iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    if let Some(user_dirs) = UserDirs::new() {
        paths.push(user_dirs.home_dir().join(".local/bin/sp"));
    }
    paths
}

enum Installation {
    Missing,
    Legacy,
    Current,
    Other,
}

fn installation_at(path: &Path, executable: &Path) -> io::Result<Installation> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Installation::Missing),
        Err(error) => return Err(error),
    };
    if metadata.is_symlink() && fs::read_link(path)? == executable {
        return Ok(Installation::Current);
    }
    if metadata.is_file()
        && metadata.len() == LEGACY_CLI_SCRIPT.len() as u64
        && fs::read(path)? == LEGACY_CLI_SCRIPT
    {
        return Ok(Installation::Legacy);
    }
    Ok(Installation::Other)
}

fn install_at(path: &Path, executable: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "command path has no parent"))?;
    fs::create_dir_all(parent)?;
    match installation_at(path, executable)? {
        Installation::Missing => symlink(executable, path),
        Installation::Current => Ok(()),
        Installation::Legacy => {
            let staging = tempfile::tempdir_in(parent)?;
            let link = staging.path().join("sp");
            symlink(executable, &link)?;
            fs::rename(link, path)
        }
        Installation::Other => Err(io::Error::new(
            ErrorKind::AlreadyExists,
            format!(
                "{} already exists and was not created by Scratchpad",
                path.display()
            ),
        )),
    }
}

fn path_from_file_url(url: &str) -> Result<PathBuf> {
    let encoded = url
        .strip_prefix("file://")
        .context("Scratchpad only imports local files")?;
    let encoded = encoded.strip_prefix("localhost").unwrap_or(encoded);
    if !encoded.starts_with('/') {
        bail!("Scratchpad only imports local files");
    }

    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let Some(hex) = bytes.get(index + 1..index + 3) else {
                bail!("invalid file URL");
            };
            let value = std::str::from_utf8(hex)
                .ok()
                .and_then(|value| u8::from_str_radix(value, 16).ok())
                .context("invalid file URL")?;
            decoded.push(value);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Ok(PathBuf::from(OsString::from_vec(decoded)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_from_file_url_should_decode_local_paths() {
        assert_eq!(
            path_from_file_url("file:///tmp/hello%20world.py")
                .unwrap_or_else(|error| panic!("file URL should parse: {error}")),
            PathBuf::from("/tmp/hello world.py")
        );
    }

    #[test]
    fn install_at_should_not_overwrite_an_existing_command() {
        let directory = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("temporary directory should be created: {error}"));
        let path = directory.path().join("sp");
        fs::write(&path, "someone else's command")
            .unwrap_or_else(|error| panic!("existing command should be written: {error}"));

        let error = install_at(&path, &directory.path().join("scratchpad"))
            .err()
            .unwrap_or_else(|| panic!("existing command should not be overwritten"));
        assert_eq!(
            fs::read_to_string(&path).ok().as_deref(),
            Some("someone else's command")
        );
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
    }

    #[test]
    fn install_at_should_upgrade_the_legacy_launcher() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("sp");
        let executable = directory.path().join("scratchpad");
        fs::write(&path, LEGACY_CLI_SCRIPT)?;

        install_at(&path, &executable)?;

        assert_eq!(fs::read_link(path)?, executable);
        Ok(())
    }
}
