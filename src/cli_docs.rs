use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    io::{self, Write},
    process::ExitCode,
};

use anyhow::{Context as _, Result};
use schemars::{JsonSchema, Schema, schema_for};
use serde::Serialize;

use crate::{
    cli::capture_help,
    workspace::{BlockUpdateReceipt, QueryFailure, VERSION, WireResponse},
};

const USAGE: &str = "Usage: sp docs [<topic>...] [--json | --schema [request|response|error]]\n\nRead documentation for this installed version without opening Scratchpad.\n\nExample: sp docs block update";

const START: &str = "# Scratchpad CLI\n\n1. Run `sp doc list --json` to find a document. Use `sp search <known text> --doc <id> --json` to find a text Block in it.\n2. Run `sp block get --doc <id> <block> --json` to read the text and its current revision.\n3. Run `sp docs block update` to replace the text using that revision.\n\nUse `sp docs --json` for the installed command index, `sp docs whiteboard` for Whiteboards, or `sp docs recovery` for conflicts and timeouts.";

const UPDATE: &str = "# Replace text in a Block\n\nSet `doc` to the document ID from `sp doc list --json` and `block` to the ID from `sp search <known text> --doc <id> --json`.\n\n```sh\nrevision=$(sp block get --doc \"$doc\" \"$block\" --json | jq -er '.revision')\nrequest_id=$(uuidgen)\nsp block update --doc \"$doc\" \"$block\" --if-revision \"$revision\" \\\n  --idempotency-key \"$request_id\" --file revised.txt --json\nsp block get --doc \"$doc\" \"$block\" --raw\n```\n\nKeep `request_id` for retries. A successful update returns the Block ID and committed revision. See `sp docs recovery` for conflicts or unknown outcomes.";

const RECOVERY: &str = "# Recover from a failed command\n\n- `conflict`: re-read with `sp block get --json` (text) or `sp whiteboard overview --json` (Whiteboard). Compare the new revision before attempting a new update.\n- `unknown_outcome`: the write may have committed. Retry the same request and idempotency key.\n- `busy`: finish the in-progress GUI interaction or allow Scratchpad to finish starting before retrying.\n- `idempotency_mismatch`: the key belongs to a different request. Look up the original request before deciding whether to issue a new one.";

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Effect {
    Offline,
    Read,
    Write,
    Tab,
    File,
    Approval,
    Stream,
}

struct Command {
    path: &'static str,
    effect: Effect,
    response: Option<SchemaSource>,
}

type SchemaSource = fn() -> Schema;

macro_rules! commands {
    ($($path:literal: $effect:ident $(=> $response:ty)?),* $(,)?) => {
        const COMMANDS: &[Command] = &[$(Command {
            path: $path,
            effect: Effect::$effect,
            response: commands!(@response $($response)?),
        }),*];
    };
    (@response) => { None };
    (@response $response:ty) => { Some(schema::<$response>) };
}

commands! {
    "docs": Offline,
    "open": Tab,
    "doc list": Read,
    "doc get": Read,
    "doc create": Write,
    "doc rename": Write,
    "doc open": Tab,
    "doc close": Tab,
    "doc delete": Write,
    "block create": Write,
    "block get": Read,
    "block update": Write => BlockUpdateReceipt,
    "whiteboard overview": Read,
    "whiteboard inspect": Read,
    "whiteboard render": File,
    "whiteboard session request": Approval,
    "whiteboard session status": Read,
    "whiteboard watch": Stream,
    "search": Read,
    "syntax detect": Read,
    "calculate": Read,
    "spellcheck": Read,
    "theme list": Read,
    "theme get": Read,
    "theme set": Write,
    "prefs list": Read,
    "prefs get": Read,
    "prefs set": Write,
    "prefs reset": Write,
    "keybind list": Read,
    "keybind get": Read,
    "keybind set": Write,
    "keybind reset": Write,
}

fn schema<T: JsonSchema>() -> Schema {
    schema_for!(WireResponse<T>)
}

pub(crate) fn accepts(family: &OsStr, command: &OsStr) -> bool {
    if command == "--help" || command == "-h" {
        return true;
    }
    COMMANDS.iter().any(|entry| {
        let mut words = entry.path.split_whitespace();
        words.next().is_some_and(|word| family == word)
            && words.next().is_some_and(|word| command == word)
    })
}

fn includes(topic: &str, path: &str) -> bool {
    topic.is_empty()
        || path == topic
        || path
            .strip_prefix(topic)
            .is_some_and(|suffix| suffix.starts_with(' '))
}

impl Command {
    fn schema_id(&self, kind: &str) -> String {
        let path = self.path.replace(' ', "/");
        format!("urn:scratchpad:cli:v{VERSION}:{path}:{kind}")
    }

    fn metadata(&self) -> Result<serde_json::Value> {
        let help = capture_help(self.path)?;
        let usage = help
            .lines()
            .filter_map(|line| {
                let line = line
                    .trim_start()
                    .strip_prefix("Usage: ")
                    .unwrap_or_else(|| line.trim_start());
                let invocation = line.strip_prefix("sp ")?;
                includes(self.path, invocation).then_some(line)
            })
            .collect::<Vec<_>>();
        anyhow::ensure!(!usage.is_empty(), "help is missing usage for {}", self.path);
        let flags = usage
            .iter()
            .flat_map(|line| line.split(|ch: char| ch.is_whitespace() || "[]()|".contains(ch)))
            .filter(|word| word.starts_with("--") && word.len() > 2)
            .collect::<BTreeSet<_>>();
        let requirements = [
            "--confirm",
            "--if-revision",
            "--idempotency-key",
            "--session",
        ]
        .into_iter()
        .filter(|flag| flags.contains(flag))
        .collect::<Vec<_>>();
        let mut schemas = BTreeMap::new();
        if flags.contains("--json") && !matches!(self.effect, Effect::Offline) {
            schemas.insert("error", self.schema_id("error"));
        }
        if self.response.is_some() {
            schemas.insert("response", self.schema_id("response"));
        }
        Ok(serde_json::json!({
            "path": self.path,
            "effect": self.effect,
            "usage": usage,
            "flags": flags,
            "safety_flags": requirements,
            "schemas": schemas,
        }))
    }
}

fn error(message: &str, as_json: bool) -> Result<ExitCode> {
    if as_json {
        crate::cli::output_response(
            crate::workspace::DocumentResponse::error("invalid_input", message),
            true,
        )
    } else {
        writeln!(io::stderr().lock(), "sp docs: {message}\n\n{USAGE}")?;
        Ok(ExitCode::FAILURE)
    }
}

pub(crate) fn run(args: &[OsString], out: &mut dyn Write) -> Result<ExitCode> {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        writeln!(out, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let topic_end = args
        .iter()
        .position(|arg| arg.as_encoded_bytes().starts_with(b"-"))
        .unwrap_or(args.len());
    let json_error = args.iter().any(|arg| arg == "--json" || arg == "--schema");
    let Some(topic) = args[..topic_end]
        .iter()
        .map(|word| word.to_str())
        .collect::<Option<Vec<_>>>()
    else {
        return error("topic must be UTF-8", json_error);
    };
    let topic = topic.join(" ");
    let matching: Vec<_> = COMMANDS
        .iter()
        .filter(|command| includes(&topic, command.path))
        .collect();
    if matching.is_empty() && topic != "recovery" {
        return error("unknown topic; see sp docs --json", json_error);
    }
    match &args[topic_end..] {
        [] => match topic.as_str() {
            "" => writeln!(out, "{START}")?,
            "recovery" => writeln!(out, "{RECOVERY}")?,
            "block update" => writeln!(out, "{UPDATE}\n\n{}", capture_help(&topic)?)?,
            _ => write!(out, "{}", capture_help(&topic)?)?,
        },
        [flag] if flag == "--json" => {
            let commands = matching
                .into_iter()
                .map(Command::metadata)
                .collect::<Result<Vec<_>>>()?;
            serde_json::to_writer(
                &mut *out,
                &serde_json::json!({"version": VERSION, "cli_version": env!("CARGO_PKG_VERSION"), "commands": commands}),
            )?;
            writeln!(out)?;
        }
        [flag] | [flag, _] if flag == "--schema" => {
            let Some(command) = matching.into_iter().find(|entry| entry.path == topic) else {
                return error("select an exact command path to load its schema", true);
            };
            let kind = args
                .get(topic_end + 1)
                .map_or(Some("request"), |kind| kind.to_str());
            let Some((kind, mut schema)) = (match kind {
                Some("response") => command.response.map(|source| ("response", source())),
                Some("error")
                    if command.metadata()?["flags"]
                        .as_array()
                        .context("command flags")?
                        .iter()
                        .any(|flag| flag == "--json")
                        && !matches!(command.effect, Effect::Offline) =>
                {
                    Some(("error", schema::<QueryFailure>()))
                }
                _ => None,
            }) else {
                return error(
                    "schema unavailable for this command; see sp docs <command> --json",
                    true,
                );
            };
            schema.insert("$id".to_owned(), command.schema_id(kind).into());
            serde_json::to_writer_pretty(&mut *out, &schema)?;
            writeln!(out)?;
        }
        _ => return error("invalid documentation option", json_error),
    }
    Ok(ExitCode::SUCCESS)
}
