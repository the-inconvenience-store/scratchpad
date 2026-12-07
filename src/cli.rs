use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, ErrorKind, Read, Write},
    os::unix::{ffi::OsStringExt as _, fs::PermissionsExt as _},
    path::{Path, PathBuf},
    process::Command,
    process::ExitCode,
    thread,
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use directories::UserDirs;
use gpui::{Context, Window};

use crate::{
    app::Scratchpad,
    collaboration::assignments::{AssignmentEvent, AssignmentReply, MESSAGE_LIMIT},
    collaboration::{EditPermission, ScopedRead, SessionMode, SessionRequest},
    diagnostics_cli::DiagnosticsKind,
    keybind_cli::KeybindingRequest,
    language::{detect_syntax, syntax_for_path},
    portable::{ASSET_LIMIT, BUNDLE_LIMIT, Bundle, ExportCommand, ImportAsset, read_limited},
    preferences_cli::PreferenceRequest,
    search_cli::parse_search,
    theme_preferences::ThemeRequest,
    whiteboard_apply::{ApplyCommand, ApplyRequest, Diagram, MAX_PATCH_BYTES, TextEditPatch},
    whiteboard_cli::{WhiteboardRequest, parse_inspection, parse_region},
    whiteboard_digest::{DigestBuffer, DigestTrigger},
    whiteboard_templates::PlaceTemplate,
    whiteboard_watch::{
        BoardChange, WatchRequest,
        journal::{DEFAULT_HISTORY_PAGE, JournalRequest, POLL_INTERVAL, WorkspaceEvent},
    },
    workspace::{
        DocumentCommand, DocumentDeletion, DocumentQuery, DocumentResponse, DocumentResult,
        DocumentSummary, DocumentTab, DocumentWrite, TEXT_LIMIT, TabAction, TextBlockCommand,
        VERSION, Workspace,
    },
};

const BUNDLE_ID: &str = "dev.scratchpad.Scratchpad";
const LEGACY_CLI_SCRIPT: &[u8] =
    b"#!/bin/sh\nexec /usr/bin/open -b dev.scratchpad.Scratchpad -- \"$@\"\n";
// Resolve the registered bundle on every invocation; an installed command must
// keep working after its app bundle moves.
const CLI_SCRIPT: &[u8] = br#"#!/bin/sh
executable=$(/usr/bin/osascript -l JavaScript -e '
ObjC.import("AppKit");
const url = $.NSWorkspace.sharedWorkspace.URLForApplicationWithBundleIdentifier("dev.scratchpad.Scratchpad");
if (url.isNil()) throw Error("Scratchpad.app is not registered with macOS");
const executable = ObjC.unwrap($.NSBundle.bundleWithURL(url).executablePath);
if (!executable) throw Error("Cannot find the Scratchpad executable");
executable;
') || exit 1
exec "$executable" --scratchpad-cli "$@"
"#;
const HELP: &str = "\
Usage: sp
       sp <file>...
       sp open [--] <file>...
       sp docs [<topic>...] [--json | --schema [request|response|error|digest]]
       sp doc list [--json]
       sp doc get <id> [--json]
       sp doc create --idempotency-key <key> [--title <title>] [--json]
       sp doc --help
       sp block --help
       sp whiteboard --help
       sp history --help
       sp watch [--since <cursor>] --ndjson
       sp skills --help
       sp search <query> [--doc <id>] [--limit <n>] [--json]
       sp syntax detect --doc <id> <block> [--json]
       sp calculate --doc <id> <block> [--json]
       sp spellcheck --doc <id> <block> [--json]
       sp theme --help
       sp prefs --help
       sp keybind --help

Use sp docs for offline workflows and the installed command index.

With no arguments, open Scratchpad. With files, import them into the active document.

Options:
  -h, --help     Print help without opening Scratchpad
  -V, --version  Print the Scratchpad version";

pub(crate) const ENTRY_ARG: &str = "--scratchpad-cli";

pub(crate) fn run(args: Vec<OsString>) -> Result<ExitCode> {
    run_with_help(&args, &mut io::stdout(), false)
}

pub(crate) fn capture_help(path: &str) -> Result<String> {
    let args = path
        .split_whitespace()
        .map(OsString::from)
        .chain([OsString::from("--help")])
        .collect::<Vec<_>>();
    let mut bytes = Vec::new();
    anyhow::ensure!(
        run_with_help(&args, &mut bytes, true)? == ExitCode::SUCCESS,
        "no help for {path}"
    );
    Ok(String::from_utf8(bytes)?)
}

fn run_with_help(args: &[OsString], help: &mut dyn Write, capture: bool) -> Result<ExitCode> {
    let files_only = || !capture && args.iter().all(|path| Path::new(path).is_file());
    if !capture
        && let Some((flag, path)) = args.split_last()
        && (flag == "--help" || flag == "-h")
        && !files_only()
        && let Some(text) = crate::cli_docs::leaf_help(path)?
    {
        write!(help, "{text}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let paths = match args {
        [arg] if arg == "--help" || arg == "-h" => {
            writeln!(help, "{HELP}")?;
            return Ok(ExitCode::SUCCESS);
        }
        [arg] if arg == "--version" || arg == "-V" => {
            writeln!(io::stdout().lock(), "sp {}", env!("CARGO_PKG_VERSION"))?;
            return Ok(ExitCode::SUCCESS);
        }
        [arg, rest @ ..] if arg == "docs" && !files_only() => {
            return crate::cli_docs::run(rest, help);
        }
        [arg, rest @ ..] if arg == "skills" && !files_only() => {
            return crate::skills_cli::run(rest, help);
        }
        [arg, rest @ ..] if arg == "doc" && !rest.is_empty() => return run_documents(rest, help),
        [arg, command, ..]
            if arg == "block" && crate::cli_docs::accepts(arg, command) && !files_only() =>
        {
            return run_blocks(&args[1..], help);
        }
        [arg, command, ..]
            if arg == "whiteboard" && crate::cli_docs::accepts(arg, command) && !files_only() =>
        {
            return run_whiteboards(&args[1..], help);
        }
        [arg, rest @ ..] if arg == "history" && !files_only() => return run_history(rest, help),
        [arg, rest @ ..] if arg == "watch" && !files_only() => {
            return run_workspace_watch(rest, help);
        }
        [arg, rest @ ..] if arg == "search" && !files_only() => {
            return run_search(rest, help);
        }
        [arg, rest @ ..] if arg == "calculate" && !files_only() => {
            return run_diagnostics(rest, DiagnosticsKind::Calculations, help);
        }
        [arg, rest @ ..] if arg == "spellcheck" && !files_only() => {
            return run_diagnostics(rest, DiagnosticsKind::Spellcheck, help);
        }
        [arg, command, rest @ ..]
            if arg == "syntax" && crate::cli_docs::accepts(arg, command) && !files_only() =>
        {
            return run_diagnostics(
                if command == "detect" {
                    rest
                } else {
                    &args[1..]
                },
                DiagnosticsKind::Syntax,
                help,
            );
        }
        [arg, rest @ ..] if arg == "theme" && !rest.is_empty() && !files_only() => {
            return run_themes(rest, help);
        }
        [arg, rest @ ..] if arg == "prefs" && !files_only() => {
            return run_preferences(rest, help);
        }
        [arg, rest @ ..] if arg == "keybind" && !files_only() => {
            return run_keybindings(rest, help);
        }
        [arg, flag]
            if arg == "open"
                && (flag == "--help" || flag == "-h")
                && (capture || !Path::new(flag).is_file()) =>
        {
            writeln!(
                help,
                "Usage: sp open [--] <file>...\n\nOpen Scratchpad and import the named files into its active document.\n\nExample: sp open -- ./draft.md"
            )?;
            return Ok(ExitCode::SUCCESS);
        }
        [arg, rest @ ..] if arg == "open" && !rest.is_empty() => {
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
    anyhow::ensure!(!capture, "unregistered help path");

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
    Ok(ExitCode::SUCCESS)
}

fn run_documents(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    if let [command, rest @ ..] = args
        && command == "delete"
    {
        return run_document_deletion(rest, help);
    }
    if let [command, ..] = args
        && matches!(command.to_str(), Some("import" | "export"))
    {
        return run_portable_document(args, help);
    }
    const USAGE: &str = "\
Usage: sp doc list [--json]
       sp doc get <id> [--json]
       sp doc create --idempotency-key <key> [--title <title>] [--json]
       sp doc rename <id> --title <title> [--json]
       sp doc open <id> [--json]
       sp doc close <id> [--json]
       sp doc delete --help
       sp doc import --help
       sp doc export --help

Create leaves the document closed; repeat the same key to recover its receipt.
Open selects the document tab. Close keeps the document and all its Blocks.
For a title that looks like an option, use --title=<title>.

Example: sp doc open doc_2 --json";
    let json = args.last().is_some_and(|arg| arg == "--json");
    let unparsed = args;
    let args = if json { &args[..args.len() - 1] } else { args };
    if matches!(args, [arg] if arg == "--help" || arg == "-h")
        || matches!(args, [command, option]
            if matches!(command.to_str(), Some("list" | "get" | "create" | "rename" | "open" | "close")) && (option == "--help" || option == "-h"))
    {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let (command, json) = if let [command, options @ ..] = unparsed
        && command == "create"
    {
        let mut create_json = false;
        let command = parse_document_create(options, &mut create_json);
        let create_json = create_json || (command.is_none() && json);
        (command, create_json)
    } else {
        (
            match args {
                [command] if command == "list" => Some(DocumentCommand::Read(DocumentQuery::List)),
                [command, id] if command == "get" => id
                    .to_str()
                    .map(|id| DocumentCommand::Read(DocumentQuery::Get { id: id.to_owned() })),
                [command, id] if command == "open" => tab_command(id, TabAction::Open),
                [command, id] if command == "close" => tab_command(id, TabAction::Close),
                [command, id, flag, title] if command == "rename" && flag == "--title" => title
                    .to_str()
                    .filter(|title| !title.starts_with("--"))
                    .and_then(|title| tab_command(id, TabAction::Rename(title.to_owned()))),
                [command, id, option] if command == "rename" => option
                    .to_str()
                    .and_then(|option| option.strip_prefix("--title="))
                    .and_then(|title| tab_command(id, TabAction::Rename(title.to_owned()))),
                _ => None,
            },
            json,
        )
    };
    output_response(execute_command(command, USAGE), json)
}

fn run_portable_document(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp doc export <id> --output <new-file> [--json]
       sp doc import --file <bundle> --idempotency-key <key> [--json]

Export a committed version 1 document bundle with managed Whiteboard images.
Import creates a closed document with new document and Block IDs. Page cards
keep their appearance; cross-document links do not transfer. Bundles are
limited to 6 MiB and never overwrite output files. Retry import with the
same key and bundle after an unknown outcome.
Use - to read an import from stdin. See sp docs doc import --schema.

Example: sp doc export doc_2 --output project.scratchpad --json";
    if matches!(args,[_,flag] if flag=="--help" || flag=="-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let (args, json) = match args.split_last() {
        Some((flag, rest)) if flag == "--json" => (rest, true),
        _ => (args, false),
    };
    let response = match args {
        [action, id, flag, path] if action == "export" && flag == "--output" => {
            let response = execute_command(
                id.to_str().map(|document| {
                    DocumentCommand::Export(ExportCommand::ExportPortableDocument {
                        document: document.to_owned(),
                    })
                }),
                USAGE,
            );
            match response.result {
                DocumentResult::PortableBundle {
                    document,
                    revision,
                    bundle,
                } => match bundle.export_to(document, revision, Path::new(path)) {
                    Ok(receipt) => DocumentResponse::new(DocumentResult::PortableExported(receipt)),
                    Err(error) => DocumentResponse::error("export_error", format!("{error:#}")),
                },
                _ => response,
            }
        }
        [action, flag, file, idem, key]
            if action == "import" && flag == "--file" && idem == "--idempotency-key" =>
        {
            let parse = || -> Result<Bundle> {
                let bytes = if file == "-" {
                    read_limited(io::stdin().lock(), BUNDLE_LIMIT)?
                } else {
                    read_limited(fs::File::open(file)?, BUNDLE_LIMIT)?
                };
                serde_json::from_slice(&bytes).context("invalid portable document JSON")
            };
            match parse() {
                Ok(bundle) => execute_command(
                    key.to_str().map(|key| {
                        DocumentCommand::Write(DocumentWrite::ImportPortableDocument {
                            key: key.to_owned(),
                            bundle,
                        })
                    }),
                    USAGE,
                ),
                Err(error) => DocumentResponse::error("invalid_input", format!("{error:#}")),
            }
        }
        _ => DocumentResponse::error("invalid_input", USAGE),
    };
    output_response(response, json)
}

fn run_whiteboard_asset(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE:&str = "\
Usage: sp whiteboard asset import --doc <id> <board> --file <image> --at <x,y> --if-revision <revision> --idempotency-key <key> [--json]

Import explicit PNG or JPEG bytes as a managed PNG in the Whiteboard.
Use - for stdin. Image input is limited to 3 MiB and 12 megapixels. The
image keeps its aspect ratio, with the longest side at most 512 world units.
Set --at to the image's top left. The receipt identifies the image element.
Read the current revision with sp whiteboard overview; retry an unknown
outcome with the same file, position, revision, and key.

Example: sp whiteboard asset import --doc doc_2 blk_1 --file image.png --at 40,30 --if-revision rev_2_5 --idempotency-key image-01 --json";
    if args.is_empty() || matches!(args,[flag] | [_,flag] if flag=="--help" || flag=="-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let (args, json) = match args.split_last() {
        Some((flag, rest)) if flag == "--json" => (rest, true),
        _ => (args, false),
    };
    let parse = || -> Result<Option<DocumentCommand>> {
        let [
            action,
            doc,
            document,
            board,
            flag,
            file,
            at,
            point,
            rev,
            revision,
            idem,
            key,
        ] = args
        else {
            return Ok(None);
        };
        if action != "import"
            || doc != "--doc"
            || flag != "--file"
            || at != "--at"
            || rev != "--if-revision"
            || idem != "--idempotency-key"
        {
            return Ok(None);
        }
        let (Some(document), Some(board), Some(revision), Some(key), Some((x, y))) = (
            document.to_str(),
            board.to_str(),
            revision.to_str(),
            key.to_str(),
            point.to_str().and_then(|point| point.split_once(',')),
        ) else {
            return Ok(None);
        };
        let position = [x.parse::<f32>()?, y.parse::<f32>()?];
        anyhow::ensure!(
            position.into_iter().all(f32::is_finite),
            "use finite world coordinates"
        );
        let bytes = if file == "-" {
            read_limited(io::stdin().lock(), ASSET_LIMIT)?
        } else {
            read_limited(fs::File::open(file)?, ASSET_LIMIT)?
        };
        Ok(Some(DocumentCommand::Apply(
            ApplyCommand::ImportWhiteboardAsset(ImportAsset {
                document: document.to_owned(),
                board: board.to_owned(),
                revision: revision.to_owned(),
                key: key.to_owned(),
                at: position,
                bytes: ImportAsset::encode(&bytes),
            }),
        )))
    };
    let response = match parse() {
        Ok(command) => execute_command(command, USAGE),
        Err(error) => DocumentResponse::error("invalid_input", format!("{error:#}")),
    };
    output_response(response, json)
}

fn run_document_deletion(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp doc delete <id> --dry-run [--if-revision <revision>] [--json]
       sp doc delete <id> --confirm --if-revision <revision> --idempotency-key <key> [--json]

Preview the document and its Block counts without deleting it. Confirm permanently deletes the document and its Blocks.
Use the revision from the preview. If the outcome is unknown, retry with the same key.
Deleting the active document selects a remaining tab or opens a new empty one.

Example: sp doc delete doc_2 --dry-run --json";
    if matches!(args, [help] if help == "--help" || help == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let json = args.iter().any(|arg| arg == "--json");
    let parse = || {
        let (document, args) = args.split_first()?;
        let document = document.to_str()?.to_owned();
        let mut dry_run = false;
        let mut confirm = false;
        let mut revision = None;
        let mut key = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.to_str()? {
                "--dry-run" if !dry_run => dry_run = true,
                "--confirm" if !confirm => confirm = true,
                "--json" => {}
                "--if-revision" if revision.is_none() => {
                    revision = Some(
                        args.next()?
                            .to_str()
                            .filter(|value| !value.starts_with('-'))?
                            .to_owned(),
                    )
                }
                "--idempotency-key" if key.is_none() => {
                    key = Some(
                        args.next()?
                            .to_str()
                            .filter(|value| !value.starts_with('-'))?
                            .to_owned(),
                    )
                }
                _ => return None,
            }
        }
        match (dry_run, confirm, revision, key) {
            (true, false, revision, None) => {
                Some(DocumentDeletion::PreviewDocumentDeletion { document, revision })
            }
            (false, true, Some(revision), Some(key)) => {
                Some(DocumentDeletion::ConfirmDocumentDeletion {
                    document,
                    revision,
                    key,
                })
            }
            _ => None,
        }
    };
    output_response(
        execute_command(parse().map(DocumentCommand::Deletion), USAGE),
        json,
    )
}

fn tab_command(id: &OsString, action: TabAction) -> Option<DocumentCommand> {
    Some(DocumentCommand::Tab(DocumentTab {
        id: id.to_str()?.to_owned(),
        action,
    }))
}

fn execute_command(command: Option<DocumentCommand>, usage: &str) -> DocumentResponse {
    match command {
        Some(command) => Workspace::discover()
            .and_then(|workspace| workspace.execute(command))
            .unwrap_or_else(|error| {
                DocumentResponse::error("workspace_error", format!("{error:#}"))
            }),
        None => DocumentResponse::error("invalid_input", usage),
    }
}

fn run_history(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp history list [--before <change>] [--limit <n>] [--json]
       sp history show <change> [--json]
       sp history revert <change> (--dry-run | --idempotency-key <key>) [--json]

List committed Whiteboard changes across documents, newest first. List pages
default to 25 changes (maximum 100); pass next_before to read older entries.
Show reports the recorded document, Block, origin and affected element bounds.
Only the last 2,048 changes are retained. Deleting a Whiteboard removes its history.
Revert reverses a single Whiteboard change without undoing unrelated edits.
Preview with --dry-run. On conflict, inspect the current Whiteboard; on an
unknown outcome, retry with the original key.

Example: sp history list --limit 10 --json";
    if args.is_empty() || matches!(args, [flag] | [_, flag] if flag == "--help" || flag == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let (command_args, json) = match args.split_last() {
        Some((flag, rest)) if flag == "--json" => (rest, true),
        _ => (args, false),
    };
    let command = match command_args {
        [action, rest @ ..] if action == "list" => {
            let mut before = None;
            let mut limit = None;
            let mut rest = rest;
            while let [flag, value, tail @ ..] = rest {
                if flag == "--limit" && limit.is_none() {
                    let Some(value) = value.to_str().and_then(|value| value.parse::<usize>().ok())
                    else {
                        break;
                    };
                    limit = Some(value);
                } else if flag == "--before" && before.is_none() {
                    let Some(value) = value.to_str() else {
                        break;
                    };
                    before = Some(value.to_owned());
                } else {
                    break;
                }
                rest = tail;
            }
            rest.is_empty().then_some(DocumentCommand::Journal(
                JournalRequest::ListWorkspaceHistory {
                    before,
                    limit: limit.unwrap_or(DEFAULT_HISTORY_PAGE),
                },
            ))
        }
        [action, id] if action == "show" => id.to_str().map(|id| {
            DocumentCommand::Journal(JournalRequest::ShowWorkspaceChange {
                change: id.to_owned(),
            })
        }),
        _ => crate::whiteboard_revert::parse_cli(args).map(DocumentCommand::History),
    };
    output_response(execute_command(command, USAGE), json)
}

fn run_workspace_watch(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp watch [--since <cursor>] --ndjson

Follow committed Whiteboard edits across all documents. Without --since, start
at the current head. The first line is ready; each change line has a workspace
cursor. Save the last processed cursor to resume without replaying it. Whiteboard
cursors are not interchangeable with workspace cursors. If the cursor expired,
start a new watch, save its ready cursor, then reconcile with current Whiteboard
snapshots. Buffer events during reconciliation and resume from that checkpoint.
Only the last 2,048 changes are retained. Deleting a Whiteboard removes its history.

Example: sp watch --since \"$cursor\" --ndjson";
    if args.is_empty() || matches!(args,[flag] if flag == "--help" || flag == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let mut since = match args {
        [flag] if flag == "--ndjson" => None,
        [after, cursor, ndjson] | [ndjson, after, cursor]
            if after == "--since" && ndjson == "--ndjson" && cursor.to_str().is_some() =>
        {
            cursor.to_str().map(str::to_owned)
        }
        _ => return output_response(DocumentResponse::error("invalid_input", USAGE), true),
    };
    let workspace = match Workspace::discover() {
        Ok(workspace) => workspace,
        Err(error) => {
            return output_response(
                DocumentResponse::error("workspace_error", format!("{error:#}")),
                true,
            );
        }
    };
    let mut stdout = io::stdout().lock();
    let mut started = false;
    loop {
        let command = DocumentCommand::Journal(JournalRequest::PollWorkspaceWatch {
            since: since.clone(),
        });
        let response = workspace.execute(command).unwrap_or_else(|error| {
            DocumentResponse::error("workspace_error", format!("{error:#}"))
        });
        let page = match response.result {
            DocumentResult::WorkspaceWatch { workspace_watch } => workspace_watch,
            DocumentResult::Error(ref error) if started && error.error.code == "busy" => {
                thread::sleep(POLL_INTERVAL);
                continue;
            }
            DocumentResult::Error(_) => return output_response(response, true),
            _ => {
                return output_response(
                    DocumentResponse::error(
                        "unsupported_version",
                        "workspace owner did not return a workspace watch page",
                    ),
                    true,
                );
            }
        };
        if !started
            && !write_ndjson(
                &mut stdout,
                &WorkspaceEvent::Ready {
                    version: VERSION,
                    cursor: &page.from_cursor,
                },
            )?
        {
            return Ok(ExitCode::SUCCESS);
        }
        started = true;
        for change in &page.changes {
            if !write_ndjson(
                &mut stdout,
                &WorkspaceEvent::Change {
                    version: VERSION,
                    change,
                },
            )? {
                return Ok(ExitCode::SUCCESS);
            }
        }
        since = Some(page.cursor);
        if !page.has_more {
            thread::sleep(POLL_INTERVAL);
        }
    }
}

fn run_blocks(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp block create --doc <id> --idempotency-key <key> (--stdin | --file <path>) [--json]
       sp block create --kind whiteboard --doc <id> --idempotency-key <key> [--json]
       sp block list --doc <id> [--json]
       sp block delete --doc <id> <block> --dry-run [--json]
       sp block delete --doc <id> <block> --confirm --if-revision <revision> --idempotency-key <key> [--json]
       sp block split --doc <id> <block> --at-byte <offset> --if-revision <revision> --idempotency-key <key> [--json]
       sp block move --doc <id> <block> (--before <neighbor> | --after <neighbor>) --if-revision <revision> --idempotency-key <key> [--json]
       sp block move --doc <source> <block> --to-doc <destination> [--before <neighbor> | --after <neighbor>] --if-revision <source-revision> --if-destination-revision <destination-revision> --idempotency-key <key> [--json]
       sp block get --doc <id> <block> [--raw | --json]
       sp block update --doc <id> <block> --if-revision <revision> --idempotency-key <key> (--stdin | --file <path>) [--json]

Create appends a Block to a closed document without changing the active tab. Whiteboards start empty.
List returns persisted Blocks in document order, with their types and the document revision.
Deletion is permanent. Preview the saved revision, then confirm with that revision. Pending editor edits may cause a conflict. Retry the same request with the original key.
Split at a zero-based UTF-8 byte boundary (including either end). The first half keeps its ID; new_block identifies the second half.
Move positions a Block beside another Block in the same document. With --to-doc it keeps the ID and checks both document revisions; omit placement to append.
Read revisions with sp block list. Split and move do not open tabs. Retry with the original key after an unknown outcome.
Get reads live text in the active document. Raw output includes no extra newline.
Get with --json settles pending editor changes to include their revision. Update requires that revision.
Text input is UTF-8, at most 1 MiB, and cannot contain the reserved Block separator (U+2063).

Example: printf 'first line\\n' | sp block create --doc doc_2 --idempotency-key example --stdin --json";
    if matches!(args, [arg] | [_, arg] if arg == "--help" || arg == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let json = args.iter().any(|arg| arg == "--json");
    let response = match parse_block(args) {
        Ok(Some(command)) => execute_command(Some(command), USAGE),
        Ok(None) => DocumentResponse::error("invalid_input", USAGE),
        Err(error) => DocumentResponse::error("invalid_input", format!("{error:#}")),
    };
    output_response(response, json)
}

fn parse_block(args: &[OsString]) -> Result<Option<DocumentCommand>> {
    let [command, options @ ..] = args else {
        return Ok(None);
    };
    if matches!(command.to_str(), Some("list" | "delete" | "split" | "move")) {
        return Ok(crate::block_structure::parse_cli(args));
    }
    let create = command == "create";
    let update = command == "update";
    let writes = create || update;
    if !writes && command != "get" {
        return Ok(None);
    }
    let (mut document, mut key, mut input, mut block) = (None, None, None, None);
    let mut revision = None;
    let mut kind = None;
    let (mut json, mut raw) = (false, false);
    let mut options = options.iter();
    while let Some(option) = options.next() {
        match option.to_str() {
            Some("--doc") if document.is_none() => {
                document = options
                    .next()
                    .and_then(|arg| arg.to_str())
                    .filter(|value| value.starts_with("doc_"));
                if document.is_none() {
                    return Ok(None);
                }
            }
            Some("--kind") if create && kind.is_none() => {
                kind = match options.next().and_then(|arg| arg.to_str()) {
                    value @ Some("text" | "whiteboard") => value,
                    _ => return Ok(None),
                };
            }
            Some("--if-revision") if update && revision.is_none() => {
                revision = options
                    .next()
                    .and_then(|arg| arg.to_str())
                    .filter(|value| value.starts_with("rev_"));
                if revision.is_none() {
                    return Ok(None);
                }
            }
            Some("--idempotency-key") if writes && key.is_none() => {
                key = options
                    .next()
                    .and_then(|arg| arg.to_str())
                    .filter(|value| !value.starts_with("--"));
                if key.is_none() {
                    return Ok(None);
                }
            }
            Some("--stdin") if writes && input.is_none() => input = Some(None),
            Some("--file") if writes && input.is_none() => match options.next() {
                Some(path) if !path.as_encoded_bytes().starts_with(b"--") => {
                    input = Some(Some(path))
                }
                _ => return Ok(None),
            },
            Some("--json") if !json && !raw => json = true,
            Some("--raw") if !writes && !raw && !json => raw = true,
            Some(value) if !create && block.is_none() && value.starts_with("blk_") => {
                block = Some(value)
            }
            _ => return Ok(None),
        }
    }
    if kind == Some("whiteboard") {
        return Ok(match (document, key, input) {
            (Some(document), Some(key), None) => Some(DocumentCommand::Whiteboard(
                WhiteboardRequest::CreateWhiteboard {
                    document: document.to_owned(),
                    key: key.to_owned(),
                },
            )),
            _ => None,
        });
    }
    Ok(match (document, key, input, block.zip(revision), block) {
        (Some(document), Some(key), Some(input), update, _) if create || update.is_some() => {
            fn read_body(source: impl io::Read) -> Result<String> {
                let mut bytes = Vec::new();
                source.take(TEXT_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
                anyhow::ensure!(bytes.len() <= TEXT_LIMIT, "Block text exceeds 1 MiB");
                String::from_utf8(bytes).context("Block text must be UTF-8")
            }
            let body = match input {
                Some(path) => {
                    read_body(fs::File::open(path).context("could not open the Block input file")?)?
                }
                None => read_body(io::stdin().lock())?,
            };
            Some(DocumentCommand::TextBlock(
                if let Some((block, revision)) = update {
                    TextBlockCommand::Update {
                        document: document.to_owned(),
                        block: block.to_owned(),
                        revision: revision.to_owned(),
                        key: key.to_owned(),
                        body,
                    }
                } else {
                    TextBlockCommand::Create {
                        document: document.to_owned(),
                        key: key.to_owned(),
                        body,
                    }
                },
            ))
        }
        (Some(document), None, None, None, Some(block)) if !writes => {
            Some(DocumentCommand::TextBlock(TextBlockCommand::Get {
                document: document.to_owned(),
                block: block.to_owned(),
                with_revision: json,
            }))
        }
        _ => None,
    })
}

fn run_diagnostics(
    args: &[OsString],
    kind: DiagnosticsKind,
    help: &mut dyn Write,
) -> Result<ExitCode> {
    const SYNTAX_USAGE: &str = "\
Usage: sp syntax detect --doc <id> <block> [--json]

Report the effective syntax of a saved text Block without changing focus.

Example: sp syntax detect --doc doc_2 blk_3 --json";
    const CALCULATION_USAGE: &str = "\
Usage: sp calculate --doc <id> <block> [--json]

Evaluate inline formulas in a saved text Block without changing it or moving focus.
Offsets are UTF-8 bytes in the saved body. Only a running app can supply cached exchange rates.
Inspect Blocks up to 1 MiB. Long formulas must be split into shorter formulas.

Example: sp calculate --doc doc_2 blk_3 --json";
    const SPELLCHECK_USAGE: &str = "\
Usage: sp spellcheck --doc <id> <block> [--json]

Check spelling in saved Plain Text or Markdown using the same preference and system dictionary as the editor.
Ranges are UTF-8 byte offsets in the saved body. Returns at most 100 findings per Block.
If calculation exclusions cannot be fully determined, calculation_exclusions_complete is false.

Example: sp spellcheck --doc doc_2 blk_3 --json";
    let usage = match kind {
        DiagnosticsKind::Syntax => SYNTAX_USAGE,
        DiagnosticsKind::Calculations => CALCULATION_USAGE,
        DiagnosticsKind::Spellcheck => SPELLCHECK_USAGE,
    };
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        writeln!(help, "{usage}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let json = args.last().is_some_and(|arg| arg == "--json");
    let args = if json { &args[..args.len() - 1] } else { args };
    let command =
        match args {
            [flag, document, block] if flag == "--doc" => document
                .to_str()
                .zip(block.to_str())
                .map(|(document, block)| {
                    DocumentCommand::Diagnostics(
                        kind.request(document.to_owned(), block.to_owned()),
                    )
                }),
            _ => None,
        };
    let response = execute_command(command, usage);
    let response = match response.result {
        DocumentResult::SpellingInput { spelling_input } => spelling_input.check(),
        _ => response,
    };
    output_response(response, json)
}

fn run_search(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp search <query> [--doc <id>] [--limit <n>] [--json]
       sp search [--doc <id>] [--limit <n>] [--json] -- <query>

Find literal, case-sensitive text across open and closed documents. Returns at most one match per text Block.
Use --doc to search only one document. Limit: 1–100 (default 25). Use -- before a query starting with a dash.
The result IDs work with sp block get. Match offsets are UTF-8 bytes within the snippet.

Example: sp search 'release notes' --limit 10 --json";
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let json = args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json");
    let command = parse_search(args).map(DocumentCommand::Search);
    output_response(execute_command(command, USAGE), json)
}

fn run_whiteboards(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    if let [command, rest @ ..] = args
        && command == "watch"
    {
        return run_whiteboard_watch(rest, help);
    }
    if let [command, rest @ ..] = args
        && command == "assignment"
    {
        return run_whiteboard_assignment(rest, help);
    }
    if let [command, rest @ ..] = args
        && command == "session"
    {
        return run_whiteboard_sessions(rest, help);
    }
    if let [command, rest @ ..] = args
        && command == "render"
    {
        return run_whiteboard_render(rest, help);
    }
    if let [command, rest @ ..] = args
        && command == "apply"
    {
        return run_whiteboard_apply(rest, BatchInput::Patch, help);
    }
    if let [command, rest @ ..] = args
        && command == "edit"
    {
        return run_whiteboard_edit(rest, help);
    }
    if let [diagram, import, rest @ ..] = args
        && diagram == "diagram"
        && import == "import"
    {
        return run_whiteboard_apply(rest, BatchInput::Diagram, help);
    }
    if let [command, rest @ ..] = args
        && command == "suggest"
    {
        return run_whiteboard_suggest(rest, help);
    }
    if let [command, rest @ ..] = args
        && command == "template"
    {
        return run_whiteboard_templates(rest, help);
    }
    if let [asset, rest @ ..] = args
        && asset == "asset"
    {
        return run_whiteboard_asset(rest, help);
    }
    const USAGE: &str = "\
Usage: sp whiteboard overview --doc <id> <board> [--session <token>] [--json]
       sp whiteboard inspect --doc <id> <board> --bounds <x,y,width,height> [--limit <1..100>] [--cursor <cursor>] [--session <token>] [--json]
       sp whiteboard inspect --doc <id> <board> --element <id> [--session <token>] [--json]
       sp whiteboard apply --help
       sp whiteboard edit --help
       sp whiteboard diagram import --help
       sp whiteboard template --help
       sp whiteboard asset import --help
       sp whiteboard suggest --help
       sp whiteboard render --help
       sp whiteboard watch --help
       sp whiteboard assignment --help
       sp whiteboard session --help

Inspect world coordinates without moving the viewport. Finished edits in the active document are saved before reading.
An element ID is scoped to its Whiteboard. To continue a region read, reuse the same bounds and pass next_cursor.
Add --session <token> to limit inspection to an approved collaboration region.

Example: sp whiteboard inspect --doc doc_2 blk_1 --bounds 0,0,800,600 --json";
    let json = args.last().is_some_and(|arg| arg == "--json");
    let args = if json { &args[..args.len() - 1] } else { args };
    if matches!(args, [arg] | [_, arg] if arg == "--help" || arg == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let command = match args {
        [inspection @ .., option, token] if option == "--session" => parse_inspection(inspection)
            .zip(token.to_str())
            .map(|(read, token)| {
                DocumentCommand::Session(SessionRequest::AuthorizedWhiteboardRead {
                    token: token.to_owned(),
                    read: ScopedRead::Inspect(read),
                })
            }),
        _ => parse_inspection(args).map(DocumentCommand::Whiteboard),
    };
    output_response(execute_command(command, USAGE), json)
}

fn run_whiteboard_suggest(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp whiteboard suggest --session <token> --title <title> --doc <id> <board> --if-revision <revision> --file <patch> --idempotency-key <key> [--json]

Send a typed patch for human review in an approved Suggest or Edit session.
The board stays unchanged until a human accepts. Use - for stdin. Keep the key for retries.
Read the patch schema with sp docs whiteboard suggest --schema.

Example: sp whiteboard suggest --session \"$session\" --title 'Connect source to sink' --doc doc_2 blk_1 --if-revision rev_2_5 --file patch.json --idempotency-key review-01 --json";
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let json = args.last().is_some_and(|arg| arg == "--json");
    let args = if json { &args[..args.len() - 1] } else { args };
    let parsed = (|| -> Result<Option<DocumentCommand>> {
        let [session_flag, token, title_flag, title, rest @ ..] = args else {
            return Ok(None);
        };
        let Some((token, title)) = token.to_str().zip(title.to_str()) else {
            return Ok(None);
        };
        if session_flag != "--session" || title_flag != "--title" {
            return Ok(None);
        }
        let Some(request) = parse_whiteboard_apply(rest, BatchInput::Patch)?
            .filter(|request| request.key.is_some())
        else {
            return Ok(None);
        };
        Ok(Some(DocumentCommand::Session(
            SessionRequest::SubmitWhiteboardSuggestion {
                token: token.to_owned(),
                title: title.to_owned(),
                request,
            },
        )))
    })();
    let response = match parsed {
        Ok(command) => execute_command(command, USAGE),
        Err(error) => DocumentResponse::error("invalid_input", format!("{error:#}")),
    };
    output_response(response, json)
}

#[derive(Clone, Copy)]
enum BatchInput {
    Patch,
    TextEdit,
    Diagram,
}

fn run_whiteboard_apply(
    args: &[OsString],
    input: BatchInput,
    help: &mut dyn Write,
) -> Result<ExitCode> {
    const PATCH_USAGE: &str = "\
Usage: sp whiteboard apply --doc <id> <board> --if-revision <revision> --file <patch> --dry-run [--json]
       sp whiteboard apply --doc <id> <board> --if-revision <revision> --file <patch> --idempotency-key <key> [--json]

Preview or atomically apply up to 128 versioned operations without changing focus. Use - for stdin.
Preview changes no elements or IDs; its references are provisional. For the schema, run sp docs whiteboard apply --schema.
Read introduced and resolved text-overlap warnings in apply.layout. Warnings do not block edits.
Read the current revision with sp whiteboard overview. If the outcome is unknown, retry the same file, revision and key.

Example: sp whiteboard apply --doc doc_2 blk_1 --if-revision rev_2_5 --file patch.json --dry-run --json";
    const DIAGRAM_USAGE: &str = "\
Usage: sp whiteboard diagram import --doc <id> <board> --if-revision <revision> --file <diagram> --dry-run [--json]
       sp whiteboard diagram import --doc <id> <board> --if-revision <revision> --file <diagram> --idempotency-key <key> [--json]

Import a version 1 JSON diagram as editable shapes and attached arrows without changing focus. Use - for stdin.
Provide at least one node and up to 128 total nodes and edges. Nodes have an id, label, and optional shape (rect, diamond, ellipse).
Edges connect distinct nodes in the diagram. Optional edge IDs appear beside node IDs in references; all IDs must be unique.
Set origin to [x,y] to place the diagram. Acyclic edges flow left to right; cyclic nodes use an extra column.
Use sp docs whiteboard diagram import --schema for the input schema. Preview writes nothing; if busy, wait for autosave and read the revision again.

Example: sp whiteboard diagram import --doc doc_2 blk_1 --if-revision rev_2_5 --file flow.json --dry-run --json";
    let usage = match input {
        BatchInput::Patch | BatchInput::TextEdit => PATCH_USAGE,
        BatchInput::Diagram => DIAGRAM_USAGE,
    };
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        writeln!(help, "{usage}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let json = args.last().is_some_and(|arg| arg == "--json");
    let args = if json { &args[..args.len() - 1] } else { args };
    let response = match parse_whiteboard_apply(args, input) {
        Ok(Some(command)) => execute_command(
            Some(DocumentCommand::Apply(ApplyCommand::ApplyWhiteboard(
                command,
            ))),
            usage,
        ),
        Ok(None) => DocumentResponse::error("invalid_input", usage),
        Err(error) => DocumentResponse::error("invalid_input", format!("{error:#}")),
    };
    output_response(response, json)
}

fn run_whiteboard_templates(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp whiteboard template list [--before <page>] [--json]
       sp whiteboard template place <template> --doc <id> <board> --at <x,y> --if-revision <revision> --idempotency-key <key> [--json]

List stored Whiteboard templates, newest first. Pass next_before to read older
templates. Long names are shortened for display. A null ID means the template
cannot be placed by the CLI.
Place independently editable native elements at a world-space origin. Internal
connectors attach to the new copies; connectors to elements outside the template
are detached. The source template and focus do not change. The receipt maps each
original element ID to its new ID. Retry an unknown outcome with the same key.

Example: sp whiteboard template list --json";
    if args.is_empty() || matches!(args,[arg] | [_,arg] if arg == "--help" || arg == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let (args, json) = match args.split_last() {
        Some((flag, rest)) if flag == "--json" => (rest, true),
        _ => (args, false),
    };
    let parse = || match args {
        [action] if action == "list" => Some(DocumentCommand::Whiteboard(
            WhiteboardRequest::WhiteboardTemplateList { before: None },
        )),
        [action, flag, before] if action == "list" && flag == "--before" => Some(
            DocumentCommand::Whiteboard(WhiteboardRequest::WhiteboardTemplateList {
                before: Some(before.to_str()?.parse::<i64>().ok().filter(|id| *id > 0)?),
            }),
        ),
        [action, template, doc, document, board, rest @ ..]
            if action == "place" && doc == "--doc" =>
        {
            let [at, point, revision, expected, idem, key] = rest else {
                return None;
            };
            if at != "--at" || revision != "--if-revision" || idem != "--idempotency-key" {
                return None;
            }
            let (x, y) = point.to_str()?.split_once(',')?;
            let at = [x.parse::<f32>().ok()?, y.parse::<f32>().ok()?];
            if !at.into_iter().all(f32::is_finite) {
                return None;
            }
            Some(DocumentCommand::Apply(
                ApplyCommand::PlaceWhiteboardTemplate(PlaceTemplate {
                    template: template.to_str()?.to_owned(),
                    document: document.to_str()?.to_owned(),
                    board: board.to_str()?.to_owned(),
                    revision: expected.to_str()?.to_owned(),
                    key: key.to_str()?.to_owned(),
                    at,
                }),
            ))
        }
        _ => None,
    };
    output_response(execute_command(parse(), USAGE), json)
}

fn run_whiteboard_edit(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp whiteboard edit --session <token> --epoch <session_epoch> --doc <id> <board> --if-revision <revision> --file <patch> --idempotency-key <key> [--json]

Replace text in explicitly approved elements of an active Edit session.
Use a version 1 patch with update operations containing only changes.text.
Use - for stdin. Read both revision and session_epoch with sp whiteboard inspect
--session. Only existing, unstyled native text without attached edges is eligible.
Text must fit the write region before and after the edit. Retry an unknown outcome
with the same patch, revision, epoch, and key; after Resume, re-read before planning.

Example: sp whiteboard edit --session \"$session\" --epoch \"$epoch\" --doc doc_2 blk_1 --if-revision rev_2_5 --file summary.json --idempotency-key summary-01 --json";
    if matches!(args,[flag] if flag == "--help" || flag == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let (command_args, json) = match args.split_last() {
        Some((flag, rest)) if flag == "--json" => (rest, true),
        _ => (args, false),
    };
    let response = match command_args {
        [session, token, at, epoch, rest @ ..] if session == "--session" && at == "--epoch" => {
            match (
                token.to_str(),
                epoch.to_str().and_then(|epoch| epoch.parse().ok()),
                parse_whiteboard_apply(rest, BatchInput::TextEdit),
            ) {
                (Some(token), Some(epoch), Ok(Some(request))) if request.key.is_some() => {
                    execute_command(
                        Some(DocumentCommand::Session(
                            SessionRequest::ApplyWhiteboardEdit {
                                token: token.to_owned(),
                                epoch,
                                request,
                            },
                        )),
                        USAGE,
                    )
                }
                (_, _, Err(error)) => {
                    DocumentResponse::error("invalid_input", format!("{error:#}"))
                }
                _ => DocumentResponse::error("invalid_input", USAGE),
            }
        }
        _ => DocumentResponse::error("invalid_input", USAGE),
    };
    output_response(response, json)
}

fn parse_whiteboard_apply(args: &[OsString], input: BatchInput) -> Result<Option<ApplyRequest>> {
    let [flag, document, board, options @ ..] = args else {
        return Ok(None);
    };
    let Some((document, board)) = document.to_str().zip(board.to_str()) else {
        return Ok(None);
    };
    if flag != "--doc" {
        return Ok(None);
    }
    let mut revision = None;
    let mut file = None;
    let mut key = None;
    let mut dry_run = false;
    let mut options = options.iter();
    while let Some(flag) = options.next() {
        match flag.to_str() {
            Some("--if-revision") if revision.is_none() => {
                revision = options.next().and_then(|value| value.to_str())
            }
            Some("--file") if file.is_none() => file = options.next(),
            Some("--idempotency-key") if key.is_none() && !dry_run => {
                let Some(value) = options
                    .next()
                    .and_then(|value| value.to_str())
                    .filter(|value| !value.starts_with("--"))
                else {
                    return Ok(None);
                };
                key = Some(value);
            }
            Some("--dry-run") if !dry_run && key.is_none() => dry_run = true,
            _ => return Ok(None),
        }
    }
    let (Some(revision), Some(file)) = (revision, file) else {
        return Ok(None);
    };
    if !dry_run && key.is_none() {
        return Ok(None);
    }
    fn batch_bytes(reader: impl Read) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        reader
            .take(MAX_PATCH_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() <= MAX_PATCH_BYTES,
            "Whiteboard batch files cannot exceed 256 KiB"
        );
        Ok(bytes)
    }
    let bytes = if file == "-" {
        batch_bytes(io::stdin().lock())?
    } else {
        batch_bytes(fs::File::open(file).context("could not open the Whiteboard batch file")?)?
    };
    let patch = match input {
        BatchInput::Patch => {
            serde_json::from_slice(&bytes).context("invalid Whiteboard patch JSON")?
        }
        BatchInput::TextEdit => serde_json::from_slice::<TextEditPatch>(&bytes)
            .context("automatic edits require an update with changes.text only")?
            .into(),
        BatchInput::Diagram => serde_json::from_slice::<Diagram>(&bytes)
            .context("invalid Whiteboard diagram JSON")?
            .into_patch()
            .map_err(anyhow::Error::msg)?,
    };
    Ok(Some(ApplyRequest {
        document: document.to_owned(),
        board: board.to_owned(),
        revision: revision.to_owned(),
        patch,
        key: key.map(str::to_owned),
    }))
}

fn run_whiteboard_render(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp whiteboard render --doc <id> <board> --at <revision> --bounds <x,y,width,height> --output <png> [--json]

Render a region without opening the tab or moving the camera. Read the revision with sp whiteboard overview.
The PNG uses the saved theme. The output path must not already exist.
Image coordinates are (world point minus the bounds origin) times pixels_per_world_unit.

Example: sp whiteboard render --doc doc_2 blk_1 --at rev_2_5 --bounds 0,0,960,540 --output review.png --json";
    let json = args.last().is_some_and(|arg| arg == "--json");
    let args = if json { &args[..args.len() - 1] } else { args };
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let Some((command, output)) = parse_whiteboard_render(args) else {
        return output_response(DocumentResponse::error("invalid_input", USAGE), json);
    };
    let workspace = match Workspace::discover() {
        Ok(workspace) => workspace,
        Err(error) => {
            return output_response(
                DocumentResponse::error("workspace_error", format!("{error:#}")),
                json,
            );
        }
    };
    let response = workspace
        .execute(DocumentCommand::Whiteboard(command))
        .unwrap_or_else(|error| DocumentResponse::error("workspace_error", format!("{error:#}")));
    let response = match response.result {
        DocumentResult::WhiteboardRenderReady { render_ready } => render_ready
            .render(&workspace, output)
            .unwrap_or_else(|error| DocumentResponse::error("render_error", format!("{error:#}"))),
        DocumentResult::Error(_) => response,
        _ => DocumentResponse::error(
            "unsupported_version",
            "restart Scratchpad with a version that supports region rendering",
        ),
    };
    output_response(response, json)
}

fn parse_whiteboard_render(args: &[OsString]) -> Option<(WhiteboardRequest, &Path)> {
    let [flag, document, board, options @ ..] = args else {
        return None;
    };
    if flag != "--doc" {
        return None;
    }
    let mut at = None;
    let mut bounds = None;
    let mut output = None;
    let (pairs, []) = options.as_chunks::<2>() else {
        return None;
    };
    for [flag, value] in pairs {
        match flag.to_str()? {
            "--at" if at.is_none() => at = Some(value.to_str()?),
            "--bounds" if bounds.is_none() => bounds = Some(parse_region(value.to_str()?)?),
            "--output" if output.is_none() && !value.is_empty() => output = Some(Path::new(value)),
            _ => return None,
        }
    }
    Some((
        WhiteboardRequest::WhiteboardRender {
            document: document.to_str()?.to_owned(),
            board: board.to_str()?.to_owned(),
            bounds: bounds?,
            at: at?.to_owned(),
        },
        output?,
    ))
}

fn run_whiteboard_sessions(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp whiteboard session request --doc <id> <board> --bounds <x,y,w,h> --agent <label> --mode <observe|suggest|edit> --minutes <1..120> [--write-bounds <x,y,w,h> --allow-text <element>...] [--json]
       sp whiteboard session status <token> [--json]

Ask for permission in the running Scratchpad app. Approval is required before using the token with sp whiteboard inspect or watch.
Edit requires --write-bounds inside the read region and 1–8 --allow-text element IDs.
Approval allows text replacement on those elements only; see sp docs whiteboard edit.
The human can pause, resume, or end the session. Restart a resumed watch without --since.
Treat the returned token as a credential.

Example: sp whiteboard session request --doc doc_2 blk_1 --bounds 0,0,800,600 --agent 'Diagram reviewer' --mode suggest --minutes 30 --json";
    let json = args.last().is_some_and(|arg| arg == "--json");
    let args = if json { &args[..args.len() - 1] } else { args };
    if matches!(args, [arg] | [_, arg] if arg == "--help" || arg == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let parse = || match args {
        [command, token] if command == "status" => Some(SessionRequest::StatusWhiteboardSession {
            token: token.to_str()?.to_owned(),
        }),
        [command, flag, document, board, options @ ..]
            if command == "request" && flag == "--doc" =>
        {
            let mut bounds = None;
            let mut agent = None;
            let mut mode = None;
            let mut minutes = None;
            let mut write_bounds = None;
            let mut text_elements = Vec::new();
            let mut args = options.iter();
            while let Some(flag) = args.next() {
                let value = args.next()?.to_str()?;
                match flag.to_str()? {
                    "--bounds" if bounds.is_none() => bounds = Some(parse_region(value)?),
                    "--agent" if agent.is_none() => agent = Some(value.to_owned()),
                    "--mode" if mode.is_none() => mode = Some(SessionMode::parse(value)?),
                    "--minutes" if minutes.is_none() => minutes = Some(value.parse().ok()?),
                    "--write-bounds" if write_bounds.is_none() => {
                        write_bounds = Some(parse_region(value)?)
                    }
                    "--allow-text" if text_elements.len() < 8 => {
                        text_elements.push(value.to_owned())
                    }
                    _ => return None,
                }
            }
            if write_bounds.is_none() && !text_elements.is_empty() {
                return None;
            }
            Some(SessionRequest::RequestWhiteboardSession {
                document: document.to_str()?.to_owned(),
                board: board.to_str()?.to_owned(),
                bounds: bounds?,
                mode: mode?,
                minutes: minutes?,
                agent: agent?,
                edit: write_bounds.map(|bounds| EditPermission {
                    bounds,
                    text_elements,
                }),
            })
        }
        _ => None,
    };
    output_response(
        execute_command(parse().map(DocumentCommand::Session), USAGE),
        json,
    )
}

fn run_whiteboard_assignment(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE:&str = "\
Usage: sp whiteboard assignment show <assignment> --session <token> [--json]
       sp whiteboard assignment reply <assignment> --session <token> --file <reply> --idempotency-key <key> [--json]

Use the assignment ID from your scoped Whiteboard watch. Only the assigned
active session can retrieve its instructions or send a reply. The reply
stays attached to the assignment on the board. The reported bounds are those
approved at handoff, not a later position outside your region. Use - for
stdin and send at most 4096 UTF-8 bytes. Retry the same reply with its original key.

Example: sp whiteboard assignment show assignment_1 --session \"$session\" --json";
    if args.is_empty() || matches!(args,[flag] | [_,flag] if flag=="--help" || flag=="-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let (args, json) = match args.split_last() {
        Some((flag, rest)) if flag == "--json" => (rest, true),
        _ => (args, false),
    };
    let parse = || -> Result<Option<DocumentCommand>> {
        let [action, id, scope, token, rest @ ..] = args else {
            return Ok(None);
        };
        if scope != "--session" {
            return Ok(None);
        }
        let (Some(assignment), Some(token)) = (id.to_str(), token.to_str()) else {
            return Ok(None);
        };
        let reply = match (action.to_str(), rest) {
            (Some("show"), []) => None,
            (Some("reply"), [flag, file, idem, key])
                if flag == "--file" && idem == "--idempotency-key" =>
            {
                let Some(key) = key.to_str() else {
                    return Ok(None);
                };
                let bytes = if file == "-" {
                    read_limited(io::stdin().lock(), MESSAGE_LIMIT)?
                } else {
                    read_limited(fs::File::open(file)?, MESSAGE_LIMIT)?
                };
                Some(AssignmentReply {
                    body: String::from_utf8(bytes)?,
                    key: key.to_owned(),
                })
            }
            _ => return Ok(None),
        };
        Ok(Some(DocumentCommand::Session(
            SessionRequest::WhiteboardAssignment {
                token: token.to_owned(),
                assignment: assignment.to_owned(),
                reply,
            },
        )))
    };
    let response = match parse() {
        Ok(command) => execute_command(command, USAGE),
        Err(error) => DocumentResponse::error("invalid_input", format!("{error:#}")),
    };
    output_response(response, json)
}

fn run_whiteboard_watch(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp whiteboard watch --doc <id> <board> [--since <cursor>] [--session <token>] --ndjson [--monitor [--trigger <any|added|moved|removed>]]

Stream committed edits without moving the viewport or invoking an agent. Stop with Ctrl-C.
Session watches emit digests of settled human edits after 1.5 s of quiet, or 8 s during continuous edits.
The ready line provides a baseline; checkpoint a line's cursor only after handling that line.
For Claude Code Monitor, use --monitor with --session and --since. It emits settled human digests matching --trigger (default: any), plus explicit assignments to this session. Added and removed refer to entry into or exit from the approved region; moved means changed bounds inside the region.
While paused it emits nothing. On resume it skips old human edits but can replay assignments after your checkpoint. See sp docs whiteboard watch --schema digest or --schema assignment.
If a cursor expires or geometry requires a fresh snapshot, inspect again and resume from its watch_cursor. Monitor recovers unanswered handoffs independently of the snapshot cursor.

Example: sp whiteboard watch --doc doc_2 blk_1 --ndjson";
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let parse = || {
        let [flag, document, board, options @ ..] = args else {
            return None;
        };
        if flag != "--doc" {
            return None;
        }
        let mut ndjson = false;
        let mut since = None;
        let mut session = None;
        let mut monitor = false;
        let mut trigger = None;
        let mut options = options.iter();
        while let Some(option) = options.next() {
            match option.to_str()? {
                "--ndjson" if !ndjson => ndjson = true,
                "--monitor" if !monitor => monitor = true,
                "--trigger" if trigger.is_none() => {
                    trigger = Some(DigestTrigger::parse(options.next()?.to_str()?)?);
                }
                "--since" if since.is_none() => since = Some(options.next()?.to_str()?.to_owned()),
                "--session" if session.is_none() => {
                    session = Some(options.next()?.to_str()?.to_owned())
                }
                _ => return None,
            }
        }
        (ndjson
            && if monitor {
                since.is_some() && session.is_some()
            } else {
                trigger.is_none()
            })
        .then_some((
            document.to_str()?.to_owned(),
            board.to_str()?.to_owned(),
            since,
            session,
            monitor,
            trigger.unwrap_or_default(),
        ))
    };
    let Some((document, board, mut since, session, monitor, trigger)) = parse() else {
        return output_response(DocumentResponse::error("invalid_input", USAGE), true);
    };
    let workspace = match Workspace::discover() {
        Ok(workspace) => workspace,
        Err(error) => {
            return output_response(
                DocumentResponse::error("workspace_error", format!("{error:#}")),
                true,
            );
        }
    };
    let mut stdout = io::stdout().lock();
    let mut started = false;
    let mut digest_buffer = session.as_ref().map(|_| DigestBuffer::default());
    let mut digest_epoch = None;
    let mut assignment_after = None;
    loop {
        let request = WatchRequest::WhiteboardWatchPoll {
            document: document.clone(),
            board: board.clone(),
            since: since.clone(),
            resume_assignments: monitor,
            assignment_after,
        };
        let command = match &session {
            Some(token) => DocumentCommand::Session(SessionRequest::AuthorizedWhiteboardRead {
                token: token.clone(),
                read: ScopedRead::Watch(request),
            }),
            None => DocumentCommand::Watch(request),
        };
        let response = workspace.execute(command).unwrap_or_else(|error| {
            DocumentResponse::error("workspace_error", format!("{error:#}"))
        });
        if let DocumentResult::Error(failure) = &response.result {
            let code = failure.error.code.as_str();
            if monitor && matches!(code, "session_paused" | "session_reset_required") {
                // Keep the private assignment cursor, but never carry a human digest across epochs.
                digest_epoch = None;
                digest_buffer = Some(DigestBuffer::default());
                thread::sleep(Duration::from_millis(250));
                continue;
            }
            if started && code == "busy" {
                thread::sleep(Duration::from_millis(250));
                continue;
            }
        }
        let watch = match response.result {
            DocumentResult::Watch { watch } => watch,
            DocumentResult::Error(_) => return output_response(response, true),
            _ => {
                return output_response(
                    DocumentResponse::error(
                        "unsupported_version",
                        "workspace owner did not return a Whiteboard watch page",
                    ),
                    true,
                );
            }
        };
        if !started && !monitor {
            let ready = serde_json::json!({
                "version": VERSION,
                "type": "ready",
                "document": document,
                "board": board,
                "cursor": watch.from_cursor.as_deref().or(since.as_deref()).unwrap_or(&watch.cursor),
                "latest_revision": watch.revision,
            });
            if !write_ndjson(&mut stdout, &ready)? {
                return Ok(ExitCode::SUCCESS);
            }
        }
        started = true;
        #[derive(serde::Serialize)]
        struct ChangeLine<'a> {
            version: u32,
            #[serde(rename = "type")]
            kind: &'static str,
            #[serde(flatten)]
            change: &'a BoardChange,
        }
        let empty = watch.changes.is_empty();
        if let Some(buffer) = &mut digest_buffer {
            let Some(epoch) = watch.session_epoch else {
                return output_response(
                    DocumentResponse::error(
                        "unsupported_version",
                        "restart Scratchpad with a version that supports scoped watch digests",
                    ),
                    true,
                );
            };
            if digest_epoch.is_some_and(|previous| previous != epoch) {
                if monitor {
                    digest_epoch = None;
                    *buffer = DigestBuffer::default();
                    continue;
                }
                return output_response(
                    DocumentResponse::error(
                        "session_reset_required",
                        "restart the watch without --since for a new baseline",
                    ),
                    true,
                );
            }
            digest_epoch = Some(epoch);
            let mut from = watch
                .from_cursor
                .or_else(|| since.clone())
                .unwrap_or_else(|| watch.cursor.clone());
            let now = chrono::Utc::now().timestamp_millis();
            for mut change in watch.changes {
                let next = change.cursor.clone();
                if let Some(assignment) = change.assignment.take() {
                    if let Some(digest) = buffer.flush()
                        && trigger.matches(&digest)
                        && !write_ndjson(&mut stdout, &digest)?
                    {
                        return Ok(ExitCode::SUCCESS);
                    }
                    if !write_ndjson(
                        &mut stdout,
                        &AssignmentEvent::new(
                            later_whiteboard_cursor(&from, &change.cursor).to_owned(),
                            change.document,
                            change.board,
                            assignment,
                        ),
                    )? {
                        return Ok(ExitCode::SUCCESS);
                    }
                    from = later_whiteboard_cursor(&from, &next).to_owned();
                    continue;
                }
                let committed = change.committed_at_ms.unwrap_or(now).min(now);
                if change.origin == "human"
                    && let Some(digest) = buffer.take_due(committed, watch.defer_digest)
                    && trigger.matches(&digest)
                    && !write_ndjson(&mut stdout, &digest)?
                {
                    return Ok(ExitCode::SUCCESS);
                }
                buffer.observe(committed, &from, change);
                from = next;
            }
            if let Some(digest) = buffer.take_due(now, watch.defer_digest || watch.has_more)
                && trigger.matches(&digest)
                && !write_ndjson(&mut stdout, &digest)?
            {
                return Ok(ExitCode::SUCCESS);
            }
        } else {
            for change in &watch.changes {
                if !write_ndjson(
                    &mut stdout,
                    &ChangeLine {
                        version: VERSION,
                        kind: "change",
                        change,
                    },
                )? {
                    return Ok(ExitCode::SUCCESS);
                }
            }
        }
        assignment_after = watch.assignment_through;
        since = Some(watch.cursor);
        if empty && !watch.has_more {
            thread::sleep(Duration::from_millis(250));
        }
    }
}

fn later_whiteboard_cursor<'a>(first: &'a str, second: &'a str) -> &'a str {
    fn sequence(cursor: &str) -> Option<i64> {
        cursor.rsplit_once('_')?.1.parse().ok()
    }
    if sequence(first) > sequence(second) {
        first
    } else {
        second
    }
}

fn write_ndjson(output: &mut impl io::Write, item: &impl serde::Serialize) -> Result<bool> {
    let mut line = serde_json::to_vec(item)?;
    line.push(b'\n');
    match output.write_all(&line).and_then(|()| output.flush()) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn run_themes(args: &[OsString], help: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp theme list [--json]
       sp theme get [--json]
       sp theme set <name> [--json]

List registered themes or read the saved selection. Set changes the theme used on the next launch.

Example: sp theme set 'Default Dark' --json";
    let json = args.last().is_some_and(|arg| arg == "--json");
    let args = if json { &args[..args.len() - 1] } else { args };
    if matches!(args, [arg] | [_, arg] if arg == "--help" || arg == "-h") {
        writeln!(help, "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let command = match args {
        [command] if command == "list" => Some(ThemeRequest::ListThemes),
        [command] if command == "get" => Some(ThemeRequest::GetTheme),
        [command, name] if command == "set" => name.to_str().map(|name| ThemeRequest::SetTheme {
            name: name.to_owned(),
        }),
        _ => None,
    };
    output_response(
        execute_command(command.map(DocumentCommand::Theme), USAGE),
        json,
    )
}

fn run_preferences(args: &[OsString], help_out: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp prefs list [--json]
       sp prefs get <name> [--json]
       sp prefs set <name> <value> [--json]
       sp prefs reset <name> [--json]

List editor preferences with their current values, defaults, choices and restart requirements.
Use true or false for a toggle. Reset removes the override and restores the default.

Example: sp prefs set spellcheck false --json";
    let json = args.last().is_some_and(|arg| arg == "--json");
    let args = if json { &args[..args.len() - 1] } else { args };
    let help = match args {
        [flag] if flag == "--help" || flag == "-h" => Some(USAGE),
        [leaf, flag] if flag == "--help" || flag == "-h" => match leaf.to_str() {
            Some("list") => Some(
                "Usage: sp prefs list [--json]\n\nList saved values, defaults, allowed choices and restart requirements without changing focus.\n\nExample: sp prefs list --json",
            ),
            Some("get") => Some(
                "Usage: sp prefs get <name> [--json]\n\nRead one saved preference without changing it or moving focus.\n\nExample: sp prefs get spellcheck --json",
            ),
            Some("set") => Some(
                "Usage: sp prefs set <name> <value> [--json]\n\nSave a value without moving focus. Applies immediately unless restart_required is true. Find allowed values with sp prefs list.\n\nExample: sp prefs set spellcheck false --json",
            ),
            Some("reset") => Some(
                "Usage: sp prefs reset <name> [--json]\n\nRemove the saved override without moving focus. The default applies immediately unless restart_required is true.\n\nExample: sp prefs reset spellcheck --json",
            ),
            _ => Some(USAGE),
        },
        _ => None,
    };
    if let Some(help) = help {
        writeln!(help_out, "{help}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let command = match args {
        [command] if command == "list" => Some(PreferenceRequest::ListPreferences),
        [command, name] if command == "get" => {
            name.to_str().map(|name| PreferenceRequest::GetPreference {
                name: name.to_owned(),
            })
        }
        [command, name] if command == "reset" => {
            name.to_str()
                .map(|name| PreferenceRequest::ResetPreference {
                    name: name.to_owned(),
                })
        }
        [command, name, value] if command == "set" => {
            name.to_str().zip(value.to_str()).map(|(name, value)| {
                PreferenceRequest::SetPreference {
                    name: name.to_owned(),
                    value: value.to_owned(),
                }
            })
        }
        _ => None,
    };
    output_response(
        execute_command(command.map(DocumentCommand::Preferences), USAGE),
        json,
    )
}

fn run_keybindings(args: &[OsString], help_out: &mut dyn Write) -> Result<ExitCode> {
    const USAGE: &str = "\
Usage: sp keybind list [--json]
       sp keybind get <action> [--json]
       sp keybind set <action> <shortcut> [--json]
       sp keybind reset <action> [--json]

Manage registered shortcuts without moving focus. Use secondary for Command on macOS or Control elsewhere.
Use ASCII keys or names such as enter, escape, left, or f5. Quote a sequence as one argument.
Whiteboard Pan, Open Selected Whiteboard, and Whiteboard Delete Block require one keystroke.
Capture selected text uses double-shift, double-control, double-option or double-command.

Example: sp keybind set create-block-after secondary-alt-j --json";
    let json = args.last().is_some_and(|arg| arg == "--json");
    let args = if json { &args[..args.len() - 1] } else { args };
    let help = match args {
        [flag] if flag == "--help" || flag == "-h" => Some(USAGE),
        [leaf, flag] if flag == "--help" || flag == "-h" => match leaf.to_str() {
            Some("list") => Some(
                "Usage: sp keybind list [--json]\n\nList registered actions and their current and default shortcuts.\n\nExample: sp keybind list --json",
            ),
            Some("get") => Some(
                "Usage: sp keybind get <action> [--json]\n\nRead one shortcut without modifying it.\n\nExample: sp keybind get create-block-after --json",
            ),
            Some("set") => Some(
                "Usage: sp keybind set <action> <shortcut> [--json]\n\nSave and apply a shortcut without moving focus. Conflicts fail without changing either action. Use ASCII keys, GPUI key names such as enter, and secondary for Command on macOS or Control elsewhere.\n\nExample: sp keybind set create-block-after secondary-alt-j --json",
            ),
            Some("reset") => Some(
                "Usage: sp keybind reset <action> [--json]\n\nRestore the registered default without moving focus. If another action uses that shortcut, reset fails.\n\nExample: sp keybind reset create-block-after --json",
            ),
            _ => Some(USAGE),
        },
        _ => None,
    };
    if let Some(help) = help {
        writeln!(help_out, "{help}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let command = match args {
        [command] if command == "list" => Some(KeybindingRequest::ListKeybindings),
        [command, action] if command == "get" => {
            action
                .to_str()
                .map(|action| KeybindingRequest::GetKeybinding {
                    action: action.to_owned(),
                })
        }
        [command, action] if command == "reset" => {
            action
                .to_str()
                .map(|action| KeybindingRequest::ResetKeybinding {
                    action: action.to_owned(),
                })
        }
        [command, action, binding] if command == "set" => action
            .to_str()
            .zip(binding.to_str())
            .map(|(action, binding)| KeybindingRequest::SetKeybinding {
                action: action.to_owned(),
                binding: binding.to_owned(),
            }),
        _ => None,
    };
    output_response(
        execute_command(command.map(DocumentCommand::Keybindings), USAGE),
        json,
    )
}

pub(crate) fn output_response(response: DocumentResponse, json: bool) -> Result<ExitCode> {
    if matches!(
        response.result,
        DocumentResult::SpellingInput { .. } | DocumentResult::WhiteboardRenderReady { .. }
    ) {
        bail!("unexpected internal input");
    }
    if let DocumentResult::Error(crate::workspace::QueryFailure { error }) = &response.result {
        let mut stderr = io::stderr().lock();
        if json {
            serde_json::to_writer(&mut stderr, &response)?;
            writeln!(stderr)?;
        } else {
            writeln!(stderr, "sp: {error}")?;
        }
        return Ok(ExitCode::FAILURE);
    }
    let mut stdout = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut stdout, &response)?;
        writeln!(stdout)?;
    } else {
        match response.result {
            DocumentResult::List { documents } => {
                for document in documents {
                    write_document(&mut stdout, &document)?;
                }
            }
            DocumentResult::One { document } => write_document(&mut stdout, &document)?,
            DocumentResult::Text(text) => stdout.write_all(text.body.as_bytes())?,
            DocumentResult::BlockCreated { block } => writeln!(stdout, "{block}")?,
            DocumentResult::BlockUpdated(receipt) => {
                writeln!(stdout, "{}\t{}", receipt.block, receipt.revision)?
            }
            DocumentResult::BlockSplit(receipt) => writeln!(
                stdout,
                "{}\t{}\t{}",
                receipt.block, receipt.new_block, receipt.revision
            )?,
            DocumentResult::BlockTransferred(receipt) => writeln!(
                stdout,
                "{}\t{}\t{}\t{}\t{}",
                receipt.block,
                receipt.source,
                receipt.destination,
                receipt.source_revision,
                receipt.destination_revision
            )?,
            DocumentResult::BlockCatalog(catalog) => {
                for block in catalog.blocks {
                    writeln!(stdout, "{}\t{}", block.id, block.kind)?;
                }
            }
            DocumentResult::BlockDeletionPreview { deletion } => {
                writeln!(
                    stdout,
                    "{}\t{}\t{}\t{}",
                    deletion.document, deletion.block, deletion.kind, deletion.revision
                )?;
            }
            DocumentResult::BlockDeleted { deleted_block, .. } => {
                writeln!(stdout, "{deleted_block}")?
            }
            DocumentResult::WhiteboardTemplates(catalog) => {
                serde_json::to_writer_pretty(&mut stdout, &catalog)?;
                writeln!(stdout)?;
            }
            DocumentResult::RevertedWhiteboard(reply) => {
                let change = reply
                    .revert
                    .change_id
                    .unwrap_or(reply.revert.reverted_change);
                writeln!(
                    stdout,
                    "{}\t{}\t{}",
                    change, reply.revert.board, reply.revert.revision
                )?;
            }
            DocumentResult::DeletionPreview {
                deletion_preview: scope,
            } => {
                writeln!(
                    stdout,
                    "{}\t{}\t{:?}\t{} Blocks ({} Whiteboards)",
                    scope.document, scope.revision, scope.title, scope.blocks, scope.whiteboards
                )?;
            }
            DocumentResult::DocumentDeleted {
                deleted_document, ..
            } => writeln!(stdout, "{deleted_document}")?,
            DocumentResult::Search { matches, truncated } => {
                for hit in matches {
                    writeln!(stdout, "{}\t{}\t{:?}", hit.document, hit.block, hit.snippet)?;
                }
                if truncated {
                    writeln!(
                        io::stderr().lock(),
                        "More Blocks match; narrow the search or raise --limit."
                    )?;
                }
            }
            DocumentResult::PortableExported(receipt) => {
                serde_json::to_writer_pretty(&mut stdout, &receipt)?;
                writeln!(stdout)?;
            }
            DocumentResult::PortableBundle { .. } => bail!("unexpected internal export payload"),
            DocumentResult::Whiteboard { whiteboard } => {
                serde_json::to_writer_pretty(&mut stdout, &whiteboard)?;
                writeln!(stdout)?;
            }
            DocumentResult::Diagnostics { diagnostics } => {
                serde_json::to_writer_pretty(&mut stdout, &diagnostics)?;
                writeln!(stdout)?;
            }
            DocumentResult::Theme { theme } => {
                if let Some(names) = theme.available {
                    for name in names {
                        writeln!(stdout, "{name}")?;
                    }
                } else {
                    writeln!(stdout, "{}", theme.selected)?;
                }
            }
            DocumentResult::Preference { preference } => {
                serde_json::to_writer_pretty(&mut stdout, &preference)?;
                writeln!(stdout)?;
            }
            DocumentResult::Preferences { preferences } => {
                serde_json::to_writer_pretty(&mut stdout, &preferences)?;
                writeln!(stdout)?;
            }
            DocumentResult::Keybinding { keybinding } => {
                serde_json::to_writer_pretty(&mut stdout, &keybinding)?;
                writeln!(stdout)?;
            }
            DocumentResult::Keybindings { keybindings } => {
                serde_json::to_writer_pretty(&mut stdout, &keybindings)?;
                writeln!(stdout)?;
            }
            DocumentResult::Session { session } => {
                serde_json::to_writer_pretty(&mut stdout, &session)?;
                writeln!(stdout)?;
            }
            DocumentResult::Suggestion(suggestion) => {
                serde_json::to_writer_pretty(&mut stdout, &suggestion)?;
                writeln!(stdout)?;
            }
            DocumentResult::Assignment(reply) => {
                serde_json::to_writer_pretty(&mut stdout, &reply.assignment)?;
                writeln!(stdout)?;
            }
            DocumentResult::Watch { .. } => bail!("Whiteboard watch requires --ndjson"),
            DocumentResult::WorkspaceWatch { .. } => bail!("workspace watch requires --ndjson"),
            DocumentResult::HistoryList(reply) => {
                serde_json::to_writer_pretty(&mut stdout, &reply.history)?;
                writeln!(stdout)?;
            }
            DocumentResult::HistoryDetail(reply) => {
                serde_json::to_writer_pretty(&mut stdout, &reply.change)?;
                writeln!(stdout)?;
            }
            DocumentResult::AppliedWhiteboard(reply) => {
                serde_json::to_writer_pretty(&mut stdout, &reply.apply)?;
                writeln!(stdout)?;
            }
            DocumentResult::SpellingInput { .. } | DocumentResult::WhiteboardRenderReady { .. } => {
                bail!("unexpected internal input")
            }
            DocumentResult::WhiteboardRender { render } => {
                serde_json::to_writer_pretty(&mut stdout, &render)?;
                writeln!(stdout)?;
            }
            DocumentResult::Error(_) => {}
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn parse_document_create(args: &[OsString], json: &mut bool) -> Option<DocumentCommand> {
    let mut key = None;
    let mut title = None;
    let mut options = args.iter();
    while let Some(option) = options.next() {
        let option = option.to_str()?;
        if option == "--json" {
            if std::mem::replace(json, true) {
                return None;
            }
            continue;
        }
        let (flag, value) = if let Some((flag, value)) = option.split_once('=') {
            (flag, value)
        } else {
            let value = options.next()?.to_str()?;
            if value.starts_with("--") {
                return None;
            }
            (option, value)
        };
        match flag {
            "--idempotency-key" if key.is_none() => key = Some(value.to_owned()),
            "--title" if title.is_none() => title = Some(value.to_owned()),
            _ => return None,
        }
    }
    Some(DocumentCommand::Write(DocumentWrite::Create {
        key: key?,
        title,
    }))
}

fn write_document(out: &mut impl io::Write, document: &DocumentSummary) -> io::Result<()> {
    let state = if document.active {
        "active"
    } else if document.open {
        "open"
    } else {
        "closed"
    };
    writeln!(out, "{}\t{}\t{}", document.id, state, document.title)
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
    candidate_paths().into_iter().find(|path| {
        matches!(installation_at(path), Ok(Installation::Current))
            && fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    })
}

pub fn install() -> Result<PathBuf> {
    install_in(candidate_paths())
}

fn install_in(candidates: Vec<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = candidates.iter().find(|path| {
        matches!(
            installation_at(path),
            Ok(Installation::Legacy | Installation::Current)
        )
    }) {
        install_at(path).with_context(|| format!("could not update {}", path.display()))?;
        return Ok(path.clone());
    }

    let mut candidate_error = None;
    for path in candidates {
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
        let installation = installation_at(&path)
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

fn installation_at(path: &Path) -> io::Result<Installation> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Installation::Missing),
        Err(error) => return Err(error),
    };
    if !metadata.is_file()
        || ![CLI_SCRIPT.len(), LEGACY_CLI_SCRIPT.len()].contains(&(metadata.len() as usize))
    {
        return Ok(Installation::Other);
    }
    Ok(match fs::read(path)?.as_slice() {
        CLI_SCRIPT => Installation::Current,
        LEGACY_CLI_SCRIPT => Installation::Legacy,
        _ => Installation::Other,
    })
}

fn install_at(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "command path has no parent"))?;
    fs::create_dir_all(parent)?;
    let installation = installation_at(path)?;
    let permissions = fs::Permissions::from_mode(0o755);
    match installation {
        Installation::Current => return fs::set_permissions(path, permissions),
        Installation::Other => {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "{} already exists and was not created by Scratchpad",
                    path.display()
                ),
            ));
        }
        Installation::Legacy | Installation::Missing => {}
    }
    let mut staging = tempfile::NamedTempFile::new_in(parent)?;
    staging.write_all(CLI_SCRIPT)?;
    staging.as_file().set_permissions(permissions)?;
    match installation {
        Installation::Legacy => staging.persist(path),
        _ => staging.persist_noclobber(path),
    }
    .map(|_| ())
    .map_err(|error| error.error)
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
        assert_eq!(
            fs::read_to_string(&path).ok().as_deref(),
            Some("someone else's command")
        );
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
    }

    #[test]
    fn install_should_upgrade_the_legacy_launcher_in_place() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let preferred = directory.path().join("first/sp");
        let existing = directory.path().join("sp");
        fs::write(&existing, LEGACY_CLI_SCRIPT)?;

        let installed = install_in(vec![preferred.clone(), existing.clone()])?;

        assert_eq!(installed, existing);
        assert!(!preferred.exists());
        assert_eq!(fs::read(&existing)?, CLI_SCRIPT);
        assert_ne!(existing.metadata()?.permissions().mode() & 0o111, 0);
        Ok(())
    }
}
