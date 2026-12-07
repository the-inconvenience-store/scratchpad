use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::{cli::output_response, workspace::DocumentResponse};

const NAME: &str = "whiteboard-collab";
const VERSION: u32 = 1;
const SKILL: &str = include_str!("../resources/agent-skills/whiteboard-collab/SKILL.md");
const CLIENT: &str = "claude-code";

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
    let dir = config.join("skills").join(NAME);
    let path = dir.join("SKILL.md");
    let receipt = dir.join(".scratchpad-skill.json");
    let existing = read_regular(&path)?;
    let managed = read_regular(&receipt)?;
    let fingerprint = |content: &[u8]| -> [u8; 32] { Sha256::digest(content).into() };
    if let Some(old) = &existing {
        let metadata: Option<InstallReceipt> = managed
            .as_deref()
            .and_then(|bytes| serde_json::from_slice(bytes).ok());
        let digest = fingerprint(old);
        anyhow::ensure!(
            metadata.is_some_and(|entry| entry.skill == NAME
                && entry.sha256 == digest
                && entry.version <= VERSION),
            "will not replace or remove unmanaged or modified {}",
            path.display()
        );
        if command == "uninstall" {
            fs::remove_file(&path)?;
            fs::remove_file(&receipt)?;
            return Ok((path, "removed"));
        }
        if old == SKILL.as_bytes() {
            return Ok((path, "unchanged"));
        }
        anyhow::ensure!(
            command == "update",
            "an older skill is installed; run sp skills update"
        );
    } else {
        anyhow::ensure!(
            managed.is_none(),
            "incomplete prior installation at {}",
            dir.display()
        );
        if command == "uninstall" {
            return Ok((path, "absent"));
        }
        anyhow::ensure!(
            command == "install",
            "no managed skill installed at {}",
            path.display()
        );
    }
    fs::create_dir_all(&dir)?;
    let mut new_skill = tempfile::NamedTempFile::new_in(&dir)?;
    new_skill.write_all(SKILL.as_bytes())?;
    let mut new_receipt = tempfile::NamedTempFile::new_in(&dir)?;
    serde_json::to_writer(
        &mut new_receipt,
        &InstallReceipt {
            skill: NAME.to_owned(),
            version: VERSION,
            sha256: fingerprint(SKILL.as_bytes()),
        },
    )?;
    if existing.is_some() {
        anyhow::ensure!(
            read_regular(&path)? == existing && read_regular(&receipt)? == managed,
            "skill changed while updating {}",
            path.display()
        );
        new_skill.persist(&path)?;
        new_receipt.persist(&receipt)?;
        Ok((path, "updated"))
    } else {
        new_receipt.persist_noclobber(&receipt)?;
        if let Err(error) = new_skill.persist_noclobber(&path) {
            fs::remove_file(&receipt)?;
            return Err(error.into());
        }
        Ok((path, "installed"))
    }
}

fn read_regular(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(fs::read(path)?)),
        Ok(_) => anyhow::bail!("will not manage a non-regular file: {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
