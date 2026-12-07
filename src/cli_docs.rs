use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    io::{self, Write},
    process::ExitCode,
};

use anyhow::Result;
use schemars::{JsonSchema, Schema, schema_for};
use serde::Serialize;

use crate::{
    block_structure::{BlockCatalog, BlockMoveReceipts, BlockSplit},
    cli::capture_help,
    collaboration::SuggestionReceipt,
    collaboration::assignments::{AssignmentEvent, AssignmentReport},
    portable::{Bundle, ExportReceipt},
    whiteboard_apply::{ApplyReply, Diagram, TextEditPatch, WhiteboardPatch},
    whiteboard_digest::WhiteboardDigest,
    whiteboard_revert::RevertReply,
    whiteboard_templates::TemplateCatalog,
    whiteboard_watch::journal::{HistoryDetail, HistoryList, WorkspaceEvent},
    workspace::{BlockUpdateReceipt, QueryFailure, TextBlockRead, VERSION, WireResponse},
};

const USAGE: &str = "Usage: sp docs [<topic>...] [--json | --schema [request|response|error|digest]]\n\nRead documentation for this installed version without opening Scratchpad.\nUse `sp docs start` if a file named docs exists in the current directory.\nBare --schema selects a request schema if available, otherwise the response schema.\n\nExample: sp docs block update";

const START: &str = "# Scratchpad CLI\n\n1. Run `sp doc list --json` to find a document. Use `sp search <known text> --doc <id> --json` to find a text Block in it.\n2. Run `sp block get --doc <id> <block> --json` to read the text and its current revision.\n3. Run `sp docs block update` to replace the text using that revision.\n\nUse `sp docs --json` for the installed command index, `sp docs whiteboard` for Whiteboards, or `sp docs recovery` for conflicts and timeouts.";

const UPDATE: &str = "# Replace text in a Block\n\nSet `doc` to the document ID from `sp doc list --json` and `block` to the ID from `sp search <known text> --doc <id> --json`. The example uses `jq` and macOS `uuidgen`.\n\n```sh\nrevision=$(sp block get --doc \"$doc\" \"$block\" --json | jq -er '.revision')\nrequest_id=$(uuidgen)\nsp block update --doc \"$doc\" \"$block\" --if-revision \"$revision\" \\\n  --idempotency-key \"$request_id\" --file revised.txt --json\nsp block get --doc \"$doc\" \"$block\" --raw\n```\n\nKeep `request_id` for retries. A successful update returns the Block ID and committed revision. See `sp docs recovery` for conflicts or unknown outcomes.";

const RECOVERY: &str = "# Recover from a failed command\n\n- `conflict`: re-read the resource named in the error. For a Block, use `sp block get --doc <id> <block> --json`; for a Whiteboard, use `sp whiteboard overview --doc <id> <board> --json`. Compare the new revision before deciding whether to write again.\n- `unknown_outcome`: the write may have committed. If it took an idempotency key, retry the identical request with that key; otherwise read the target state before deciding whether to repeat it.\n- `busy`: finish the in-progress GUI interaction or allow Scratchpad to finish starting before retrying.\n- `idempotency_mismatch`: the key belongs to a different request. Look up the original request before deciding whether to issue a new one.";

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Effect {
    Offline,
    Read,
    Write,
    Tab,
    Import,
    File,
    Approval,
    Stream,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Output {
    Text,
    Json,
    Ndjson,
}

impl Output {
    fn has_error_schema(self) -> bool {
        !matches!(self, Self::Text)
    }
}

struct Command {
    path: &'static str,
    effect: Effect,
    output: Output,
    example: &'static str,
    response: Option<SchemaSource>,
}

type SchemaSource = fn() -> Schema;

macro_rules! commands {
    ($($path:literal: $effect:ident, $output:ident, $example:literal $(=> $response:ty)?);* $(;)?) => {
        const COMMANDS: &[Command] = &[$(Command {
            path: $path,
            effect: Effect::$effect,
            output: Output::$output,
            example: $example,
            response: commands!(@response $($response)?),
        }),*];
    };
    (@response) => { None };
    (@response $response:ty) => { Some(schema::<$response>) };
}

commands! {
    "docs": Offline, Json, "sp docs block update";
    "open": Import, Text, "sp open -- ./draft.md";
    "doc list": Read, Json, "sp doc list --json";
    "doc get": Read, Json, "sp doc get doc_2 --json";
    "doc create": Write, Json, "sp doc create --title Draft --idempotency-key draft-create --json";
    "doc import": Write, Json, "sp doc import --file project.scratchpad --idempotency-key restore-01 --json";
    "doc export": File, Json, "sp doc export doc_2 --output project.scratchpad --json" => ExportReceipt;
    "doc rename": Write, Json, "sp doc rename doc_2 --title Draft --json";
    "doc open": Tab, Json, "sp doc open doc_2 --json";
    "doc close": Tab, Json, "sp doc close doc_2 --json";
    "doc delete": Write, Json, "sp doc delete doc_2 --dry-run --json";
    "block create": Write, Json, "printf 'first line\\n' | sp block create --doc doc_2 --idempotency-key draft-block --stdin --json";
    "block list": Read, Json, "sp block list --doc doc_2 --json" => BlockCatalog;
    "block delete": Write, Json, "sp block delete --doc doc_2 blk_3 --dry-run --json";
    "block split": Write, Json, "sp block split --doc doc_2 blk_3 --at-byte 12 --if-revision rev_2_5 --idempotency-key split-01 --json" => BlockSplit;
    "block move": Write, Json, "sp block move --doc doc_2 blk_3 --to-doc doc_4 --if-revision rev_2_5 --if-destination-revision rev_4_3 --idempotency-key move-01 --json" => BlockMoveReceipts;
    "block get": Read, Json, "sp block get --doc doc_2 blk_3 --json" => TextBlockRead;
    "block update": Write, Json, "sp block update --doc doc_2 blk_3 --if-revision rev_2_5 --idempotency-key draft-update --file revised.txt --json" => BlockUpdateReceipt;
    "whiteboard overview": Read, Json, "sp whiteboard overview --doc doc_2 blk_1 --json";
    "whiteboard inspect": Read, Json, "sp whiteboard inspect --doc doc_2 blk_1 --bounds 0,0,800,600 --json";
    "whiteboard apply": Write, Json, "sp whiteboard apply --doc doc_2 blk_1 --if-revision rev_2_5 --file patch.json --dry-run --json" => ApplyReply;
    "whiteboard edit": Write, Json, "sp whiteboard edit --session \"$session\" --epoch \"$epoch\" --doc doc_2 blk_1 --if-revision rev_2_5 --file summary.json --idempotency-key summary-01 --json" => ApplyReply;
    "whiteboard diagram import": Write, Json, "sp whiteboard diagram import --doc doc_2 blk_1 --if-revision rev_2_5 --file flow.json --dry-run --json" => ApplyReply;
    "whiteboard template list": Read, Json, "sp whiteboard template list --json" => TemplateCatalog;
    "whiteboard template place": Write, Json, "sp whiteboard template place \"$template\" --doc doc_2 blk_1 --at 80,90 --if-revision rev_2_5 --idempotency-key copy-01 --json" => ApplyReply;
    "whiteboard asset import": Write, Json, "sp whiteboard asset import --doc doc_2 blk_1 --file image.png --at 40,30 --if-revision rev_2_5 --idempotency-key image-01 --json" => ApplyReply;
    "whiteboard suggest": Approval, Json, "sp whiteboard suggest --session \"$session\" --title 'Connect source to sink' --doc doc_2 blk_1 --if-revision rev_2_5 --file patch.json --idempotency-key review-01 --json" => SuggestionReceipt;
    "whiteboard render": File, Json, "sp whiteboard render --doc doc_2 blk_1 --at rev_2_5 --bounds 0,0,960,540 --output review.png --json";
    "whiteboard session request": Approval, Json, "sp whiteboard session request --doc doc_2 blk_1 --bounds 0,0,800,600 --agent 'Diagram reviewer' --mode suggest --minutes 30 --json";
    "whiteboard session status": Read, Json, "sp whiteboard session status \"$session\" --json";
    "whiteboard watch": Stream, Ndjson, "sp whiteboard watch --doc doc_2 blk_1 --session \"$session\" --since \"$cursor\" --ndjson --monitor --trigger moved";
    "whiteboard assignment show": Read, Json, "sp whiteboard assignment show assignment_1 --session \"$session\" --json" => AssignmentReport;
    "whiteboard assignment reply": Write, Json, "sp whiteboard assignment reply assignment_1 --session \"$session\" --file reply.txt --idempotency-key handoff-1 --json" => AssignmentReport;
    "history revert": Write, Json, "sp history revert chg_3 --dry-run --json" => RevertReply;
    "history list": Read, Json, "sp history list --limit 10 --json" => HistoryList;
    "history show": Read, Json, "sp history show chg_3 --json" => HistoryDetail;
    "watch": Stream, Ndjson, "sp watch --since \"$cursor\" --ndjson" => WorkspaceEvent<'static>;
    "skills list": Offline, Json, "sp skills list --json";
    "skills show": Offline, Json, "sp skills show whiteboard-collab";
    "skills install": File, Json, "sp skills install whiteboard-collab --client claude-code --scope user";
    "skills update": File, Json, "sp skills update whiteboard-collab --client claude-code --scope user";
    "skills uninstall": File, Json, "sp skills uninstall whiteboard-collab --client claude-code --scope user";
    "search": Read, Json, "sp search 'release notes' --limit 10 --json";
    "syntax detect": Read, Json, "sp syntax detect --doc doc_2 blk_3 --json";
    "calculate": Read, Json, "sp calculate --doc doc_2 blk_3 --json";
    "spellcheck": Read, Json, "sp spellcheck --doc doc_2 blk_3 --json";
    "theme list": Read, Json, "sp theme list --json";
    "theme get": Read, Json, "sp theme get --json";
    "theme set": Write, Json, "sp theme set 'Default Dark' --json";
    "prefs list": Read, Json, "sp prefs list --json";
    "prefs get": Read, Json, "sp prefs get spellcheck --json";
    "prefs set": Write, Json, "sp prefs set spellcheck false --json";
    "prefs reset": Write, Json, "sp prefs reset spellcheck --json";
    "keybind list": Read, Json, "sp keybind list --json";
    "keybind get": Read, Json, "sp keybind get create-block-after --json";
    "keybind set": Write, Json, "sp keybind set create-block-after secondary-alt-j --json";
    "keybind reset": Write, Json, "sp keybind reset create-block-after --json";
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

pub(crate) fn leaf_help(path: &[OsString]) -> Result<Option<String>> {
    let entry = COMMANDS.iter().find(|entry| {
        entry
            .path
            .split_whitespace()
            .eq(path.iter().map(|part| part.to_str().unwrap_or_default()))
    });
    entry.map(Command::leaf_help).transpose()
}

impl Command {
    fn schema_id(&self, kind: &str) -> String {
        let path = self.path.replace(' ', "/");
        format!("urn:scratchpad:cli:v{VERSION}:{path}:{kind}")
    }

    fn usage<'a>(&self, help: &'a str) -> impl Iterator<Item = &'a str> {
        help.lines()
            .take_while(|line| !line.is_empty())
            .filter_map(|line| {
                let line = line.trim_start();
                let line = line.strip_prefix("Usage: ").unwrap_or(line);
                let invocation = line.strip_prefix("sp ")?;
                includes(self.path, invocation).then_some(line)
            })
    }

    fn leaf_help(&self) -> Result<String> {
        let help = capture_help(self.path)?;
        let syntax = self.usage(&help).collect::<Vec<_>>().join("\n       ");
        anyhow::ensure!(!syntax.is_empty(), "missing usage for {}", self.path);
        let notes = help
            .lines()
            .skip_while(|line| !line.is_empty())
            .skip(1)
            .take_while(|line| !line.starts_with("Example:"))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(format!(
            "Usage: {syntax}\n\n{}\n\nExample: {}\n",
            notes.trim(),
            self.example
        ))
    }

    fn metadata(&self) -> Result<serde_json::Value> {
        let help = capture_help(self.path)?;
        let usage = self.usage(&help).collect::<Vec<_>>();
        anyhow::ensure!(!usage.is_empty(), "help is missing usage for {}", self.path);
        let flags = usage
            .iter()
            .flat_map(|line| line.split(|ch: char| ch.is_whitespace() || "[]()|".contains(ch)))
            .filter(|word| word.starts_with("--"))
            .collect::<BTreeSet<_>>();
        let requirements = [
            "--confirm",
            "--if-revision",
            "--if-destination-revision",
            "--idempotency-key",
            "--session",
            "--epoch",
        ]
        .into_iter()
        .filter(|flag| flags.contains(flag))
        .collect::<Vec<_>>();
        let mut schemas = BTreeMap::new();
        if self.output.has_error_schema() {
            schemas.insert("error", self.schema_id("error"));
        }
        if self.response.is_some() {
            schemas.insert("response", self.schema_id("response"));
        }
        if self.path == "whiteboard watch" {
            schemas.insert("digest", self.schema_id("digest"));
            schemas.insert("assignment", self.schema_id("assignment"));
        }
        if matches!(
            self.path,
            "block update"
                | "doc import"
                | "whiteboard apply"
                | "whiteboard edit"
                | "whiteboard suggest"
                | "whiteboard diagram import"
        ) {
            schemas.insert("request", self.schema_id("request"));
        }
        Ok(serde_json::json!({
            "path": self.path,
            "effect": self.effect,
            "machine_output": self.output,
            "example": self.example,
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
    if matching.is_empty() && !matches!(topic.as_str(), "recovery" | "start") {
        return error("unknown topic; see sp docs --json", json_error);
    }
    match &args[topic_end..] {
        [] => match topic.as_str() {
            "" | "start" => writeln!(out, "{START}")?,
            "recovery" => writeln!(out, "{RECOVERY}")?,
            "block update" => writeln!(out, "{UPDATE}\n\n{}", matching[0].leaf_help()?)?,
            _ if let Some(command) = matching.iter().find(|entry| entry.path == topic) => {
                write!(out, "{}", command.leaf_help()?)?
            }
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
            let kind = args.get(topic_end + 1).map_or_else(
                || {
                    Some(
                        if matches!(
                            command.path,
                            "block update"
                                | "doc import"
                                | "whiteboard apply"
                                | "whiteboard edit"
                                | "whiteboard suggest"
                                | "whiteboard diagram import"
                        ) {
                            "request"
                        } else {
                            "response"
                        },
                    )
                },
                |kind| kind.to_str(),
            );
            let Some((kind, mut schema)) = (match kind {
                Some("request") if command.path == "block update" => {
                    let mut body = schema_for!(String);
                    body.insert(
                        "contentMediaType".to_owned(),
                        "text/plain; charset=utf-8".into(),
                    );
                    body.insert("description".to_owned(), "Exact UTF-8 body passed to --stdin or --file (not a JSON document); limited to 1 MiB; U+2063 is reserved.".into());
                    Some(("request", body))
                }
                Some("request") if command.path == "doc import" => {
                    Some(("request", schema_for!(Bundle)))
                }
                Some("request")
                    if matches!(command.path, "whiteboard apply" | "whiteboard suggest") =>
                {
                    Some(("request", schema_for!(WhiteboardPatch)))
                }
                Some("request") if command.path == "whiteboard edit" => {
                    Some(("request", schema_for!(TextEditPatch)))
                }
                Some("request") if command.path == "whiteboard diagram import" => {
                    Some(("request", schema_for!(Diagram)))
                }
                Some("response") => command.response.map(|source| ("response", source())),
                Some("digest") if command.path == "whiteboard watch" => {
                    Some(("digest", schema_for!(WhiteboardDigest)))
                }
                Some("assignment") if command.path == "whiteboard watch" => {
                    Some(("assignment", schema_for!(AssignmentEvent)))
                }
                Some("error") if command.output.has_error_schema() => {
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
