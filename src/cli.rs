use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write as _},
    os::unix::{
        ffi::OsStringExt as _,
        fs::{OpenOptionsExt as _, PermissionsExt as _},
    },
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use directories::UserDirs;
use gpui::{Context, Window};

use crate::{
    app::Scratchpad,
    language::{detect_syntax, syntax_for_path},
};

const CLI_SCRIPT: &str = "#!/bin/sh\nexec /usr/bin/open -b dev.scratchpad.Scratchpad -- \"$@\"\n";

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
    candidate_paths().into_iter().find(|path| {
        fs::read_to_string(path).is_ok_and(|contents| contents == CLI_SCRIPT)
            && fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    })
}

pub fn install() -> Result<PathBuf> {
    if let Some(path) = installed_path() {
        return Ok(path);
    }

    let mut candidate_error = None;
    for path in candidate_paths() {
        match install_at(&path) {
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
    for path in candidate_paths() {
        match fs::read_to_string(&path) {
            Ok(contents) if contents == CLI_SCRIPT => fs::remove_file(&path)
                .with_context(|| format!("could not remove {}", path.display()))?,
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("could not inspect {}", path.display()));
            }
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

fn install_at(path: &Path) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "command path has no parent directory",
        ));
    };
    fs::create_dir_all(parent)?;
    match fs::read_to_string(path) {
        Ok(contents) if contents == CLI_SCRIPT => {
            return fs::set_permissions(path, fs::Permissions::from_mode(0o755));
        }
        Ok(_) => {
            return Err(std::io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "{} already exists and was not created by Scratchpad",
                    path.display()
                ),
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(path)?;
    if let Err(error) = file.write_all(CLI_SCRIPT.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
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

        let error = install_at(&path)
            .err()
            .unwrap_or_else(|| panic!("existing command should not be overwritten"));
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
    }
}
