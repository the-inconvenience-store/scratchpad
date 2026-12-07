use std::{
    io::Write as _,
    process::{Command, Stdio},
};

#[test]
fn workspace_watch_resumes_across_documents_and_resolves_recorded_changes() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    use std::{
        io::{BufRead as _, BufReader},
        sync::mpsc,
        time::Duration,
    };

    let home = tempfile::tempdir()?;
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_scratchpad"));
        cmd.env("HOME", home.path())
            .current_dir(home.path())
            .arg("--scratchpad-cli");
        cmd
    };
    let sp = |args: &[&str]| -> anyhow::Result<Value> {
        let output = command().args(args).arg("--json").output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let docs = sp(&["docs", "history", "list"])?;
    assert_eq!(docs["commands"][0]["path"], "history list");
    let watch = |prefix: &[&str], since: Option<&str>, take: usize| -> anyhow::Result<Vec<Value>> {
        let mut cmd = command();
        cmd.args(prefix).arg("--ndjson").stdout(Stdio::piped());
        if let Some(since) = since {
            cmd.args(["--since", since]);
        }
        let mut child = cmd.spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing watch output"))?;
        let (send, recv) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let rows = BufReader::new(stdout)
                .lines()
                .take(take)
                .collect::<Result<Vec<_>, _>>();
            let _ = send.send(rows);
        });
        let observed = recv.recv_timeout(Duration::from_secs(8));
        let _ = child.kill();
        child.wait()?;
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("watch reader panicked"))?;
        let lines = observed??;
        anyhow::ensure!(lines.len() == take, "incomplete feed: {lines:?}");
        Ok(lines
            .iter()
            .map(|line| serde_json::from_str(line))
            .collect::<Result<_, _>>()?)
    };
    let value = |record: &Value, field: &str| {
        record[field]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("missing {field}"))
    };
    let setup = |key: &str| -> anyhow::Result<(String, String)> {
        let document = sp(&["doc", "create", "--idempotency-key", key])?;
        let id = value(&document["document"], "id")?;
        let board = sp(&[
            "block",
            "create",
            "--doc",
            &id,
            "--kind",
            "whiteboard",
            "--idempotency-key",
            key,
        ])?;
        Ok((id, value(&board, "block")?))
    };
    let (alpha, first) = setup("alpha")?;
    let (beta, second) = setup("beta")?;
    let workspace = ["watch"];
    let scoped = ["whiteboard", "watch", "--doc", &beta, &second];
    let scope_baseline = watch(&scoped, None, 1)?;
    let scoped_cursor = value(&scope_baseline[0], "cursor")?;
    let ready = watch(&workspace, None, 1)?;
    let cursor = value(&ready[0], "cursor")?;
    let patch = home.path().join("change.json");
    let filename = patch
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("path isn't UTF-8"))?;
    let apply = |document, board, key, x| -> anyhow::Result<Value> {
        let current = sp(&["whiteboard", "overview", "--doc", document, board])?;
        let revision = value(&current["whiteboard"], "revision")?;
        std::fs::write(
            &patch,
            serde_json::to_vec(&json!({"version":1,"ops":[
                {"op":"create","element":{"kind":"rect","bounds":{"x":x,"y":10,"width":30,"height":40}}}
            ]}))?,
        )?;
        sp(&[
            "whiteboard",
            "apply",
            "--doc",
            document,
            board,
            "--if-revision",
            &revision,
            "--file",
            filename,
            "--idempotency-key",
            key,
        ])
    };
    let alpha_change = apply(&alpha, &first, "edit-alpha", 30)?;
    let beta_change = apply(&beta, &second, "edit-beta", 180)?;
    let resumed = watch(&workspace, Some(&cursor), 3)?;
    assert_eq!(resumed[1]["document"], alpha);
    assert_eq!(resumed[2]["document"], beta);
    let checkpoint = value(&resumed[1], "cursor")?;
    assert_eq!(watch(&workspace, Some(&checkpoint), 2)?[1], resumed[2]);
    for (receipt, event) in [(alpha_change, &resumed[1]), (beta_change, &resumed[2])] {
        let change_id = value(&receipt["apply"], "change_id")?;
        let shown = sp(&["history", "show", &change_id])?;
        for field in ["change_id", "document", "board", "affected", "revision"] {
            assert_eq!(shown["change"][field], event[field]);
        }
        assert_eq!(shown["change"]["affected"], receipt["apply"]["affected"]);
    }
    let latest = sp(&["history", "list", "--limit", "1"])?;
    let before = value(&latest["history"], "next_before")?;
    assert_eq!(
        latest["history"]["changes"][0]["change_id"],
        resumed[2]["change_id"]
    );
    let earlier = sp(&["history", "list", "--before", &before, "--limit", "1"])?;
    assert_eq!(
        earlier["history"]["changes"][0]["change_id"],
        resumed[1]["change_id"]
    );
    let invalid = command()
        .args(["watch", "--since", "watch_1_0", "--ndjson"])
        .output()?;
    assert!(!invalid.status.success());
    let invalid: Value = serde_json::from_slice(&invalid.stderr)?;
    assert_eq!(invalid["error"]["code"], "invalid_input");
    let source = sp(&["block", "list", "--doc", &alpha])?;
    let revision = value(&source, "revision")?;
    sp(&[
        "block",
        "delete",
        "--doc",
        &alpha,
        &first,
        "--confirm",
        "--if-revision",
        &revision,
        "--idempotency-key",
        "delete-alpha",
    ])?;
    let expired = command()
        .args(["watch", "--since", &cursor, "--ndjson"])
        .output()?;
    assert!(!expired.status.success());
    let expired: Value = serde_json::from_slice(&expired.stderr)?;
    assert_eq!(expired["error"]["code"], "cursor_expired");
    assert_eq!(watch(&workspace, Some(&checkpoint), 2)?[1], resumed[2]);
    assert_eq!(
        watch(&scoped, Some(&scoped_cursor), 2)?[1]["change_id"],
        resumed[2]["change_id"]
    );

    let database = home
        .path()
        .join("Library/Application Support/dev.Scratchpad.Scratchpad/blocks.sqlite3");
    rusqlite::Connection::open(database)?.execute_batch(
        "DROP TRIGGER advance_workspace_purge_floor; DROP TABLE workspace_journal_purge_floor;",
    )?;
    let legacy = command().args(["watch", "--ndjson"]).output()?;
    assert!(!legacy.status.success());
    let legacy: Value = serde_json::from_slice(&legacy.stderr)?;
    assert_eq!(legacy["error"]["code"], "workspace_upgrade_required");
    apply(&beta, &second, "upgrade-beta", 350)?;
    assert_eq!(
        watch(&workspace, Some(&checkpoint), 3)?[2]["document"],
        beta
    );

    let inaccessible = tempfile::NamedTempFile::new()?;
    let failed = command()
        .env("HOME", inaccessible.path())
        .args(["watch", "--ndjson"])
        .output()?;
    assert!(!failed.status.success());
    let failed: Value = serde_json::from_slice(&failed.stderr)?;
    assert_eq!(failed["error"]["code"], "workspace_error");
    Ok(())
}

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

#[test]
fn headless_document_reads_migrate_legacy_ids_and_preserve_focus() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let directory = home
        .path()
        .join("Library/Application Support/dev.Scratchpad.Scratchpad");
    std::fs::create_dir_all(&directory)?;
    let db = rusqlite::Connection::open(directory.join("blocks.sqlite3"))?;
    db.execute_batch(
        "CREATE TABLE documents (
            id INTEGER PRIMARY KEY, title TEXT NOT NULL, tab_position INTEGER,
            active INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL DEFAULT (unixepoch()),
            updated_at INTEGER NOT NULL DEFAULT (unixepoch())
        );
        INSERT INTO documents (id, title, tab_position, active)
        VALUES (10, 'Active fixture', 0, 1), (20, 'Closed fixture', NULL, 0);",
    )?;
    drop(db);

    let run = |args: &[&str]| -> anyhow::Result<serde_json::Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let listing = run(&["doc", "list"])?;
    let closed = &listing["documents"][1];
    assert_eq!(closed["title"], "Closed fixture");
    assert_eq!(closed["open"], false);
    let id = closed["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
    assert_eq!(run(&["doc", "get", id])?["document"], *closed);
    assert_eq!(run(&["doc", "list"])?["documents"][0]["active"], true);
    Ok(())
}

#[test]
fn headless_document_reads_do_not_open_sqlite_while_owner_is_starting() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let directory = home
        .path()
        .join("Library/Application Support/dev.Scratchpad.Scratchpad");
    std::fs::create_dir_all(&directory)?;
    let owner = std::fs::File::create(directory.join("owner.lock"))?;
    owner.lock()?;

    let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
        .env("HOME", home.path())
        .args(["--scratchpad-cli", "doc", "list", "--json"])
        .output()?;
    assert!(!output.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stderr)?["error"]["code"],
        "busy"
    );
    assert!(!directory.join("blocks.sqlite3").exists());
    Ok(())
}

#[test]
fn document_create_replays_original_receipt_without_adding_a_second_document() -> anyhow::Result<()>
{
    let home = tempfile::tempdir()?;
    let directory = home
        .path()
        .join("Library/Application Support/dev.Scratchpad.Scratchpad");
    std::fs::create_dir_all(&directory)?;
    let path = directory.join("blocks.sqlite3");
    let legacy = rusqlite::Connection::open(&path)?;
    legacy.execute_batch(
        "CREATE TABLE blocks (
            id INTEGER PRIMARY KEY, document_id INTEGER NOT NULL, position INTEGER NOT NULL,
            body TEXT NOT NULL, updated_at INTEGER NOT NULL DEFAULT (unixepoch())
        );
        INSERT INTO blocks (id, document_id, position, body) VALUES (42, 1, 0, 'Legacy body');
        CREATE TABLE preferences (
            key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL DEFAULT (unixepoch())
        );
        INSERT INTO preferences (key, value) VALUES ('verification', 'Preserve preference');",
    )?;
    drop(legacy);
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()
    };
    let first = run(&[
        "doc",
        "create",
        "--title",
        "Roadmap",
        "--idempotency-key",
        "fixture-01",
    ])?;
    anyhow::ensure!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let retry = run(&[
        "doc",
        "create",
        "--title",
        " Roadmap ",
        "--idempotency-key",
        "fixture-01",
    ])?;
    assert!(retry.status.success());
    assert_eq!(retry.stdout, first.stdout);

    let mismatch = run(&[
        "doc",
        "create",
        "--title",
        "Different",
        "--idempotency-key",
        "fixture-01",
    ])?;
    assert!(!mismatch.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&mismatch.stderr)?["error"]["code"],
        "idempotency_mismatch"
    );
    let listing = run(&["doc", "list"])?;
    assert!(listing.status.success());
    let listed: serde_json::Value = serde_json::from_slice(&listing.stdout)?;
    let receipt: serde_json::Value = serde_json::from_slice(&first.stdout)?;
    assert_eq!(listed["documents"].as_array().map(Vec::len), Some(2));
    assert_eq!(listed["documents"][1], receipt["document"]);
    assert_eq!(listed["documents"][1]["open"], false);
    assert_eq!(listed["documents"][0]["active"], true);

    let db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let body: String = db.query_row("SELECT body FROM blocks WHERE id = 42", [], |row| {
        row.get(0)
    })?;
    let preference: String = db.query_row(
        "SELECT value FROM preferences WHERE key = 'verification'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(body, "Legacy body");
    assert_eq!(preference, "Preserve preference");
    drop(db);

    let missing = run(&["doc", "create", "--idempotency-key", "--title"])?;
    assert!(!missing.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&missing.stderr)?["error"]["code"],
        "invalid_input"
    );
    let literal = run(&[
        "doc",
        "create",
        "--idempotency-key",
        "literal-flag",
        "--title=--json",
    ])?;
    assert!(literal.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&literal.stdout)?["document"]["title"],
        "--json"
    );
    Ok(())
}

#[test]
fn split_and_move_blocks_preserve_exact_text_and_identity_after_reopen() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let home = tempfile::tempdir()?;
    let sp = |args: &[&str], error: Option<&str>| -> anyhow::Result<Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()?;
        if let Some(code) = error {
            assert!(!output.status.success());
            let response: Value = serde_json::from_slice(&output.stderr)?;
            assert_eq!(response["error"]["code"], code);
            return Ok(response);
        }
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    assert_eq!(
        sp(&["docs", "block", "split"], None)?["commands"][0]["path"],
        "block split"
    );
    let created = sp(
        &["doc", "create", "--idempotency-key", "structure-document"],
        None,
    )?;
    let doc = created["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
    let file = home.path().join("body");
    let filename = file
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("path not UTF-8"))?;
    let block = |key: &str, body: &str| -> anyhow::Result<String> {
        std::fs::write(&file, body)?;
        let saved = sp(
            &[
                "block",
                "create",
                "--doc",
                doc,
                "--file",
                filename,
                "--idempotency-key",
                key,
            ],
            None,
        )?;
        saved["block"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("missing Block ID"))
    };
    let split = block("text-to-split", "head 🧪\r\nnext\n")?;
    let neighbor = block("neighbor", "keep this\r\nintact")?;
    let list = || sp(&["block", "list", "--doc", doc], None);
    let old = list()?;
    let old_rev = old["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing revision"))?;
    let split_at = |offset: &str, outcome| {
        sp(
            &[
                "block",
                "split",
                "--doc",
                doc,
                &split,
                "--at-byte",
                offset,
                "--if-revision",
                old_rev,
                "--idempotency-key",
                "split-once",
            ],
            outcome,
        )
    };
    split_at("6", Some("invalid_input"))?;
    assert_eq!(list()?, old);
    let receipt = split_at("9", None)?;
    assert_eq!(split_at("9", None)?, receipt);
    let new = receipt["new_block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing new Block ID"))?;
    let revision = receipt["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing split revision"))?;
    sp(
        &[
            "block",
            "move",
            "--doc",
            doc,
            new,
            "--after",
            &neighbor,
            "--if-revision",
            old_rev,
            "--idempotency-key",
            "move-once",
        ],
        Some("conflict"),
    )?;
    let args = [
        "block",
        "move",
        "--doc",
        doc,
        new,
        "--after",
        &neighbor,
        "--if-revision",
        revision,
        "--idempotency-key",
        "move-once",
    ];
    let moved = sp(&args, None)?;
    assert_eq!(sp(&args, None)?, moved);
    sp(&["doc", "open", doc], None)?;
    let reopened = list()?;
    assert_eq!(
        reopened["blocks"],
        json!([
            {"id":split,"kind":"text"},{"id":neighbor,"kind":"text"},{"id":new,"kind":"text"}
        ])
    );
    for (id, body) in [
        (split.as_str(), "head 🧪"),
        (neighbor.as_str(), "keep this\r\nintact"),
        (new, "\r\nnext\n"),
    ] {
        let read = sp(&["block", "get", "--doc", doc, id], None)?;
        assert_eq!(read["body"], body);
    }
    let reopened_revision = reopened["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing moved revision"))?;
    let noop = sp(
        &[
            "block",
            "move",
            "--doc",
            doc,
            &neighbor,
            "--before",
            new,
            "--if-revision",
            reopened_revision,
            "--idempotency-key",
            "already-before",
        ],
        None,
    )?;
    assert_eq!(noop["revision"], reopened_revision);
    sp(
        &[
            "block",
            "move",
            "--doc",
            doc,
            new,
            "--before",
            &split,
            "--if-revision",
            reopened_revision,
            "--idempotency-key",
            "move-to-front",
        ],
        None,
    )?;
    assert_eq!(
        list()?["blocks"],
        json!([
            {"id":new,"kind":"text"},{"id":split,"kind":"text"},{"id":neighbor,"kind":"text"}
        ])
    );
    Ok(())
}

#[test]
fn cross_document_move_fences_both_revisions_and_keeps_the_block_id() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let home = tempfile::tempdir()?;
    let sp = |args: &[&str], error: Option<&str>| -> anyhow::Result<Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .current_dir(home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()?;
        if let Some(code) = error {
            assert!(!output.status.success());
            let response: Value = serde_json::from_slice(&output.stderr)?;
            assert_eq!(response["error"]["code"], code);
            return Ok(response);
        }
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let docs = sp(&["docs", "block", "move"], None)?;
    assert!(
        docs["commands"][0]["flags"]
            .as_array()
            .is_some_and(|flags| flags.contains(&json!("--to-doc")))
    );
    let create_doc = |key| -> anyhow::Result<String> {
        let created = sp(&["doc", "create", "--idempotency-key", key], None)?;
        created["document"]["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("missing document"))
    };
    let source = create_doc("source-doc")?;
    let destination = create_doc("destination-doc")?;
    let path = home.path().join("body.txt");
    let file = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("fixture path is not UTF-8"))?;
    let create_block = |doc, key, body: &str| -> anyhow::Result<String> {
        std::fs::write(&path, body)?;
        let created = sp(
            &[
                "block",
                "create",
                "--doc",
                doc,
                "--file",
                file,
                "--idempotency-key",
                key,
            ],
            None,
        )?;
        created["block"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("missing Block"))
    };
    let text = "to move 🧪\r\npreserve exact bytes\n";
    let moved = create_block(&source, "move-block", text)?;
    let neighbor = create_block(&destination, "existing-destination", "destination content")?;
    let catalog = |doc| sp(&["block", "list", "--doc", doc], None);
    let initial_source = catalog(&source)?;
    let initial_destination = catalog(&destination)?;
    let token = |receipt: &Value, field: &str| {
        receipt[field]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("missing {field}"))
    };
    let old_source = token(&initial_source, "revision")?;
    let old_destination = token(&initial_destination, "revision")?;
    let unchanged = create_block(&source, "source-had-an-edit", "new source content")?;
    let after = create_block(
        &destination,
        "destination-had-an-edit",
        "new destination content",
    )?;
    let ready_source = catalog(&source)?;
    let ready_destination = catalog(&destination)?;
    let current_source = token(&ready_source, "revision")?;
    let current_destination = token(&ready_destination, "revision")?;
    let transfer = |from, to, error| {
        sp(
            &[
                "block",
                "move",
                "--doc",
                &source,
                &moved,
                "--to-doc",
                &destination,
                "--before",
                &neighbor,
                "--if-revision",
                from,
                "--if-destination-revision",
                to,
                "--idempotency-key",
                "transfer-once",
            ],
            error,
        )
    };
    let stale_dest = transfer(&current_source, &old_destination, Some("conflict"))?;
    assert_eq!(stale_dest["error"]["document"], destination);
    assert_eq!(catalog(&source)?, ready_source);
    let stale_source = transfer(&old_source, &current_destination, Some("conflict"))?;
    assert_eq!(stale_source["error"]["document"], source);
    assert_eq!(catalog(&destination)?, ready_destination);
    let receipt = transfer(&current_source, &current_destination, None)?;
    assert_eq!(receipt["block"], moved);
    assert_eq!(
        transfer(&current_source, &current_destination, None)?,
        receipt
    );
    let source_after = catalog(&source)?;
    let destination_after = catalog(&destination)?;
    assert_eq!(
        source_after["blocks"],
        json!([{"id":unchanged,"kind":"text"}])
    );
    assert_eq!(
        destination_after["blocks"],
        json!([{"id":moved,"kind":"text"},{"id":neighbor,"kind":"text"},{"id":after,"kind":"text"}])
    );
    assert_eq!(receipt["source_revision"], source_after["revision"]);
    assert_eq!(
        receipt["destination_revision"],
        destination_after["revision"]
    );
    assert_eq!(
        sp(&["block", "get", "--doc", &destination, &moved], None)?["body"],
        text
    );
    sp(
        &["block", "get", "--doc", &source, &moved],
        Some("not_found"),
    )?;
    Ok(())
}

#[test]
fn installed_help_leads_to_an_offline_revision_checked_update() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sp = |args: &[&str]| -> anyhow::Result<String> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .current_dir(home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    assert!(sp(&["--help"])?.contains("sp docs"));
    assert!(sp(&["docs"])?.contains("sp docs block update"));
    let index: serde_json::Value = serde_json::from_str(&sp(&["docs", "--json"])?)?;
    let commands = index["commands"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing command index"))?;
    let update = commands
        .iter()
        .find(|command| command["path"] == "block update")
        .ok_or_else(|| anyhow::anyhow!("missing Block update contract"))?;
    let response: serde_json::Value =
        serde_json::from_str(&sp(&["docs", "block", "update", "--schema", "response"])?)?;
    let request: serde_json::Value =
        serde_json::from_str(&sp(&["docs", "block", "update", "--schema"])?)?;
    assert_eq!(request["$id"], update["schemas"]["request"]);
    assert_eq!(request["type"], "string");
    let watch_error: serde_json::Value =
        serde_json::from_str(&sp(&["docs", "whiteboard", "watch", "--schema", "error"])?)?;
    assert!(watch_error["properties"].get("error").is_some());
    let edit_schema: serde_json::Value =
        serde_json::from_str(&sp(&["docs", "whiteboard", "edit", "--schema"])?)?;
    assert_eq!(edit_schema["properties"]["ops"]["maxItems"], 8);
    assert_eq!(
        edit_schema["$defs"]["TextEdit"]["oneOf"][0]["properties"]["op"]["const"],
        "update"
    );
    assert_eq!(
        edit_schema["$defs"]["TextEditFields"]["required"],
        serde_json::json!(["text"])
    );
    assert!(sp(&["whiteboard", "edit", "--help"])?.contains("explicitly approved elements"));
    let update_help = sp(&["block", "update", "--help"])?;
    assert!(update_help.contains("Example: sp block update"));
    assert!(!update_help.contains("Usage: sp block create"));
    std::fs::write(home.path().join("docs"), "existing positional file")?;
    assert!(sp(&["docs", "start"])?.contains("sp docs block update"));
    assert_eq!(update["schemas"]["response"], response["$id"]);
    assert_eq!(response["properties"]["revision"]["type"], "string");
    assert!(
        !home.path().join("Library").exists(),
        "discovery opened the workspace"
    );

    let replacement = home.path().join("replacement.txt");
    std::fs::write(&replacement, "original")?;
    let file = replacement
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("fixture path is not UTF-8"))?;
    let create: serde_json::Value = serde_json::from_str(&sp(&[
        "doc",
        "create",
        "--idempotency-key",
        "docs-example-doc",
        "--json",
    ])?)?;
    let doc = create["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no document ID"))?;
    let create: serde_json::Value = serde_json::from_str(&sp(&[
        "block",
        "create",
        "--doc",
        doc,
        "--idempotency-key",
        "docs-example-create",
        "--file",
        file,
        "--json",
    ])?)?;
    let block = create["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no Block ID"))?;
    let snapshot: serde_json::Value =
        serde_json::from_str(&sp(&["block", "get", "--doc", doc, block, "--json"])?)?;
    let revision = snapshot["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no revision"))?;
    std::fs::write(&replacement, "corrected")?;
    let write: serde_json::Value = serde_json::from_str(&sp(&[
        "block",
        "update",
        "--doc",
        doc,
        block,
        "--if-revision",
        revision,
        "--idempotency-key",
        "docs-example-update",
        "--file",
        file,
        "--json",
    ])?)?;
    let read: serde_json::Value =
        serde_json::from_str(&sp(&["block", "get", "--doc", doc, block, "--json"])?)?;
    assert_eq!(write["block"], block);
    assert_eq!(write["revision"], read["revision"]);
    assert!(
        write["revision"]
            .as_str()
            .is_some_and(|updated| updated != revision)
    );
    assert_eq!(
        sp(&["block", "get", "--doc", doc, block, "--raw"])?,
        "corrected"
    );
    Ok(())
}

#[test]
fn text_block_stdin_is_lossless_and_scoped_to_the_closed_document() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let command = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_scratchpad"));
        command
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args);
        command
    };
    let created =
        command(&["doc", "create", "--idempotency-key", "closed-doc", "--json"]).output()?;
    anyhow::ensure!(created.status.success());
    let created: serde_json::Value = serde_json::from_slice(&created.stdout)?;
    let document = created["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing closed document ID"))?;
    let fixture = "first\r\n  café — 🗺️\nlast\0line\n\n".as_bytes();
    let pipe = |bytes: &[u8]| -> anyhow::Result<_> {
        let mut child = command(&[
            "block",
            "create",
            "--doc",
            document,
            "--idempotency-key",
            "one-block",
            "--stdin",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
        child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing stdin pipe"))?
            .write_all(bytes)?;
        Ok(child.wait_with_output()?)
    };
    let receipt = pipe(fixture)?;
    anyhow::ensure!(receipt.status.success(), "{:?}", receipt.stderr);
    let replay = pipe(fixture)?;
    assert!(replay.status.success());
    assert_eq!(replay.stdout, receipt.stdout);
    let mismatch = pipe(b"other text")?;
    assert!(!mismatch.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&mismatch.stderr)?["error"]["code"],
        "idempotency_mismatch"
    );
    let invalid = pipe(&[0xff])?;
    assert!(!invalid.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&invalid.stderr)?["error"]["code"],
        "invalid_input"
    );

    let receipt: serde_json::Value = serde_json::from_slice(&receipt.stdout)?;
    let block = receipt["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing Block ID"))?;
    let raw = command(&["block", "get", "--doc", document, block, "--raw"]).output()?;
    assert!(raw.status.success());
    assert_eq!(raw.stdout, fixture);
    let wrong = command(&["block", "get", "--doc", "doc_1", block, "--json"]).output()?;
    assert!(!wrong.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&wrong.stderr)?["error"]["code"],
        "not_found"
    );
    let listing = command(&["doc", "list", "--json"]).output()?;
    let listing: serde_json::Value = serde_json::from_slice(&listing.stdout)?;
    assert_eq!(listing["documents"][0]["active"], true);
    assert_eq!(listing["documents"][1]["open"], false);

    let get = || -> anyhow::Result<serde_json::Value> {
        let output = command(&["block", "get", "--doc", document, block, "--json"]).output()?;
        anyhow::ensure!(output.status.success(), "{:?}", output.stderr);
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let initial = get()?;
    let path = home.path().join("replacement.txt");
    let replacement = "revised\r\ncafé\n";
    std::fs::write(&path, replacement)?;
    let update = |revision: &str, key: &str| -> anyhow::Result<_> {
        Ok(command(&[
            "block",
            "update",
            "--doc",
            document,
            block,
            "--if-revision",
            revision,
            "--idempotency-key",
            key,
            "--file",
            path.to_str()
                .ok_or_else(|| anyhow::anyhow!("non-UTF-8 fixture path"))?,
            "--json",
        ])
        .output()?)
    };
    let revision = initial["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("revision missing from Block read"))?;
    let committed = update(revision, "first-update")?;
    anyhow::ensure!(committed.status.success(), "{:?}", committed.stderr);
    let after = get()?;
    assert_eq!(after["body"], replacement);
    assert_ne!(after["revision"], initial["revision"]);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&committed.stdout)?["revision"],
        after["revision"]
    );
    let stale = update(revision, "stale-update")?;
    assert!(!stale.status.success());
    let error: serde_json::Value = serde_json::from_slice(&stale.stderr)?;
    assert_eq!(error["error"]["code"], "conflict");
    assert_eq!(error["error"]["current_revision"], after["revision"]);
    assert_eq!(update(revision, "first-update")?.stdout, committed.stdout);
    Ok(())
}

#[test]
fn tab_lifecycle_keeps_identity_and_text_across_independent_invocations() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let run = |args: &[&str]| -> anyhow::Result<serde_json::Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()?;
        anyhow::ensure!(output.status.success(), "{:?}", output.stderr);
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let saved_document = run(&["doc", "create", "--idempotency-key", "tab-fixture"])?;
    let id = saved_document["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
    let path = home.path().join("body.txt");
    let text = "café\nwrapped\n";
    std::fs::write(&path, text)?;
    let receipt = run(&[
        "block",
        "create",
        "--doc",
        id,
        "--idempotency-key",
        "tab-fixture-block",
        "--file",
        path.to_str()
            .ok_or_else(|| anyhow::anyhow!("input path was not UTF-8"))?,
    ])?;
    let block = receipt["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing Block ID"))?;
    let initial = run(&["block", "get", "--doc", id, block])?;
    let opened = run(&["doc", "open", id])?;
    assert_eq!(opened["document"]["active"], true);
    let renamed = run(&["doc", "rename", id, "--title", "  Workbench "])?;
    assert_eq!(renamed["document"]["id"], id);
    assert_eq!(renamed["document"]["title"], "Workbench");
    let renamed_content = run(&["block", "get", "--doc", id, block])?;
    assert_eq!(renamed_content["body"], initial["body"]);
    assert_eq!(renamed_content["block"], initial["block"]);
    assert_ne!(renamed_content["revision"], initial["revision"]);
    let closed = run(&["doc", "close", id])?;
    assert_eq!(closed["document"]["open"], false);
    assert_eq!(run(&["doc", "get", "doc_1"])?["document"]["active"], true);
    assert_eq!(run(&["doc", "close", id])?, closed);
    let reopened = run(&["doc", "open", id])?;
    assert_eq!(reopened["document"]["active"], true);
    assert_eq!(reopened["document"]["title"], "Workbench");
    assert_eq!(run(&["block", "get", "--doc", id, block])?, renamed_content);

    run(&["doc", "close", "doc_1"])?;
    run(&["doc", "close", id])?;
    let after_last_close = run(&["doc", "list"])?;
    run(&["doc", "close", id])?;
    assert_eq!(run(&["doc", "list"])?, after_last_close);
    assert_eq!(
        after_last_close["documents"].as_array().map(|documents| {
            documents
                .iter()
                .filter(|document| document["open"] == true && document["active"] == true)
                .count()
        }),
        Some(1),
    );
    Ok(())
}

#[test]
fn whiteboard_render_captures_known_world_coordinates_and_refuses_stale_output()
-> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sp = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()
    };
    let run = |args: &[&str]| -> anyhow::Result<serde_json::Value> {
        let result = sp(args)?;
        anyhow::ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(serde_json::from_slice(&result.stdout)?)
    };
    let doc = run(&["doc", "create", "--idempotency-key", "render-doc"])?;
    let doc = doc["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
    let made = run(&[
        "block",
        "create",
        "--doc",
        doc,
        "--kind",
        "whiteboard",
        "--idempotency-key",
        "render-board",
    ])?;
    let board = made["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing Whiteboard ID"))?;
    let directory = home
        .path()
        .join("Library/Application Support/dev.Scratchpad.Scratchpad");
    let connection = rusqlite::Connection::open(directory.join("blocks.sqlite3"))?;
    let (row, before): (i64, String) = connection.query_row(
        "SELECT id, body FROM blocks WHERE kind = 'whiteboard'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let fill = serde_json::json!({
        "id": 0, "kind": { "rect": { "x": 5020, "y": 7020, "w": 25, "h": 20, "width": 1, "rotation": 0.25 }},
        "fill": 0xd40077ff_u32
    });
    connection.execute(
        "INSERT INTO whiteboard_elements (block_id, element_id, position, element_json) VALUES (?1,'0',0,?2)",
        rusqlite::params![row, fill.to_string()],
    )?;
    let images = directory.join("whiteboard-images");
    std::fs::create_dir_all(&images)?;
    let bitmap_path = images.join("rotated.png");
    image::RgbaImage::from_fn(8, 8, |x, _| {
        image::Rgba(if x < 4 {
            [250, 60, 25, 255]
        } else {
            [0, 176, 90, 255]
        })
    })
    .save(&bitmap_path)?;
    let svg_path = images.join("square.svg");
    std::fs::write(
        &svg_path,
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="20" height="20"><image width="20" height="20" xlink:href="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNQTrnzHwAEdAJj+R/YVwAAAABJRU5ErkJggg=="/></svg>"#,
    )?;
    for element in [
        serde_json::json!({"id":1, "kind":{"image":{"src":bitmap_path, "x":5060, "y":7008, "w":20, "h":20, "rotation":std::f32::consts::FRAC_PI_2}}}),
        serde_json::json!({"id":2, "kind":{"image":{"src":svg_path, "x":5060, "y":7037, "w":20, "h":20}}}),
        serde_json::json!({"id":3, "kind":{"text":{"x":5006, "y":7050, "size":14, "content":"Type"}}, "stroke":0x225ef4ff_u32}),
    ] {
        let id = element["id"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("missing fixture element ID"))?;
        connection.execute(
            "INSERT INTO whiteboard_elements (block_id, element_id, position, element_json) VALUES (?1,?2,?3,?4)",
            rusqlite::params![row, id.to_string(), id, element.to_string()],
        )?;
    }
    let current = run(&["whiteboard", "overview", "--doc", doc, board])?;
    let revision = current["whiteboard"]["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing board revision"))?;
    let path = home.path().join("render.png");
    let png = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("expected UTF-8 fixture path"))?;
    let rendered = run(&[
        "whiteboard",
        "render",
        "--doc",
        doc,
        board,
        "--at",
        revision,
        "--bounds",
        "5000,7000,96,72",
        "--output",
        png,
    ])?;
    let metadata = &rendered["render"];
    assert_eq!(metadata["revision"], revision);
    assert_eq!(
        serde_json::from_value::<[f32; 4]>(metadata["world_bounds"].clone())?,
        [5000., 7000., 96., 72.]
    );
    let image = image::open(&path)?.to_rgba8();
    assert_eq!(metadata["width_px"], image.width());
    assert_eq!(metadata["height_px"], image.height());
    let scale = metadata["pixels_per_world_unit"]
        .as_f64()
        .ok_or_else(|| anyhow::anyhow!("missing world scale"))?;
    let pixel = |x: f64, y: f64| image.get_pixel((x * scale) as u32, (y * scale) as u32).0;
    assert_eq!(pixel(30., 30.), [212, 0, 119, 255]);
    assert_eq!(pixel(70., 12.), [250, 60, 25, 255]);
    assert_eq!(pixel(70., 24.), [0, 176, 90, 255]);
    assert_eq!(pixel(70., 46.), [35, 100, 220, 255]);
    assert!(
        image.enumerate_pixels().any(|(x, y, pixel)| {
            x < (45. * scale) as u32
                && y > (49. * scale) as u32
                && pixel[0] < 120
                && pixel[1] < 150
                && pixel[2] > 180
        }),
        "expected rasterized font outlines below the rectangle"
    );
    assert_eq!(
        connection.query_row("SELECT body FROM blocks WHERE id = ?1", [row], |row| row
            .get::<_, String>(
            0
        ))?,
        before
    );
    assert_eq!(run(&["doc", "get", doc])?["document"]["open"], false);
    let edge = home.path().join("far-origin.png");
    let edge_path = edge
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("expected UTF-8 fixture path"))?;
    let far = run(&[
        "whiteboard",
        "render",
        "--doc",
        doc,
        board,
        "--at",
        revision,
        "--bounds",
        "4294967296,0,1024,100",
        "--output",
        edge_path,
    ])?;
    assert_eq!(far["render"]["width_px"], image::open(&edge)?.width());
    let tiny = sp(&[
        "whiteboard",
        "render",
        "--doc",
        doc,
        board,
        "--at",
        revision,
        "--bounds",
        "0,0,0.1,100",
        "--output",
        edge_path,
    ])?;
    assert!(!tiny.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&tiny.stderr)?["error"]["code"],
        "invalid_input"
    );
    connection.execute("DELETE FROM whiteboard_elements WHERE block_id = ?1", [row])?;
    let stale_path = home.path().join("stale.png");
    let stale_path = stale_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("expected UTF-8 fixture path"))?;
    let stale = sp(&[
        "whiteboard",
        "render",
        "--doc",
        doc,
        board,
        "--at",
        revision,
        "--bounds",
        "5000,7000,96,72",
        "--output",
        stale_path,
    ])?;
    assert!(!stale.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&stale.stderr)?["error"]["code"],
        "conflict"
    );
    assert!(!std::path::Path::new(stale_path).exists());
    Ok(())
}

#[test]
fn skill_install_is_offline_repeatable_and_preserves_local_edits() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .env_remove("CLAUDE_CONFIG_DIR")
            .current_dir(home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .output()
    };
    let listed = run(&["docs", "skills", "--json"])?;
    assert!(listed.status.success());
    let action = |verb, scope| {
        run(&[
            "skills",
            verb,
            "whiteboard-collab",
            "--client",
            "claude-code",
            "--scope",
            scope,
            "--json",
        ])
    };
    let installed = action("install", "user")?;
    anyhow::ensure!(
        installed.status.success(),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let entry = home
        .path()
        .join(".claude/skills/whiteboard-collab/SKILL.md");
    let original = std::fs::read_to_string(&entry)?;
    assert!(original.contains("disable-model-invocation: true"));
    assert!(original.contains("Monitor"));
    let repeated = action("install", "user")?;
    assert!(repeated.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&repeated.stdout)?["skill"]["status"],
        "unchanged"
    );
    assert!(
        !home.path().join("Library").exists(),
        "install initialized the workspace"
    );
    std::fs::write(&entry, "a locally edited skill")?;
    for verb in ["update", "uninstall"] {
        let result = action(verb, "user")?;
        assert!(!result.status.success());
        assert_eq!(std::fs::read_to_string(&entry)?, "a locally edited skill");
    }
    std::fs::write(&entry, original)?;
    assert!(action("uninstall", "user")?.status.success());
    assert!(!entry.exists());
    assert!(
        action("install", "user")?.status.success(),
        "reinstall failed"
    );
    let project = tempfile::tempdir()?;
    std::os::unix::fs::symlink(home.path().join(".claude"), project.path().join(".claude"))?;
    let rejected = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
        .current_dir(project.path())
        .args([
            "--scratchpad-cli",
            "skills",
            "uninstall",
            "whiteboard-collab",
            "--client",
            "claude-code",
            "--scope",
            "project",
            "--json",
        ])
        .output()?;
    assert!(!rejected.status.success());
    assert!(
        entry.is_file(),
        "project scope removed the user installation"
    );
    let schema = run(&["docs", "whiteboard", "watch", "--schema", "digest"])?;
    assert!(schema.status.success());
    let schema: serde_json::Value = serde_json::from_slice(&schema.stdout)?;
    assert!(schema["properties"]["from_cursor"].is_object());
    assert!(schema["properties"]["affected"].is_object());
    let output = run(&["docs", "whiteboard", "watch", "--schema", "assignment"])?;
    assert!(output.status.success());
    let schema: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert!(schema["properties"]["assignment"].is_object());
    assert!(
        !output
            .stdout
            .windows(b"instructions".len())
            .any(|window| window == b"instructions")
    );
    Ok(())
}

#[test]
fn suggestion_submission_requires_a_running_authorized_workspace() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sp = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .output()
    };
    let docs = sp(&["docs", "whiteboard", "suggest", "--schema"])?;
    assert!(docs.status.success());
    assert!(
        serde_json::from_slice::<serde_json::Value>(&docs.stdout)?["properties"]
            .get("ops")
            .is_some()
    );
    let patch = home.path().join("suggestion.json");
    std::fs::write(
        &patch,
        r#"{"version":1,"ops":[{"op":"connect","from":{"id":"el_1","side":"right"},"to":{"id":"el_2","side":"left"}}]}"#,
    )?;
    let path = patch
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("expected UTF-8 fixture path"))?;
    let token = "a".repeat(64);
    let denied = sp(&[
        "whiteboard",
        "suggest",
        "--session",
        &token,
        "--title",
        "Connect the nodes",
        "--doc",
        "doc_1",
        "blk_1",
        "--if-revision",
        "rev_1_1",
        "--file",
        path,
        "--idempotency-key",
        "review-01",
        "--json",
    ])?;
    assert!(!denied.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&denied.stderr)?["error"]["code"],
        "session_unavailable"
    );
    std::fs::write(
        &patch,
        r#"{"version":1,"ops":[{"op":"update","id":"el_0","changes":{"text":"Do not commit"}}]}"#,
    )?;
    let denied = sp(&[
        "whiteboard",
        "edit",
        "--session",
        &token,
        "--epoch",
        "1",
        "--doc",
        "doc_1",
        "blk_1",
        "--if-revision",
        "rev_1_1",
        "--file",
        path,
        "--idempotency-key",
        "offline-edit",
        "--json",
    ])?;
    assert!(!denied.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&denied.stderr)?["error"]["code"],
        "session_unavailable"
    );
    Ok(())
}

#[test]
fn portable_document_preserves_image_pixels_without_the_source_profile() -> anyhow::Result<()> {
    use serde_json::Value;
    let directory = tempfile::tempdir()?;
    let source = tempfile::tempdir()?;
    let target = tempfile::tempdir()?;
    let run = |home: &std::path::Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home)
            .current_dir(directory.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()
    };
    let sp = |home: &std::path::Path, args: &[&str]| -> anyhow::Result<Value> {
        let output = run(home, args)?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let value = |result: &Value, path: &str| {
        result
            .pointer(path)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("missing {path}"))
    };
    let home = source.path();
    let doc = value(
        &sp(
            home,
            &[
                "doc",
                "create",
                "--title",
                "Images",
                "--idempotency-key",
                "document",
            ],
        )?,
        "/document/id",
    )?;
    let board = value(
        &sp(
            home,
            &[
                "block",
                "create",
                "--kind",
                "whiteboard",
                "--doc",
                &doc,
                "--idempotency-key",
                "whiteboard",
            ],
        )?,
        "/block",
    )?;
    std::fs::write(directory.path().join("seed.txt"), "seed")?;
    let text = value(
        &sp(
            home,
            &[
                "block",
                "create",
                "--doc",
                &doc,
                "--idempotency-key",
                "large-text",
                "--file",
                "seed.txt",
            ],
        )?,
        "/block",
    )?;
    let text_row = text
        .strip_prefix("blk_")
        .ok_or_else(|| anyhow::anyhow!("invalid fixture Block"))?
        .parse::<i64>()?;
    let large_body = "τ\n".repeat(400_000);
    rusqlite::Connection::open(home.join("Library/Application Support/dev.Scratchpad.Scratchpad/blocks.sqlite3"))?.execute(
        "UPDATE blocks SET body=?1 WHERE id=(SELECT block_id FROM block_identities WHERE public_id=?2)",
        rusqlite::params![large_body,text_row],
    )?;
    let image = directory.path().join("explicit.png");
    let filename = image
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 fixture path"))?;
    let pixels = image::RgbaImage::from_pixel(8, 8, image::Rgba([53, 214, 112, 255]));
    pixels.save(&image)?;
    let revision = |home: &std::path::Path, doc, board| {
        value(
            &sp(home, &["whiteboard", "overview", "--doc", doc, board])?,
            "/whiteboard/revision",
        )
    };
    let initial = revision(home, &doc, &board)?;
    let applied = sp(
        home,
        &[
            "whiteboard",
            "asset",
            "import",
            "--doc",
            &doc,
            &board,
            "--file",
            filename,
            "--at",
            "40,30",
            "--if-revision",
            &initial,
            "--idempotency-key",
            "asset",
        ],
    )?;
    assert_eq!(applied["apply"]["references"]["image"], "el_0");
    let render =
        |home: &std::path::Path, doc, board, filename| -> anyhow::Result<image::RgbaImage> {
            let rev = revision(home, doc, board)?;
            let receipt = sp(
                home,
                &[
                    "whiteboard",
                    "render",
                    "--doc",
                    doc,
                    board,
                    "--at",
                    &rev,
                    "--bounds",
                    "0,0,120,90",
                    "--output",
                    filename,
                ],
            )?;
            let zoom = receipt["render"]["pixels_per_world_unit"]
                .as_f64()
                .ok_or_else(|| anyhow::anyhow!("missing render scale"))?;
            let bitmap = image::open(directory.path().join(filename))?.into_rgba8();
            assert_eq!(
                bitmap.get_pixel((44. * zoom) as u32, (34. * zoom) as u32),
                &image::Rgba([53, 214, 112, 255])
            );
            Ok(bitmap)
        };
    let before = render(home, &doc, &board, "before.png")?;
    let export = sp(
        home,
        &["doc", "export", &doc, "--output", "project.scratchpad"],
    )?;
    assert_eq!(export["export"]["assets"], 1);
    let mut broken: Value = serde_json::from_reader(std::fs::File::open(
        directory.path().join("project.scratchpad"),
    )?)?;
    let asset = value(&broken, "/blocks/0/scene/elements/0/kind/image/src")?;
    let mut corrupt = broken.clone();
    corrupt["assets"][&asset] = "not base64".into();
    std::fs::write(
        directory.path().join("corrupt.scratchpad"),
        serde_json::to_vec(&corrupt)?,
    )?;
    let mut oversized_ids = broken.clone();
    oversized_ids["blocks"][0]["scene"]["next_element_id"] = (u64::MAX - 1).into();
    std::fs::write(
        directory.path().join("counter.scratchpad"),
        serde_json::to_vec(&oversized_ids)?,
    )?;
    let mut deep = broken.clone();
    let elements = deep["blocks"][0]["scene"]["elements"]
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("expected board elements"))?;
    for id in 1..=65 {
        elements.push(serde_json::json!({"id":id,"kind":{"rect":{"x":5,"y":5,"w":10,"h":10,"width":2}},"mindmap":{"parent":(id>1).then_some(id-1),"side":"right"}}));
    }
    std::fs::write(
        directory.path().join("depth.scratchpad"),
        serde_json::to_vec(&deep)?,
    )?;
    broken["blocks"][0]["scene"]["elements"][0]["kind"]["image"]["src"] =
        "/unmanaged/image.png".into();
    std::fs::write(
        directory.path().join("incomplete.scratchpad"),
        serde_json::to_vec(&broken)?,
    )?;
    source.close()?;
    std::fs::remove_file(image)?;
    let home = target.path();
    let imported = sp(
        home,
        &[
            "doc",
            "import",
            "--file",
            "project.scratchpad",
            "--idempotency-key",
            "incoming",
        ],
    )?;
    assert_eq!(
        sp(
            home,
            &[
                "doc",
                "import",
                "--file",
                "project.scratchpad",
                "--idempotency-key",
                "incoming"
            ]
        )?,
        imported
    );
    let doc = value(&imported, "/document/id")?;
    let board = value(
        &sp(home, &["block", "list", "--doc", &doc])?,
        "/blocks/0/id",
    )?;
    assert_eq!(render(home, &doc, &board, "after.png")?, before);
    let history = sp(home, &["history", "list", "--limit", "1"])?;
    assert_eq!(history["history"]["changes"][0]["document"], doc);
    assert_eq!(history["history"]["changes"][0]["board"], board);
    assert_eq!(
        history["history"]["changes"][0]["affected"]["elements"][0]["element"],
        "el_0"
    );
    sp(
        home,
        &["doc", "export", &doc, "--output", "restored.scratchpad"],
    )?;
    let restored: Value = serde_json::from_reader(std::fs::File::open(
        directory.path().join("restored.scratchpad"),
    )?)?;
    assert_eq!(restored["blocks"][1]["body"], large_body);
    let baseline = sp(home, &["doc", "list"])?;
    for (file, message) in [
        ("incomplete.scratchpad", "no matching portable asset"),
        ("corrupt.scratchpad", "not valid base64"),
        ("counter.scratchpad", "element IDs are exhausted"),
        ("depth.scratchpad", "exceeds 64 levels"),
    ] {
        let rejected = run(
            home,
            &[
                "doc",
                "import",
                "--file",
                file,
                "--idempotency-key",
                "missing",
            ],
        )?;
        assert!(!rejected.status.success());
        let error: Value = serde_json::from_slice(&rejected.stderr)?;
        assert_eq!(error["error"]["code"], "invalid_input");
        assert!(value(&error, "/error/message")?.contains(message));
    }
    assert_eq!(sp(home, &["doc", "list"])?, baseline);
    Ok(())
}

#[test]
fn whiteboard_template_placement_gives_each_copy_its_own_native_anchors() -> anyhow::Result<()> {
    use serde_json::Value;
    let home = tempfile::tempdir()?;
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .current_dir(home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()
    };
    let sp = |args: &[&str]| -> anyhow::Result<Value> {
        let output = invoke(args)?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let reject = |args: &[&str], expected| -> anyhow::Result<()> {
        let output = invoke(args)?;
        assert!(!output.status.success());
        let error: Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(error["error"]["code"], expected);
        Ok(())
    };
    sp(&["docs", "whiteboard", "template", "place"])?;
    let document = sp(&["doc", "create", "--idempotency-key", "template-doc"])?;
    let doc = document["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document"))?;
    let block = sp(&[
        "block",
        "create",
        "--doc",
        doc,
        "--kind",
        "whiteboard",
        "--idempotency-key",
        "template-board",
    ])?;
    let board = block["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing Whiteboard"))?;
    let database = home
        .path()
        .join("Library/Application Support/dev.Scratchpad.Scratchpad/blocks.sqlite3");
    let connection = rusqlite::Connection::open(&database)?;
    connection.execute_batch("DROP TRIGGER assign_whiteboard_template_identity;
        DROP TRIGGER purge_whiteboard_template_identity; DROP TABLE whiteboard_template_identities;")?;
    connection.execute("INSERT INTO whiteboard_templates(name,elements_json) VALUES (?1,?2)",
        ["Link pair",r#"[
            {"id":9,"kind":{"rect":{"x":0,"y":0,"w":100,"h":50,"width":2}},"label":"Input"},
            {"id":13,"kind":{"rect":{"x":140,"y":0,"w":100,"h":50,"width":2}},"label":"Output"},
            {"id":17,"kind":{"arrow":{"x1":100,"y1":25,"x2":140,"y2":25,"width":2,"start_anchor":{"element_id":9,"connector":1},"end_anchor":{"element_id":13,"connector":3}}}}
        ]"#])?;
    drop(connection);
    reject(
        &["whiteboard", "template", "list"],
        "workspace_upgrade_required",
    )?;
    sp(&["prefs", "set", "capture-selected-text", "false"])?;
    let discover = || sp(&["whiteboard", "template", "list"]);
    let listed = discover()?;
    let entry = &listed["templates"][0];
    assert_eq!(entry["name"], "Link pair");
    assert_eq!(entry["element_count"], 3);
    let template = entry["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing template ID"))?;
    let overview = sp(&["whiteboard", "overview", "--doc", doc, board])?;
    let revision = overview["whiteboard"]["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing revision"))?;
    let place = |at, expected, key| {
        sp(&[
            "whiteboard",
            "template",
            "place",
            template,
            "--doc",
            doc,
            board,
            "--at",
            at,
            "--if-revision",
            expected,
            "--idempotency-key",
            key,
        ])
    };
    let first = place("80,90", revision, "place-first")?;
    let next = first["apply"]["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing first receipt"))?;
    let second = place("440,90", next, "place-second")?;
    assert_eq!(place("80,90", revision, "place-first")?, first);
    for receipt in [first, second] {
        let ids = &receipt["apply"]["references"];
        let connector = ids["el_17"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing connector reference"))?;
        let value = sp(&[
            "whiteboard",
            "inspect",
            "--doc",
            doc,
            board,
            "--element",
            connector,
        ])?;
        assert_eq!(
            value["whiteboard"]["element"]["start_anchor"]["element"],
            ids["el_9"]
        );
        assert_eq!(
            value["whiteboard"]["element"]["end_anchor"]["element"],
            ids["el_13"]
        );
    }
    assert_eq!(discover()?, listed);
    let current = sp(&["whiteboard", "overview", "--doc", doc, board])?;
    let revision = current["whiteboard"]["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing revision"))?;
    let reject_place = |position, expected| {
        reject(
            &[
                "whiteboard",
                "template",
                "place",
                template,
                "--doc",
                doc,
                board,
                "--at",
                position,
                "--if-revision",
                revision,
                "--idempotency-key",
                "rejected",
            ],
            expected,
        )
    };
    reject_place("NaN,90", "invalid_input")?;
    let connection = rusqlite::Connection::open(&database)?;
    let raw: String = connection.query_row(
        "SELECT elements_json FROM whiteboard_templates",
        [],
        |row| row.get(0),
    )?;
    connection.execute("DELETE FROM whiteboard_templates", [])?;
    connection.execute(
        "INSERT INTO whiteboard_templates (name,elements_json) VALUES (?1,?2)",
        ["Link pair", &raw],
    )?;
    assert_ne!(discover()?["templates"][0]["id"], template);
    reject_place("80,90", "not_found")?;
    connection.execute(
        "UPDATE whiteboard_templates SET name = ?1",
        ["τ".repeat(350_000)],
    )?;
    let catalog = discover()?;
    let shown = catalog["templates"][0]["name"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing display name"))?;
    assert_eq!(shown, "τ".repeat(256));
    assert_eq!(
        sp(&["whiteboard", "overview", "--doc", doc, board])?,
        current
    );
    Ok(())
}

#[test]
fn diagram_import_is_an_atomic_retryable_native_batch() -> anyhow::Result<()> {
    use serde_json::{Value, json};

    let home = tempfile::tempdir()?;
    let run = |args: &[&str], error: Option<&str>| -> anyhow::Result<Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()?;
        if let Some(code) = error {
            assert!(!output.status.success());
            let response: Value = serde_json::from_slice(&output.stderr)?;
            assert_eq!(response["error"]["code"], code);
            return Ok(response);
        }
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let commands = run(&["docs", "whiteboard", "diagram"], None)?;
    assert_eq!(commands["commands"][0]["path"], "whiteboard diagram import");
    let document = run(&["doc", "create", "--idempotency-key", "diagram-doc"], None)?;
    let doc = document["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
    let created = run(
        &[
            "block",
            "create",
            "--doc",
            doc,
            "--kind",
            "whiteboard",
            "--idempotency-key",
            "diagram-board",
        ],
        None,
    )?;
    let board = created["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing board ID"))?;
    let overview = || run(&["whiteboard", "overview", "--doc", doc, board], None);
    let before = overview()?;
    let revision = before["whiteboard"]["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing revision"))?;
    let path = home.path().join("diagram.json");
    let file = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("path is not UTF-8"))?;
    let import = |mode: &[&str], input: &Value, error| -> anyhow::Result<Value> {
        std::fs::write(&path, serde_json::to_vec(input)?)?;
        let mut args = vec![
            "whiteboard",
            "diagram",
            "import",
            "--doc",
            doc,
            board,
            "--if-revision",
            revision,
            "--file",
            file,
        ];
        args.extend_from_slice(mode);
        run(&args, error)
    };
    let mut input = json!({"version":1,"origin":[100,100],"nodes":[
        {"id":"start","label":"Start"},{"id":"check","label":"Check","shape":"diamond"},{"id":"done","label":"Done"}
    ],"edges":[{"from":"start","to":"check","id":"next"},{"from":"check","to":"done"},{"from":"start","to":"done","id":"shortcut"}]});
    assert_eq!(
        import(&["--dry-run"], &input, None)?,
        import(&["--dry-run"], &input, None)?
    );
    input["edges"][1]["to"] = json!("missing");
    import(
        &["--idempotency-key", "import-diagram"],
        &input,
        Some("invalid_input"),
    )?;
    assert_eq!(overview()?, before);
    input["edges"][1]["to"] = json!("done");
    input["origin"] = json!([1_000_000, 0]);
    import(
        &["--idempotency-key", "import-diagram"],
        &input,
        Some("invalid_input"),
    )?;
    assert_eq!(overview()?, before);
    input["origin"] = json!([100, 100]);
    let applied = import(&["--idempotency-key", "import-diagram"], &input, None)?;
    assert_eq!(
        import(&["--idempotency-key", "import-diagram"], &input, None)?,
        applied
    );
    let get = |reference: &str| -> anyhow::Result<Value> {
        let id = applied["apply"]["references"][reference]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing {reference} ID"))?;
        Ok(run(
            &[
                "whiteboard",
                "inspect",
                "--doc",
                doc,
                board,
                "--element",
                id,
            ],
            None,
        )?["whiteboard"]["element"]
            .clone())
    };
    let start = get("start")?;
    let check = get("check")?;
    let next = get("next")?;
    assert_eq!(start["label"], "Start");
    assert_eq!(check["kind"], "diamond");
    assert_eq!(check["bounds"], json!([330.0, 100.0, 144.0, 64.0]));
    assert_eq!(next["start_anchor"]["element"], start["id"]);
    assert_eq!(next["end_anchor"]["element"], check["id"]);
    let shortcut = get("shortcut")?;
    assert!(shortcut["z_index"].as_u64() < check["z_index"].as_u64());
    assert_eq!(shortcut["geometry"]["start"], json!([172.0, 100.0]));
    assert_eq!(shortcut["geometry"]["end"], json!([632.0, 100.0]));
    Ok(())
}

#[test]
fn whiteboard_apply_reports_only_overlap_changes() -> anyhow::Result<()> {
    use serde_json::{Value, json};

    let home = tempfile::tempdir()?;
    let run = |args: &[&str]| -> anyhow::Result<Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let document = run(&["doc", "create", "--idempotency-key", "layout-doc"])?;
    let doc = document["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
    let created = run(&[
        "block",
        "create",
        "--doc",
        doc,
        "--kind",
        "whiteboard",
        "--idempotency-key",
        "layout-board",
    ])?;
    let board = created["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing board ID"))?;
    let path = home.path().join("layout.json");
    let file = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("fixture path is not UTF-8"))?;
    let revision = || -> anyhow::Result<String> {
        let result = run(&["whiteboard", "overview", "--doc", doc, board])?;
        result["whiteboard"]["revision"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("missing revision"))
    };
    let apply = |revision: &str, mode: &[&str], ops: Value| -> anyhow::Result<Value> {
        std::fs::write(&path, serde_json::to_vec(&json!({"version":1,"ops":ops}))?)?;
        let mut args = vec![
            "whiteboard",
            "apply",
            "--doc",
            doc,
            board,
            "--if-revision",
            revision,
            "--file",
            file,
        ];
        args.extend_from_slice(mode);
        run(&args)
    };
    apply(
        &revision()?,
        &["--idempotency-key", "seed-layout"],
        json!([
            {"op":"create","element":{"kind":"rect","bounds":{"x":300,"y":100,"width":100,"height":40}}},
            {"op":"create","element":{"kind":"rect","bounds":{"x":120,"y":108,"width":85,"height":24},"label":"Unchanged"}},
            {"op":"create","element":{"kind":"rect","bounds":{"x":500,"y":100,"width":100,"height":40}}},
            {"op":"create","element":{"kind":"text","x":505,"y":106,"text":"Existing","size":16}}
        ]),
    )?;
    let overlap = json!({"code":"text_overlap","elements":["el_0","el_1"]});
    let moved = json!([{"op":"update","id":"el_0","changes":{"bounds":{"x":115,"y":100,"width":100,"height":40}}}]);
    let before = revision()?;
    let preview = apply(&before, &["--dry-run"], moved.clone())?;
    assert_eq!(
        preview["apply"]["layout"],
        json!({"introduced":[overlap.clone()],"resolved":[],"truncated":false})
    );
    assert_eq!(revision()?, before);
    let covered = apply(
        &before,
        &["--idempotency-key", "cover-label"],
        moved.clone(),
    )?;
    assert_eq!(covered["apply"]["layout"], preview["apply"]["layout"]);
    let fixed = apply(
        &revision()?,
        &["--idempotency-key", "fix-label"],
        json!([
            {"op":"update","id":"el_0","changes":{"bounds":{"x":300,"y":100,"width":100,"height":40}}}
        ]),
    )?;
    assert_eq!(
        fixed["apply"]["layout"],
        json!({"introduced":[],"resolved":[overlap],"truncated":false})
    );
    assert_eq!(
        apply(
            &before,
            &["--idempotency-key", "cover-label"],
            moved.clone()
        )?,
        covered
    );
    let legacy_database = home
        .path()
        .join("Library/Application Support/dev.Scratchpad.Scratchpad/blocks.sqlite3");
    rusqlite::Connection::open(legacy_database)?.execute(
        "UPDATE whiteboard_batch_receipts SET response_json = json_remove(response_json, '$.apply.layout')
         WHERE request_key = 'cover-label'",
        [],
    )?;
    let mut legacy = covered;
    legacy["apply"]
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("expected apply receipt"))?
        .remove("layout");
    assert_eq!(
        apply(&before, &["--idempotency-key", "cover-label"], moved)?,
        legacy
    );

    let rotation = std::f32::consts::FRAC_PI_4;
    apply(
        &revision()?,
        &["--idempotency-key", "seed-rotated"],
        json!([
            {"op":"create","element":{"kind":"rect","bounds":{"x":100,"y":300,"width":100,"height":10,"rotation":rotation}}},
            {"op":"create","element":{"kind":"text","x":113,"y":325,"text":"Hi","size":12}}
        ]),
    )?;
    let tilted = apply(
        &revision()?,
        &["--idempotency-key", "cover-rotated"],
        json!([
            {"op":"update","id":"el_4","changes":{"bounds":{"x":100,"y":350,"width":100,"height":10,"rotation":rotation}}}
        ]),
    )?;
    let rotated_overlap = json!({"code":"text_overlap","elements":["el_4","el_5"]});
    assert_eq!(
        tilted["apply"]["layout"]["introduced"],
        json!([rotated_overlap.clone()])
    );
    let source = tilted["apply"]["change_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing change ID"))?;
    let preview = run(&["history", "revert", source, "--dry-run"])?;
    let reverted = run(&[
        "history",
        "revert",
        source,
        "--idempotency-key",
        "restore-rotated",
    ])?;
    assert_eq!(reverted["revert"]["layout"], preview["revert"]["layout"]);
    assert_eq!(
        reverted["revert"]["layout"]["resolved"],
        json!([rotated_overlap])
    );
    Ok(())
}

#[test]
fn whiteboard_apply_previews_atomically_and_persists_native_anchor_ids() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sp = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .output()
    };
    let json = |args: &[&str]| -> anyhow::Result<serde_json::Value> {
        let output = sp(args)?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let index = json(&["docs", "whiteboard", "--json"])?;
    assert!(index["commands"].as_array().is_some_and(|commands| {
        commands
            .iter()
            .any(|entry| entry["path"] == "whiteboard apply")
    }));
    let document = json(&[
        "doc",
        "create",
        "--idempotency-key",
        "atomic-diagram",
        "--json",
    ])?;
    let doc = document["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("document ID is missing"))?;
    let created = json(&[
        "block",
        "create",
        "--kind",
        "whiteboard",
        "--doc",
        doc,
        "--idempotency-key",
        "atomic-board",
        "--json",
    ])?;
    let board = created["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Whiteboard ID is missing"))?;
    let overview = || json(&["whiteboard", "overview", "--doc", doc, board, "--json"]);
    let before = overview()?;
    let revision = before["whiteboard"]["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Whiteboard revision is missing"))?;
    let patch = home.path().join("diagram.json");
    let file = patch
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("fixture path must be UTF-8"))?;
    let mut data = serde_json::json!({"version": 1, "ops": [
        {"op": "create", "ref": "source", "element": {"kind": "rect", "bounds": {"x": 20, "y": 20, "width": 100, "height": 55}, "label": "Source"}},
        {"op": "create", "ref": "sink", "element": {"kind": "rect", "bounds": {"x": 240, "y": 30, "width": 100, "height": 55}, "label": "Sink"}},
        {"op": "connect", "from": {"ref": "source", "side": "right"}, "to": {"ref": "sink", "side": "left"}}
    ]});
    std::fs::write(&patch, data.to_string())?;
    let prefix = [
        "whiteboard",
        "apply",
        "--doc",
        doc,
        board,
        "--if-revision",
        revision,
        "--file",
        file,
    ];
    let run = |options: &[&str]| -> anyhow::Result<serde_json::Value> {
        json(&[prefix.as_slice(), options, &["--json"]].concat())
    };
    assert_eq!(run(&["--dry-run"])?["apply"]["dry_run"], true);
    let malformed = sp(&[
        prefix.as_slice(),
        &["--idempotency-key", "--dry-run", "--json"],
    ]
    .concat())?;
    assert!(!malformed.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&malformed.stderr)?["error"]["code"],
        "invalid_input"
    );
    assert_eq!(overview()?, before);
    data["ops"][2]["to"]["ref"] = "absent".into();
    std::fs::write(&patch, data.to_string())?;
    let options = ["--idempotency-key", "connected-diagram"];
    let invalid = sp(&[prefix.as_slice(), options.as_slice(), &["--json"]].concat())?;
    assert!(!invalid.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&invalid.stderr)?["error"]["code"],
        "invalid_input"
    );
    assert_eq!(overview()?, before);
    data["ops"][2]["to"]["ref"] = "sink".into();
    std::fs::write(&patch, data.to_string())?;
    let receipt = run(&options)?;
    assert_eq!(receipt["apply"]["dry_run"], false);
    assert_eq!(receipt, run(&options)?);
    assert_eq!(overview()?["whiteboard"]["count"], 3);
    let drawing = json(&[
        "whiteboard",
        "inspect",
        "--doc",
        doc,
        board,
        "--bounds",
        "0,0,500,300",
        "--json",
    ])?;
    let elements = drawing["whiteboard"]["elements"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("expected drawn elements"))?;
    let source = elements
        .iter()
        .find(|element| element["label"] == "Source")
        .ok_or_else(|| anyhow::anyhow!("missing Source"))?;
    let sink = elements
        .iter()
        .find(|element| element["label"] == "Sink")
        .ok_or_else(|| anyhow::anyhow!("missing Sink"))?;
    let arrow = elements
        .iter()
        .find(|element| element["kind"] == "arrow")
        .ok_or_else(|| anyhow::anyhow!("missing native arrow"))?;
    assert_eq!(arrow["start_anchor"]["element"], source["id"]);
    assert_eq!(arrow["end_anchor"]["element"], sink["id"]);
    let applied_revision = receipt["apply"]["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing applied revision"))?;
    let current = overview()?;
    for invalid_ops in [
        serde_json::json!([{"op":"update", "id": source["id"], "changes":{"bounds":{"x":140,"y":30,"width":100,"height":55}}}]),
        serde_json::json!([{"op":"delete", "id": source["id"]}]),
        serde_json::json!([{"op":"update", "id": source["id"], "changes": {
            "label":{"set":"é"}, "styles":[{"start":1,"end":2,"style":{"bold":true}}]
        }}]),
    ] {
        std::fs::write(
            &patch,
            serde_json::json!({"version":1,"ops":invalid_ops}).to_string(),
        )?;
        let rejected = sp(&[
            "whiteboard",
            "apply",
            "--doc",
            doc,
            board,
            "--if-revision",
            applied_revision,
            "--file",
            file,
            "--idempotency-key",
            "rejected-edge",
            "--json",
        ])?;
        assert!(!rejected.status.success());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&rejected.stderr)?["error"]["code"],
            "invalid_input"
        );
        assert_eq!(overview()?, current);
    }
    std::fs::write(
        &patch,
        serde_json::json!({"version":1,"ops":[
            {"op":"update", "id":source["id"],"changes":{"label":{"set":"renamed"}}}
        ]})
        .to_string(),
    )?;
    let plan = json(&[
        "whiteboard",
        "apply",
        "--doc",
        doc,
        board,
        "--if-revision",
        applied_revision,
        "--file",
        file,
        "--dry-run",
        "--json",
    ])?;
    assert_eq!(
        plan["apply"]["plan"]["ops"][0]["changes"]["label"]["set"],
        "renamed"
    );
    assert_eq!(overview()?, current);

    std::fs::write(&patch, serde_json::json!({"version":1,"ops":[
        {"op":"update", "id": source["id"], "changes":{"bounds":{"x":40,"y":50,"width":100,"height":55}}},
        {"op":"delete", "id":source["id"], "detach":true}
    ]}).to_string())?;
    json(&[
        "whiteboard",
        "apply",
        "--doc",
        doc,
        board,
        "--if-revision",
        applied_revision,
        "--file",
        file,
        "--idempotency-key",
        "detach-moved-edge",
        "--json",
    ])?;
    let edge = arrow["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("expected connector ID"))?;
    let detached = json(&[
        "whiteboard",
        "inspect",
        "--doc",
        doc,
        board,
        "--element",
        edge,
        "--json",
    ])?;
    let detached = &detached["whiteboard"]["element"];
    assert!(detached["start_anchor"].is_null());
    assert_eq!(
        detached["geometry"]["start"],
        serde_json::json!([140.0, 77.5])
    );

    let untouched = tempfile::tempdir()?;
    let fresh = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
        .env("HOME", untouched.path())
        .arg("--scratchpad-cli")
        .args([
            "whiteboard",
            "apply",
            "--doc",
            "doc_1",
            "blk_1",
            "--if-revision",
            "rev_1_1",
            "--file",
            file,
            "--dry-run",
            "--json",
        ])
        .output()?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fresh.stderr)?["error"]["code"],
        "not_found"
    );
    let directories = std::fs::read_dir(untouched.path().join("Library/Application Support"))?;
    for directory in directories {
        assert!(!directory?.path().join("blocks.sqlite3").exists());
    }
    Ok(())
}

#[test]
fn closed_whiteboard_inspection_scopes_pages_and_stable_ids() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let run = |args: &[&str]| -> anyhow::Result<serde_json::Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()?;
        anyhow::ensure!(output.status.success(), "{:?}", output.stderr);
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let doc = run(&["doc", "create", "--idempotency-key", "whiteboard-doc"])?;
    let doc = doc["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
    let create = [
        "block",
        "create",
        "--kind",
        "whiteboard",
        "--doc",
        doc,
        "--idempotency-key",
        "empty-whiteboard",
    ];
    let receipt = run(&create)?;
    assert_eq!(run(&create)?, receipt);
    let board = receipt["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing Whiteboard ID"))?;
    let overview = ["whiteboard", "overview", "--doc", doc, board];
    assert_eq!(run(&overview)?["whiteboard"]["count"], 0);

    let db = home
        .path()
        .join("Library/Application Support/dev.Scratchpad.Scratchpad/blocks.sqlite3");
    let connection = rusqlite::Connection::open(&db)?;
    let id: i64 = connection.query_row(
        "SELECT id FROM blocks WHERE kind = 'whiteboard'",
        [],
        |row| row.get(0),
    )?;
    for (i, x) in [10, 30, 400].into_iter().enumerate() {
        let rotation = if i == 2 { 0.25 } else { 0.0 };
        let kind = serde_json::json!({"rect": {"x":x, "y":10, "w":10, "h":10, "width":1, "rotation":rotation}});
        let element = serde_json::json!({"id":i, "kind":kind, "label":format!("Box {i}")});
        connection.execute(
            "INSERT INTO whiteboard_elements (block_id, element_id, position, element_json) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![id, i.to_string(), i, element.to_string()],
        )?;
    }
    let compact = run(&overview)?;
    assert_eq!(compact["whiteboard"]["counts"]["rect"], 3);
    assert_eq!(
        compact["whiteboard"]["regions"].as_array().map(Vec::len),
        Some(2)
    );
    let rotated = run(&[
        "whiteboard",
        "inspect",
        "--doc",
        doc,
        board,
        "--element",
        "el_2",
    ])?;
    assert_eq!(
        rotated["whiteboard"]["element"]["geometry"]["rotation"],
        0.25
    );
    let base = [
        "whiteboard",
        "inspect",
        "--doc",
        doc,
        board,
        "--bounds",
        "0,0,80,80",
        "--limit",
        "1",
    ];
    let first = run(&base)?;
    assert_eq!(first["whiteboard"]["elements"][0]["id"], "el_0");
    assert_eq!(first["whiteboard"]["truncated"], true);
    let cursor = first["whiteboard"]["next_cursor"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("expected second page"))?;
    let page = [base.as_slice(), &["--cursor", cursor]].concat();
    let second = run(&page)?;
    assert_eq!(second["whiteboard"]["elements"][0]["id"], "el_1");
    assert_eq!(second["whiteboard"]["truncated"], false);
    let resolve = run(&[
        "whiteboard",
        "inspect",
        "--doc",
        doc,
        board,
        "--element",
        "el_1",
    ])?;
    assert_eq!(
        resolve["whiteboard"]["element"]["bounds"],
        serde_json::json!([30.0, 10.0, 10.0, 10.0])
    );

    connection.execute(
        "DELETE FROM whiteboard_elements WHERE block_id = ?1 AND element_id = '0'",
        [id],
    )?;
    let stale = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
        .env("HOME", home.path())
        .arg("--scratchpad-cli")
        .args(page)
        .arg("--json")
        .output()?;
    assert!(!stale.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&stale.stderr)?["error"]["code"],
        "conflict"
    );
    assert_eq!(run(&["doc", "get", doc])?["document"]["open"], false);

    // Older workspaces can still have inline elements until the first GUI save.
    connection.execute("DELETE FROM whiteboard_elements WHERE block_id = ?1", [id])?;
    let legacy_elements = [10, 30].into_iter().enumerate().map(|(i, x)| {
        serde_json::json!({"id":i, "kind":{"rect":{"x":x,"y":10,"w":10,"h":10,"width":1}}})
    }).collect::<Vec<_>>();
    connection.execute(
        "UPDATE blocks SET body = ?2 WHERE id = ?1",
        rusqlite::params![
            id,
            serde_json::json!({"elements":legacy_elements}).to_string()
        ],
    )?;
    let legacy = run(&base)?;
    let cursor = legacy["whiteboard"]["next_cursor"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("expected inline second page"))?;
    connection.execute(
        "UPDATE blocks SET body = '{\"elements\":[]}' WHERE id = ?1",
        [id],
    )?;
    let removed = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
        .env("HOME", home.path())
        .arg("--scratchpad-cli")
        .args(base)
        .args(["--cursor", cursor, "--json"])
        .output()?;
    assert!(!removed.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&removed.stderr)?["error"]["code"],
        "conflict"
    );

    let lockfile = db.with_file_name("owner.lock");
    let owner = std::fs::File::create(lockfile)?;
    owner.lock()?;
    let invalid = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
        .env("HOME", home.path())
        .args([
            "--scratchpad-cli",
            "whiteboard",
            "inspect",
            "--doc",
            doc,
            board,
            "--bounds",
            "NaN,0,10,10",
            "--json",
        ])
        .output()?;
    assert!(!invalid.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&invalid.stderr)?["error"]["code"],
        "invalid_input"
    );
    Ok(())
}

#[test]
fn workspace_search_finds_literal_text_in_closed_documents_and_returns_resolvable_ids()
-> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sp = |args: &[&str]| -> anyhow::Result<Vec<u8>> {
        let result = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .output()?;
        anyhow::ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(result.stdout)
    };
    let inspect = |args: &[&str]| -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::from_slice(&sp(args)?)?)
    };
    let search = "München_100%";
    let fixture = format!("{}\0{search}{}", "→".repeat(34), "🗺".repeat(34));
    let input = home.path().join("input.txt");
    let path = input
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("fixture path is not UTF-8"))?;
    std::fs::write(&input, &fixture)?;
    for (document, block) in [("closed-a", "block-a"), ("closed-b", "block-b")] {
        let created = inspect(&["doc", "create", "--idempotency-key", document, "--json"])?;
        let document = created["document"]["id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
        inspect(&[
            "block",
            "create",
            "--doc",
            document,
            "--idempotency-key",
            block,
            "--file",
            path,
            "--json",
        ])?;
    }
    let first_page = inspect(&["search", search, "--limit", "1", "--json"])?;
    assert_eq!(first_page["truncated"], true);
    assert_eq!(first_page["matches"].as_array().map(Vec::len), Some(1));
    let hit = &first_page["matches"][0];
    let document = hit["document"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing match document ID"))?;
    let block = hit["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing match Block ID"))?;
    assert_eq!(
        sp(&["block", "get", "--doc", document, block, "--raw"])?,
        fixture.as_bytes()
    );
    let snippet = hit["snippet"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing snippet"))?;
    let start = serde_json::from_value::<usize>(hit["match_bytes"][0].clone())?;
    let end = serde_json::from_value::<usize>(hit["match_bytes"][1].clone())?;
    assert_eq!(snippet.get(start..end), Some(search));
    assert_eq!(hit["leading_truncated"], true);
    assert_eq!(hit["trailing_truncated"], true);
    assert_eq!(
        inspect(&["search", search, "--doc", document, "--json"])?["truncated"],
        false
    );
    assert_eq!(
        inspect(&["search", search, "--doc", "doc_1", "--json"])?["matches"],
        serde_json::json!([])
    );
    assert_eq!(
        inspect(&["search", "MünchenX100extra", "--json"])?["matches"],
        serde_json::json!([])
    );
    let docs = inspect(&["doc", "list", "--json"])?;
    assert_eq!(docs["documents"][0]["active"], true);
    assert_eq!(docs["documents"][1]["open"], false);
    Ok(())
}

#[test]
fn detects_and_calculates_a_closed_markdown_block_without_changing_it() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sp = |args: &[&str]| -> anyhow::Result<Vec<u8>> {
        let result = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .output()?;
        anyhow::ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(result.stdout)
    };
    let inspect = |args: &[&str]| -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::from_slice(&sp(args)?)?)
    };
    let fixture = "# Café budget\nprice = 12\nprice * 3 = 36\n5 * 3 =\nans * 2 = 72\n2 + 1 = handwritten\n```\n7 + 8 =\n```\n";
    let file = home.path().join("budget.md");
    std::fs::write(&file, fixture)?;
    let path = file
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("fixture path is not UTF-8"))?;
    let doc = inspect(&["doc", "create", "--idempotency-key", "budget", "--json"])?;
    let document = doc["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("expected a document ID"))?;
    let created = inspect(&[
        "block",
        "create",
        "--doc",
        document,
        "--idempotency-key",
        "budget-text",
        "--file",
        path,
        "--json",
    ])?;
    let block = created["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("expected a Block ID"))?;
    let syntax = inspect(&["syntax", "detect", "--doc", document, block, "--json"])?;
    assert_eq!(
        syntax["diagnostics"],
        serde_json::json!({
            "kind": "syntax", "id": "markdown", "label": "Markdown", "manual": false
        })
    );
    let calculations = inspect(&["calculate", "--doc", document, block, "--json"])?;
    let results = calculations["diagnostics"]["results"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("expected structured results"))?;
    assert_eq!(results.len(), 3, "{calculations}");
    assert_eq!(results[0]["value"], "36");
    let [start, end] = serde_json::from_value::<[usize; 2]>(results[0]["output_bytes"].clone())?;
    assert_eq!(fixture.get(start..end), Some("36"));
    let [start, end] =
        serde_json::from_value::<[usize; 2]>(results[0]["expression_bytes"].clone())?;
    assert_eq!(fixture.get(start..end), Some("price * 3"));
    assert_eq!(results[1]["value"], "15");
    assert!(results[1]["output_bytes"].is_null());
    assert_eq!(results[2]["value"], "72");
    assert_eq!(
        sp(&["block", "get", "--doc", document, block, "--raw"])?,
        fixture.as_bytes()
    );
    let after = inspect(&["doc", "get", document, "--json"])?;
    assert_eq!(after["document"]["open"], false);
    Ok(())
}

#[test]
fn spellchecks_only_supported_saved_blocks_without_opening_the_document() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let fixture_db = home
        .path()
        .join("Library/Application Support/dev.Scratchpad.Scratchpad/blocks.sqlite3");
    let missing = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
        .env("HOME", home.path())
        .args([
            "--scratchpad-cli",
            "spellcheck",
            "--doc",
            "doc_1",
            "blk_1",
            "--json",
        ])
        .output()?;
    assert!(!missing.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&missing.stderr)?["error"]["code"],
        "not_found"
    );
    assert!(!fixture_db.exists());
    let call = |args: &[&str]| -> anyhow::Result<serde_json::Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let document = call(&["doc", "create", "--idempotency-key", "spelling"])?;
    let document = document["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
    let create = |name: &str, body: &str| -> anyhow::Result<String> {
        let file = home.path().join(name);
        std::fs::write(&file, body)?;
        let path = file
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("expected UTF-8 fixture path"))?;
        let result = call(&[
            "block",
            "create",
            "--doc",
            document,
            "--idempotency-key",
            name,
            "--file",
            path,
        ])?;
        result["block"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("missing Block ID"))
    };
    let fixture = format!(
        "# Café budget\n\n🧪 zzzxqvword\n\nqqqzzvar = 2\n\n>   = plain prose\n\n{}= plain prose\n",
        "some words ".repeat(30)
    );
    let markdown = create("fixture.md", &fixture)?;
    let rust = create(
        "fixture.rs",
        "use std::collections::HashMap;\n\nfn main() {\n    let mut map = HashMap::<String, String>::new();\n    map.insert(String::from(\"zzzxqvword\"), String::new());\n}\n",
    )?;
    let spellcheck = |block| call(&["spellcheck", "--doc", document, block]);
    let checked = spellcheck(&markdown)?;
    assert!(checked.get("spelling_input").is_none());
    let spelling = &checked["diagnostics"];
    assert_eq!(spelling["kind"], "spellcheck");
    assert_eq!(spelling["enabled"], true);
    assert_eq!(spelling["supported"], true);
    assert_eq!(spelling["calculation_exclusions_complete"], false);
    let offset = fixture
        .find("zzzxqvword")
        .ok_or_else(|| anyhow::anyhow!("missing spelling fixture"))?;
    let findings = spelling["results"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing results"))?;
    assert!(
        findings
            .iter()
            .any(|finding| finding["range_bytes"] == serde_json::json!([offset, offset + 10])),
        "{spelling}"
    );
    let ranges = findings
        .iter()
        .map(|finding| serde_json::from_value::<[usize; 2]>(finding["range_bytes"].clone()))
        .collect::<Result<Vec<_>, _>>()?;
    assert!(
        !ranges
            .iter()
            .any(|[start, end]| fixture.get(*start..*end) == Some("qqqzzvar"))
    );
    let unsupported = spellcheck(&rust)?;
    assert_eq!(unsupported["diagnostics"]["supported"], false);
    assert_eq!(unsupported["diagnostics"]["results"], serde_json::json!([]));
    rusqlite::Connection::open(fixture_db)?.execute(
        "INSERT OR REPLACE INTO preferences (key, value) VALUES ('editor.spellcheck', 'false')",
        [],
    )?;
    let disabled = spellcheck(&markdown)?;
    assert_eq!(disabled["diagnostics"]["enabled"], false);
    assert_eq!(disabled["diagnostics"]["results"], serde_json::json!([]));
    assert_eq!(call(&["doc", "get", document])?["document"]["open"], false);
    Ok(())
}

#[test]
fn deletion_preview_guards_against_content_changes_and_replays_the_receipt() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let call = |args: &[&str], error: Option<&str>| -> anyhow::Result<serde_json::Value> {
        let result = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()?;
        anyhow::ensure!(
            result.status.success() == error.is_none(),
            "{args:?}: {:?}",
            result
        );
        if let Some(error) = error {
            let response: serde_json::Value = serde_json::from_slice(&result.stderr)?;
            assert_eq!(response["error"]["code"], error);
            Ok(response)
        } else {
            Ok(serde_json::from_slice(&result.stdout)?)
        }
    };
    call(&["doc", "delete", "doc_1", "--dry-run"], Some("not_found"))?;
    assert!(
        !home
            .path()
            .join("Library/Application Support/dev.Scratchpad.Scratchpad/blocks.sqlite3")
            .exists()
    );
    let created = call(
        &[
            "doc",
            "create",
            "--title",
            "Delete only this",
            "--idempotency-key",
            "target-doc",
        ],
        None,
    )?;
    let id = created["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
    let first = call(&["doc", "delete", id, "--dry-run"], None)?;
    assert_eq!(first["deletion_preview"]["blocks"], 0);
    assert_eq!(first, call(&["doc", "delete", id, "--dry-run"], None)?);
    let before = first["deletion_preview"]["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing revision"))?;
    let update = home.path().join("content.txt");
    std::fs::write(&update, "must not be deleted by the stale request")?;
    let path = update
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("expected UTF-8 fixture path"))?;
    let block = call(
        &[
            "block",
            "create",
            "--doc",
            id,
            "--idempotency-key",
            "new-block",
            "--file",
            path,
        ],
        None,
    )?;
    let block = block["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing Block ID"))?;
    let confirm = |revision, key, error| {
        call(
            &[
                "doc",
                "delete",
                id,
                "--if-revision",
                revision,
                "--confirm",
                "--idempotency-key",
                key,
            ],
            error,
        )
    };
    let stale = confirm(before, "delete", Some("conflict"))?;
    assert_eq!(
        call(&["block", "get", "--doc", id, block], None)?["body"],
        "must not be deleted by the stale request"
    );
    let current = call(&["doc", "delete", id, "--dry-run"], None)?;
    assert_eq!(current["deletion_preview"]["blocks"], 1);
    assert_eq!(
        current["deletion_preview"]["revision"],
        stale["error"]["current_revision"]
    );
    let after = current["deletion_preview"]["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing revision"))?;
    for flag in ["--dry-run", "--json", "--confirm"] {
        confirm(after, flag, Some("invalid_input"))?;
        assert_eq!(call(&["doc", "delete", id, "--dry-run"], None)?, current);
    }
    let receipt = confirm(after, "delete", None)?;
    assert_eq!(receipt["deleted_document"], id);
    assert_eq!(receipt, confirm(after, "delete", None)?);
    confirm(before, "delete", Some("idempotency_mismatch"))?;
    call(&["doc", "get", id], Some("not_found"))?;
    call(&["block", "get", "--doc", id, block], Some("not_found"))?;
    assert_eq!(
        call(&["doc", "get", "doc_1"], None)?["document"]["active"],
        true
    );
    Ok(())
}

#[test]
fn theme_selection_rejects_unregistered_names_without_replacing_the_saved_choice()
-> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let call = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .args(["--scratchpad-cli", "theme"])
            .args(args)
            .arg("--json")
            .output()
    };
    let listing = call(&["list"])?;
    anyhow::ensure!(listing.status.success(), "{:?}", listing.stderr);
    let listing: serde_json::Value = serde_json::from_slice(&listing.stdout)?;
    let names = listing["theme"]["available"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing registered themes"))?;
    assert!(names.contains(&"Default Light".into()));
    assert!(names.contains(&"Default Dark".into()));
    assert!(names.iter().any(|name| {
        name.as_str()
            .is_some_and(|name| name.contains("Catppuccin"))
    }));
    let selection = call(&["set", "Default Dark"])?;
    anyhow::ensure!(selection.status.success(), "{:?}", selection.stderr);
    let invalid = call(&["set", "unregistered"])?;
    assert!(!invalid.status.success());
    let error: serde_json::Value = serde_json::from_slice(&invalid.stderr)?;
    assert_eq!(error["error"]["code"], "invalid_input");
    let typo = call(&["lst"])?;
    assert!(!typo.status.success());
    let error: serde_json::Value = serde_json::from_slice(&typo.stderr)?;
    assert_eq!(error["version"], 1);
    assert_eq!(error["error"]["code"], "invalid_input");
    let saved: serde_json::Value = serde_json::from_slice(&call(&["get"])?.stdout)?;
    assert_eq!(saved["theme"]["selected"], "Default Dark");
    Ok(())
}

#[test]
fn preferences_use_typed_values_and_reset_to_the_listed_default() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let call = |args: &[&str], expected_error: Option<&str>| -> anyhow::Result<serde_json::Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .args(["--scratchpad-cli", "prefs"])
            .args(args)
            .arg("--json")
            .output()?;
        if let Some(code) = expected_error {
            assert!(!output.status.success());
            let reply: serde_json::Value = serde_json::from_slice(&output.stderr)?;
            assert_eq!(reply["error"]["code"], code);
            Ok(reply)
        } else {
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(serde_json::from_slice(&output.stdout)?)
        }
    };
    call(&["set", "tab-width", "17"], Some("invalid_input"))?;
    assert!(
        !home
            .path()
            .join("Library/Application Support/dev.Scratchpad.Scratchpad/blocks.sqlite3")
            .exists()
    );
    let listing = call(&["list"], None)?;
    let rows = listing["preferences"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing preference list"))?;
    let default = rows
        .iter()
        .find(|row| row["name"] == "spellcheck")
        .ok_or_else(|| anyhow::anyhow!("missing spellcheck default"))?;
    assert_eq!(default["default"], true);
    assert_eq!(
        call(&["set", "spellcheck", "false"], None)?["preference"]["value"],
        false
    );
    call(&["set", "spellcheck", "invalid"], Some("invalid_input"))?;
    assert_eq!(
        call(&["get", "spellcheck"], None)?["preference"]["value"],
        false
    );
    assert_eq!(
        call(&["reset", "spellcheck"], None)?["preference"],
        *default
    );
    assert_eq!(
        call(&["set", "tab-width", "8"], None)?["preference"]["value"],
        8
    );
    call(&["set", "tab-width", "17"], Some("invalid_input"))?;
    assert_eq!(call(&["get", "tab-width"], None)?["preference"]["value"], 8);
    Ok(())
}

#[test]
fn keybinds_reject_equivalent_conflicts_and_restore_registered_defaults() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let call = |args: &[&str], expected_error: Option<&str>| -> anyhow::Result<serde_json::Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .args(["--scratchpad-cli", "keybind"])
            .args(args)
            .arg("--json")
            .output()?;
        if let Some(code) = expected_error {
            assert!(!output.status.success());
            let reply: serde_json::Value = serde_json::from_slice(&output.stderr)?;
            assert_eq!(reply["error"]["code"], code);
            Ok(reply)
        } else {
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(serde_json::from_slice(&output.stdout)?)
        }
    };
    let action = "create-block-after";
    let conflict = "create-block-before";
    let listing = call(&["list"], None)?;
    let bindings = listing["keybindings"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing registered shortcuts"))?;
    let default = bindings
        .iter()
        .find(|binding| binding["action"] == action)
        .ok_or_else(|| anyhow::anyhow!("missing Block action"))?;
    assert_eq!(default["binding"], "secondary-enter");
    assert_eq!(
        call(&["set", action, "secondary-alt-j"], None)?["keybinding"]["binding"],
        "secondary-alt-j"
    );
    let rejected = call(&["set", conflict, "alt-secondary-j"], Some("conflict"))?;
    assert!(
        rejected["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("sp keybind get create-block-after"))
    );
    call(
        &["set", conflict, "alt-secondary-j secondary-k"],
        Some("conflict"),
    )?;
    call(&["set", action, "secondary-alt-k secondary-alt-j"], None)?;
    call(&["set", conflict, "alt-secondary-k"], Some("conflict"))?;
    for (action, binding) in [
        ("whiteboard-pan", "secondary-j secondary-k"),
        ("open-selected-whiteboard", "secondary-j secondary-k"),
        ("whiteboard-delete-block", "secondary-j secondary-k"),
        ("whiteboard-rectangle", "secondary-return"),
        ("whiteboard-rectangle", "ß"),
    ] {
        call(&["set", action, binding], Some("invalid_input"))?;
    }
    assert_eq!(
        call(&["get", conflict], None)?["keybinding"]["binding"],
        "alt-enter"
    );
    assert_eq!(call(&["reset", action], None)?["keybinding"], *default);
    assert_eq!(call(&["get", action], None)?["keybinding"], *default);
    Ok(())
}

#[test]
fn block_delete_requires_confirmation_and_leaves_no_placeholder_in_the_catalog()
-> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let call = |args: &[&str], code: Option<&str>| -> anyhow::Result<serde_json::Value> {
        let result = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .output()?;
        if let Some(code) = code {
            assert!(!result.status.success(), "unexpected success: {args:?}");
            let error: serde_json::Value = serde_json::from_slice(&result.stderr)?;
            assert_eq!(error["error"]["code"], code);
            return Ok(error);
        }
        anyhow::ensure!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(serde_json::from_slice(&result.stdout)?)
    };
    call(
        &[
            "block",
            "delete",
            "--doc",
            "bad",
            "blk_1",
            "--confirm",
            "--if-revision",
            "rev_2_1",
            "--idempotency-key",
            "invalid-doc",
            "--json",
        ],
        Some("invalid_input"),
    )?;
    assert!(
        !home
            .path()
            .join("Library/Application Support/dev.Scratchpad.Scratchpad/blocks.sqlite3")
            .exists()
    );
    let created = call(
        &[
            "doc",
            "create",
            "--title",
            "Deletion fixture",
            "--idempotency-key",
            "new-doc",
            "--json",
        ],
        None,
    )?;
    let doc = created["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("document ID missing"))?;
    let list = || call(&["block", "list", "--doc", doc, "--json"], None);
    let empty = list()?;
    let stale = empty["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("empty document revision missing"))?;
    let file = home.path().join("draft.txt");
    std::fs::write(&file, "remove this exact block\n")?;
    let created = call(
        &[
            "block",
            "create",
            "--doc",
            doc,
            "--idempotency-key",
            "new-block",
            "--file",
            file.to_str()
                .ok_or_else(|| anyhow::anyhow!("fixture path"))?,
            "--json",
        ],
        None,
    )?;
    let block = created["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Block ID missing"))?;
    let before = list()?;
    assert_eq!(before["blocks"][0]["id"], block);
    call(
        &["block", "delete", "--doc", doc, block, "--json"],
        Some("invalid_input"),
    )?;
    let preview = call(
        &[
            "block",
            "delete",
            "--doc",
            doc,
            block,
            "--dry-run",
            "--json",
        ],
        None,
    )?;
    assert_eq!(preview["deletion"]["block"], block);
    assert_eq!(list()?, before);
    let revision = preview["deletion"]["revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("preview revision missing"))?;
    let mut delete = vec![
        "block",
        "delete",
        "--doc",
        doc,
        block,
        "--confirm",
        "--if-revision",
        stale,
        "--idempotency-key",
        "remove-block",
        "--json",
    ];
    call(&delete, Some("conflict"))?;
    assert_eq!(list()?, before);
    delete[7] = revision;
    let receipt = call(&delete, None)?;
    assert_eq!(receipt["deleted_block"], block);
    assert_eq!(list()?["blocks"], serde_json::json!([]));
    assert_eq!(call(&delete, None)?, receipt);
    delete[9] = "other-delete";
    assert_eq!(
        call(&delete, Some("conflict"))?["error"]["current_revision"],
        receipt["revision"]
    );
    Ok(())
}

#[test]
fn selective_revert_preserves_unrelated_whiteboard_edits_and_rejects_changed_records()
-> anyhow::Result<()> {
    use serde_json::{Value, json};
    let home = tempfile::tempdir()?;
    let sp = |args: &[&str], expected_error: Option<&str>| -> anyhow::Result<Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_scratchpad"))
            .env("HOME", home.path())
            .arg("--scratchpad-cli")
            .args(args)
            .arg("--json")
            .output()?;
        if let Some(code) = expected_error {
            assert!(!output.status.success());
            let response: Value = serde_json::from_slice(&output.stderr)?;
            assert_eq!(response["error"]["code"], code);
            return Ok(response);
        }
        anyhow::ensure!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let doc = sp(&["doc", "create", "--idempotency-key", "history-doc"], None)?;
    let document = doc["document"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("document"))?;
    let block = sp(
        &[
            "block",
            "create",
            "--doc",
            document,
            "--kind",
            "whiteboard",
            "--idempotency-key",
            "history-board",
        ],
        None,
    )?;
    let board = block["block"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Whiteboard Block"))?;
    let patch = home.path().join("patch.json");
    let patch_path = patch
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("patch path"))?;
    let apply = |key, ops: Value| -> anyhow::Result<Value> {
        let overview = sp(&["whiteboard", "overview", "--doc", document, board], None)?;
        let revision = overview["whiteboard"]["revision"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("revision"))?;
        std::fs::write(&patch, serde_json::to_vec(&json!({"version":1,"ops":ops}))?)?;
        sp(
            &[
                "whiteboard",
                "apply",
                "--doc",
                document,
                board,
                "--if-revision",
                revision,
                "--file",
                patch_path,
                "--idempotency-key",
                key,
            ],
            None,
        )
    };
    let earliest = apply(
        "seed-shapes",
        json!([
            {"op":"create","element":{"kind":"rect","label":"original source","bounds":{"x":80,"y":100,"width":110,"height":60}}},
            {"op":"create","element":{"kind":"rect","label":"original neighbor","bounds":{"x":410,"y":100,"width":110,"height":60}}}
        ]),
    )?;
    let legacy = earliest["apply"]["change_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("legacy change ID"))?;
    let workspace = home
        .path()
        .join("Library/Application Support/dev.Scratchpad.Scratchpad/blocks.sqlite3");
    rusqlite::Connection::open(workspace)?.execute_batch(
        "DROP TABLE whiteboard_change_inverse; DROP TABLE whiteboard_revert_receipts;",
    )?;
    sp(
        &["history", "revert", legacy, "--dry-run"],
        Some("not_revertible"),
    )?;
    let edited = apply(
        "edit-source",
        json!([
            {"op":"update","id":"el_0","changes":{"label":{"set":"edited source"}}},
            {"op":"reorder","id":"el_1","position":{"after":"el_0"}}
        ]),
    )?;
    sp(
        &["history", "revert", legacy, "--dry-run"],
        Some("not_revertible"),
    )?;
    let change = edited["apply"]["change_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("change ID"))?;
    apply(
        "edit-unrelated",
        json!([{"op":"update","id":"el_1","changes":{"label":{"set":"later neighbor"}}}]),
    )?;
    let revert = [
        "history",
        "revert",
        change,
        "--idempotency-key",
        "reverse-source",
    ];
    let response = sp(&revert, None)?;
    assert_eq!(response["revert"]["reverted_change"], change);
    assert_ne!(response["revert"]["change_id"], change);
    assert_eq!(sp(&revert, None)?, response);
    let inspect = || {
        sp(
            &[
                "whiteboard",
                "inspect",
                "--doc",
                document,
                board,
                "--bounds",
                "0,0,700,400",
            ],
            None,
        )
    };
    let expected = inspect()?;
    assert_eq!(
        expected["whiteboard"]["elements"][0]["label"],
        "original source"
    );
    assert_eq!(
        expected["whiteboard"]["elements"][1]["label"],
        "later neighbor"
    );
    sp(
        &[
            "history",
            "revert",
            change,
            "--idempotency-key",
            "another-inverse",
        ],
        Some("conflict"),
    )?;
    assert_eq!(inspect()?, expected);
    Ok(())
}
