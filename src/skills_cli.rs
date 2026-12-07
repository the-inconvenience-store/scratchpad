use std::{
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::{cli::output_response, workspace::DocumentResponse};

const NAME: &str = "whiteboard-collab";
const VERSION: u32 = 3;
const SKILL: &str = include_str!("../resources/agent-skills/whiteboard-collab/SKILL.md");
const CLIENT: &str = "claude-code";
const RECEIPT_PREFIX: &str = "\n<!-- Scratchpad managed skill ";

#[derive(Deserialize, Serialize)]
struct InstallReceipt {
    skill: String,
    version: u32,
    sha256: [u8; 32],
}

pub(crate) fn run(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    let help_only = args.is_empty()
        || args
            .last()
            .is_some_and(|flag| flag == "--help" || flag == "-h");
    let json = args.last().is_some_and(|flag| flag == "--json");
    let args = if help_only || json {
        &args[..args.len().saturating_sub(1)]
    } else {
        args
    };
    let command = args.first().and_then(|word| word.to_str()).unwrap_or("");
    let usage = match command {
        "list" => "Usage: sp skills list [--json]\n\nList bundled skills without reading client settings.".to_owned(),
        "show" => format!("Usage: sp skills show {NAME} [--json]\n\nPrint the bundled instructions without installing."),
        "install" | "update" | "uninstall" => format!("Usage: sp skills {command} {NAME} --client {CLIENT} --scope <user|project> [--json]\n\nManage the Claude Code skill without starting a watcher. Existing unmanaged or locally modified files are not replaced."),
        _ => "Usage: sp skills <list|show|install|update|uninstall>\n\nManage bundled agent skills. Use sp docs skills for examples.".to_owned(),
    };
    if help_only {
        writeln!(help, "{usage}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let mut stdout = io::stdout().lock();
    let entry = json!({"name": NAME, "version": VERSION, "clients": [CLIENT]});
    if command == "list" && args.len() == 1 {
        if json {
            writeln!(stdout, "{}", json!({"version": 1, "skills": [entry]}))?;
        } else {
            writeln!(stdout, "{NAME}\t{CLIENT}\tv{VERSION}")?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    if command == "show" && matches!(args, [_, name] if name == NAME) {
        if json {
            writeln!(
                stdout,
                "{}",
                json!({"version": 1, "skill": {"name": NAME, "version": VERSION, "content": SKILL}})
            )?;
        } else {
            write!(stdout, "{SKILL}")?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    let [_, name, client_flag, client, scope_flag, scope] = args else {
        drop(stdout);
        return output_response(DocumentResponse::error("invalid_input", usage), json);
    };
    let scope = scope.to_str().unwrap_or_default();
    if !matches!(command, "install" | "update" | "uninstall")
        || name != NAME
        || client_flag != "--client"
        || client != CLIENT
        || scope_flag != "--scope"
        || !matches!(scope, "user" | "project")
    {
        drop(stdout);
        return output_response(DocumentResponse::error("invalid_input", usage), json);
    }
    let result = manage(command, scope);
    match result {
        Ok((path, status)) => {
            if json {
                writeln!(
                    stdout,
                    "{}",
                    json!({"version": 1, "skill": {"name": NAME, "version": VERSION, "scope": scope, "client": CLIENT, "path": path, "status": status}})
                )?;
            } else {
                writeln!(stdout, "{status}: {} ({scope})", path.display())?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(error) => {
            drop(stdout);
            output_response(
                DocumentResponse::error("skill_install_error", format!("{error:#}")),
                json,
            )
        }
    }
}

fn manage(command: &str, scope: &str) -> Result<(PathBuf, &'static str)> {
    let config = if scope == "project" {
        env::current_dir()?.join(".claude")
    } else if let Some(path) = env::var_os("CLAUDE_CONFIG_DIR").filter(|path| !path.is_empty()) {
        PathBuf::from(path)
    } else {
        PathBuf::from(env::var_os("HOME").context("HOME is not set")?).join(".claude")
    };
    let skills = config.join("skills");
    let dir = skills.join(NAME);
    let path = dir.join("SKILL.md");
    for directory in [&config, &skills, &dir] {
        if !ensure_skill_dir(directory, command == "install")? {
            return absent(command, path);
        }
    }
    let lock_path = dir.join(".scratchpad-install.lock");
    match fs::symlink_metadata(&lock_path) {
        Ok(metadata) => anyhow::ensure!(
            metadata.is_file(),
            "not a regular skill lock at {}",
            lock_path.display()
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)?;
    lock.lock()?;
    let existing = read_regular(&path)?;
    let status = if let Some(old) = &existing {
        let body = managed_body(old).with_context(|| {
            format!(
                "will not replace or remove unmanaged or modified {}",
                path.display()
            )
        })?;
        if command == "uninstall" {
            fs::remove_file(&path)?;
            return Ok((path, "removed"));
        }
        if body == SKILL {
            return Ok((path, "unchanged"));
        }
        anyhow::ensure!(
            command == "update",
            "an older skill is installed; run sp skills update"
        );
        "updated"
    } else if command == "install" {
        "installed"
    } else {
        return absent(command, path);
    };
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    let receipt = InstallReceipt {
        skill: NAME.to_owned(),
        version: VERSION,
        sha256: Sha256::digest(SKILL.as_bytes()).into(),
    };
    writeln!(
        file,
        "{SKILL}{RECEIPT_PREFIX}{} -->",
        serde_json::to_string(&receipt)?
    )?;
    if existing.is_some() {
        anyhow::ensure!(
            read_regular(&path)? == existing,
            "skill changed while updating {}",
            path.display()
        );
        file.persist(&path)?;
    } else {
        file.persist_noclobber(&path)?;
    }
    Ok((path, status))
}

fn managed_body(text: &str) -> Option<&str> {
    let (body, suffix) = text.rsplit_once(RECEIPT_PREFIX)?;
    let receipt: InstallReceipt = serde_json::from_str(suffix.strip_suffix(" -->\n")?).ok()?;
    (receipt.skill == NAME
        && receipt.version <= VERSION
        && receipt.sha256 == <[u8; 32]>::from(Sha256::digest(body.as_bytes())))
    .then_some(body)
}

fn absent(command: &str, path: PathBuf) -> Result<(PathBuf, &'static str)> {
    anyhow::ensure!(
        command == "uninstall",
        "no managed skill installed at {}",
        path.display()
    );
    Ok((path, "absent"))
}

fn ensure_skill_dir(path: &Path, create: bool) -> Result<bool> {
    if create {
        match fs::create_dir(path) {
            Ok(()) => return Ok(true),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(err).with_context(|| format!("could not create {}", path.display()));
            }
        }
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => anyhow::bail!(
            "will not follow a symlink or non-directory at {}",
            path.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn read_regular(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(fs::read_to_string(path)?)),
        Ok(_) => anyhow::bail!("will not manage a non-regular file: {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
